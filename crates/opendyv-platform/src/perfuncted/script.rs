//! Ordered commands over the public `pf run - --input-only` script interface.
use std::process::Stdio;

use serde::Deserialize;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};

use super::{CLEANUP_TIMEOUT, COMMAND_TIMEOUT, MAX_RESPONSE_BYTES, Perfuncted, PlatformError, input_error, terminate};
use crate::input::{CommandCancellation, wait_for_command_cancellation};

pub(super) const ARGS: &[&str] = &["run", "-", "--input-only"];

#[derive(Clone, Copy)]
pub(super) struct Cancellation<'a> {
    pub(super) session: &'a Perfuncted,
    pub(super) start_epoch: u64,
    pub(super) signal: CommandCancellation<'a>,
}

pub(super) struct Script {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    pub(super) held: Vec<String>,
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
        Ok(Self { child, stdin, stdout: BufReader::new(stdout), held: Vec::new() })
    }

    pub(super) async fn command(
        &mut self,
        line: Option<&str>,
        cancellation: Cancellation<'_>,
    ) -> Result<(), PlatformError> {
        let reply = tokio::select! {
            biased;
            _ = wait_for_command_cancellation(cancellation.signal) => Err(input_error("pf script cancelled")),
            _ = cancellation.session.wait_for_cancel_epoch(cancellation.start_epoch) => Err(input_error("pf script cancelled")),
            _ = tokio::signal::ctrl_c() => Err(input_error("pf script interrupted")),
            result = tokio::time::timeout(COMMAND_TIMEOUT, self.exchange(line)) => {
                result.map_err(|_| input_error("pf script timed out"))?
            }
        }?;
        validate_native_input(&reply)
    }

    async fn exchange(&mut self, line: Option<&str>) -> Result<Vec<u8>, PlatformError> {
        // Dispatch stops on a malformed or failed action. The following info
        // response confirms that dispatch completed, with no claim about the
        // receiving application. Only the adapter generates script commands.
        let request = line.map_or_else(|| "info\n".to_owned(), |line| format!("{line}\ninfo\n"));
        self.stdin.write_all(request.as_bytes()).await.map_err(|_| input_error("could not write pf script"))?;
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
        let Self { mut child, stdin, stdout: _, held: _ } = self;
        // EOF unblocks the script reader. On Sway, disconnecting the native
        // virtual keyboard releases its pressed keys even if pf was killed.
        drop(stdin);
        match tokio::time::timeout(CLEANUP_TIMEOUT, child.wait()).await {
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

/// Keep the operand on one record and escape the characters that are
/// structural inside a double-quoted field.
pub(super) fn text_command(text: &str) -> Result<String, PlatformError> {
    if text.contains('{') || text.chars().any(char::is_control) {
        return Err(input_error("release held keys before typing an opening brace or a control character"));
    }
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
