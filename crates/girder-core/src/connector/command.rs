//! Bounded execution of one connector CLI, and the authorization-link filter.
//!
//! Upstream `packages/connector/cli-account/src/executor.ts` and the `offer` check in
//! `runtime.ts`. A command that does not wait for the user gets 30 seconds. A command that waits
//! for the user gets 10 minutes. Stdout is kept up to 1 MiB and then the command fails. Stderr
//! keeps the last 4 KiB. The failure a page sees is the command name and the exit code, never the
//! output, because native output may contain credentials.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

/// Deadline for a command that does not wait for the user, including process start.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// Deadline for a command that waits for the user in a browser.
pub const AUTHORIZATION_TIMEOUT: Duration = Duration::from_secs(600);

/// Stdout kept, in UTF-8 bytes. More than this fails the command.
pub const MAX_OUTPUT_BYTES: usize = 1_048_576;

/// Stderr tail kept, in UTF-8 bytes.
pub const STDERR_TAIL_BYTES: usize = 4_096;

const DRAIN_AFTER_EXIT: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(20);

/// One command that exited. A nonzero code is the caller's to interpret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOutput {
    /// The process exit code. `None` when the process was signalled.
    pub exit_code: Option<i32>,
    /// At most [`MAX_OUTPUT_BYTES`] of stdout.
    pub stdout: String,
    /// The last [`STDERR_TAIL_BYTES`] of stderr.
    pub stderr: String,
}

/// Why a command did not return an exit code.
#[derive(Debug)]
pub enum RunError {
    /// The executable could not be spawned.
    Spawn,
    /// The deadline elapsed.
    Timeout,
    /// The process ended by a signal.
    Signalled,
    /// Stdout exceeded [`MAX_OUTPUT_BYTES`].
    Overflow,
    /// The operation was cancelled.
    Cancelled,
}

/// Accepts an HTTPS authorization URL on one of `hosts` or their subdomains.
///
/// Credentials in the URL, any other scheme, and a host that only shares a suffix are refused.
/// The returned string is the normalized URL.
#[must_use]
pub fn accept_authorization_url(value: &str, hosts: &[&str]) -> Option<String> {
    let url = url::Url::parse(value).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let trusted = hosts.iter().any(|allowed| {
        let allowed = allowed.to_ascii_lowercase();
        host == allowed || host.ends_with(&format!(".{allowed}"))
    });
    if !trusted {
        return None;
    }
    Some(url.to_string())
}

/// Runs `executable` with `args` until it exits, the deadline elapses, or `cancel` fires.
///
/// `on_line` sees each stdout and stderr line without its terminator. `\n`, `\r\n`, and a lone
/// `\r` each end a line. A line longer than that stream's limit is skipped whole.
///
/// # Errors
///
/// Spawn failure, timeout, signal, stdout overflow, and cancellation. The error does not carry
/// command output.
pub fn run_command(
    executable: &Path,
    args: &[String],
    timeout: Duration,
    cancel: &CancellationToken,
    mut on_line: Option<&mut dyn FnMut(&str, &str)>,
) -> Result<CommandOutput, RunError> {
    if cancel.is_cancelled() {
        return Err(RunError::Cancelled);
    }
    let mut child = Command::new(executable)
        .args(args)
        .current_dir(working_directory())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| RunError::Spawn)?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (tx, rx) = mpsc::channel();
    spawn_reader(stdout, "stdout", MAX_OUTPUT_BYTES, false, tx.clone());
    spawn_reader(stderr, "stderr", STDERR_TAIL_BYTES, true, tx);
    drop_reader_end(rx, &mut child, timeout, cancel, &mut on_line)
}

fn working_directory() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

enum ReaderEvent {
    Line {
        stream: &'static str,
        line: String,
    },
    Done {
        stream: &'static str,
        text: String,
        overflowed: bool,
    },
}

