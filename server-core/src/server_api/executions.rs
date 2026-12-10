use std::collections::VecDeque;
use std::sync::{Arc, Weak};

use hebbian_contracts::JobRun;
use tokio::sync::watch;

#[derive(Clone)]
pub(super) struct ExecutionProgress {
    updates: Arc<watch::Sender<JobRun>>,
}

pub(super) struct ActiveExecution {
    progress: ExecutionProgress,
}

#[derive(Default)]
pub(super) struct ExecutionRegistry {
    sequences: VecDeque<ActiveExecution>,
}

impl ExecutionRegistry {
    pub(super) fn install(&mut self, job_run: ActiveExecution) -> Result<(), ExecutionRefusal> {
        let arms = job_run.arms();
        if self
            .sequences
            .iter()
            .any(|active| active.is_running_on(&arms))
        {
            return Err(ExecutionRefusal::ArmBusy);
        }
        while self.sequences.len() >= 100 {
            let Some(index) = self
                .sequences
                .iter()
                .position(|active| !active.is_running())
            else {
                break;
            };
            self.sequences.remove(index);
        }
        self.sequences.push_back(job_run);
        Ok(())
    }

    #[must_use]
    pub fn lookup(&self, id: &str) -> Option<JobRun> {
        self.sequences
            .iter()
            .find_map(|active| active.record_for_id(id))
    }

    #[must_use]
    pub fn current(&self) -> Option<watch::Receiver<JobRun>> {
        self.sequences.back().map(ActiveExecution::subscribe)
    }
}

impl ActiveExecution {
    fn is_running(&self) -> bool {
        self.progress.updates.borrow().phase.is_active()
    }

    fn is_running_on(&self, arms: &[impl AsRef<str>]) -> bool {
        let record = self.progress.updates.borrow();
        record.phase.is_active()
            && arms.iter().any(|arm| {
                record
                    .arms
                    .iter()
                    .any(|active_arm| active_arm == arm.as_ref())
            })
    }

    fn arms(&self) -> Vec<String> {
        self.progress.updates.borrow().arms.clone()
    }

    fn record_for_id(&self, id: &str) -> Option<JobRun> {
        let record = self.progress.updates.borrow();
        (record.id == id).then(|| record.clone())
    }

    fn subscribe(&self) -> watch::Receiver<JobRun> {
        self.progress.subscribe()
    }

    pub fn new(record: JobRun) -> Self {
        Self {
            progress: ExecutionProgress::new(record),
        }
    }

    pub(super) fn progress(&self) -> ExecutionProgress {
        self.progress.clone()
    }
}

impl ExecutionProgress {
    #[must_use]
    fn new(record: JobRun) -> Self {
        let (updates, _) = watch::channel(record);
        Self {
            updates: Arc::new(updates),
        }
    }

    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<JobRun> {
        self.updates.subscribe()
    }

    pub fn downgrade(&self) -> Weak<watch::Sender<JobRun>> {
        Arc::downgrade(&self.updates)
    }

    pub fn update(&self, update: impl FnOnce(&mut JobRun)) {
        self.updates.send_modify(update);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExecutionRefusal {
    PriorUnknown,
    PriorRunning,
    FreshRevisionsRequired,
    StepAlreadyAttempted,
    NoRemainingStep,
    PrefixChanged,
    ArmBusy,
    Admission(String),
    UnknownArm(String),
    Interlocked(hebbian_contracts::Interlock),
}

impl std::fmt::Display for ExecutionRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownArm(arm) => write!(formatter, "No arm named {arm}"),
            Self::Interlocked(interlock) => interlock.fmt(formatter),
            Self::PriorUnknown => formatter.write_str("Prior execution is unknown or expired"),
            Self::PriorRunning => formatter.write_str("Finish or cancel the prior execution before continuing"),
            Self::FreshRevisionsRequired => formatter.write_str("Observe every arm in the remaining job and supply its current revision after an uncertain outcome"),
            Self::StepAlreadyAttempted => formatter.write_str("Continuation cannot repeat an attempted step; inspect partial outcomes and submit new work explicitly"),
            Self::NoRemainingStep => formatter.write_str("Continuation must select at least one remaining step"),
            Self::PrefixChanged => formatter.write_str("Continuation must preserve the consumed source prefix"),
            Self::ArmBusy => formatter.write_str("An arm required by this job is busy"),
            Self::Admission(detail) => formatter.write_str(detail),
        }
    }
}
