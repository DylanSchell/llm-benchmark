//! Kube exec helpers.
//!
//! The exec API is the cluster equivalent of `docker exec`: it runs a command inside the
//! sandbox container and streams stdout/stderr back. Unlike `docker run`, there is no exit-code
//! field in the response, so the exit code is read from the exec status object (`ExitCode` cause),
//! which is what the API server sends on the status channel.

use anyhow::{anyhow, Context};
use benchmark_types::cancellation::CancellationToken;
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Status;
use kube::api::{Api, AttachParams};
use kube::Client;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::time::Duration;
use tracing::debug;

/// A callback fed each output line as it arrives.
type LineSink = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

/// One exec target: a pod in a namespace.
#[derive(Clone)]
pub struct ExecTarget {
    client: Client,
    namespace: String,
    pod: String,
}

impl ExecTarget {
    pub fn new(client: Client, namespace: impl Into<String>, pod: impl Into<String>) -> Self {
        Self {
            client,
            namespace: namespace.into(),
            pod: pod.into(),
        }
    }

    /// Run `argv` in the sandbox container and collect stdout, stderr and the exit code.
    ///
    /// `stdin` is written to the command's standard input and then closed; `None` means the
    /// command gets no stdin (the default for every agent/test command).
    pub async fn collect(
        &self,
        argv: &[String],
        stdin: Option<Vec<u8>>,
    ) -> Result<ExecOutcome, anyhow::Error> {
        let api: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let attach = AttachParams {
            container: Some("sandbox".to_string()),
            stdin: stdin.is_some(),
            stdout: true,
            stderr: true,
            tty: false,
            // The default pipe is 1 KiB; agents emit multi-MB JSON streams and tar archives.
            max_stdout_buf_size: Some(1024 * 1024),
            max_stderr_buf_size: Some(1024 * 1024),
            ..Default::default()
        };

        let mut attached = api
            .exec(&self.pod, argv.iter().cloned(), &attach)
            .await
            .with_context(|| format!("kube exec failed in pod {}", self.pod))?;

        let status_fut = attached.take_status();
        let stdout_reader = attached.stdout();
        let stderr_reader = attached.stderr();
        let stdin_writer = attached.stdin();

        let stdout_task = tokio::spawn(async move {
            let mut buffer = Vec::new();
            if let Some(mut reader) = stdout_reader {
                let _ = reader.read_to_end(&mut buffer).await;
            }
            buffer
        });

        let stderr_task = tokio::spawn(async move {
            let mut buffer = Vec::new();
            if let Some(mut reader) = stderr_reader {
                let _ = reader.read_to_end(&mut buffer).await;
            }
            buffer
        });

        let stdin_task = stdin.map(|bytes| {
            tokio::spawn(async move {
                if let Some(mut writer) = stdin_writer {
                    let _ = writer.write_all(&bytes).await;
                    // Dropping the writer does not close stdin; shutdown sends EOF.
                    let _ = writer.shutdown().await;
                }
            })
        });

        let status = async {
            match status_fut {
                Some(fut) => fut.await,
                None => None,
            }
        };

        let (joined, status) = tokio::join!(attached.join(), status);
        if let Some(task) = stdin_task {
            let _ = task.await;
        }
        let stdout = stdout_task.await.unwrap_or_default();
        let stderr = stderr_task.await.unwrap_or_default();

        let joined_ok = joined.is_ok();
        if !joined_ok {
            debug!("kube exec stream ended with an error in pod {}", self.pod);
        }
        let exit_code = exit_code_from_status(status.as_ref(), joined_ok);

        Ok(ExecOutcome {
            stdout,
            stderr,
            exit_code,
            aborted: false,
        })
    }

    /// Run `argv` and forward each output line to `on_line` as it arrives.
    ///
    /// This is the agent path: it must stream into the message processors live, not after the
    /// command exits. `timeout` bounds the whole command; `cancellation` aborts promptly. On
    /// either, the caller deletes the Job, which is what stops the in-pod process.
    pub async fn stream_lines(
        &self,
        argv: &[String],
        stdin: Option<Vec<u8>>,
        on_line: Option<LineSink>,
        timeout: Duration,
        cancellation: Option<CancellationToken>,
    ) -> Result<ExecOutcome, anyhow::Error> {
        let api: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let attach = AttachParams {
            container: Some("sandbox".to_string()),
            stdin: stdin.is_some(),
            stdout: true,
            stderr: true,
            tty: false,
            max_stdout_buf_size: Some(1024 * 1024),
            max_stderr_buf_size: Some(1024 * 1024),
            ..Default::default()
        };

        let mut attached = api
            .exec(&self.pod, argv.iter().cloned(), &attach)
            .await
            .with_context(|| format!("kube exec failed in pod {}", self.pod))?;

        let status_fut = attached.take_status();
        let status_task = status_fut.map(|fut| tokio::spawn(fut));
        let stdout_reader = attached.stdout();
        let stderr_reader = attached.stderr();
        let stdin_writer = attached.stdin();

        let stdout_task = tokio::spawn(read_lines(stdout_reader, on_line.clone()));
        let stderr_task = tokio::spawn(read_lines(stderr_reader, on_line));
        let stdin_task = stdin.map(|bytes| {
            tokio::spawn(async move {
                if let Some(mut writer) = stdin_writer {
                    let _ = writer.write_all(&bytes).await;
                    let _ = writer.shutdown().await;
                }
            })
        });

        // Poll the join, cancellation and an absolute deadline in one loop. `join_task` is
        // abortable; dropping its join future is what aborts the websocket task.
        let mut join_task = tokio::spawn(async move { attached.join().await });
        let deadline = tokio::time::Instant::now() + timeout;
        let aborted = loop {
            tokio::select! {
                biased;
                _ = cancel_poll(&cancellation) => {
                    if cancellation.as_ref().is_some_and(|t| t.is_cancelled()) {
                        break true;
                    }
                }
                _ = tokio::time::sleep_until(deadline) => break true,
                _ = &mut join_task => break false,
            }
        };
        if aborted {
            join_task.abort();
        }

        let stdout = await_lines(stdout_task).await;
        let stderr = await_lines(stderr_task).await;
        if let Some(task) = stdin_task {
            let _ = task.await;
        }
        let status = match status_task {
            Some(task) => task.await.unwrap_or(None),
            None => None,
        };

        let exit_code = exit_code_from_status(status.as_ref(), !aborted);
        Ok(ExecOutcome {
            stdout: stdout.join("\n").into_bytes(),
            stderr: stderr.join("\n").into_bytes(),
            exit_code,
            aborted,
        })
    }

