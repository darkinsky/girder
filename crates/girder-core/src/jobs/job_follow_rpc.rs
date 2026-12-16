//! `job.follow`: reading a job's output from a byte offset.
//!
//! The standard Remote mux receives an `opened` anchor, output batches, and a terminal `status` frame.
//! The existing cursor-based projection remains available to code that reads the job model directly:
//! `from` names the byte already held and `next` names the next byte to request.
//!
//! # Why the job's output is addressed by bytes rather than by chunk index
//!
//! A chunk index would count frames, and frames are this layer's shape rather than the job's. A client that
//! reconnected with a different build could count differently. The offset is the job's own coordinate and survives any
//! change to how a frame is shaped.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::api::job::{project, project_chunk};
use crate::api::remote::{RemoteCall, RemoteError, RemoteRegistry};
use crate::jobs::{JobRegistry, Status};

/// The namespace and method this module registers.
pub const NAMESPACE: &str = "job";
/// The method name.
pub const METHOD: &str = "follow";

/// How long `job.follow` waits after a wake before reading the next burst.
///
/// Upstream `observeFlushMs`. Output that arrives inside the window leaves as one frame.
const OBSERVE_FLUSH: Duration = Duration::from_millis(100);

/// Soft cap on one output frame, in UTF-8 bytes. Upstream `observeMaxFrameBytes`.
///
/// A single chunk larger than the cap ships whole. A lossy flag rides only the first frame of a split.
const OBSERVE_MAX_FRAME_BYTES: usize = 65_536;

/// Registers `job.follow`.
pub fn register_job_follow(registry: &mut RemoteRegistry, jobs: &Arc<JobRegistry>) {
    let unary_jobs = Arc::clone(jobs);
    registry.register(NAMESPACE, METHOD, move |call: RemoteCall| {
        let jobs = Arc::clone(&unary_jobs);
        Box::pin(async move { follow(&call.args, &jobs) })
    });
    let jobs = Arc::clone(jobs);
    registry.register_stream(NAMESPACE, METHOD, move |open| {
        let jobs = Arc::clone(&jobs);
        Box::pin(async move { follow_stream(open, jobs).await })
    });
    registry.declare(
        NAMESPACE,
        METHOD,
        crate::guard::access::Declaration::read("job"),
    );
}

async fn follow_stream(open: girder_core::StreamOpen, jobs: Arc<JobRegistry>) {
    let Some(job_id) = open.call.args.get("jobId").and_then(Value::as_str) else {
        let _ = open
            .fail(RemoteError::InvalidArguments {
                namespace: NAMESPACE.to_owned(),
                method: METHOD.to_owned(),
                message: "`jobId` is required".to_owned(),
            })
            .await;
        return;
    };
    let session_id = open
        .call
        .args
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let job_id = job_id.to_owned();
    let job = match jobs.get(&job_id) {
        Ok(job) if job.visible_to(session_id) => job,
        Ok(_) => {
            let _ = open.fail(hidden_job(&job_id)).await;
            return;
        }
        Err(error) => {
            let _ = open.fail(missing_job(&error)).await;
            return;
        }
    };
    let mut cursor = open
        .call
        .args
        .get("from")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| job.output.head_offset());
    let opened = serde_json::json!({
        "type": "opened",
        "job": job_view(&job),
        "from": cursor,
    });
    if !open.push(opened).await {
        return;
    }
    let mut uplink_open = true;

    loop {
        let notified = jobs.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let job = match jobs.get(&job_id) {
            Ok(job) => job,
            Err(_) => return,
        };
        let (chunks, lost) = job.output.read_from(cursor);
        if !chunks.is_empty() || lost {
            let next = chunks.last().map_or(cursor, |chunk| {
                chunk
                    .at
                    .saturating_add(u64::try_from(chunk.text.len()).unwrap_or(0))
            });
            for frame in output_frames(&chunks, lost, next) {
                if !open.push(frame).await {
                    return;
                }
            }
            if !chunks.is_empty() {
                cursor = next;
                continue;
            }
        }
        if job.status.is_terminal() {
            if open
                .push(serde_json::json!({
                    "type": "status",
                    "job": job_view(&job),
                }))
                .await
            {
                return;
            }
            return;
        }

        tokio::select! {
            () = open.cancel.cancelled() => return,
            incoming = open.uplink.recv(), if uplink_open => {
                match incoming {
                    Ok(Some(_)) => {}
                    Ok(None) => uplink_open = false,
                    Err(_) => return,
                }
            }
            () = notified => {}
        }
        tokio::select! {
            () = open.cancel.cancelled() => return,
            () = tokio::time::sleep(OBSERVE_FLUSH) => {}
        }
    }
}

