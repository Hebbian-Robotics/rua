// INVARIANT: Control group generations and active reservations are fenced under one authority lock. See docs/control-model.md for admission and interlock behavior.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};

use portable_atomic::AtomicU64;

use crate::control_group::Rejection;
use crate::sync::LockUnpoisoned;
use hebbian_contracts::{Command, Interlock, RejectionReason};

#[derive(Clone, Debug)]
pub struct GenerationTicket {
    generation: Arc<AtomicU64>,
    expected: u64,
}

pub(crate) struct StaleGeneration;

impl GenerationTicket {
    pub(crate) fn capture(generation: &Arc<AtomicU64>) -> Self {
        Self {
            generation: Arc::clone(generation),
            expected: generation.load(Ordering::Acquire),
        }
    }

    fn fence(generation: &Arc<AtomicU64>) -> Self {
        Self {
            generation: Arc::clone(generation),
            expected: generation.fetch_add(1, Ordering::AcqRel) + 1,
        }
    }

    pub(crate) fn expected_for(&self, generation: &Arc<AtomicU64>) -> Option<u64> {
        Arc::ptr_eq(&self.generation, generation).then_some(self.expected)
    }

    fn check(&self) -> Result<(), StaleGeneration> {
        if self.generation.load(Ordering::Acquire) == self.expected {
            Ok(())
        } else {
            Err(StaleGeneration)
        }
    }
}

pub(crate) enum CommandAuthority {
    Interrupt,
    Disable,
    ApproveRecovery,
    Admit(ControlGroupAdmission),
}

impl CommandAuthority {
    pub(crate) fn for_command(command: &Command) -> Self {
        match command {
            Command::Stop | Command::Shutdown => Self::Interrupt,
            Command::ApproveRecovery => Self::ApproveRecovery,
            Command::Disable => Self::Disable,
            Command::ClearFault => Self::Admit(ControlGroupAdmission::ClearFault),
            Command::Enable
            | Command::Move { .. }
            | Command::StartLiveMotion { .. }
            | Command::FinishLiveMotion { .. }
            | Command::UpdateLiveMotion { .. }
            | Command::ReachPose { .. }
            | Command::SetGripper { .. } => Self::Admit(ControlGroupAdmission::Normal),
        }
    }
}

#[derive(Debug, Default)]
pub struct ControlGroupInterlocks {
    active: Vec<Interlock>,
    revision: u64,
}

pub type SharedInterlocks = Arc<Mutex<ControlGroupInterlocks>>;

#[derive(Clone)]
pub struct ControlGroupGate {
    pub interlocks: SharedInterlocks,
    pub expected_revision: Option<u64>,
}

pub struct MotionAuthority {
    authority: Mutex<AuthorityState>,
    authority_changes: tokio::sync::watch::Sender<()>,
}

struct AuthorityState {
    control_groups: Vec<RegisteredControlGroup>,
    controller_readiness: BTreeMap<Arc<str>, bool>,
    controller: ControllerPresence,
    runs: Vec<Weak<[GenerationTicket]>>,
}