fn spawn_reader<R>(
    pipe: Option<R>,
    stream: &'static str,
    max_bytes: usize,
    tail: bool,
    tx: mpsc::Sender<ReaderEvent>,
) where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let Some(mut pipe) = pipe else {
            let _ = tx.send(ReaderEvent::Done {
                stream,
                text: String::new(),
                overflowed: false,
            });
            return;
        };
        let mut raw = Vec::new();
        let mut buf = [0_u8; 8_192];
        let mut text = String::new();
        let mut overflowed = false;
        let mut splitter = LineSplitter::new(max_bytes);
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let chunk = &buf[..n];
                    if tail {
                        text.push_str(&String::from_utf8_lossy(chunk));
                        text = utf8_tail(&text, max_bytes);
                    } else if !overflowed {
                        raw.extend_from_slice(chunk);
                        if raw.len() > max_bytes {
                            overflowed = true;
                            raw.clear();
                        }
                    }
                    let decoded = String::from_utf8_lossy(chunk);
                    splitter.push(&decoded, &mut |line| {
                        let _ = tx.send(ReaderEvent::Line {
                            stream,
                            line: line.to_owned(),
                        });
                    });
                }
                Err(_) => break,
            }
        }
        splitter.end(&mut |line| {
            let _ = tx.send(ReaderEvent::Line {
                stream,
                line: line.to_owned(),
            });
        });
        if !tail && !overflowed {
            text = String::from_utf8_lossy(&raw).into_owned();
        }
        let _ = tx.send(ReaderEvent::Done {
            stream,
            text,
            overflowed,
        });
    });
}

fn drop_reader_end(
    rx: Receiver<ReaderEvent>,
    child: &mut Child,
    timeout: Duration,
    cancel: &CancellationToken,
    on_line: &mut Option<&mut dyn FnMut(&str, &str)>,
) -> Result<CommandOutput, RunError> {
    let started = Instant::now();
    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut stdout_done = false;
    let mut stderr_done = false;
    let mut overflowed = false;
    let mut exit: Option<std::process::ExitStatus> = None;
    let mut drain_deadline: Option<Instant> = None;
    loop {
        if cancel.is_cancelled() {
            stop_child(child);
            return Err(RunError::Cancelled);
        }
        if started.elapsed() > timeout {
            stop_child(child);
            return Err(RunError::Timeout);
        }
        if exit.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    exit = Some(status);
                    drain_deadline = Some(Instant::now() + DRAIN_AFTER_EXIT);
                }
                Ok(None) => {}
                Err(_) => {
                    stop_child(child);
                    return Err(RunError::Spawn);
                }
            }
        }
        if stdout_done && stderr_done && exit.is_some() {
            break;
        }
        if drain_deadline.is_some_and(|deadline| Instant::now() > deadline) {
            break;
        }
        match rx.recv_timeout(POLL) {
            Ok(ReaderEvent::Line { stream, line }) => {
                if let Some(callback) = on_line.as_mut() {
                    callback(stream, &line);
                }
            }
            Ok(ReaderEvent::Done {
                stream,
                text,
                overflowed: over,
            }) => {
                if stream == "stdout" {
                    stdout = text;
                    stdout_done = true;
                    overflowed = over;
                } else {
                    stderr = text;
                    stderr_done = true;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                stdout_done = true;
                stderr_done = true;
            }
        }
    }
    let status = match exit {
        Some(status) => status,
        None => {
            stop_child(child);
            return Err(RunError::Timeout);
        }
    };
    let _ = child.wait();
    if overflowed {
        return Err(RunError::Overflow);
    }
    if terminated_by_signal(&status) {
        return Err(RunError::Signalled);
    }
    Ok(CommandOutput {
        exit_code: status.code(),
        stdout,
        stderr,
    })
}