fn hidden_job(job_id: &str) -> RemoteError {
    RemoteError::Failed(format!(
        "job/not-found: job {job_id} belongs to another session"
    ))
}

fn missing_job(error: &impl std::fmt::Display) -> RemoteError {
    RemoteError::Failed(format!("job/not-found: {error}"))
}

/// Splits one read into output frames at [`OBSERVE_MAX_FRAME_BYTES`].
fn output_frames(chunks: &[crate::jobs::JobChunk], lost: bool, next: u64) -> Vec<Value> {
    if chunks.is_empty() {
        return if lost {
            vec![output_frame(&[], next, true)]
        } else {
            Vec::new()
        };
    }
    let mut frames = Vec::new();
    let mut start = 0usize;
    let mut bytes = 0usize;
    let mut first = true;
    let mut index = 0usize;
    while index < chunks.len() {
        let size = chunks[index].text.len();
        if index > start && bytes.saturating_add(size) > OBSERVE_MAX_FRAME_BYTES {
            frames.push(output_frame(
                &chunks[start..index],
                frame_next(&chunks[start..index]),
                lost && first,
            ));
            first = false;
            start = index;
            bytes = 0;
        }
        if size > OBSERVE_MAX_FRAME_BYTES && start == index {
            frames.push(output_frame(
                &chunks[index..=index],
                frame_next(&chunks[index..=index]),
                lost && first,
            ));
            first = false;
            start = index + 1;
            bytes = 0;
            index += 1;
            continue;
        }
        bytes = bytes.saturating_add(size);
        index += 1;
    }
    if start < chunks.len() {
        frames.push(output_frame(
            &chunks[start..],
            frame_next(&chunks[start..]),
            lost && first,
        ));
    }
    frames
}

fn frame_next(chunks: &[crate::jobs::JobChunk]) -> u64 {
    chunks.last().map_or(0, |chunk| {
        chunk
            .at
            .saturating_add(u64::try_from(chunk.text.len()).unwrap_or(0))
    })
}

fn output_frame(chunks: &[crate::jobs::JobChunk], next: u64, lossy: bool) -> Value {
    serde_json::json!({
        "type": "output",
        "chunks": chunks.iter().map(project_chunk_value).collect::<Vec<_>>(),
        "next": next,
        "lossy": lossy.then_some(true),
    })
}

fn job_view(job: &crate::jobs::Job) -> serde_json::Value {
    let view = project(job);
    serde_json::json!({
        "id": view.id,
        "kind": view.kind,
        "label": view.label,
        "status": view.status,
        "code": view.code,
    })
}

fn project_chunk_value(chunk: &crate::jobs::JobChunk) -> serde_json::Value {
    let frame = project_chunk(chunk);
    serde_json::json!({
        "at": frame.at,
        "text": frame.text,
        "channel": frame.channel,
        "gap": frame.gap,
    })
}

/// Runs one poll.
fn follow(args: &Value, jobs: &JobRegistry) -> Result<Value, RemoteError> {
    let job_id =
        args.get("jobId")
            .and_then(Value::as_str)
            .ok_or_else(|| RemoteError::InvalidArguments {
                namespace: NAMESPACE.to_owned(),
                method: METHOD.to_owned(),
                message: "`jobId` is required".to_owned(),
            })?;
    // Absent means "from the beginning", which is what a client that just learned the id wants. Zero and absent agree.
    let from = args.get("from").and_then(Value::as_u64).unwrap_or(0);

    let session_id = args
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let job = jobs.get(job_id).map_err(|error| missing_job(&error))?;
    if !job.visible_to(session_id) {
        return Err(hidden_job(job_id));
    }

    let (chunks, lost) = job.output.read_from(from);
    let frames: Vec<Value> = chunks
        .iter()
        .map(|chunk| {
            let frame = project_chunk(chunk);
            serde_json::json!({
                "at": frame.at,
                "channel": frame.channel,
                "text": frame.text,
            })
        })
        .collect();

    // The offset *after* the last byte returned, which is `at` plus the text's length -- not `at` itself. Using the
    // starting offset re-reads the final line on the next poll, and a test caught exactly that: a cursor that resumes
    // one line early repeats a line, which a client would render twice.
    //
    // A poll that returned nothing leaves the cursor where it was, so a caller cannot be sent backwards.
    let next = chunks.last().map_or(from, |chunk| {
        chunk.at + u64::try_from(chunk.text.len()).unwrap_or(0)
    });

    Ok(serde_json::json!({
        "jobId": job_id,
        "frames": frames,
        "next": next,
        // A job that has stopped and has nothing further to send ends the subscription. Without this a client polls a
        // finished job forever, which is the shape of a bug that looks like a hang.
        // `lost` means the ring dropped data before `from`, so the caller's position is no longer continuous. That is
        // reported rather than hidden: a client resuming a log wants to know it missed output.
        "lost": lost,
        "done": !matches!(job.status, Status::Running),
        "status": job.status.as_str(),
    }))
}

