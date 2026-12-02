//! Backpressure and bounded I/O on the process supervisor's blocking stdio pipes.
use super::{CONTROL_TIMEOUT, ClaudeError};
use devworks_core::framing::MAX_FRAME_BYTES;
use devworks_core::services::process::{OwnedProcess, ProcessSupervisor};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::Instant;

type WriteRequest = (Vec<u8>, SyncSender<Result<(), ClaudeError>>);
pub(super) struct Pipes {
    write: SyncSender<WriteRequest>,
    read: Receiver<Result<Value, ClaudeError>>,
}

impl Pipes {
    pub fn attach(
        supervisor: &ProcessSupervisor,
        process: &OwnedProcess,
    ) -> Result<Self, ClaudeError> {
        let mut input = supervisor
            .take_input(process)
            .ok_or(ClaudeError::Transport)?;
        let (output, mut errors) = supervisor
            .take_output(process)
            .ok_or(ClaudeError::Transport)?;
        let (write, requests) = sync_channel::<WriteRequest>(1);
        std::thread::Builder::new()
            .name("claude-stdin".into())
            .spawn(move || {
                for (bytes, reply) in requests {
                    let result = input
                        .write_all(&bytes)
                        .and_then(|()| input.flush())
                        .map_err(|_| ClaudeError::Transport);
                    let failed = result.is_err();
                    let _ = reply.send(result);
                    if failed {
                        break;
                    }
                }
            })
            .map_err(|_| ClaudeError::Transport)?;
        let (frames, read) = sync_channel(4);
        std::thread::Builder::new()
            .name("claude-stdout".into())
            .spawn(move || {
                let mut reader = BufReader::new(output);
                loop {
                    let result = read_frame(&mut reader);
                    let failed = result.is_err();
                    if frames.send(result).is_err() || failed {
                        break;
                    }
                }
            })
            .map_err(|_| ClaudeError::Transport)?;
        // Verbose stderr can contain account and repository information. Drain without logging.
        std::thread::Builder::new()
            .name("claude-stderr".into())
            .spawn(move || {
                let _ = std::io::copy(&mut errors, &mut std::io::sink());
            })
            .map_err(|_| ClaudeError::Transport)?;
        Ok(Self { write, read })
    }

    pub fn write(&self, frame: &Value) -> Result<(), ClaudeError> {
        let mut bytes = serde_json::to_vec(frame).map_err(|_| ClaudeError::Protocol)?;
        if bytes.len() >= MAX_FRAME_BYTES {
            return Err(ClaudeError::InvalidOptions);
        }
        bytes.push(b'\n');
        let (ack, result) = sync_channel(1);
        self.write
            .try_send((bytes, ack))
            .map_err(|_| ClaudeError::Transport)?;
        result
            .recv_timeout(CONTROL_TIMEOUT)
            .map_err(|_| ClaudeError::Transport)?
    }

    pub fn read(&self, deadline: Instant) -> Result<Option<Value>, ClaudeError> {
        match self
            .read
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(frame) => frame.map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(ClaudeError::Transport),
        }
    }
}

pub(super) fn read_frame(reader: &mut impl BufRead) -> Result<Value, ClaudeError> {
    let mut line = Vec::new();
    let read = reader
        .take((MAX_FRAME_BYTES + 1) as u64)
        .read_until(b'\n', &mut line)
        .map_err(|_| ClaudeError::Transport)?;
    if read == 0 {
        return Err(ClaudeError::Transport);
    }
    if read > MAX_FRAME_BYTES || line.last() != Some(&b'\n') {
        return Err(ClaudeError::Protocol);
    }
    serde_json::from_slice(&line).map_err(|_| ClaudeError::Protocol)
}
