//! Ordered commands over the public `pf run - --input-only` script interface.
use std::pin::Pin;
use std::process::Stdio;

use serde::Deserialize;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};

use super::{CLEANUP_TIMEOUT, COMMAND_TIMEOUT, MAX_RESPONSE_BYTES, Perfuncted, PlatformError, input_error, terminate};
use crate::input::{Approval, CommandCancellation, wait_for_command_cancellation};

pub(super) const ARGS: &[&str] = &["run", "-", "--input-only"];

#[derive(Clone, Copy)]
pub(super) struct Cancellation<'a> {
    pub(super) session: &'a Perfuncted,
    pub(super) start_epoch: u64,
    pub(super) signal: CommandCancellation<'a>,
    pub(super) approval: Option<&'a Approval<'a>>,
}

pub(super) enum Record<'a> {
    Info,
    Input(&'a str),
    Down(String),
    Up,
}

pub(super) struct Script {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    pub(super) held: Vec<String>,
    at_boundary: bool,
}

impl Script {
    pub(super) fn spawn(mut process: Command) -> Result<Self, PlatformError> {
        let mut child = process
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|err| input_error(format!("could not start pf script: {err}")))?;
        let stdin = child.stdin.take().ok_or_else(|| input_error("pf script stdin unavailable"))?;
        let stdout = child.stdout.take().ok_or_else(|| input_error("pf script stdout unavailable"))?;
        Ok(Self { child, stdin, stdout: BufReader::new(stdout), held: Vec::new(), at_boundary: true })
    }

    pub(super) async fn command(
        &mut self,
        record: Record<'_>,
        cancellation: Cancellation<'_>,
    ) -> Result<(), PlatformError> {
        let reply = tokio::select! {
            biased;
            _ = wait_for_command_cancellation(cancellation.signal) => Err(input_error("pf script cancelled")),
            _ = cancellation.session.wait_for_cancel_epoch(cancellation.start_epoch) => Err(input_error("pf script cancelled")),
            _ = tokio::signal::ctrl_c() => Err(input_error("pf script interrupted")),
            result = tokio::time::timeout(COMMAND_TIMEOUT, self.exchange(record, cancellation)) => {
                result.map_err(|_| input_error("pf script timed out"))?
            }
        }?;
        validate_native_input(&reply)
    }

    async fn exchange(&mut self, record: Record<'_>, cancellation: Cancellation<'_>) -> Result<Vec<u8>, PlatformError> {
        // Dispatch stops on a malformed or failed action. The following info
        // response confirms that dispatch completed, with no claim about the
        // receiving application. Only the adapter generates script commands.
        let request = match &record {
            Record::Info => "info\n".to_owned(),
            Record::Input(line) => format!("{line}\ninfo\n"),
            Record::Down(key) => format!("key \"{{{key} down}}\"\ninfo\n"),
            Record::Up => format!("key \"{{{} up}}\"\ninfo\n", self.held.last().expect("held key")),
        };
        let mut remaining = request.as_bytes();
        while !remaining.is_empty() {
            let written = std::future::poll_fn(|cx| {
                let poll = cancellation.session.if_active(cancellation.signal, cancellation.start_epoch, || {
                    Ok(Pin::new(&mut self.stdin).poll_write(cx, remaining))
                })?;
                poll.map(|result| match result {
                    Ok(count) if count > 0 => Ok(count),
                    _ => Err(input_error("could not write pf script")),
                })
            })
            .await?;
            remaining = &remaining[written..];
            self.at_boundary = remaining.is_empty();
        }
        // A cancelled reply does not retract a queued key transition. Cleanup
        // follows the same pipe in order, without consuming a stale info reply.
        match record {
            Record::Down(key) => self.held.push(key),
            Record::Up => {
                self.held.pop();
            }
            _ => {}
        }
        let mut response = Vec::new();
        let mut bounded = (&mut self.stdout).take(MAX_RESPONSE_BYTES + 1);
        loop {
            let start = response.len();
            let count = bounded
                .read_until(b'\n', &mut response)
                .await
                .map_err(|_| input_error("could not read pf script response"))?;
            if count == 0 || response.len() as u64 > MAX_RESPONSE_BYTES {
                return Err(input_error("pf script exited or returned an oversized response before completing input"));
            }
            // info emits one indented JSON object. Nested objects end at
            // greater indentation, so no later response is consumed here.
            if &response[start..] == b"}\n" {
                return Ok(response);
            }
        }
    }

    pub(super) async fn close(self) -> Result<(), PlatformError> {
        let Self { mut child, mut stdin, mut stdout, held, at_boundary } = self;
        let shutdown = async {
            if at_boundary {
                for key in held.iter().rev() {
                    stdin.write_all(format!("key \"{{{key} up}}\"\n").as_bytes()).await?;
                }
            }
            // EOF also disconnects the native keyboard if the stream was interrupted.
            drop(stdin);
            tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await?;
            child.wait().await
        };
        match tokio::time::timeout(CLEANUP_TIMEOUT, shutdown).await {
            Ok(Ok(status)) if status.success() => Ok(()),
            Ok(Ok(status)) => Err(input_error(format!("pf script exited with {status}"))),
            _ => {
                terminate(&mut child).await;
                Err(input_error("pf script did not shut down cleanly"))
            }
        }
    }
}

fn validate_native_input(report: &[u8]) -> Result<(), PlatformError> {
    #[derive(Deserialize)]
    struct Report {
        capabilities: Capabilities,
    }

    #[derive(Deserialize)]
    struct Capabilities {
        input: Input,
    }

    #[derive(Deserialize)]
    struct Input {
        supported: bool,
        #[serde(default)]
        backend: String,
        #[serde(default)]
        operations: Vec<String>,
    }

    let report: Report =
        serde_json::from_slice(report).map_err(|_| input_error("invalid pf Wayland input capability report"))?;
    let input = report.capabilities.input;
    if !input.supported
        || input.backend != "*input.WlVirtualBackend"
        || !["keyboard", "pointer", "click", "scroll", "drag"]
            .iter()
            .all(|op| input.operations.iter().any(|operation| operation == op))
    {
        return Err(input_error("Perfuncted requires native Wayland virtual pointer and keyboard support"));
    }
    Ok(())
}

pub(super) fn validate_text(text: &str) -> Result<(), PlatformError> {
    if text.contains('{') || text.chars().any(char::is_control) {
        return Err(input_error("release held keys before typing an opening brace or a control character"));
    }
    Ok(())
}

/// Keep the operand on one record and escape the characters that are
/// structural inside a double-quoted field.
pub(super) fn text_command(text: &str) -> Result<String, PlatformError> {
    validate_text(text)?;
    let mut line = String::from("type -- \"");
    for ch in text.chars() {
        if matches!(ch, '\\' | '"') {
            line.push('\\');
        }
        line.push(ch);
    }
    line.push('"');
    Ok(line)
}
