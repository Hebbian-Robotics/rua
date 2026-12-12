use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use hebbian_contracts::{RunEvent, TraceSpan};
use tokio::sync::watch;

use super::telemetry::RunTelemetry;
use crate::runtime::JobRuntime;

pub(super) struct ServerHttpState {
    pub(super) runtime: Arc<JobRuntime>,
    pub(super) agent_task_observer: Arc<OnceLock<super::history_http::AgentTaskObserver>>,
    pub(super) trace_directories: Vec<PathBuf>,
    pub(super) trace_archive: OnceLock<recordings::TraceArchive>,
    telemetry: Arc<dyn RunTelemetry>,
    run_changes: watch::Sender<()>,
}

impl ServerHttpState {
    pub(super) fn new(
        runtime: Arc<JobRuntime>,
        trace_directories: Vec<PathBuf>,
        telemetry: Arc<dyn RunTelemetry>,
    ) -> Self {
        Self {
            runtime,
            agent_task_observer: Arc::new(OnceLock::new()),
            trace_directories,
            trace_archive: OnceLock::new(),
            telemetry,
            run_changes: watch::Sender::new(()),
        }
    }

    pub(super) fn record_run_event(&self, event: RunEvent) {
        self.telemetry.record_event(event);
        self.run_changes.send_replace(());
    }

    pub(super) fn record_run_spans(&self, spans: Vec<TraceSpan>) {
        self.telemetry.record_spans(spans);
        self.run_changes.send_replace(());
    }

    pub(super) fn subscribe_run(&self) -> watch::Receiver<()> {
        self.run_changes.subscribe()
    }

    pub(super) fn run_replay_window(&self) -> super::RunReplayWindow {
        self.telemetry.replay_window()
    }

    pub(super) fn run_updates(
        &self,
        sequence: &mut u64,
        revision: &mut Option<u64>,
    ) -> super::telemetry::RunUpdates {
        self.telemetry.updates(sequence, revision)
    }
}
