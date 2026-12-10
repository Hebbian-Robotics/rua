//! The resumable HTTP event stream and its cached server observations.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::convert::Infallible;
use std::sync::Mutex;
use std::time::Duration;

use hebbian_contracts::{
    ArmRecord, Event, Frame, JobRun, LiveRun, MAX_RUN_REPLAY_RECORDS, RobotState, RunEvent,
    ServerEventSnapshot, ServerMessage, TraceSpan, UnixNanos,
};
use tokio::sync::{broadcast, watch};

use crate::authentication::ServerAuthentication;

pub(crate) type DiagnosticReporter = Box<dyn Fn(&str) + Send + Sync>;

enum StreamUpdate {
    Continue,
    SnapshotRequired,
}

#[derive(Debug, thiserror::Error)]
enum StreamFailureReason {
    #[error("HTTP {0}")]
    Http(reqwest::StatusCode),
    #[error("timeout")]
    Timeout,
    #[error("transport failure")]
    Transport,
    #[error("protocol failure")]
    Protocol,
    #[error("could not prepare the request")]
    RequestPreparation,
    #[error("stream ended")]
    Ended,
}

struct StreamFailure {
    reason: StreamFailureReason,
    detail: String,
}

impl StreamFailure {
    fn new(reason: StreamFailureReason, detail: &(impl ToString + ?Sized)) -> Self {
        Self {
            reason,
            detail: detail.to_string(),
        }
    }

    fn from_http_error(error: &reqwest::Error) -> Self {
        let reason = if let Some(status) = error.status() {
            StreamFailureReason::Http(status)
        } else if error.is_timeout() {
            StreamFailureReason::Timeout
        } else {
            StreamFailureReason::Transport
        };
        Self::new(reason, error)
    }
}

const RECONNECT_DELAY_CAP: Duration = Duration::from_secs(1);
const EVENT_READ_TIMEOUT: Duration = Duration::from_secs(30);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const RETAINED_RECORDS: usize = 10_000;

pub(crate) const EVENT_STREAM_CLOSED: &str = "the server event stream is closed";

