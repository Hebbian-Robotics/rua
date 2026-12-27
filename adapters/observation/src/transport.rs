use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use serde::{Deserialize, Serialize};
use socket2::{Domain, SockAddr, Socket, Type};

pub(super) const MAX_FRAME_BYTES: usize = 65_536;

pub(super) fn remaining(deadline: Instant) -> anyhow::Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    ensure!(
        !remaining.is_zero(),
        "Observation exceeded its cycle budget"
    );
    Ok(remaining)
}

pub(super) struct Transport {
    stream: UnixStream,
    request: Vec<u8>,
    reply: Vec<u8>,
}

impl Transport {
    pub(super) fn connect(address: &SockAddr, deadline: Instant) -> anyhow::Result<Self> {
        // WHY: Even a local connect can block when the driver's accept queue is full.
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        socket.connect_timeout(address, remaining(deadline)?)?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            stream: UnixStream::from(OwnedFd::from(socket)),
            request: Vec::with_capacity(128),
            reply: vec![0; MAX_FRAME_BYTES],
        })
    }

    pub(super) fn exchange<'buffer, Reply: Deserialize<'buffer>>(
        &'buffer mut self,
        request: &impl Serialize,
        deadline: Instant,
    ) -> anyhow::Result<Reply> {
        self.request.clear();
        serde_json::to_writer(&mut self.request, request)?;
        self.request.push(b'\n');
        // INVARIANT: Partial writes and a peer trickling bytes share the original deadline.
        let mut pending = &self.request[..];
        while !pending.is_empty() {
            let written = transfer(&self.stream, PollFlags::POLLOUT, deadline, |mut stream| {
                stream.write(pending)
            })?;
            ensure!(written > 0, "Observation driver stopped reading");
            pending = &pending[written..];
        }
        let mut received = 0;
        while received < MAX_FRAME_BYTES {
            let count = transfer(&self.stream, PollFlags::POLLIN, deadline, |mut stream| {
                stream.read(&mut self.reply[received..])
            })?;
            ensure!(count > 0, "Observation driver disconnected");
            let end = received + count;
            if let Some(newline) = self.reply[received..end]
                .iter()
                .position(|byte| *byte == b'\n')
            {
                ensure!(
                    newline + 1 == count,
                    "Unexpected data after observation reply"
                );
                // WHY: Serde also accepts positional arrays for named structs.
                ensure!(
                    self.reply[..end].trim_ascii_start().starts_with(b"{"),
                    "Expected an observation JSON object"
                );
                remaining(deadline)?;
                return serde_json::from_slice(&self.reply[..end])
                    .context("Invalid observation reply");
            }
            received = end;
        }
        bail!("Observation reply exceeds {MAX_FRAME_BYTES} bytes")
    }
}

// WHY: On Darwin a peer can close after sending its last reply, before the reader
// updates SO_RCVTIMEO. Poll only when blocked so buffered data survives the hangup.
fn transfer(
    stream: &UnixStream,
    interest: PollFlags,
    deadline: Instant,
    mut attempt: impl FnMut(&UnixStream) -> io::Result<usize>,
) -> anyhow::Result<usize> {
    loop {
        remaining(deadline)?;
        match attempt(stream) {
            Ok(count) => return Ok(count),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let mut descriptors = [PollFd::new(stream.as_fd(), interest)];
                let milliseconds = remaining(deadline)?.as_nanos().div_ceil(1_000_000);
                let timeout = PollTimeout::try_from(milliseconds).unwrap_or(PollTimeout::MAX);
                match poll(&mut descriptors, timeout) {
                    Ok(_) | Err(nix::errno::Errno::EINTR) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
}
