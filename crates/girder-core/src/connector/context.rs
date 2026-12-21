//! Runtime-context text that tells the model a connector CLI's absolute path.
//!
//! Upstream `packages/connector/cli-account/src/context.ts`. The text is never interpolated.
//! Paths are quoted as literals of the shell the Host gives the model: JSON strings for a POSIX
//! shell, PowerShell single quotes on Windows.

/// The runtime-context prose for one CLI.
///
/// `windows` selects the PowerShell dialect even when this process is not Windows, so the text
/// can be checked on either host. `executable` is quoted, not interpreted.
#[must_use]
pub fn cli_path_context_text(
    product: &str,
    program: &str,
    executable: &str,
    scripts: bool,
    windows: bool,
) -> String {
    if windows {
        let mut lines = vec![format!(
            "{product} CLI: run `{program}` by its absolute path with the call operator, & {}; the bare name may resolve to another installation or to none.",
            pwsh_literal(executable)
        )];
        if scripts {
            let prefix = format!("{};", win_dirname(executable));
            lines.push(format!(
                "Scripts in the {product} skill call `{program}` by name; start only the commands that run them with $env:PATH = {} + $env:PATH, and never run `{program}` by name yourself.",
                pwsh_literal(&prefix)
            ));
        }
        return lines.join("\n");
    }
    let quoted = serde_json::to_string(executable).unwrap_or_else(|_| "\"\"".to_owned());
    let mut lines = vec![format!(
        "{product} CLI: run `{program}` by its absolute path {quoted}; the bare name may resolve to another installation or to none."
    )];
    if scripts {
        let prefix = format!("{}:$PATH", posix_dirname(executable));
        let quoted_prefix = serde_json::to_string(&prefix).unwrap_or_else(|_| "\"\"".to_owned());
        lines.push(format!(
            "Scripts in the {product} skill call `{program}` by name; prefix only the commands that run them with PATH={quoted_prefix}, and never export PATH or run `{program}` by name yourself."
        ));
    }
    lines.join("\n")
}

fn pwsh_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn posix_dirname(path: &str) -> String {
    match path.rfind('/') {
        Some(0) => "/".to_owned(),
        Some(index) => path[..index].to_owned(),
        None => ".".to_owned(),
    }
}

fn win_dirname(path: &str) -> String {
    let trimmed = path.trim_end_matches(['\\', '/']);
    match trimmed.rfind(['\\', '/']) {
        Some(index) => {
            let parent = &trimmed[..index];
            if parent.ends_with(':') {
                format!("{parent}\\")
            } else if parent.is_empty() {
                "\\".to_owned()
            } else {
                parent.to_owned()
            }
        }
        None => ".".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_text_names_the_absolute_path_and_the_script_prefix() {
        let text = cli_path_context_text("Feishu", "lark-cli", "/opt/lark/lark-cli", true, false);
        assert_eq!(
            text,
            "Feishu CLI: run `lark-cli` by its absolute path \"/opt/lark/lark-cli\"; the bare name may resolve to another installation or to none.\n\
             Scripts in the Feishu skill call `lark-cli` by name; prefix only the commands that run them with PATH=\"/opt/lark:$PATH\", and never export PATH or run `lark-cli` by name yourself."
        );
    }

    #[test]
    fn windows_text_uses_powershell_quotes() {
        let text = cli_path_context_text(
            "DingTalk",
            "dws",
            r"C:\Tools\dws.exe",
            true,
            true,
        );
        assert!(text.contains("& 'C:\\Tools\\dws.exe'"));
        assert!(text.contains("$env:PATH = 'C:\\Tools;' + $env:PATH"));
        assert!(!text.contains("PATH="));
    }

    #[test]
    fn a_quote_in_a_powershell_path_is_doubled() {
        let text = cli_path_context_text("WeCom", "wecom-cli", r"C:\it's\wecom-cli.exe", false, true);
        assert!(text.contains(r"& 'C:\it''s\wecom-cli.exe'"));
    }
}