/// What the telemetry stream of a model loop's run reports.
#[derive(Debug, Clone)]
pub enum RunUpdate {
    Event {
        seq: u64,
        received_unix_nano: UnixNanos,
        event: RunEvent,
    },
    Span {
        seq: u64,
        received_unix_nano: UnixNanos,
        span: Box<TraceSpan>,
    },
    /// Records after the cursor fell out of the retained buffer; the stream
    /// continues after `newest`.
    Resync {
        oldest_retained: u64,
        newest: u64,
    },
    Snapshot(Box<LiveRun>),
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum Incoming {
    Control(StreamControl),
    Known(Box<ServerMessage>),
    /// A message this SDK could not decode, including newer variants nested in arm frames.
    Unsupported {
        kind: String,
    },
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum StreamControl {
    ResyncRequired,
}

#[derive(Default)]
enum LeaseState {
    #[default]
    Idle,
    Acquiring,
    Held {
        token: String,
    },
}

impl LeaseState {
    fn token(&self) -> Option<&str> {
        match self {
            Self::Held { token } => Some(token),
            Self::Idle | Self::Acquiring => None,
        }
    }

    fn clear_if_held_by(&mut self, token: &str) -> bool {
        if self.token() == Some(token) {
            *self = Self::Idle;
            true
        } else {
            false
        }
    }

    fn lose(&mut self) -> bool {
        if matches!(self, Self::Held { .. }) {
            *self = Self::Idle;
            true
        } else {
            false
        }
    }
}

#[derive(Default)]
enum EventStreamState {
    #[default]
    Starting,
    Streaming,
    Disconnected {
        since: tokio::time::Instant,
        error: String,
    },
    Closed,
}

pub(crate) enum HandshakeError {
    Closed,
    Refused(String),
}

impl EventStreamState {
    fn disconnected_since(&self) -> Option<tokio::time::Instant> {
        match self {
            Self::Disconnected { since, .. } => Some(*since),
            Self::Starting | Self::Streaming | Self::Closed => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct Inner {
    stream: EventStreamState,
    stream_updates: Option<StreamUpdates>,
    connection_generation: u64,
    event_cursor: Option<String>,
    pub(crate) state: Option<RobotState>,
    /// State frames received so far, so a waiter can tell a frame that arrived after
    /// some event from the cached one.
    pub(crate) state_count: u64,
    pub(crate) job_run: Option<JobRun>,
    pub(crate) job_run_revision: u64,
    records: HashMap<hebbian_contracts::CommandId, ArmRecord>,
    record_order: VecDeque<hebbian_contracts::CommandId>,
    lease_state: LeaseState,
    lease_loss_status: bool,
    resume_after: BTreeMap<String, u64>,
    run_after: Option<u64>,
    run_instance: Option<String>,
}

impl Inner {
    pub(crate) fn is_connected(&self) -> bool {
        matches!(self.stream, EventStreamState::Streaming)
    }

    pub(crate) fn stream_closed(&self) -> bool {
        matches!(self.stream, EventStreamState::Closed)
    }

    fn leave_live_stream(&mut self, next: EventStreamState) -> (bool, bool) {
        let was_streaming = self.is_connected();
        if was_streaming {
            self.connection_generation = self.connection_generation.wrapping_add(1);
        }
        self.stream = next;
        self.state = None;
        let lease_lost = self.lease_state.lose();
        self.lease_loss_status |= lease_lost;
        (was_streaming, lease_lost)
    }

    fn stream_disconnected(&mut self, now: tokio::time::Instant, error: String) -> (bool, bool) {
        self.leave_live_stream(EventStreamState::Disconnected {
            since: self.stream.disconnected_since().unwrap_or(now),
            error,
        })
    }

    pub(crate) fn handshake_result(&self) -> Option<Result<(), HandshakeError>> {
        match &self.stream {
            EventStreamState::Streaming => Some(Ok(())),
            EventStreamState::Closed => Some(Err(HandshakeError::Closed)),
            EventStreamState::Disconnected { error, .. } if self.connection_generation == 0 => {
                Some(Err(HandshakeError::Refused(error.clone())))
            }
            EventStreamState::Starting | EventStreamState::Disconnected { .. } => None,
        }
    }

    pub(crate) fn observation_cursor(&self) -> (u64, u64) {
        (self.state_count, self.connection_generation)
    }

    pub(crate) fn record(&self, command_id: &str) -> Option<&ArmRecord> {
        self.records.get(command_id)
    }

    pub(crate) fn keep_record(&mut self, arm_record: ArmRecord) {
        let record = &arm_record.record;
        // INVARIANT: A late, unfinished revision never replaces the finished one.
        if let Some(previous) = self.records.get(&record.command_id)
            && !previous.record.is_pending()
            && record.is_pending()
        {
            return;
        }
        let id = record.command_id.clone();
        if self.records.insert(id.clone(), arm_record).is_none() {
            self.record_order.push_back(id);
            if self.record_order.len() > RETAINED_RECORDS
                && let Some(oldest) = self.record_order.pop_front()
            {
                self.records.remove(&oldest);
            }
        }
    }

    fn keep_frame(&mut self, arm: &str, frame: &Frame) {
        if frame.seq.is_some_and(|frame_sequence| {
            self.resume_after
                .get(arm)
                .is_some_and(|previous| frame_sequence <= *previous)
        }) {
            return;
        }
        let cursor = match &frame.event {
            Event::Record(record) => {
                self.keep_record(ArmRecord {
                    arm: arm.to_owned(),
                    record: record.clone(),
                });
                frame.seq
            }
            Event::Snapshot {
                seq, records, log, ..
            } => {
                for retained in log {
                    self.keep_frame(arm, retained);
                }
                for record in records {
                    self.keep_record(ArmRecord {
                        arm: arm.to_owned(),
                        record: record.clone(),
                    });
                }
                Some(*seq)
            }
            Event::State(_)
            | Event::Resync { .. }
            | Event::Mode { .. }
            | Event::Rejected { .. }
            | Event::Tripped { .. }
            | Event::ControllerUnavailable { .. }
            | Event::ControllerAvailable => frame.seq,
        };
        if let Some(cursor) = cursor {
            self.resume_after.insert(arm.to_owned(), cursor);
        }
    }
}

struct StreamUpdates {
    run: broadcast::Sender<RunUpdate>,
    job_run: watch::Sender<Option<JobRun>>,
}

pub(crate) struct Shared {
    pub(crate) url: String,
    pub(crate) authentication: ServerAuthentication,
    inner: Mutex<Inner>,
    changed: watch::Sender<u64>,
    lease_lost: watch::Sender<bool>,
    diagnostic_reporter: Option<DiagnosticReporter>,
}

impl Shared {
    pub(crate) fn new(
        url: String,
        run_after: Option<u64>,
        authentication: ServerAuthentication,
    ) -> Self {
        Self {
            url,
            authentication,
            inner: Mutex::new(Inner {
                stream_updates: Some(StreamUpdates {
                    // WHY: Leave room for live events that arrive while the caller finishes connecting.
                    run: broadcast::channel(MAX_RUN_REPLAY_RECORDS * 2).0,
                    job_run: watch::channel(None).0,
                }),
                run_after,
                ..Inner::default()
            }),
            changed: watch::channel(0).0,
            lease_lost: watch::channel(false).0,
            diagnostic_reporter: None,
        }
    }

    pub(crate) fn with_diagnostic_reporter(mut self, reporter: Option<DiagnosticReporter>) -> Self {
        self.diagnostic_reporter = reporter;
        self
    }

    pub(crate) fn warn_diagnostic(&self, message: &str) {
        if let Some(reporter) = &self.diagnostic_reporter {
            reporter(message);
        } else {
            tracing::warn!("{message}");
        }
    }

    pub(crate) fn subscribe_run(&self) -> broadcast::Receiver<RunUpdate> {
        self.read(|inner| {
            inner.stream_updates.as_ref().map_or_else(
                || broadcast::channel(1).1,
                |updates| updates.run.subscribe(),
            )
        })
    }

    pub(crate) fn subscribe_job_run(&self) -> watch::Receiver<Option<JobRun>> {
        self.read(|inner| {
            inner.stream_updates.as_ref().map_or_else(
                || watch::channel(inner.job_run.clone()).1,
                |updates| updates.job_run.subscribe(),
            )
        })
    }

    pub(crate) fn observation_cursor(&self) -> (u64, u64) {
        self.read(Inner::observation_cursor)
    }

    pub(crate) async fn wait_for_observation(&self, cursor: (u64, u64)) {
        self.wait_for(|inner| {
            (inner.stream_closed() || inner.observation_cursor() != cursor).then_some(())
        })
        .await;
    }

    pub(crate) async fn wait_for_state_event(&self, instance: &str, sequence: u64) {
        self.wait_for(|inner| {
            let state_reflected = inner.state.is_some()
                && inner
                    .event_cursor
                    .as_deref()
                    .and_then(|cursor| cursor.rsplit_once(':'))
                    .is_some_and(|(applied_instance, applied_sequence)| {
                        applied_instance == instance
                            && applied_sequence
                                .parse::<u64>()
                                .is_ok_and(|applied| applied >= sequence)
                    });
            (!inner.is_connected() || state_reflected).then_some(())
        })
        .await;
    }

    pub(crate) async fn wait_for_continuous_disconnect(&self, patience: Duration) {
        loop {
            let since = self
                .wait_for(|inner| inner.stream.disconnected_since())
                .await;
            tokio::time::sleep_until(since + patience).await;
            if self.read(|inner| inner.stream.disconnected_since()) == Some(since) {
                return;
            }
        }
    }

    pub(crate) fn subscribe_lease_lost(&self) -> watch::Receiver<bool> {
        self.lease_lost.subscribe()
    }

    pub(crate) fn reserve_lease_acquisition(&self) -> Option<u64> {
        self.update(|inner| {
            if !inner.is_connected() || !matches!(inner.lease_state, LeaseState::Idle) {
                return None;
            }
            inner.lease_state = LeaseState::Acquiring;
            Some(inner.connection_generation)
        })
    }

    pub(crate) fn finish_lease_acquisition(&self) {
        self.update(|inner| {
            if matches!(inner.lease_state, LeaseState::Acquiring) {
                inner.lease_state = LeaseState::Idle;
            }
        });
    }

    pub(crate) fn install_lease(&self, generation: u64, token: String) -> bool {
        let installed = self.update(|inner| {
            if !inner.is_connected()
                || inner.connection_generation != generation
                || !matches!(inner.lease_state, LeaseState::Acquiring)
            {
                return false;
            }
            inner.lease_state = LeaseState::Held { token };
            inner.lease_loss_status = false;
            true
        });
        if installed {
            self.publish_lease_loss_status();
        }
        installed
    }

    pub(crate) fn lose_lease_if_held_by(&self, token: &str) -> bool {
        let lost = self.update(|inner| {
            let lost = inner.lease_state.clear_if_held_by(token);
            inner.lease_loss_status |= lost;
            lost
        });
        if lost {
            self.publish_lease_loss_status();
        }
        lost
    }

    pub(crate) fn publish_lease_loss_status(&self) {
        // INVARIANT: Acquire the watch lock with no server lock held. Sample the
        // latest state once publications are serialized so a late publisher cannot
        // overwrite a newer transition with its own snapshot.
        self.lease_lost.send_modify(|published| {
            *published = self.read(|inner| inner.lease_loss_status);
        });
    }

    pub(crate) fn release_lease_if_held_by(&self, token: &str) -> bool {
        self.update(|inner| inner.lease_state.clear_if_held_by(token))
    }

    pub(crate) fn lease_token(&self) -> Option<String> {
        self.read(|inner| inner.lease_state.token().map(str::to_owned))
    }

    pub(crate) fn observes_lease(&self, token: &str) -> Option<bool> {
        self.read(|inner| {
            (inner.lease_state.token() == Some(token))
                .then_some(inner.is_connected() && inner.state.is_some())
        })
    }

    pub(crate) async fn wait_for_lease_loss(&self, token: &str) {
        self.wait_for(|inner| (inner.lease_state.token() != Some(token)).then_some(()))
            .await;
    }

    /// Change the shared state and wake everything waiting on it.
    #[expect(
        clippy::expect_used,
        reason = "Poisoning may indicate an incomplete SDK state update; fail closed rather than reuse uncertain state."
    )]
    pub(crate) fn update<R>(&self, change: impl FnOnce(&mut Inner) -> R) -> R {
        let result = change(&mut self.inner.lock().expect("the state lock is never poisoned"));
        self.changed.send_modify(|revision| *revision += 1);
        result
    }

    #[expect(
        clippy::expect_used,
        reason = "Poisoning may indicate an incomplete SDK state update; fail closed rather than reuse uncertain state."
    )]
    fn read<R>(&self, read: impl FnOnce(&Inner) -> R) -> R {
        read(&self.inner.lock().expect("the state lock is never poisoned"))
    }

    /// Wait until `check` returns a value; it runs again after every change.
    pub(crate) async fn wait_for<R>(&self, mut check: impl FnMut(&Inner) -> Option<R>) -> R {
        let mut changes = self.changed.subscribe();
        loop {
            if let Some(result) = self.read(&mut check) {
                return result;
            }
            if changes.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    pub(crate) fn close_event_stream(&self) -> bool {
        let Some((lease_lost, updates)) = self.update_stream(|inner| {
            let (_, lease_lost) = inner.leave_live_stream(EventStreamState::Closed);
            (lease_lost, inner.stream_updates.take())
        }) else {
            return false;
        };
        drop(updates);
        lease_lost
    }

    // INVARIANT: A frame or transport error already being handled cannot reopen a closed reader.
    fn update_stream<R>(&self, change: impl FnOnce(&mut Inner) -> R) -> Option<R> {
        self.update(|inner| (!inner.stream_closed()).then(|| change(inner)))
    }

    /// Keep the event stream open, reconnecting with its last delivered cursor.
    pub(crate) async fn keep_connected(&self) {
        let mut backoff = hebbian_contracts::Backoff::new(RECONNECT_DELAY_CAP);
        let mut reported_outage = false;
        loop {
            let Err(StreamFailure { reason, detail }) = self.serve().await;
            let now = tokio::time::Instant::now();
            let Some((was_connected, lease_lost)) =
                self.update_stream(|inner| inner.stream_disconnected(now, detail))
            else {
                return;
            };
            if lease_lost {
                self.publish_lease_loss_status();
            }
            if was_connected {
                let lease_note = if lease_lost {
                    " The local control lease was lost."
                } else {
                    ""
                };
                self.warn_diagnostic(&format!(
                    "Server event stream disconnected ({reason}). Reconnecting.{lease_note}"
                ));
                backoff.reset();
                reported_outage = true;
            } else {
                if !reported_outage {
                    self.warn_diagnostic(&format!(
                        "Server event stream could not connect ({reason}). Retrying."
                    ));
                    reported_outage = true;
                }
                let delay = backoff.next_delay();
                tracing::debug!(delay_ms = %delay.as_millis(), "Retrying server event stream");
                tokio::time::sleep(delay).await;
            }
        }
    }

    async fn serve(&self) -> Result<Infallible, StreamFailure> {
        let client = self
            .authentication
            .configure(reqwest::Client::builder().read_timeout(EVENT_READ_TIMEOUT))
            .build()
            .map_err(|error| StreamFailure::new(StreamFailureReason::RequestPreparation, &error))?;
        let mut url = crate::transport::endpoint(&self.url, &["events"])
            .map_err(|error| StreamFailure::new(StreamFailureReason::RequestPreparation, &error))?;
        url.set_query(None);
        url.set_fragment(None);
        'snapshot: loop {
            let (cursor, run_cursor) = self.read(|inner| {
                let run_cursor = match (inner.run_instance.as_deref(), inner.run_after) {
                    (Some(instance), Some(sequence)) => format!("{instance}:{sequence}"),
                    (None, Some(sequence)) => sequence.to_string(),
                    (_, None) => "latest".to_owned(),
                };
                (inner.event_cursor.clone(), run_cursor)
            });
            let mut request = self
                .authentication
                .request(&client, reqwest::Method::GET, url.clone())
                .await
                .map_err(|error| {
                    StreamFailure::new(StreamFailureReason::RequestPreparation, &error)
                })?
                .header("x-rua-run-cursor", run_cursor);
            if let Some(cursor) = &cursor {
                request = request.header("Last-Event-ID", cursor);
            }
            let response = tokio::time::timeout(HANDSHAKE_TIMEOUT, request.send())
                .await
                .map_err(|error| StreamFailure::new(StreamFailureReason::Timeout, &error))?
                .map_err(|error| StreamFailure::from_http_error(&error))?;
            let run_instance = response
                .headers()
                .get("x-rua-run-cursor")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let mut response = response
                .error_for_status()
                .map_err(|error| StreamFailure::from_http_error(&error))?;
            let mut decoder =
                hebbian_contracts::server_sent_events::ServerSentEventDecoder::default();
            let initial_state_count = self.read(|inner| inner.state_count);
            let mut rotated = false;
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|error| StreamFailure::from_http_error(&error))?
            {
                decoder.push(&chunk);
                while let Some(event) = decoder
                    .next_event()
                    .map_err(|error| StreamFailure::new(StreamFailureReason::Protocol, &error))?
                {
                    if event.kind == "rua_stream_rotate" {
                        rotated = self.read(|inner| {
                            inner.is_connected() && inner.state_count > initial_state_count
                        });
                        continue;
                    }
                    rotated = false;
                    let update = self
                        .apply_event(
                            &event.kind,
                            event.identifier.as_deref(),
                            &event.data,
                            run_instance.as_deref(),
                        )
                        .map_err(|error| {
                            StreamFailure::new(StreamFailureReason::Protocol, &error)
                        })?;
                    if matches!(update, StreamUpdate::SnapshotRequired) {
                        let retry_without_cursor = self.update_stream(|inner| {
                            inner.event_cursor.take().is_some() && !inner.is_connected()
                        });
                        if retry_without_cursor == Some(true) {
                            continue 'snapshot;
                        }
                        return Err(StreamFailure::new(
                            StreamFailureReason::Protocol,
                            "Server event replay requires a snapshot",
                        ));
                    }
                }
            }
            // WHY: The gateway rotates healthy streams to recheck authorization.
            // A clean, marked end can resume the cursor without abandoning the lease.
            if !rotated {
                return Err(StreamFailure::new(
                    StreamFailureReason::Ended,
                    "server event stream ended",
                ));
            }
        }
    }

    fn apply_event(
        &self,
        kind: &str,
        event_id: Option<&str>,
        data: &str,
        run_instance: Option<&str>,
    ) -> Result<StreamUpdate, String> {
        if kind == "resync_required" {
            return Ok(StreamUpdate::SnapshotRequired);
        }
        if kind == "snapshot" {
            let snapshot: ServerEventSnapshot<Incoming> = serde_json::from_str(data)
                .map_err(|error| format!("Invalid server snapshot: {error}"))?;
            let ServerEventSnapshot {
                items,
                run_sequence,
                server_instance_id,
                ..
            } = snapshot;
            self.update_stream(|inner| {
                inner.state = None;
                inner.records.clear();
                inner.record_order.clear();
                inner.resume_after.clear();
                inner.run_after.get_or_insert(run_sequence);
                inner.run_instance.get_or_insert(server_instance_id);
            });
            for item in items {
                self.receive(item);
            }
        } else if kind == "run" {
            let message = serde_json::from_str(data).map_err(|error| error.to_string())?;
            self.receive(message);
            if let Some(instance) = run_instance {
                self.update_stream(|inner| inner.run_instance = Some(instance.to_owned()));
            }
            return Ok(StreamUpdate::Continue);
        } else if kind == "server" {
            let incoming = serde_json::from_str(data).map_err(|error| error.to_string())?;
            if matches!(incoming, Incoming::Control(StreamControl::ResyncRequired)) {
                return Ok(StreamUpdate::SnapshotRequired);
            }
            self.receive(incoming);
        } else {
            return Ok(StreamUpdate::Continue);
        }
        self.update_stream(|inner| {
            if let Some(event_id) = event_id.filter(|id| !id.is_empty()) {
                inner.event_cursor = Some(event_id.to_owned());
            }
            inner.stream = EventStreamState::Streaming;
        });
        Ok(StreamUpdate::Continue)
    }

    fn receive(&self, incoming: Incoming) {
        let message = match incoming {
            Incoming::Known(message) => message,
            Incoming::Control(_) => return,
            Incoming::Unsupported { kind } => {
                tracing::debug!(kind, "Ignoring unsupported server message");
                return;
            }
        };
        match *message {
            ServerMessage::State { state } => {
                self.update_stream(|inner| {
                    inner.state = Some(*state);
                    inner.state_count += 1;
                });
            }
            ServerMessage::JobRunState { job_run } => {
                let sender = self
                    .update_stream(|inner| {
                        inner.job_run.clone_from(&job_run);
                        inner.job_run_revision += 1;
                        inner
                            .stream_updates
                            .as_ref()
                            .map(|updates| updates.job_run.clone())
                    })
                    .flatten();
                if let Some(sender) = sender {
                    sender.send_replace(job_run);
                }
            }
            ServerMessage::Frame { arm, frame } => {
                self.update_stream(|inner| inner.keep_frame(&arm, &frame));
            }
            ServerMessage::LeaseLost { .. } => {
                let received = self.update_stream(|inner| {
                    inner.lease_state.lose();
                    inner.lease_loss_status = true;
                });
                if received.is_some() {
                    self.publish_lease_loss_status();
                }
            }
            ServerMessage::RunEvent {
                seq,
                received_unix_nano,
                event,
            } => self.run_record(
                seq,
                RunUpdate::Event {
                    seq,
                    received_unix_nano,
                    event,
                },
            ),
            ServerMessage::RunSpan {
                seq,
                received_unix_nano,
                span,
            } => self.run_record(
                seq,
                RunUpdate::Span {
                    seq,
                    received_unix_nano,
                    span: Box::new(span),
                },
            ),
            ServerMessage::RunResync {
                oldest_retained,
                newest,
            } => {
                if self
                    .update_stream(|inner| inner.run_after = Some(newest))
                    .is_some()
                {
                    self.publish_run_update(RunUpdate::Resync {
                        oldest_retained,
                        newest,
                    });
                }
            }
            ServerMessage::Run { run } => {
                self.publish_run_update(RunUpdate::Snapshot(run));
            }
            ServerMessage::Hello { .. }
            | ServerMessage::JobAccepted { .. }
            | ServerMessage::Lease { .. }
            | ServerMessage::CommandAnswer { .. }
            | ServerMessage::PreviewAnswer { .. }
            | ServerMessage::Refused { .. } => {}
        }
    }

    /// Deliver a run record once, in order, after a resume or a duplicate.
    fn run_record(&self, seq: u64, update: RunUpdate) {
        let fresh = self.update_stream(|inner| {
            let fresh = inner.run_after.is_none_or(|previous| seq > previous);
            if fresh {
                inner.run_after = Some(seq);
            }
            fresh
        });
        if fresh == Some(true) {
            self.publish_run_update(update);
        }
    }

    fn publish_run_update(&self, update: RunUpdate) {
        let sender = self.read(|inner| {
            inner
                .stream_updates
                .as_ref()
                .map(|updates| updates.run.clone())
        });
        if let Some(sender) = sender {
            let _ = sender.send(update);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{EventStreamState, ServerAuthentication, Shared};
    use std::time::Duration;

    #[tokio::test]
    async fn lease_loss_is_visible_while_a_subscriber_holds_the_previous_notification()
    -> Result<(), Box<dyn std::error::Error>> {
        let shared = Shared::new(String::new(), None, ServerAuthentication::default());
        shared.update(|inner| inner.stream = EventStreamState::Streaming);
        let generation = shared
            .reserve_lease_acquisition()
            .ok_or("reservation refused")?;
        let token = "held";
        assert!(shared.install_lease(generation, token.into()));
        let notifications = shared.subscribe_lease_lost();
        let notification = notifications.borrow();
        let runtime = tokio::runtime::Handle::current();
        let (loss_observed, observed) = std::sync::mpsc::channel();
        let observed_while_borrowed = std::thread::scope(|threads| {
            threads.spawn(|| shared.lose_lease_if_held_by(token));
            let shared = &shared;
            threads.spawn(move || {
                runtime.block_on(shared.wait_for_lease_loss(token));
                let _ = loss_observed.send(());
            });
            let observed_while_borrowed = observed.recv_timeout(Duration::from_secs(2));
            drop(notification);
            observed_while_borrowed
        });
        assert!(
            observed_while_borrowed.is_ok(),
            "lease state was blocked by a notification reader"
        );
        assert!(*notifications.borrow());
        Ok(())
    }
}