fn stop_child(child: &mut Child) {
    #[cfg(unix)]
    {
        if let Some(pid) = child.id().try_into().ok() {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
        let grace = Instant::now() + DRAIN_AFTER_EXIT;
        while Instant::now() < grace {
            if child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(POLL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn terminated_by_signal(status: &std::process::ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        return status.signal().is_some() && status.code().is_none();
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        false
    }
}

/// The longest suffix of `text` that fits in `max_bytes` UTF-8 bytes.
#[must_use]
pub fn utf8_tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut start = bytes.len().saturating_sub(max_bytes);
    while start < bytes.len() && bytes[start] & 0b1100_0000 == 0b1000_0000 {
        start += 1;
    }
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

/// Incremental line splitting. A line longer than `max_bytes` is dropped whole.
struct LineSplitter {
    line: String,
    bytes: usize,
    skipping: bool,
    after_cr: bool,
    max_bytes: usize,
}

impl LineSplitter {
    fn new(max_bytes: usize) -> Self {
        Self {
            line: String::new(),
            bytes: 0,
            skipping: false,
            after_cr: false,
            max_bytes,
        }
    }

    fn push(&mut self, text: &str, emit: &mut dyn FnMut(&str)) {
        let chars: Vec<char> = text.chars().collect();
        let mut index = 0;
        if self.after_cr && chars.first() == Some(&'\n') {
            index = 1;
        }
        while index < chars.len() {
            let ch = chars[index];
            if ch == '\n' || ch == '\r' {
                self.finish(emit);
                if ch == '\r' && chars.get(index + 1) == Some(&'\n') {
                    index += 1;
                }
                index += 1;
                continue;
            }
            self.append(ch);
            index += 1;
        }
        self.after_cr = text.ends_with('\r');
    }

    fn end(&mut self, emit: &mut dyn FnMut(&str)) {
        if !self.line.is_empty() || self.bytes > 0 {
            if !self.skipping {
                emit(&self.line);
            }
        }
        self.line.clear();
        self.bytes = 0;
        self.skipping = false;
    }

    fn append(&mut self, ch: char) {
        if self.skipping {
            return;
        }
        self.bytes += ch.len_utf8();
        if self.bytes > self.max_bytes {
            self.skipping = true;
            self.line.clear();
        } else {
            self.line.push(ch);
        }
    }

    fn finish(&mut self, emit: &mut dyn FnMut(&str)) {
        if !self.skipping {
            emit(&self.line);
        }
        self.line.clear();
        self.bytes = 0;
        self.skipping = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorization_urls_stay_on_the_plugin_hosts() {
        let hosts = ["feishu.cn", "larksuite.com"];
        assert!(accept_authorization_url("http://feishu.cn/a", &hosts).is_none());
        assert!(accept_authorization_url("https://user:pw@feishu.cn/a", &hosts).is_none());
        assert!(accept_authorization_url("https://evil.com/a", &hosts).is_none());
        assert!(accept_authorization_url("https://feishu.cn.evil.com/a", &hosts).is_none());
        assert!(accept_authorization_url("https://notfeishu.cn/a", &hosts).is_none());
        let ok = accept_authorization_url("https://accounts.feishu.cn/oauth", &hosts)
            .expect("subdomain");
        assert!(ok.starts_with("https://accounts.feishu.cn/"));
        assert!(accept_authorization_url("https://feishu.cn/oauth", &hosts).is_some());
    }

    #[test]
    fn utf8_tail_cuts_on_a_character_boundary() {
        let text = "ééé";
        let tail = utf8_tail(text, 3);
        assert_eq!(tail, "é");
    }

    #[test]
    fn lines_split_on_cr_lf_and_skip_an_overlong_line() {
        let mut splitter = LineSplitter::new(4);
        let mut lines = Vec::new();
        splitter.push("ab\r\ncd\ré", &mut |line| lines.push(line.to_owned()));
        splitter.end(&mut |line| lines.push(line.to_owned()));
        assert_eq!(
            lines,
            vec!["ab".to_owned(), "cd".to_owned(), "é".to_owned()]
        );

        let mut splitter = LineSplitter::new(2);
        let mut lines = Vec::new();
        splitter.push("abcd\nok", &mut |line| lines.push(line.to_owned()));
        splitter.end(&mut |line| lines.push(line.to_owned()));
        assert_eq!(lines, vec!["ok".to_owned()]);
    }
}
