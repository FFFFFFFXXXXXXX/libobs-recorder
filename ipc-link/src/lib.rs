use std::{
    io::{self, BufRead, BufReader, BufWriter, StdinLock, StdoutLock, Write},
    path::{Component, Path},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::Duration,
};

use intprocess_recorder::settings::{Adapter, Encoder, RecorderSettings};

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub enum IpcCommand {
    Init {
        libobs_data_path: Option<String>,
        plugin_bin_path: Option<String>,
        plugin_data_path: Option<String>,
    },
    Configure(RecorderSettings),
    Encoders,
    Adapter,
    StartRecording,
    StopRecording,
    IsRecording,
    Shutdown,
    Exit,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum IpcResponse {
    Ok,
    Encoders { available: Vec<Encoder>, selected: Encoder },
    Adapter(Adapter),
    Recording(bool),
    Err(String),
}

#[derive(Debug)]
pub struct IpcLinkMaster {
    tx: BufWriter<ChildStdin>,
    rx: BufReader<ChildStdout>,
    buffer: String,
    child_process: Child,
}

impl IpcLinkMaster {
    pub fn new(executable: impl AsRef<Path>) -> io::Result<Self> {
        let executable = executable.as_ref().canonicalize()?;

        let mut child_process = Command::new(executable.as_os_str())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .current_dir(executable.parent().unwrap_or_else(|| Path::new(&Component::RootDir)))
            .spawn()?;

        Ok(Self {
            tx: BufWriter::new(child_process.stdin.take().unwrap()),
            rx: BufReader::new(child_process.stdout.take().unwrap()),
            buffer: String::with_capacity(512),
            child_process,
        })
    }

    pub fn send(&mut self, cmd: IpcCommand) -> IpcResponse {
        if let Err(e) = serde_json::to_writer(&mut self.tx, &cmd) {
            return IpcResponse::Err(format!("{e:?}"));
        }
        if let Err(e) = self.tx.write(b"\n") {
            return IpcResponse::Err(format!("{e:?}"));
        }
        if let Err(e) = self.tx.flush() {
            return IpcResponse::Err(format!("{e:?}"));
        }

        loop {
            let line = match self.read_line() {
                Ok(line) => line,
                Err(e) => return IpcResponse::Err(format!("failed to read from recorder: {e}")),
            };
            match serde_json::from_str::<IpcResponse>(line) {
                Ok(response) => return response,
                // trim newlines from the end because log::info!() adds one
                Err(_) => log::info!("[rec]: {}", line.trim_end()),
            }
        }
    }

    pub fn drain_logs(&mut self) {
        while let Ok(line) = self.read_line() {
            // trim newlines from the end because log::info!() adds one
            log::info!("[rec]: {}", line.trim_end());
        }
    }

    fn read_line(&mut self) -> Result<&str, String> {
        self.buffer.clear();

        match self.rx.read_line(&mut self.buffer) {
            Ok(0) => Err("EOF".into()),
            Err(e) => Err(format!("{e:?}")),
            Ok(_) => Ok(&self.buffer),
        }
    }
}

impl Drop for IpcLinkMaster {
    fn drop(&mut self) {
        use wait_timeout::ChildExt;

        // the normal self.send function waits indefinitely for an answer that might not come if the subprocess
        // has already been stopped with IpcCommand::Exit
        _ = serde_json::to_writer(&mut self.tx, &IpcCommand::StopRecording);
        _ = self.tx.write(b"\n");
        _ = serde_json::to_writer(&mut self.tx, &IpcCommand::Shutdown);
        _ = self.tx.write(b"\n");
        _ = serde_json::to_writer(&mut self.tx, &IpcCommand::Exit);
        _ = self.tx.write(b"\n");
        _ = self.tx.flush();

        match self.child_process.wait_timeout(Duration::from_secs(3)) {
            Ok(Some(status)) if status.success() => { /* process exited successfully */ }
            _ => _ = self.child_process.kill(),
        }
    }
}

/// Why [`IpcLinkSlave::respond`] stopped serving commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum SlaveExit {
    /// The master sent [`IpcCommand::Exit`] and the handler accepted it.
    Exit,
    /// The IPC pipe closed underneath the loop: EOF on the command stream, or an
    /// error reading it or writing a response. The master is gone, typically
    /// because its process was closed or killed (an installer closing the app,
    /// for one), so nothing is listening and nothing will send
    /// [`IpcCommand::Shutdown`]. The caller should release whatever it holds and
    /// exit normally.
    Disconnected,
}

pub struct IpcLinkSlave<R = BufReader<StdinLock<'static>>, W = BufWriter<StdoutLock<'static>>> {
    tx: W,
    rx: R,
    buffer: String,
}

impl IpcLinkSlave {
    /// A slave talking to its master over this process's stdin and stdout.
    #[must_use]
    pub fn new() -> Self {
        Self::with_io(BufReader::new(io::stdin().lock()), BufWriter::new(io::stdout().lock()))
    }
}

impl<R: BufRead, W: Write> IpcLinkSlave<R, W> {
    /// A slave reading commands from `rx` and writing responses to `tx`.
    pub fn with_io(rx: R, tx: W) -> Self {
        Self {
            tx,
            rx,
            buffer: String::with_capacity(512),
        }
    }

