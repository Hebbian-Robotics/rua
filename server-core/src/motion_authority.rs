// INVARIANT: Arm generations and active reservations are fenced under one authority lock. See docs/control-model.md for admission and interlock behavior.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};

use portable_atomic::AtomicU64;

use crate::arm::Rejection;
use crate::sync::LockUnpoisoned;
use hebbian_contracts::{Command, Interlock, RejectionReason};

#[derive(Clone)]
pub(crate) struct GenerationTicket {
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

    pub(crate) fn fence(generation: &Arc<AtomicU64>) -> Self {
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
    Admit(ArmAdmission),
}

impl CommandAuthority {
    pub(crate) fn for_command(command: &Command) -> Self {
        match command {
            Command::Stop | Command::Shutdown => Self::Interrupt,
            Command::ApproveRecovery => Self::ApproveRecovery,
            Command::Disable => Self::Disable,
            Command::ClearFault => Self::Admit(ArmAdmission::ClearFault),
            Command::Enable
            | Command::Move { .. }
            | Command::StreamJoints { .. }
            | Command::FinishStream { .. }
            | Command::StreamPose { .. }
            | Command::ReachPose { .. }
            | Command::SetGripper { .. } => Self::Admit(ArmAdmission::Normal),
        }
    }
}

#[derive(Debug, Default)]
pub struct ArmInterlocks {
    active: Vec<Interlock>,
    revision: u64,
}

pub type SharedInterlocks = Arc<Mutex<ArmInterlocks>>;

#[derive(Clone)]
pub(crate) struct ArmGate {
    pub interlocks: SharedInterlocks,
    pub expected_revision: Option<u64>,
}

pub struct MotionAuthority {
    authority: Mutex<AuthorityState>,
    arms: Mutex<Vec<RegisteredArm>>,
    controller_groups: Mutex<BTreeMap<Arc<str>, bool>>,
    authority_changes: tokio::sync::watch::Sender<()>,
}

struct AuthorityState {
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
pub(crate) enum ArmAdmission {
    Normal,
    Disable,
    ClearFault,
}

impl ArmAdmission {
    fn blocks_on_interlocks(self) -> bool {
        match self {
            Self::Normal => true,
            Self::Disable | Self::ClearFault => false,
        }
    }
}

#[derive(Clone)]
struct RegisteredArm {
    generation: Arc<AtomicU64>,
    controller_group: Option<Arc<str>>,
}

impl MotionAuthority {
    #[must_use]
    pub fn new() -> Self {
        Self {
            authority: Mutex::new(AuthorityState {
                runs: Vec::new(),
                controller: ControllerPresence::Ready,
            }),
            arms: Mutex::new(Vec::new()),
            controller_groups: Mutex::new(BTreeMap::new()),
            authority_changes: tokio::sync::watch::Sender::new(()),
        }
    }

    #[must_use]
    pub fn for_controller_groups(groups: impl IntoIterator<Item = Arc<str>>) -> Self {
        let mut motion_authority = Self::new();
        motion_authority.authority = Mutex::new(AuthorityState {
            runs: Vec::new(),
            controller: ControllerPresence::Lost,
        });
        motion_authority.controller_groups =
            Mutex::new(groups.into_iter().map(|name| (name, false)).collect());
        motion_authority
    }

    pub fn controller_group_lost(&self, group: &str) {
        let mut authority = self.authority.lock_unpoisoned();
        let mut groups = self.controller_groups.lock_unpoisoned();
        let Some(ready) = groups.get_mut(group) else {
            return;
        };
        if !std::mem::replace(ready, false) {
            return;
        }
        for arm in self
            .arms
            .lock_unpoisoned()
            .iter()
            .filter(|arm| arm.controller_group.as_deref() == Some(group))
        {
            arm.generation.fetch_add(1, Ordering::AcqRel);
        }
        if !groups.values().any(|ready| *ready) {
            authority.controller = ControllerPresence::Lost;
        }
        self.authority_changes.send_replace(());
    }

    pub(crate) fn controller_group_ready(&self, group: &str) {
        let mut authority = self.authority.lock_unpoisoned();
        if let Some(ready) = self.controller_groups.lock_unpoisoned().get_mut(group)
            && !std::mem::replace(ready, true)
        {
            // INVARIANT: Work scoped to an offline arm must not carry over to its new session.
            for arm in self
                .arms
                .lock_unpoisoned()
                .iter()
                .filter(|arm| arm.controller_group.as_deref() == Some(group))
            {
                arm.generation.fetch_add(1, Ordering::AcqRel);
            }
            authority.controller = ControllerPresence::Ready;
            self.authority_changes.send_replace(());
        }
    }

