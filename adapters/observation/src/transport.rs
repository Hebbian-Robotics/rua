use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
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
            self.stream.set_write_timeout(Some(remaining(deadline)?))?;
            let written = self.stream.write(pending)?;
            ensure!(written > 0, "Observation driver stopped reading");
            pending = &pending[written..];
        }
        let mut received = 0;
        while received < MAX_FRAME_BYTES {
            self.stream.set_read_timeout(Some(remaining(deadline)?))?;
            let count = self.stream.read(&mut self.reply[received..])?;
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