    /// Serves commands until the handler returns `None` (in answer to
    /// [`IpcCommand::Exit`]) or the pipe to the master closes.
    ///
    /// Never panics on the pipe: a closed or failing pipe returns
    /// [`SlaveExit::Disconnected`], and a line that isn't a valid command is
    /// answered with [`IpcResponse::Err`] and skipped.
    pub fn respond(&mut self, mut handler: impl FnMut(IpcCommand) -> Option<IpcResponse>) -> SlaveExit {
        loop {
            let line = match self.read_line() {
                Ok(Some(line)) => line,
                Ok(None) | Err(_) => return SlaveExit::Disconnected,
            };
            if line.trim().is_empty() {
                continue;
            }

            let response = match serde_json::from_str::<IpcCommand>(line) {
                Ok(cmd) => match handler(cmd) {
                    Some(response) => response,
                    None => break,
                },
                Err(e) => IpcResponse::Err(format!("invalid command: {e}")),
            };
            if self.write_response(&response).is_err() {
                return SlaveExit::Disconnected;
            }
        }

        // Send one last IpcResponse::Ok because the other side is waiting for a response to IpcCommand::Exit.
        // The master may already have stopped reading, so a failure here is not an error.
        _ = self.write_response(&IpcResponse::Ok);
        SlaveExit::Exit
    }

    fn write_response(&mut self, response: &IpcResponse) -> io::Result<()> {
        serde_json::to_writer(&mut self.tx, response)?;
        self.tx.write_all(b"\n")?;
        self.tx.flush()
    }

    /// `Ok(None)` on EOF, i.e. the master closed its end of the pipe.
    fn read_line(&mut self) -> io::Result<Option<&str>> {
        self.buffer.clear();
        match self.rx.read_line(&mut self.buffer)? {
            0 => Ok(None),
            _ => Ok(Some(&self.buffer)),
        }
    }
}

impl Default for IpcLinkSlave {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A writer whose peer has gone away, like stdout after the master exits.
    struct ClosedPipe;

    impl Write for ClosedPipe {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }

    fn line(cmd: &IpcCommand) -> String {
        serde_json::to_string(cmd).unwrap() + "\n"
    }

    fn responses(out: &[u8]) -> Vec<IpcResponse> {
        std::str::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn eof_before_any_command_is_a_disconnect() {
        let mut out = Vec::new();
        let mut calls = 0;
        let exit = IpcLinkSlave::with_io(io::empty(), &mut out).respond(|_| {
            calls += 1;
            Some(IpcResponse::Ok)
        });

        assert_eq!(exit, SlaveExit::Disconnected);
        assert_eq!(calls, 0);
        assert!(out.is_empty(), "nothing is written to a master that has gone");
    }

    #[test]
    fn eof_after_commands_is_a_disconnect() {
        let input = line(&IpcCommand::IsRecording) + &line(&IpcCommand::StartRecording);
        let mut out = Vec::new();
        let mut seen = Vec::new();
        let exit = IpcLinkSlave::with_io(input.as_bytes(), &mut out).respond(|cmd| {
            seen.push(format!("{cmd:?}"));
            Some(IpcResponse::Recording(false))
        });

        assert_eq!(exit, SlaveExit::Disconnected);
        assert_eq!(seen, ["IsRecording", "StartRecording"]);
        assert_eq!(
            responses(&out),
            [IpcResponse::Recording(false), IpcResponse::Recording(false)]
        );
    }

    #[test]
    fn eof_in_the_middle_of_a_line_is_a_disconnect() {
        let mut out = Vec::new();
        let exit = IpcLinkSlave::with_io(&b"\"IsRec"[..], &mut out).respond(|_| panic!("no command was sent"));

        assert_eq!(exit, SlaveExit::Disconnected);
        assert_eq!(
            responses(&out).len(),
            1,
            "the partial line is answered as an invalid command"
        );
    }

    #[test]
    fn exit_answers_ok_and_reports_exit() {
        let input = line(&IpcCommand::Shutdown) + &line(&IpcCommand::Exit) + &line(&IpcCommand::IsRecording);
        let mut out = Vec::new();
        let exit = IpcLinkSlave::with_io(input.as_bytes(), &mut out).respond(|cmd| match cmd {
            IpcCommand::Exit => None,
            _ => Some(IpcResponse::Ok),
        });

        assert_eq!(exit, SlaveExit::Exit);
        assert_eq!(
            responses(&out),
            [IpcResponse::Ok, IpcResponse::Ok],
            "nothing after Exit is read"
        );
    }

    #[test]
    fn an_invalid_line_is_answered_and_skipped() {
        let input = "not json\n\n".to_string() + &line(&IpcCommand::IsRecording);
        let mut out = Vec::new();
        let exit = IpcLinkSlave::with_io(input.as_bytes(), &mut out).respond(|_| Some(IpcResponse::Recording(true)));

        assert_eq!(exit, SlaveExit::Disconnected);
        let responses = responses(&out);
        assert!(matches!(&responses[0], IpcResponse::Err(e) if e.starts_with("invalid command")));
        assert_eq!(
            responses[1..],
            [IpcResponse::Recording(true)],
            "the blank line is not answered"
        );
    }

    #[test]
    fn a_closed_response_pipe_is_a_disconnect() {
        let input = line(&IpcCommand::IsRecording) + &line(&IpcCommand::IsRecording);
        let mut calls = 0;
        let exit = IpcLinkSlave::with_io(input.as_bytes(), ClosedPipe).respond(|_| {
            calls += 1;
            Some(IpcResponse::Ok)
        });

        assert_eq!(exit, SlaveExit::Disconnected);
        assert_eq!(calls, 1, "the loop stops at the first failed write");
    }

    #[test]
    fn the_final_ok_to_a_closed_pipe_does_not_panic() {
        let input = line(&IpcCommand::Exit);
        let exit = IpcLinkSlave::with_io(input.as_bytes(), ClosedPipe).respond(|_| None);

        assert_eq!(exit, SlaveExit::Exit);
    }
}