    pub fn controller_lost(&self) {
        let mut authority = self.authority.lock_unpoisoned();
        authority.controller = ControllerPresence::Lost;
        for arm in self.arms.lock_unpoisoned().iter() {
            arm.generation.fetch_add(1, Ordering::AcqRel);
        }
        self.authority_changes.send_replace(());
    }

    pub(crate) fn controller_ready(&self) {
        let mut authority = self.authority.lock_unpoisoned();
        authority.controller = ControllerPresence::Ready;
    }

    pub(crate) fn register_controller_arm(
        &self,
        generation: Arc<AtomicU64>,
        controller_group: Option<Arc<str>>,
    ) {
        self.arms.lock_unpoisoned().push(RegisteredArm {
            generation,
            controller_group,
        });
    }

    pub(crate) fn authority_changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.authority_changes.subscribe()
    }

    pub(crate) fn reserve_run<E>(
        &self,
        arm_generations: &[GenerationTicket],
        reserve: impl FnOnce() -> Result<Arc<[GenerationTicket]>, E>,
    ) -> Result<Result<Arc<[GenerationTicket]>, E>, Rejection> {
        let mut authority = self.authority.lock_unpoisoned();
        Self::check_controller_generation(authority.controller, arm_generations)?;
        authority.runs.retain(|run| run.strong_count() != 0);
        if arm_generations
            .iter()
            .any(|ticket| authority.reserved_for_run(&ticket.generation))
        {
            return Err(crate::arm::rejection(
                RejectionReason::ArmBusy,
                "An arm is reserved by a running job",
            ));
        }
        let reservation = reserve();
        if let Ok(tickets) = &reservation {
            authority.runs.push(Arc::downgrade(tickets));
        }
        Ok(reservation)
    }

    pub(crate) fn release_run(&self, generations: &Arc<[GenerationTicket]>) {
        let reservation = Arc::downgrade(generations);
        self.authority
            .lock_unpoisoned()
            .runs
            .retain(|other| !other.ptr_eq(&reservation));
    }

    pub(crate) fn has_reservations(&self) -> bool {
        self.authority
            .lock_unpoisoned()
            .runs
            .iter()
            .any(|run| run.strong_count() != 0)
    }

    pub(crate) fn run_authorized(
        &self,
        generations: &Arc<[GenerationTicket]>,
        gates: &[ArmGate],
    ) -> bool {
        self.admit_generation(
            Some(generations),
            gates,
            generations,
            ArmAdmission::Normal,
            || (),
        )
        .is_ok()
    }

    #[must_use]
    pub fn interlocks(&self, arm: &SharedInterlocks) -> (Vec<Interlock>, u64) {
        let interlocks = arm.lock_unpoisoned();
        (interlocks.active.clone(), interlocks.revision)
    }