    /// Run a shell command and discard its output. Used for `mkdir`, `tar` and `pkill`.
    pub async fn shell(&self, script: &str) -> Result<(), anyhow::Error> {
        let argv = vec!["sh".to_string(), "-c".to_string(), script.to_string()];
        let outcome = self.collect(&argv, None).await?;
        if outcome.exit_code != 0 {
            let stderr = String::from_utf8_lossy(&outcome.stderr);
            return Err(anyhow!(
                "pod shell command failed with exit {}: {}",
                outcome.exit_code,
                benchmark_core::safe_truncate(&stderr, 500)
            ));
        }
        Ok(())
    }
}

/// What one exec produced.
pub struct ExecOutcome {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: i32,
    /// The stream was aborted by cancellation or the whole-command timeout.
    pub aborted: bool,
}

/// Read the exit code from the exec status object.
///
/// Kubernetes sends `{"status":"Success","details":{"causes":[{"reason":"ExitCode","message":"0"}]}}`.
/// When no status arrives (an older protocol or a dropped stream), fall back to the stream's own
/// completion: a cleanly closed stream is success, anything else is a failure.
fn exit_code_from_status(status: Option<&Status>, joined_ok: bool) -> i32 {
    if let Some(status) = status {
        if let Some(details) = &status.details {
            if let Some(causes) = &details.causes {
                for cause in causes {
                    if cause.reason.as_deref() == Some("ExitCode") {
                        return cause
                            .message
                            .as_deref()
                            .and_then(|m| m.parse::<i32>().ok())
                            .unwrap_or(-1);
                    }
                }
            }
        }
        if status.status.as_deref() == Some("Success") {
            return 0;
        }
        return 1;
    }

    if joined_ok {
        0
    } else {
        -1
    }
}

/// Read a stream line by line, forwarding each line to `on_line`.
async fn read_lines(
    reader: Option<tokio::io::ReadHalf<tokio::io::SimplexStream>>,
    on_line: Option<LineSink>,
) -> Vec<String> {
    let mut lines = Vec::new();
    let Some(reader) = reader else {
        return lines;
    };
    let mut reader = BufReader::new(reader).lines();
    while let Ok(Some(line)) = reader.next_line().await {
        if let Some(callback) = &on_line {
            callback(&line);
        }
        lines.push(line);
    }
    lines
}

/// Wait for a reader task, but never forever.
async fn await_lines(task: tokio::task::JoinHandle<Vec<String>>) -> Vec<String> {
    match tokio::time::timeout(Duration::from_secs(30), task).await {
        Ok(Ok(lines)) => lines,
        _ => Vec::new(),
    }
}

/// Poll the cancellation token every 500 ms, like the docker path.
async fn cancel_poll(cancellation: &Option<CancellationToken>) {
    if cancellation.as_ref().is_some_and(|t| t.is_cancelled()) {
        return;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{StatusCause, StatusDetails};

    fn status_with_exit(code: &str) -> Status {
        Status {
            status: Some("Failure".to_string()),
            details: Some(StatusDetails {
                causes: Some(vec![StatusCause {
                    reason: Some("ExitCode".to_string()),
                    message: Some(code.to_string()),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn exit_code_comes_from_the_status_cause() {
        assert_eq!(exit_code_from_status(Some(&status_with_exit("0")), true), 0);
        assert_eq!(exit_code_from_status(Some(&status_with_exit("7")), true), 7);
        assert_eq!(
            exit_code_from_status(Some(&status_with_exit("137")), false),
            137
        );
    }

    #[test]
    fn success_status_without_a_cause_is_zero() {
        let status = Status {
            status: Some("Success".to_string()),
            ..Default::default()
        };
        assert_eq!(exit_code_from_status(Some(&status), true), 0);
    }

    #[test]
    fn a_missing_status_falls_back_to_stream_completion() {
        assert_eq!(exit_code_from_status(None, true), 0);
        assert_eq!(exit_code_from_status(None, false), -1);
    }
}