impl AuthorityState {
    fn reserved_for_run(&self, generation: &Arc<AtomicU64>) -> bool {
        self.runs.iter().filter_map(Weak::upgrade).any(|tickets| {
            tickets
                .iter()
                .any(|ticket| ticket.expected_for(generation).is_some())
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ControllerPresence {
    Ready,
    Lost,
}

#[derive(Clone, Copy)]
pub(crate) enum ControlGroupAdmission {
    Normal,
    Disable,
    ClearFault,
}

impl ControlGroupAdmission {
    fn blocks_on_interlocks(self) -> bool {
        match self {
            Self::Normal => true,
            Self::Disable | Self::ClearFault => false,
        }
    }
}

#[derive(Clone)]
struct RegisteredControlGroup {
    generation: Arc<AtomicU64>,
    controller_id: Option<Arc<str>>,
}

impl MotionAuthority {
    #[must_use]
    pub fn new() -> Self {
        Self::with_controllers(ControllerPresence::Ready, BTreeMap::new())
    }

    #[must_use]
    pub fn for_controller_groups(groups: impl IntoIterator<Item = Arc<str>>) -> Self {
        Self::with_controllers(
            ControllerPresence::Lost,
            groups.into_iter().map(|name| (name, false)).collect(),
        )
    }

    fn with_controllers(
        controller: ControllerPresence,
        controller_readiness: BTreeMap<Arc<str>, bool>,
    ) -> Self {
        Self {
            authority: Mutex::new(AuthorityState {
                runs: Vec::new(),
                controller,
                control_groups: Vec::new(),
                controller_readiness,
            }),
            authority_changes: tokio::sync::watch::Sender::new(()),
        }
    }

    pub fn controller_group_lost(&self, controller_id: &str) {
        self.set_controller_readiness(controller_id, false);
    }

    pub(crate) fn controller_group_ready(&self, controller_id: &str) {
        self.set_controller_readiness(controller_id, true);
    }

    fn set_controller_readiness(&self, controller_id: &str, ready: bool) {
        let mut authority = self.authority.lock_unpoisoned();
        let Some(previous) = authority.controller_readiness.get_mut(controller_id) else {
            return;
        };
        if std::mem::replace(previous, ready) == ready {
            return;
        }
        // INVARIANT: Neither pre-disconnect work nor work captured offline survives a reconnect.
        for group in &authority.control_groups {
            if group.controller_id.as_deref() == Some(controller_id) {
                group.generation.fetch_add(1, Ordering::AcqRel);
            }
        }
        authority.controller = if authority.controller_readiness.values().any(|ready| *ready) {
            ControllerPresence::Ready
        } else {
            ControllerPresence::Lost
        };
        self.authority_changes.send_replace(());
    }

    pub fn controller_lost(&self) {
        let mut authority = self.authority.lock_unpoisoned();
        authority.controller = ControllerPresence::Lost;
        for control_group in &authority.control_groups {
            control_group.generation.fetch_add(1, Ordering::AcqRel);
        }
        self.authority_changes.send_replace(());
    }

    pub(crate) fn controller_ready(&self) {
        let mut authority = self.authority.lock_unpoisoned();
        authority.controller = ControllerPresence::Ready;
    }

    pub(crate) fn register_control_group(
        &self,
        generation: Arc<AtomicU64>,
        controller_id: Option<Arc<str>>,
    ) {
        self.authority
            .lock_unpoisoned()
            .control_groups
            .push(RegisteredControlGroup {
                generation,
                controller_id,
            });
    }

    pub fn authority_changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.authority_changes.subscribe()
    }

    pub fn reserve_run(
        &self,
        groups: &[GenerationTicket],
    ) -> Result<Arc<[GenerationTicket]>, Rejection> {
        let mut authority = self.authority.lock_unpoisoned();
        Self::check_controller_generation(authority.controller, groups)?;
        authority.runs.retain(|run| run.strong_count() != 0);
        if groups.is_empty() {
            return Err(crate::control_group::rejection(
                RejectionReason::InvalidTarget,
                "A reservation requires at least one control group",
            ));
        }
        for (index, ticket) in groups.iter().enumerate() {
            let Some(group) = authority
                .control_groups
                .iter()
                .find(|group| Arc::ptr_eq(&group.generation, &ticket.generation))
            else {
                return Err(crate::control_group::rejection(
                    RejectionReason::InvalidTarget,
                    "The control group is not registered with this authority",
                ));
            };
            if groups[..index]
                .iter()
                .any(|prior| Arc::ptr_eq(&prior.generation, &ticket.generation))
            {
                return Err(crate::control_group::rejection(
                    RejectionReason::InvalidTarget,
                    "A reservation cannot repeat a control group",
                ));
            }
            if let Some(controller_id) = &group.controller_id
                && authority.controller_readiness.get(controller_id) != Some(&true)
            {
                return Err(crate::control_group_requests::loop_not_running());
            }
        }
        if groups
            .iter()
            .any(|ticket| authority.reserved_for_run(&ticket.generation))
        {
            return Err(crate::control_group::rejection(
                RejectionReason::ControlGroupBusy,
                "A control group is reserved by a running job",
            ));
        }
        // INVARIANT: Fence exactly the groups checked above, only after all of them pass.
        let reservation: Arc<[GenerationTicket]> = groups
            .iter()
            .map(|ticket| GenerationTicket::fence(&ticket.generation))
            .collect();
        authority.runs.push(Arc::downgrade(&reservation));
        Ok(reservation)
    }

    pub fn release_run(&self, generations: &Arc<[GenerationTicket]>) {
        let reservation = Arc::downgrade(generations);
        self.authority
            .lock_unpoisoned()
            .runs
            .retain(|other| !other.ptr_eq(&reservation));
    }

    pub fn has_reservations(&self) -> bool {
        self.authority
            .lock_unpoisoned()
            .runs
            .iter()
            .any(|run| run.strong_count() != 0)
    }

    pub fn run_authorized(
        &self,
        generations: &Arc<[GenerationTicket]>,
        gates: &[ControlGroupGate],
    ) -> bool {
        self.admit_generation(
            Some(generations),
            gates,
            generations,
            ControlGroupAdmission::Normal,
            || (),
        )
        .is_ok()
    }

    #[must_use]
    pub fn interlocks(&self, control_group: &SharedInterlocks) -> (Vec<Interlock>, u64) {
        let interlocks = control_group.lock_unpoisoned();
        (interlocks.active.clone(), interlocks.revision)
    }

    pub fn raise(&self, control_group: &SharedInterlocks, interlock: Interlock) {
        let _authority = self.authority.lock_unpoisoned();
        let raised = {
            let mut interlocks = control_group.lock_unpoisoned();
            let existing = interlocks.active.iter().position(|active| {
                std::mem::discriminant(active) == std::mem::discriminant(&interlock)
            });
            match existing {
                Some(index) if interlocks.active[index] == interlock => false,
                Some(index) => {
                    interlocks.active[index] = interlock;
                    interlocks.revision = interlocks.revision.saturating_add(1);
                    true
                }
                None => {
                    interlocks.active.push(interlock);
                    interlocks.revision = interlocks.revision.saturating_add(1);
                    true
                }
            }
        };
        if raised {
            self.authority_changes.send_replace(());
        }
    }

    pub fn clear(&self, control_group: &SharedInterlocks, matches: impl Fn(&Interlock) -> bool) {
        let _authority = self.authority.lock_unpoisoned();
        let mut interlocks = control_group.lock_unpoisoned();
        let previous_count = interlocks.active.len();
        interlocks.active.retain(|interlock| !matches(interlock));
        if interlocks.active.len() != previous_count {
            self.authority_changes.send_replace(());
        }
    }

    // INVARIANT: Invalidate prior submissions for this control group and queue its stop atomically.
    pub(crate) fn interrupt<T>(&self, generation: &AtomicU64, enqueue: impl FnOnce(u64) -> T) -> T {
        let _authority = self.authority.lock_unpoisoned();
        self.fence_and_enqueue(generation, enqueue)
    }

    pub(crate) fn interrupt_if_current<T>(
        &self,
        group_generation: &AtomicU64,
        generations: &[GenerationTicket],
        enqueue: impl FnOnce(u64) -> T,
    ) -> Result<T, Rejection> {
        let authority = self.authority.lock_unpoisoned();
        Self::check_controller_generation(authority.controller, generations)?;
        Ok(self.fence_and_enqueue(group_generation, enqueue))
    }

    pub(crate) fn admit_disable<T>(
        &self,
        group_generation: &AtomicU64,
        gate: &ControlGroupGate,
        generations: &[GenerationTicket],
        enqueue: impl FnOnce(u64) -> T,
    ) -> Result<T, Rejection> {
        self.admit_generation(
            None,
            std::slice::from_ref(gate),
            generations,
            ControlGroupAdmission::Disable,
            || self.fence_and_enqueue(group_generation, enqueue),
        )
    }

    // INVARIANT: The caller holds the authority lock across the fence and enqueue.
    fn fence_and_enqueue<T>(&self, generation: &AtomicU64, enqueue: impl FnOnce(u64) -> T) -> T {
        let token = generation.fetch_add(1, Ordering::AcqRel) + 1;
        let result = enqueue(token);
        self.authority_changes.send_replace(());
        result
    }

    fn check_controller_generation(
        controller: ControllerPresence,
        generations: &[GenerationTicket],
    ) -> Result<(), Rejection> {
        if controller == ControllerPresence::Lost {
            return Err(crate::control_group_requests::loop_not_running());
        }
        if generations.iter().any(|ticket| ticket.check().is_err()) {
            return Err(Rejection {
                reason: RejectionReason::ControlGroupBusy,
                detail: "The command was superseded by a stop or controller interruption".into(),
            });
        }
        Ok(())
    }

    // ROBOT-SAFETY: Recovery approval checks that the controller still owns the control group generation.
    pub(crate) fn admit_recovery_approval<T>(
        &self,
        generations: &[GenerationTicket],
        enqueue: impl FnOnce() -> T,
    ) -> Result<T, Rejection> {
        let authority = self.authority.lock_unpoisoned();
        Self::check_controller_generation(authority.controller, generations)?;
        Ok(enqueue())
    }

    pub(crate) fn admit_generation<T>(
        &self,
        reservation: Option<&Arc<[GenerationTicket]>>,
        gates: &[ControlGroupGate],
        generations: &[GenerationTicket],
        admission: ControlGroupAdmission,
        act: impl FnOnce() -> T,
    ) -> Result<T, Rejection> {
        let authority = self.authority.lock_unpoisoned();
        Self::check_controller_generation(authority.controller, generations)?;
        for gate in gates {
            let interlocks = gate.interlocks.lock_unpoisoned();
            if gate
                .expected_revision
                .is_some_and(|expected| expected != interlocks.revision)
            {
                return Err(Rejection {
                    reason: RejectionReason::StaleRevision,
                    detail: format!(
                        "An interlock changed since revision {}; the control group is at revision {}. \
                         Read the state again and retry.",
                        gate.expected_revision.unwrap_or_default(),
                        interlocks.revision
                    ),
                });
            }
            if admission.blocks_on_interlocks()
                && let Some(interlock) = interlocks.active.first()
            {
                return Err(Rejection {
                    reason: RejectionReason::Interlocked,
                    detail: interlock.to_string(),
                });
            }
        }
        if let Some(run) = reservation {
            let reservation = Arc::downgrade(run);
            if !authority
                .runs
                .iter()
                .any(|other| other.ptr_eq(&reservation))
            {
                return Err(crate::control_group::rejection(
                    RejectionReason::ControlGroupBusy,
                    "The job no longer reserves the control group",
                ));
            }
            Self::check_controller_generation(authority.controller, run)?;
            return Ok(act());
        }
        if matches!(admission, ControlGroupAdmission::Normal)
            && generations
                .iter()
                .any(|ticket| authority.reserved_for_run(&ticket.generation))
        {
            return Err(crate::control_group::rejection(
                RejectionReason::ControlGroupBusy,
                "A control group is reserved by a running job",
            ));
        }
        Ok(act())
    }
}

impl Default for MotionAuthority {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_raised_interlock_refuses_motion_and_makes_older_revisions_stale() {
        let motion_authority = MotionAuthority::new();
        let control_group = SharedInterlocks::default();
        assert!(gate_admission(&motion_authority, &control_group, Some(0)).is_ok());
        motion_authority.raise(&control_group, Interlock::ControlGroupDisconnected);
        motion_authority.raise(&control_group, Interlock::ControlGroupDisconnected);
        assert_eq!(
            gate_admission(&motion_authority, &control_group, None)
                .unwrap_err()
                .reason,
            RejectionReason::Interlocked
        );
        let waiter = motion_authority.authority_changes();
        motion_authority.clear(&control_group, |interlock| {
            *interlock == Interlock::ControlGroupDisconnected
        });
        assert!(waiter.has_changed().unwrap());
        assert_eq!(motion_authority.interlocks(&control_group), (Vec::new(), 1));
        assert_eq!(
            gate_admission(&motion_authority, &control_group, Some(0))
                .unwrap_err()
                .reason,
            RejectionReason::StaleRevision
        );
        assert!(gate_admission(&motion_authority, &control_group, Some(1)).is_ok());
    }

    #[test]
    fn a_run_reserves_its_arm_until_release_and_is_fenced_by_stop() {
        let motion_authority = MotionAuthority::new();
        let generation = Arc::new(AtomicU64::new(0));
        motion_authority.register_control_group(Arc::clone(&generation), None);
        let current = [GenerationTicket::capture(&generation)];
        let run = motion_authority.reserve_run(&current).unwrap();
        assert!(motion_authority.run_authorized(&run, &[]));
        assert!(motion_authority.reserve_run(&run).is_err());
        motion_authority.interrupt(&generation, |_| ());
        assert!(!motion_authority.run_authorized(&run, &[]));
        motion_authority.release_run(&run);
        let next = [GenerationTicket::capture(&generation)];
        assert!(motion_authority.reserve_run(&next).is_ok());
    }

    #[test]
    fn a_refused_multi_group_job_leaves_independent_work_admissible() {
        let authority = MotionAuthority::new();
        let left = Arc::new(AtomicU64::new(0));
        let right = Arc::new(AtomicU64::new(0));
        authority.register_control_group(Arc::clone(&left), None);
        authority.register_control_group(Arc::clone(&right), None);
        let pending = GenerationTicket::capture(&left);
        let running = authority
            .reserve_run(&[GenerationTicket::capture(&right)])
            .unwrap();
        assert_eq!(
            authority
                .reserve_run(&[pending.clone(), running[0].clone()])
                .unwrap_err()
                .reason,
            RejectionReason::ControlGroupBusy
        );
        assert_eq!(
            authority
                .reserve_run(&[pending.clone(), pending.clone()])
                .unwrap_err()
                .reason,
            RejectionReason::InvalidTarget
        );
        let other_controller = MotionAuthority::new();
        assert_eq!(
            other_controller
                .reserve_run(std::slice::from_ref(&pending))
                .unwrap_err()
                .reason,
            RejectionReason::InvalidTarget
        );
        let independent = authority.reserve_run(&[pending]).unwrap();
        assert!(authority.run_authorized(&running, &[]));
        assert!(authority.run_authorized(&independent, &[]));
    }

    #[test]
    fn controller_loss_and_recovery_only_fence_its_own_groups() {
        let authority = MotionAuthority::for_controller_groups(["mobile".into(), "bench".into()]);
        let base = Arc::new(AtomicU64::new(0));
        let control_group = Arc::new(AtomicU64::new(0));
        authority.register_control_group(Arc::clone(&base), Some("mobile".into()));
        authority.register_control_group(Arc::clone(&control_group), Some("bench".into()));
        authority.controller_group_ready("mobile");
        authority.controller_group_ready("bench");
        let driving = authority
            .reserve_run(&[GenerationTicket::capture(&base)])
            .unwrap();
        let holding = authority
            .reserve_run(&[GenerationTicket::capture(&control_group)])
            .unwrap();

        authority.controller_group_lost("mobile");
        assert!(!authority.run_authorized(&driving, &[]));
        assert!(authority.run_authorized(&holding, &[]));
        authority.release_run(&driving);
        let offline = [GenerationTicket::capture(&base)];
        assert_eq!(
            authority.reserve_run(&offline).unwrap_err().reason,
            RejectionReason::NotEnabled
        );

        authority.controller_group_ready("mobile");
        assert!(authority.reserve_run(&offline).is_err());
        assert!(
            authority
                .reserve_run(&[GenerationTicket::capture(&base)])
                .is_ok()
        );
        assert!(authority.run_authorized(&holding, &[]));
    }

    #[test]
    fn controller_reconnect_rejects_old_shutdown_and_recovery_approvals() {
        let motion_authority = MotionAuthority::new();
        let generation = Arc::new(AtomicU64::new(0));
        motion_authority.register_control_group(Arc::clone(&generation), None);
        let captured = vec![GenerationTicket::capture(&generation)];
        motion_authority.controller_lost();
        motion_authority.controller_ready();
        assert!(
            motion_authority
                .admit_recovery_approval(&captured, || ())
                .is_err()
        );
        assert!(
            motion_authority
                .interrupt_if_current(&generation, &captured, |_| ())
                .is_err()
        );
        let fresh = vec![GenerationTicket::capture(&generation)];
        assert!(
            motion_authority
                .admit_recovery_approval(&fresh, || ())
                .is_ok()
        );
        assert!(
            motion_authority
                .interrupt_if_current(&generation, &fresh, |_| ())
                .is_ok()
        );
    }

    #[test]
    fn stopping_one_arm_does_not_invalidate_another_arms_submission() {
        let motion_authority = MotionAuthority::new();
        let first_generation = Arc::new(AtomicU64::new(0));
        let second_generation = Arc::new(AtomicU64::new(0));
        let first_submission = [GenerationTicket::capture(&first_generation)];
        let second_submission = [GenerationTicket::capture(&second_generation)];

        motion_authority.interrupt(&first_generation, |_| ());

        assert!(
            motion_authority
                .admit_generation(
                    None,
                    &[],
                    &first_submission,
                    ControlGroupAdmission::Normal,
                    || (),
                )
                .is_err()
        );
        assert!(
            motion_authority
                .admit_generation(
                    None,
                    &[],
                    &second_submission,
                    ControlGroupAdmission::Normal,
                    || (),
                )
                .is_ok()
        );
    }

    fn gate_admission(
        motion_authority: &MotionAuthority,
        control_group: &SharedInterlocks,
        expected_revision: Option<u64>,
    ) -> Result<(), Rejection> {
        motion_authority.admit_generation(
            None,
            &[ControlGroupGate {
                interlocks: Arc::clone(control_group),
                expected_revision,
            }],
            &[],
            ControlGroupAdmission::Normal,
            || (),
        )
    }
}