    pub fn raise(&self, arm: &SharedInterlocks, interlock: Interlock) {
        let _authority = self.authority.lock_unpoisoned();
        let raised = {
            let mut interlocks = arm.lock_unpoisoned();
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

    pub fn clear(&self, arm: &SharedInterlocks, matches: impl Fn(&Interlock) -> bool) {
        let _authority = self.authority.lock_unpoisoned();
        let mut interlocks = arm.lock_unpoisoned();
        let previous_count = interlocks.active.len();
        interlocks.active.retain(|interlock| !matches(interlock));
        if interlocks.active.len() != previous_count {
            self.authority_changes.send_replace(());
        }
    }

    // INVARIANT: Invalidate prior submissions for this arm and queue its stop atomically.
    pub(crate) fn interrupt<T>(&self, generation: &AtomicU64, enqueue: impl FnOnce(u64) -> T) -> T {
        let _authority = self.authority.lock_unpoisoned();
        self.fence_and_enqueue(generation, enqueue)
    }

    pub(crate) fn interrupt_if_current<T>(
        &self,
        arm_generation: &AtomicU64,
        generations: &[GenerationTicket],
        enqueue: impl FnOnce(u64) -> T,
    ) -> Result<T, Rejection> {
        let authority = self.authority.lock_unpoisoned();
        Self::check_controller_generation(authority.controller, generations)?;
        Ok(self.fence_and_enqueue(arm_generation, enqueue))
    }

    pub(crate) fn admit_disable<T>(
        &self,
        arm_generation: &AtomicU64,
        gate: &ArmGate,
        generations: &[GenerationTicket],
        enqueue: impl FnOnce(u64) -> T,
    ) -> Result<T, Rejection> {
        self.admit_generation(
            None,
            std::slice::from_ref(gate),
            generations,
            ArmAdmission::Disable,
            || self.fence_and_enqueue(arm_generation, enqueue),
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
            return Err(crate::arm_requests::loop_not_running());
        }
        if generations.iter().any(|ticket| ticket.check().is_err()) {
            return Err(Rejection {
                reason: RejectionReason::ArmBusy,
                detail: "The command was superseded by a stop or controller interruption".into(),
            });
        }
        Ok(())
    }

    // ROBOT-SAFETY: Recovery approval checks that the controller still owns the arm generation.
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
        gates: &[ArmGate],
        generations: &[GenerationTicket],
        admission: ArmAdmission,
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
                        "An interlock changed since revision {}; the arm is at revision {}. \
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
                return Err(crate::arm::rejection(
                    RejectionReason::ArmBusy,
                    "The job no longer reserves the arm",
                ));
            }
            Self::check_controller_generation(authority.controller, run)?;
            return Ok(act());
        }
        if matches!(admission, ArmAdmission::Normal)
            && generations
                .iter()
                .any(|ticket| authority.reserved_for_run(&ticket.generation))
        {
            return Err(crate::arm::rejection(
                RejectionReason::ArmBusy,
                "An arm is reserved by a running job",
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
        let arm = SharedInterlocks::default();
        assert!(gate_admission(&motion_authority, &arm, Some(0)).is_ok());
        motion_authority.raise(&arm, Interlock::ArmDisconnected);
        motion_authority.raise(&arm, Interlock::ArmDisconnected);
        assert_eq!(
            gate_admission(&motion_authority, &arm, None)
                .unwrap_err()
                .reason,
            RejectionReason::Interlocked
        );
        let waiter = motion_authority.authority_changes();
        motion_authority.clear(&arm, |interlock| *interlock == Interlock::ArmDisconnected);
        assert!(waiter.has_changed().unwrap());
        assert_eq!(motion_authority.interlocks(&arm), (Vec::new(), 1));
        assert_eq!(
            gate_admission(&motion_authority, &arm, Some(0))
                .unwrap_err()
                .reason,
            RejectionReason::StaleRevision
        );
        assert!(gate_admission(&motion_authority, &arm, Some(1)).is_ok());
    }

    #[test]
    fn a_run_reserves_its_arm_until_release_and_is_fenced_by_stop() {
        let motion_authority = MotionAuthority::new();
        let generation = Arc::new(AtomicU64::new(0));
        motion_authority.register_controller_arm(Arc::clone(&generation), None);
        let current = [GenerationTicket::capture(&generation)];
        let run = motion_authority
            .reserve_run(&current, || {
                Ok::<_, ()>(Arc::from([GenerationTicket::fence(&generation)]))
            })
            .unwrap()
            .unwrap();

        assert!(motion_authority.run_authorized(&run, &[]));
        assert!(
            motion_authority
                .reserve_run(&run, || Ok::<_, ()>(Arc::clone(&run)))
                .is_err()
        );

        motion_authority.interrupt(&generation, |_| ());
        assert!(!motion_authority.run_authorized(&run, &[]));
        motion_authority.release_run(&run);
        let next = [GenerationTicket::capture(&generation)];
        assert!(
            motion_authority
                .reserve_run(&next, || Ok::<_, ()>(Arc::from(next.clone())))
                .is_ok()
        );
    }

    #[test]
    fn controller_reconnect_rejects_old_shutdown_and_recovery_approvals() {
        let motion_authority = MotionAuthority::new();
        let generation = Arc::new(AtomicU64::new(0));
        motion_authority.register_controller_arm(Arc::clone(&generation), None);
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
                .admit_generation(None, &[], &first_submission, ArmAdmission::Normal, || (),)
                .is_err()
        );
        assert!(
            motion_authority
                .admit_generation(None, &[], &second_submission, ArmAdmission::Normal, || (),)
                .is_ok()
        );
    }

    fn gate_admission(
        motion_authority: &MotionAuthority,
        arm: &SharedInterlocks,
        expected_revision: Option<u64>,
    ) -> Result<(), Rejection> {
        motion_authority.admit_generation(
            None,
            &[ArmGate {
                interlocks: Arc::clone(arm),
                expected_revision,
            }],
            &[],
            ArmAdmission::Normal,
            || (),
        )
    }
}