#[cfg(test)]
mod tests {
    use super::{OBSERVE_MAX_FRAME_BYTES, follow, output_frames};
    use crate::{JobChannel, JobChunk, JobId, JobRegistry};
    use serde_json::json;

    fn chunk(at: u64, text: &str) -> JobChunk {
        JobChunk {
            at,
            text: text.to_owned(),
            channel: JobChannel::Stdout,
            gap: false,
        }
    }

    #[test]
    fn frames_split_at_the_byte_cap_and_a_single_oversize_chunk_ships_whole() {
        let half = "a".repeat(OBSERVE_MAX_FRAME_BYTES - 1);
        let rest = "b".repeat(2);
        let frames = output_frames(
            &[chunk(0, &half), chunk(half.len() as u64, &rest)],
            true,
            (half.len() + rest.len()) as u64,
        );
        assert_eq!(frames.len(), 2, "{frames:?}");
        assert_eq!(frames[0]["lossy"], true);
        assert!(frames[1]["lossy"].is_null());
        assert_eq!(frames[0]["chunks"][0]["text"], half);

        let big = "x".repeat(OBSERVE_MAX_FRAME_BYTES + 8);
        let frames = output_frames(&[chunk(0, &big)], false, big.len() as u64);
        assert_eq!(frames.len(), 1);
        assert_eq!(
            frames[0]["chunks"][0]["text"].as_str().unwrap().len(),
            big.len()
        );
    }

    #[test]
    fn a_hidden_job_and_a_missing_job_use_job_not_found() {
        let jobs = JobRegistry::new(1024);
        let id = JobId::new("job-1").expect("id");
        jobs.register_owned(&id, "test", "owned", Some("owner"))
            .expect("registered");
        let hidden =
            follow(&json!({"jobId": "job-1", "sessionId": "other"}), &jobs).expect_err("hidden");
        assert_eq!(hidden.wire_code(), "job/not-found");
        assert!(hidden.to_string().contains("belongs to another session"));

        let missing = follow(&json!({"jobId": "absent"}), &jobs).expect_err("missing");
        assert_eq!(missing.wire_code(), "job/not-found");
        assert!(missing.to_string().contains("no job `absent`"));
    }

    #[tokio::test]
    async fn follow_waits_out_the_flush_window_before_the_next_burst() {
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        use crate::api::extra::UplinkInbox;
        use crate::api::remote::{RemoteCall, StreamOpen};

        use super::follow_stream;

        let jobs = Arc::new(JobRegistry::new(64 * 1024));
        let id = JobId::new("job-1").expect("id");
        jobs.register(&id, "test", "burst").expect("registered");
        let call = RemoteCall {
            args: json!({"jobId": "job-1"}),
            peer: "test".to_owned(),
        };
        let (open, mut frames) = StreamOpen::pair(
            call,
            Arc::new(UplinkInbox::new(1024, "job/follow")),
            tokio_util::sync::CancellationToken::new(),
        );
        let running = Arc::clone(&jobs);
        tokio::spawn(async move {
            follow_stream(open, running).await;
        });

        let opened = tokio::time::timeout(Duration::from_secs(1), frames.recv())
            .await
            .expect("opened in time")
            .expect("opened")
            .expect("frame");
        assert_eq!(opened["type"], "opened");
        tokio::time::sleep(Duration::from_millis(40)).await;
        let started = Instant::now();
        jobs.append("job-1", "a", JobChannel::Stdout).expect("a");
        jobs.append("job-1", "b", JobChannel::Stdout).expect("b");
        jobs.append("job-1", "c", JobChannel::Stdout).expect("c");
        let output = tokio::time::timeout(Duration::from_secs(1), frames.recv())
            .await
            .expect("output in time")
            .expect("output")
            .expect("frame");
        assert!(
            started.elapsed() >= Duration::from_millis(70),
            "the burst should wait out the 100ms flush, elapsed {:?}",
            started.elapsed()
        );
        assert_eq!(output["type"], "output");
        let texts: Vec<_> = output["chunks"]
            .as_array()
            .expect("chunks")
            .iter()
            .map(|chunk| chunk["text"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(texts, ["a", "b", "c"]);
    }
}
