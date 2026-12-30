// INVARIANT: The control loop hands output to one writer thread. Samples may be dropped under backpressure, but log events retain sequence order; slow clients disconnect and resume from the retained log.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use portable_atomic::AtomicU64;

use crate::config::ControllerConfig;
use crate::control_group::{PoseGoalSettings, ReachGoal};
use crate::control_group_requests::{ControlGroupHandle, control_group_channel};
use crate::controller_endpoint::ControllerEndpoint;
use crate::motion_authority::{
    CommandAuthority, ControlGroupAdmission, ControlGroupGate, GenerationTicket, MotionAuthority,
    SharedInterlocks,
};
use crate::planning::Planner;
use crate::preview::{Preview, PreviewRequest};
use crate::sync::LockUnpoisoned;
use hebbian_contracts::MAX_LIVE_FEEDBACK_AGE;
use hebbian_contracts::{
    CommandRecord, ControlGroupMode, Event, FixedJointOrigin, Frame, Interlock, LoggedEvent,
    PlantAccess, PoseOrientation, PoseProjection, RejectionReason, Sample, UnixNanos,
};

const MAXIMUM_PENDING_SAMPLES: usize = 64;
const RETAINED_LOG_LENGTH: usize = 4096;
const SNAPSHOT_RECORDS: usize = 200;
const REMEMBERED_RECORDS: usize = 10_000;
const WRITER_POLL: Duration = Duration::from_millis(20);

#[derive(Clone, Copy)]
pub struct SubmissionAuthority<'a> {
    pub reservation: Option<&'a Arc<[GenerationTicket]>>,
    pub generation: &'a [GenerationTicket],
}

enum Outgoing {
    Sample(Sample),
    Log(LoggedEvent),
    EnsureRecord(CommandRecord),
    ControllerUnavailable(String),
    Connected(u64, ClientSink),
    Disconnected(u64),
    Snapshot(u64),
    FindRecord(
        hebbian_contracts::CommandId,
        tokio::sync::oneshot::Sender<Option<CommandRecord>>,
    ),
    AwaitCompletion(
        hebbian_contracts::CommandId,
        tokio::sync::oneshot::Sender<CommandRecord>,
    ),
    WaitForRecentReport(SampleRequest),
    View(tokio::sync::oneshot::Sender<ControlGroupView>),
    ViewBlocking(SyncSender<ControlGroupView>),
}

struct SampleRequest {
    deadline: Instant,
    answer: SyncSender<Sample>,
}

// CONSTRAINT: Disconnect clients whose output queue is full so one slow reader cannot stall other clients.
type ClientSink = tokio::sync::mpsc::Sender<Frame>;

#[derive(Clone)]
struct Shared {
    plant_access: PlantAccess,
    control_group: ControlGroupHandle,
    controller_group: Option<Arc<str>>,
    generation: Arc<AtomicU64>,
    motion_authority: Arc<MotionAuthority>,
    interlocks: SharedInterlocks,
    outgoing: Sender<Outgoing>,
    preview: Option<Arc<Mutex<Preview>>>,
    planner: Option<Arc<Planner>>,
    group_collision: Option<crate::self_collision::CollisionParticipant>,
    fixed_joint_origins: Arc<[FixedJointOrigin]>,
    reach_settings: Option<PoseGoalSettings>,
    gripper: Option<crate::config::GripperLimits>,
    config: Arc<ControllerConfig>,
    next_client: Arc<AtomicU64>,
    changes: Arc<tokio::sync::watch::Sender<Option<ControlGroupMode>>>,
}

#[derive(Debug, Clone)]
pub struct ControlGroupView {
    pub sample: Option<Sample>,
    pub sample_age: Option<Duration>,
    pub sample_received_at: Option<UnixNanos>,
    pub active_record: Option<CommandRecord>,
    pub last_record: Option<CommandRecord>,
    pub has_pending_command: bool,
}

// WHY: Disconnection reports can repeat old joint readings with a new receipt time.
#[derive(Clone, Copy)]
pub enum FeedbackStatus<'a> {
    Waiting,
    Expired {
        age: Duration,
    },
    Disconnected,
    Live {
        sample: &'a Sample,
        received_at: UnixNanos,
        age: Duration,
    },
}

impl ControlGroupView {
    #[must_use]
    pub fn feedback_status(&self) -> FeedbackStatus<'_> {
        let (Some(sample), Some(received_at), Some(age)) = (
            self.sample.as_ref(),
            self.sample_received_at,
            self.sample_age,
        ) else {
            return FeedbackStatus::Waiting;
        };
        if age > MAX_LIVE_FEEDBACK_AGE {
            FeedbackStatus::Expired { age }
        } else if !sample.reports_measurement() {
            FeedbackStatus::Disconnected
        } else {
            FeedbackStatus::Live {
                sample,
                received_at,
                age,
            }
        }
    }
}

#[derive(Clone)]
pub struct LinkHandle {
    shared: Shared,
}

impl LinkHandle {
    pub fn controller_unavailable(&self, reason: String) {
        let _ = self
            .shared
            .outgoing
            .send(Outgoing::ControllerUnavailable(reason));
    }

    #[must_use]
    pub fn controller_loop_control_group(&self) -> crate::controller_bridge::LoopControlGroup {
        crate::controller_bridge::LoopControlGroup::new(self.shared.control_group.clone())
    }

    #[must_use]
    pub fn stop_run(
        &self,
        ticket: &GenerationTicket,
    ) -> Option<
        tokio::sync::oneshot::Receiver<Result<CommandRecord, crate::control_group::Rejection>>,
    > {
        self.shared
            .motion_authority
            .interrupt_if_current(
                &self.shared.generation,
                std::slice::from_ref(ticket),
                |fencing_token| {
                    self.shared.control_group.submit_async(
                        hebbian_contracts::Command::Stop,
                        fencing_token,
                        None,
                    )
                },
            )
            .ok()?
            .ok()
    }

    // ROBOT-SAFETY: The returned ticket covers work that follows this stop. Another
    // stop at any point invalidates it, so that work cannot move the control group again.
    pub fn stop_and_continue(
        &self,
        ticket: &GenerationTicket,
        trace_context: Option<hebbian_contracts::TraceContext>,
    ) -> Result<
        (
            GenerationTicket,
            tokio::sync::oneshot::Receiver<Result<CommandRecord, crate::control_group::Rejection>>,
        ),
        crate::control_group::Rejection,
    > {
        self.shared.motion_authority.interrupt_if_current(
            &self.shared.generation,
            std::slice::from_ref(ticket),
            |fencing_token| {
                let stopping = self.shared.control_group.submit_async(
                    hebbian_contracts::Command::Stop,
                    fencing_token,
                    trace_context,
                )?;
                Ok((self.submission_generation(), stopping))
            },
        )?
    }

    pub async fn wait_for_execution_stop(&self) -> bool {
        use std::sync::mpsc::TryRecvError;

        let wait = async {
            let poll_interval = Duration::from_millis(10);
            let mut changes = self.changes();
            loop {
                let Ok(reply) = self.shared.control_group.control_handoff_readiness() else {
                    return false;
                };
                let ready = loop {
                    match reply.try_recv() {
                        Ok(Ok(ready)) => break ready,
                        Err(TryRecvError::Empty) => tokio::time::sleep(poll_interval).await,
                        Ok(Err(_)) | Err(TryRecvError::Disconnected) => return false,
                    }
                };
                if ready {
                    // INVARIANT: The core is stopped. Let the sample used to plan the next
                    // command catch up before publishing the terminal sequence state.
                    return changes
                        .wait_for(|mode| *mode != Some(ControlGroupMode::Moving))
                        .await
                        .is_ok_and(|mode| {
                            matches!(
                                *mode,
                                Some(
                                    ControlGroupMode::Holding
                                        | ControlGroupMode::Disabled
                                        | ControlGroupMode::Faulted
                                )
                            )
                        });
                }
                tokio::time::sleep(poll_interval).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .unwrap_or(false)
    }

    #[must_use]
    pub fn interlocks(&self) -> (Vec<Interlock>, u64) {
        self.shared
            .motion_authority
            .interlocks(&self.shared.interlocks)
    }

    pub fn raise_interlock(&self, interlock: Interlock) {
        self.shared
            .motion_authority
            .raise(&self.shared.interlocks, interlock);
    }

    pub fn clear_interlocks(&self, matches: impl Fn(&Interlock) -> bool) {
        self.shared
            .motion_authority
            .clear(&self.shared.interlocks, matches);
    }

    #[must_use]
    pub fn controller_group(&self) -> Option<&str> {
        self.shared.controller_group.as_deref()
    }

    #[must_use]
    pub fn gate(&self, expected_revision: Option<u64>) -> ControlGroupGate {
        ControlGroupGate {
            interlocks: Arc::clone(&self.shared.interlocks),
            expected_revision,
        }
    }

    #[must_use]
    pub fn connect(&self, capacity: usize) -> (u64, tokio::sync::mpsc::Receiver<Frame>) {
        let client = self.shared.next_client.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = tokio::sync::mpsc::channel(capacity);
        let _ = self
            .shared
            .outgoing
            .send(Outgoing::Connected(client, sender));
        (client, receiver)
    }

    // CONSTRAINT: This waits for control-loop admission; call it outside async runtime workers.
    pub async fn find_record(
        &self,
        command_id: hebbian_contracts::CommandId,
    ) -> Option<CommandRecord> {
        let (answer, answered) = tokio::sync::oneshot::channel();
        self.shared
            .outgoing
            .send(Outgoing::FindRecord(command_id, answer))
            .ok()?;
        answered.await.ok().flatten()
    }

    pub async fn await_completion(
        &self,
        command_id: hebbian_contracts::CommandId,
    ) -> Option<CommandRecord> {
        let (complete, completion) = tokio::sync::oneshot::channel();
        self.shared
            .outgoing
            .send(Outgoing::AwaitCompletion(command_id, complete))
            .ok()?;
        completion.await.ok()
    }

    pub fn snapshot(&self, client: u64) {
        let _ = self.shared.outgoing.send(Outgoing::Snapshot(client));
    }

    pub fn disconnect(&self, client: u64) {
        let _ = self.shared.outgoing.send(Outgoing::Disconnected(client));
    }

    #[must_use]
    pub fn changes(&self) -> tokio::sync::watch::Receiver<Option<ControlGroupMode>> {
        self.shared.changes.subscribe()
    }

    #[must_use]
    pub fn current_mode(&self) -> Option<ControlGroupMode> {
        *self.shared.changes.borrow()
    }

    #[must_use]
    pub fn authority_changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.shared.motion_authority.authority_changes()
    }

    #[must_use]
    pub fn wait_for_recent_report(&self, timeout: Duration) -> Option<Sample> {
        let (answer, answered) = sync_channel(1);
        let deadline = Instant::now() + timeout;
        self.shared
            .outgoing
            .send(Outgoing::WaitForRecentReport(SampleRequest {
                deadline,
                answer,
            }))
            .ok()?;
        answered
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok()
    }

    pub async fn view(&self) -> Option<ControlGroupView> {
        let (answer, answered) = tokio::sync::oneshot::channel();
        self.shared.outgoing.send(Outgoing::View(answer)).ok()?;
        answered.await.ok()
    }

    #[must_use]
    pub fn view_blocking(&self) -> Option<ControlGroupView> {
        let (answer, answered) = sync_channel(1);
        self.shared
            .outgoing
            .send(Outgoing::ViewBlocking(answer))
            .ok()?;
        answered.recv().ok()
    }

    #[must_use]
    pub fn config(&self) -> &ControllerConfig {
        &self.shared.config
    }

    #[must_use]
    pub fn fixed_joint_origins(&self) -> &[FixedJointOrigin] {
        &self.shared.fixed_joint_origins
    }

    #[must_use]
    pub fn planner(&self) -> Option<&Planner> {
        self.shared.planner.as_deref()
    }

    #[must_use]
    pub fn pose_planner(&self) -> Option<&Planner> {
        self.planner().filter(|planner| planner.solver().is_some())
    }

    #[must_use]
    pub fn gripper(&self) -> Option<&crate::config::GripperLimits> {
        self.shared.gripper.as_ref()
    }

    #[must_use]
    pub fn has_policy(&self) -> bool {
        self.shared.config.policy.is_some()
    }

    #[must_use]
    pub fn plant_access(&self) -> PlantAccess {
        self.shared.plant_access
    }

    #[must_use]
    pub fn submission_generation(&self) -> GenerationTicket {
        GenerationTicket::capture(&self.shared.generation)
    }

    #[must_use]
    pub fn fencing_token(&self, tickets: &[GenerationTicket]) -> Option<u64> {
        tickets
            .iter()
            .find_map(|ticket| ticket.expected_for(&self.shared.generation))
    }

    pub fn submit_command_async(
        &self,
        command: hebbian_contracts::Command,
        authority: SubmissionAuthority<'_>,
        trace_context: Option<hebbian_contracts::TraceContext>,
        expected_revision: Option<u64>,
    ) -> Result<
        tokio::sync::oneshot::Receiver<Result<CommandRecord, crate::control_group::Rejection>>,
        crate::control_group::Rejection,
    > {
        let command_authority = CommandAuthority::for_command(&command);
        let enqueue = |fencing_token| {
            self.shared
                .control_group
                .submit_async(command, fencing_token, trace_context)
        };
        match command_authority {
            CommandAuthority::Interrupt => self.shared.motion_authority.interrupt_if_current(
                &self.shared.generation,
                authority.generation,
                enqueue,
            )?,
            CommandAuthority::Disable => self.shared.motion_authority.admit_disable(
                &self.shared.generation,
                &self.gate(expected_revision),
                authority.generation,
                enqueue,
            )?,
            CommandAuthority::ApproveRecovery => self
                .shared
                .motion_authority
                .admit_recovery_approval(authority.generation, || enqueue(0))?,
            CommandAuthority::Admit(admission) => {
                let gate = self.gate(expected_revision);
                enqueue_with_lease(
                    &self.shared,
                    authority,
                    admission,
                    std::slice::from_ref(&gate),
                    || enqueue(self.fencing_token(authority.generation).unwrap_or_default()),
                )
            }
        }
    }

    pub fn action_step_async(
        &self,
        actions: Vec<crate::action_step::PreparedControlGroupAction>,
        fencing_tokens: BTreeMap<String, u64>,
        authority: SubmissionAuthority<'_>,
        gates: &[ControlGroupGate],
        trace_context: Option<hebbian_contracts::TraceContext>,
        cancellation: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<
        tokio::sync::oneshot::Receiver<
            Result<Vec<hebbian_contracts::ControlGroupRecord>, crate::control_group::Rejection>,
        >,
        crate::control_group::Rejection,
    > {
        enqueue_with_lease(
            &self.shared,
            authority,
            ControlGroupAdmission::Normal,
            gates,
            || {
                // INVARIANT: Cancellation must acquire its fence after motion authority.
                // Acquire the cancellation fence second and retain it through enqueue.
                let cancelled = cancellation.borrow();
                if *cancelled {
                    return Err(crate::control_group::Rejection {
                        reason: hebbian_contracts::RejectionReason::ControlGroupBusy,
                        detail: "Motion submission canceled".into(),
                    });
                }
                self.shared
                    .control_group
                    .action_step_async(actions, fencing_tokens, trace_context)
            },
        )
    }

    pub fn interrupt_async(
        &self,
        trace_context: Option<hebbian_contracts::TraceContext>,
    ) -> Result<
        tokio::sync::oneshot::Receiver<Result<CommandRecord, crate::control_group::Rejection>>,
        crate::control_group::Rejection,
    > {
        self.shared
            .motion_authority
            .interrupt(&self.shared.generation, |fencing_token| {
                self.shared.control_group.submit_async(
                    hebbian_contracts::Command::Stop,
                    fencing_token,
                    trace_context,
                )
            })
    }

    pub fn interrupt(
        &self,
        trace_context: Option<hebbian_contracts::TraceContext>,
    ) -> Result<
        Receiver<Result<CommandRecord, crate::control_group::Rejection>>,
        crate::control_group::Rejection,
    > {
        self.shared
            .motion_authority
            .interrupt(&self.shared.generation, |fencing_token| {
                self.shared.control_group.submit_unawaited(
                    hebbian_contracts::Command::Stop,
                    fencing_token,
                    trace_context,
                )
            })
    }

    pub fn project(
        &self,
        position: [f64; 3],
        orientation: Option<PoseOrientation>,
        joints: &[f64],
        gripper_angle: Option<f64>,
    ) -> Result<PoseProjection, crate::control_group::Rejection> {
        let planner = self.pose_planner().ok_or_else(|| {
            crate::control_group::rejection(
                RejectionReason::InvalidTarget,
                "This control group has no tool link to plan for",
            )
        })?;
        Ok(match (&self.shared.preview, &self.shared.reach_settings) {
            (Some(preview), Some(settings)) => {
                planner.project_by_policy(joints, position, orientation, |position, quaternion| {
                    let request = PreviewRequest {
                        goal: ReachGoal {
                            target: crate::kinematics::pose_from_xyzw(position, quaternion)
                                .map_err(|error| error.to_string())?,
                            position_tolerance_meters: settings.position_tolerance_meters,
                            orientation_tolerance_radians: settings.orientation_tolerance_radians,
                        },
                        joints: joints.to_vec(),
                        gripper_angle,
                    };
                    preview
                        .lock_unpoisoned()
                        .reach(&request)
                        .map_err(|error| format!("{error:#}"))
                })
            }
            _ => planner.project(joints, position, orientation, gripper_angle),
        })
    }

    pub fn check_path_against_stationary_siblings(
        &self,
        control_group: &str,
        links: &BTreeMap<String, LinkHandle>,
        start: &[f64],
        end: &[f64],
        gripper_angle: Option<f64>,
    ) -> Result<(), crate::control_group::Rejection> {
        use crate::self_collision::INTER_GROUP_PENETRATION_METERS;
        use hebbian_robot_geometry::self_collision::{SweptBody, swept_inter_body_clearance};

        let Some(controller_group_id) = self.controller_group() else {
            return Ok(());
        };
        let Some(geometry) = self.shared.group_collision.as_ref() else {
            return Ok(());
        };
        let has_jaw = geometry.has_gripper(start.len());
        let measured_jaw = gripper_angle.filter(|angle| angle.is_finite());
        let mut siblings = Vec::new();
        for (name, other) in links {
            if name == control_group
                || Arc::ptr_eq(&other.shared.generation, &self.shared.generation)
                || other.controller_group() != Some(controller_group_id)
            {
                continue;
            }
            let Some(sibling_geometry) = other.shared.group_collision.as_ref() else {
                continue;
            };
            let Some(view) = other.view_blocking() else {
                continue;
            };
            let Some(joints) = stationary_sibling_joints(&view, other.config(), sibling_geometry)
            else {
                continue;
            };
            siblings.push((name.as_str(), sibling_geometry, joints));
        }
        if siblings.is_empty() {
            return Ok(());
        }
        if has_jaw && self.shared.config.gripper.is_some() && measured_jaw.is_none() {
            return Err(crate::control_group::rejection(
                RejectionReason::InvalidTarget,
                format!(
                    "Arm {control_group} needs jaw feedback to check stationary sibling {}",
                    siblings[0].0
                ),
            ));
        }
        let moving_start = geometry.joints_with_gripper(start, measured_jaw);
        let moving_end = geometry.joints_with_gripper(end, measured_jaw);
        let moving = SweptBody {
            start: geometry.body(&moving_start),
            end: &moving_end,
            independent_jaw: false,
            surface_floor: geometry.guard.surface_floor,
        };
        let obstacles: Vec<_> = siblings
            .iter()
            .map(|(_, sibling_geometry, joints)| SweptBody {
                start: sibling_geometry.body(joints),
                end: joints,
                independent_jaw: false,
                surface_floor: sibling_geometry.guard.surface_floor,
            })
            .collect();
        match swept_inter_body_clearance(&moving, &obstacles, INTER_GROUP_PENETRATION_METERS) {
            Ok(None) => Ok(()),
            Ok(Some(hit)) => {
                let [first_link, second_link] = hit.links;
                let (sibling_name, _, _) = siblings[hit.bodies[1] - 1];
                Err(crate::control_group::rejection(
                    RejectionReason::InvalidTarget,
                    format!(
                        "Planned motion cannot verify allowed penetration between {control_group}:{first_link} and stationary {sibling_name}:{second_link}"
                    ),
                ))
            }
            Err(error) => Err(crate::control_group::rejection(
                RejectionReason::InvalidTarget,
                format!("{error:#}"),
            )),
        }
    }

    // ROBOT-SAFETY: Fence queued commands and wait for the existing loop to settle
    // before a replacement cloud session can send commands.
    #[must_use]
    pub fn settle_for_controller_reconnect(&self, deadline: Instant) -> bool {
        let Ok(stop) = self.interrupt(None) else {
            return false;
        };
        if !matches!(
            stop.recv_timeout(deadline.saturating_duration_since(Instant::now())),
            Ok(Ok(_))
        ) {
            return false;
        }
        while Instant::now() < deadline {
            let Ok(readiness) = self.shared.control_group.control_handoff_readiness() else {
                return false;
            };
            match readiness.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Ok(true)) => return true,
                Ok(Ok(false)) => std::thread::sleep(Duration::from_millis(20)),
                _ => return false,
            }
        }
        false
    }

    pub fn stop(&self) {
        if let Ok(answer) = self.interrupt(None) {
            let _ = answer.recv();
        }
    }
}

pub struct Link {
    shared: Shared,
    pending_samples: Arc<AtomicUsize>,
    closing: Arc<AtomicBool>,
    writer: Option<JoinHandle<()>>,
}

impl Link {
    // INVARIANT: Preserve an accepted record before answering a server client.
    pub fn ensure_controller_record(&self, record: CommandRecord) {
        let _ = self.shared.outgoing.send(Outgoing::EnsureRecord(record));
    }

    pub fn controller_unavailable(&self, reason: String) {
        self.handle().controller_unavailable(reason);
    }

    #[must_use]
    pub fn controller_loop_control_group(&self) -> crate::controller_bridge::LoopControlGroup {
        crate::controller_bridge::LoopControlGroup::new(self.shared.control_group.clone())
    }

    pub fn new(
        config: &ControllerConfig,
        motion_authority: Arc<MotionAuthority>,
    ) -> anyhow::Result<(Self, ControllerEndpoint)> {
        Self::with_planning(config, motion_authority, None, PlantAccess::Commandable)
    }

    pub fn for_server(
        config: &ControllerConfig,
        motion_authority: Arc<MotionAuthority>,
    ) -> anyhow::Result<(Self, crate::controller_bridge::ServerControlGroup)> {
        let (link, endpoint) =
            Self::with_planning(config, motion_authority, None, PlantAccess::Commandable)?;
        Ok((
            link,
            crate::controller_bridge::ServerControlGroup::new(endpoint.inbox),
        ))
    }

    pub fn for_server_group(
        config: &ControllerConfig,
        motion_authority: Arc<MotionAuthority>,
        controller_group: Arc<str>,
        plant_access: PlantAccess,
    ) -> anyhow::Result<(Self, crate::controller_bridge::ServerControlGroup)> {
        let (link, endpoint) = Self::with_planning(
            config,
            motion_authority,
            Some(controller_group),
            plant_access,
        )?;
        Ok((
            link,
            crate::controller_bridge::ServerControlGroup::new(endpoint.inbox),
        ))
    }

    pub fn for_controller(
        config: &ControllerConfig,
        motion_authority: Arc<MotionAuthority>,
    ) -> (Self, ControllerEndpoint) {
        Self::with_handoff(
            config,
            motion_authority,
            None,
            PlantAccess::Commandable,
            None,
            None,
            None,
            Arc::from([]),
        )
    }

    fn with_planning(
        config: &ControllerConfig,
        motion_authority: Arc<MotionAuthority>,
        controller_group: Option<Arc<str>>,
        plant_access: PlantAccess,
    ) -> anyhow::Result<(Self, ControllerEndpoint)> {
        let preview = Preview::new(config)?.map(|preview| Arc::new(Mutex::new(preview)));
        let robot = crate::motion_guards::load_shared_robot(config)?;
        let self_collision =
            crate::motion_guards::build_self_collision(config, robot.as_ref())?.map(Arc::new);
        let group_collision =
            self_collision
                .as_ref()
                .zip(config.base_pose.as_ref())
                .map(
                    |(guard, base)| crate::self_collision::CollisionParticipant {
                        guard: Arc::clone(guard),
                        base: crate::kinematics::base_pose_isometry(base),
                        gripper_angle: None,
                    },
                );
        let planner =
            Planner::with_robot_and_self_collision(config, robot.as_ref(), self_collision)?
                .map(Arc::new);
        let fixed_joint_origins =
            crate::robot::Robot::server_fixed_joint_origins(config, robot.as_deref());
        Ok(Self::with_handoff(
            config,
            motion_authority,
            controller_group,
            plant_access,
            planner,
            group_collision,
            preview,
            fixed_joint_origins.into(),
        ))
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Keep link handoff dependencies explicit."
    )]
    fn with_handoff(
        config: &ControllerConfig,
        motion_authority: Arc<MotionAuthority>,
        controller_group: Option<Arc<str>>,
        plant_access: PlantAccess,
        planner: Option<Arc<Planner>>,
        group_collision: Option<crate::self_collision::CollisionParticipant>,
        preview: Option<Arc<Mutex<Preview>>>,
        fixed_joint_origins: Arc<[FixedJointOrigin]>,
    ) -> (Self, ControllerEndpoint) {
        let (outgoing, queue) = channel::<Outgoing>();
        let pending_samples = Arc::new(AtomicUsize::new(0));
        let closing = Arc::new(AtomicBool::new(false));

        let (recycle_sample, returned_samples) = sync_channel::<Sample>(MAXIMUM_PENDING_SAMPLES);
        let changes = Arc::new(tokio::sync::watch::Sender::new(None));
        let writer = {
            let changes = Arc::clone(&changes);
            let effort_unit = config.effort_unit();
            let pending_samples = Arc::clone(&pending_samples);
            let closing = Arc::clone(&closing);
            std::thread::spawn(move || {
                let mut hub = Hub {
                    effort_unit,
                    recycle_sample: Some(recycle_sample),
                    changes: Some(changes),
                    ..Hub::default()
                };
                loop {
                    match queue.recv_timeout(WRITER_POLL) {
                        Ok(message) => hub.handle(message, &pending_samples),
                        Err(RecvTimeoutError::Timeout) => {
                            if closing.load(Ordering::Relaxed) {
                                break;
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
        };

        let (control_group, inbox) = control_group_channel();
        let shared = Shared {
            changes: Arc::clone(&changes),
            control_group,
            controller_group,
            generation: Arc::new(AtomicU64::new(0)),
            motion_authority,
            interlocks: SharedInterlocks::default(),
            outgoing,
            preview,
            planner,
            group_collision,
            fixed_joint_origins,
            reach_settings: config.policy.as_ref().map(PoseGoalSettings::from),
            gripper: config.gripper.clone(),
            plant_access,
            config: Arc::new(config.clone()),
            next_client: Arc::new(AtomicU64::new(1)),
        };
        shared.motion_authority.register_control_group(
            Arc::clone(&shared.generation),
            shared.controller_group.clone(),
        );
        let endpoint = ControllerEndpoint::new(
            inbox,
            returned_samples,
            {
                let sender = shared.outgoing.clone();
                let pending = Arc::clone(&pending_samples);
                move |sample| publish_sample(&sender, &pending, sample)
            },
            {
                let sender = shared.outgoing.clone();
                move |event| {
                    let _ = sender.send(Outgoing::Log(event));
                }
            },
        );
        (
            Self {
                shared,
                pending_samples,
                closing,
                writer: Some(writer),
            },
            endpoint,
        )
    }

    #[must_use]
    pub fn handle(&self) -> LinkHandle {
        LinkHandle {
            shared: self.shared.clone(),
        }
    }

    pub(crate) fn configured_effort_unit(&self) -> Option<hebbian_contracts::EffortUnit> {
        self.shared.config.effort_unit()
    }

    pub fn publish_sample(&self, sample: Sample) {
        publish_sample(&self.shared.outgoing, &self.pending_samples, sample);
    }

    pub fn publish_log(&self, event: LoggedEvent) {
        let _ = self.shared.outgoing.send(Outgoing::Log(event));
    }

    pub fn close(mut self) {
        self.closing.store(true, Ordering::Relaxed);
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

fn publish_sample(sender: &Sender<Outgoing>, pending_samples: &AtomicUsize, sample: Sample) {
    if pending_samples.load(Ordering::Relaxed) < MAXIMUM_PENDING_SAMPLES {
        pending_samples.fetch_add(1, Ordering::Relaxed);
        let _ = sender.send(Outgoing::Sample(sample));
    }
}

#[derive(Clone, Copy)]
struct SampleReceipt {
    monotonic: Instant,
    unix: UnixNanos,
}

#[derive(Default)]
struct Hub {
    effort_unit: Option<hebbian_contracts::EffortUnit>,
    clients: HashMap<u64, ClientSink>,
    log: VecDeque<Frame>,
    next_seq: u64,
    latest_sample: Option<Sample>,
    latest_sample_at: Option<SampleReceipt>,
    sample_waiters: Vec<SampleRequest>,
    records: HashMap<hebbian_contracts::CommandId, CommandRecord>,
    record_order: VecDeque<hebbian_contracts::CommandId>,
    pending_records: usize,
    completion_waiters:
        HashMap<hebbian_contracts::CommandId, Vec<tokio::sync::oneshot::Sender<CommandRecord>>>,
    // INVARIANT: The command that finished latest and still awaits the resting sample that
    // follows its completion, with its finish time. Commands can be logged out of
    // finish order (a release logs the motion it interrupted after its own record),
    // so the latest finish time wins, not the last record logged.
    pending_finished: Option<(hebbian_contracts::CommandId, UnixNanos)>,
    settled_last: Option<(hebbian_contracts::CommandId, UnixNanos)>,
    mode: Option<(ControlGroupMode, Option<String>)>,
    recycle_sample: Option<SyncSender<Sample>>,
    changes: Option<Arc<tokio::sync::watch::Sender<Option<ControlGroupMode>>>>,
}

impl Hub {
    fn newest_seq(&self) -> u64 {
        self.next_seq.saturating_sub(1)
    }

    fn current_view(&self) -> ControlGroupView {
        let record = |id: Option<&str>| id.and_then(|id| self.records.get(id)).cloned();
        let active_record = record(
            self.latest_sample
                .as_ref()
                .and_then(|sample| sample.active_command.as_deref()),
        );
        ControlGroupView {
            sample: self.latest_sample.clone(),
            sample_age: self.latest_sample_at.map(|at| at.monotonic.elapsed()),
            sample_received_at: self.latest_sample_at.map(|at| at.unix),
            active_record,
            last_record: record(self.settled_last.as_ref().map(|(id, _)| id.as_str())),
            has_pending_command: self.pending_records > 0,
        }
    }

    fn handle(&mut self, message: Outgoing, pending_samples: &AtomicUsize) {
        match message {
            Outgoing::Sample(sample) => self.receive_sample(sample, pending_samples),
            Outgoing::Log(event) => {
                self.log_event(event.into());
                self.announce_change();
            }
            Outgoing::EnsureRecord(record) => {
                if !self.records.contains_key(&record.command_id) {
                    self.log_event(Event::Record(record));
                    self.announce_change();
                }
            }
            Outgoing::ControllerUnavailable(reason) => self.controller_unavailable(&reason),
            Outgoing::Connected(client, sink) => {
                self.clients.insert(client, sink);
            }
            Outgoing::Disconnected(client) => {
                self.clients.remove(&client);
            }
            Outgoing::Snapshot(client) => self.send_snapshot(client),
            Outgoing::View(answer) => {
                let _ = answer.send(self.current_view());
            }
            Outgoing::ViewBlocking(answer) => {
                let _ = answer.send(self.current_view());
            }
            Outgoing::WaitForRecentReport(request) => {
                let now = Instant::now();
                if now < request.deadline {
                    // INVARIANT: The cache can retain a pose for display after feedback ends.
                    if let Some(sample) = &self.latest_sample
                        && self.latest_sample_at.is_some_and(|receipt| {
                            now.duration_since(receipt.monotonic) <= MAX_LIVE_FEEDBACK_AGE
                        })
                    {
                        let _ = request.answer.try_send(sample.clone());
                    } else {
                        self.sample_waiters.retain(|waiting| now < waiting.deadline);
                        self.sample_waiters.push(request);
                    }
                }
            }
            Outgoing::FindRecord(command_id, answer) => {
                let _ = answer.send(self.records.get(&command_id).cloned());
            }
            Outgoing::AwaitCompletion(command_id, complete) => {
                if let Some(record) = self.records.get(&command_id) {
                    if record.is_pending() {
                        self.completion_waiters
                            .entry(command_id)
                            .or_default()
                            .push(complete);
                    } else {
                        let _ = complete.send(record.clone());
                    }
                }
            }
        }
    }

    fn receive_sample(&mut self, mut sample: Sample, pending_samples: &AtomicUsize) {
        // WHY: A remote controller can supply a unit even without a server profile.
        sample.effort_unit = sample.effort_unit.or(self.effort_unit);
        let changed = self.latest_sample_at.is_none()
            || self.latest_sample.as_ref().is_none_or(|previous| {
                previous.mode != sample.mode
                    || previous.active_command != sample.active_command
                    || previous.active_trip != sample.active_trip
                    || previous.recovery_issue != sample.recovery_issue
            });
        if let Some(finished) = self.pending_finished.take()
            && self
                .settled_last
                .as_ref()
                .is_none_or(|(_, settled_at)| finished.1 >= *settled_at)
        {
            self.settled_last = Some(finished);
        }
        let frame = Frame::emitted_now(None, Event::State(sample));
        self.latest_sample_at = Some(SampleReceipt {
            monotonic: Instant::now(),
            unix: frame.emitted_unix_nano,
        });
        self.broadcast(&frame);
        if let Event::State(sample) = frame.event
            && let Some(previous) = self.latest_sample.replace(sample)
            && let Some(recycle) = &self.recycle_sample
        {
            // WHY: Keep the newest sample and recycle the previous buffers without copying either.
            let _ = recycle.try_send(previous);
        }
        if let Some(sample) = &self.latest_sample
            && !self.sample_waiters.is_empty()
        {
            let now = Instant::now();
            for request in self.sample_waiters.drain(..) {
                if now < request.deadline {
                    let _ = request.answer.try_send(sample.clone());
                }
            }
        }
        // INVARIANT: The backlog limit includes the sample being published.
        pending_samples.fetch_sub(1, Ordering::Release);
        if changed {
            self.announce_change();
        }
    }

    fn controller_unavailable(&mut self, reason: &str) {
        self.latest_sample_at = None;
        if let Some(sample) = &mut self.latest_sample {
            sample.active_command = None;
        }
        self.log_event(Event::ControllerUnavailable {
            reason: reason.to_owned(),
        });
        let now = UnixNanos::now();
        let interrupted: Vec<_> = self
            .records
            .values()
            .filter(|record| record.is_pending())
            .cloned()
            .collect();
        for mut record in interrupted {
            record.phase = hebbian_contracts::CommandPhase::OutcomeUnknown {
                finished_unix_nano: now,
                detail: Some(format!(
                    "Controller lost; command outcome and control group torque are unknown: {reason}"
                )),
            };
            self.log_event(Event::Record(record));
        }
        self.announce_change();
    }

    fn announce_change(&self) {
        if let Some(changes) = &self.changes {
            let mode = self
                .latest_sample_at
                .and(self.latest_sample.as_ref())
                .map(|sample| sample.mode);
            changes.send_replace(mode);
        }
    }

    fn log_event(&mut self, event: Event) {
        match &event {
            Event::Record(record) => {
                if !record.is_pending()
                    && let Some(waiters) = self.completion_waiters.remove(&record.command_id)
                {
                    for complete in waiters {
                        let _ = complete.send(record.clone());
                    }
                }
                if let Some(finished_unix_nano) = record.finished_unix_nano()
                    && self
                        .pending_finished
                        .as_ref()
                        .is_none_or(|(_, pending_at)| finished_unix_nano >= *pending_at)
                {
                    self.pending_finished = Some((record.command_id.clone(), finished_unix_nano));
                }
                let previous = self
                    .records
                    .insert(record.command_id.clone(), record.clone());
                let was_pending = previous.as_ref().is_some_and(CommandRecord::is_pending);
                let is_pending = record.is_pending();
                match (was_pending, is_pending) {
                    (false, true) => self.pending_records += 1,
                    (true, false) => {
                        self.pending_records = self.pending_records.saturating_sub(1);
                    }
                    (false, false) | (true, true) => {}
                }
                if previous.is_none() {
                    self.record_order.push_back(record.command_id.clone());
                }
                while self.record_order.len() > REMEMBERED_RECORDS {
                    let Some(oldest_finished) = self.record_order.iter().position(|id| {
                        self.records
                            .get(id)
                            .is_some_and(|record| !record.is_pending())
                    }) else {
                        break;
                    };
                    if let Some(id) = self.record_order.remove(oldest_finished)
                        && let Some(removed) = self.records.remove(&id)
                        && removed.is_pending()
                    {
                        self.pending_records = self.pending_records.saturating_sub(1);
                    }
                }
            }
            Event::Mode { mode, fault } => self.mode = Some((*mode, fault.clone())),
            Event::State(_)
            | Event::Snapshot { .. }
            | Event::Resync { .. }
            | Event::Rejected { .. }
            | Event::Tripped { .. }
            | Event::ControllerUnavailable { .. }
            | Event::ControllerAvailable => {}
        }
        self.next_seq = self.next_seq.max(1);
        let frame = Frame::emitted_now(Some(self.next_seq), event);
        self.next_seq += 1;
        if self.log.len() >= RETAINED_LOG_LENGTH {
            self.log.pop_front();
        }
        self.log.push_back(frame.clone());
        self.broadcast(&frame);
    }

    fn send_snapshot(&mut self, client: u64) {
        let (mode, fault) = self
            .mode
            .clone()
            .unwrap_or((ControlGroupMode::Disabled, None));
        let records = self
            .record_order
            .iter()
            .skip(self.record_order.len().saturating_sub(SNAPSHOT_RECORDS))
            .filter_map(|id| self.records.get(id).cloned())
            .collect();
        let frame = Frame::emitted_now(
            None,
            Event::Snapshot {
                seq: self.newest_seq(),
                sample: self.latest_sample.clone(),
                mode,
                fault,
                records,
                log: self.log.iter().cloned().collect(),
            },
        );
        if let Some(sink) = self.clients.get(&client)
            && sink.try_send(frame).is_err()
        {
            self.clients.remove(&client);
        }
    }

    fn broadcast(&mut self, frame: &Frame) {
        self.clients
            .retain(|_, sink| sink.try_send(frame.clone()).is_ok());
    }
}

fn stationary_sibling_joints(
    view: &ControlGroupView,
    config: &ControllerConfig,
    geometry: &crate::self_collision::CollisionParticipant,
) -> Option<Vec<f64>> {
    let FeedbackStatus::Live { sample, .. } = view.feedback_status() else {
        return None;
    };
    if !matches!(
        sample.mode,
        ControlGroupMode::Holding | ControlGroupMode::Disabled
    ) || sample.active_command.is_some()
        || view.has_pending_command
        || sample.fault.is_some()
        || sample.positions.len() != config.joint_count
        || !sample.positions.iter().all(|position| position.is_finite())
    {
        return None;
    }
    if geometry.has_gripper(sample.positions.len())
        && !sample.gripper_angle.is_some_and(f64::is_finite)
    {
        return None;
    }
    Some(geometry.joints_with_gripper(&sample.positions, sample.gripper_angle))
}

fn enqueue_with_lease<R>(
    shared: &Shared,
    authority: SubmissionAuthority<'_>,
    admission: ControlGroupAdmission,
    gates: &[ControlGroupGate],
    enqueue: impl FnOnce() -> Result<R, crate::control_group::Rejection>,
) -> Result<R, crate::control_group::Rejection> {
    shared.motion_authority.admit_generation(
        authority.reservation,
        gates,
        authority.generation,
        admission,
        enqueue,
    )?
}

#[cfg(test)]
mod tests {
    use super::*;
    use hebbian_contracts::Command;

    #[test]
    fn a_feedback_request_made_before_publication_receives_the_first_sample() {
        let config = ControllerConfig::parse(crate::config::TEST_CONFIG).unwrap();
        let (link, _link_endpoint) = Link::new(&config, Arc::new(MotionAuthority::new())).unwrap();
        let handle = link.handle();
        let (answer, received) = sync_channel(1);
        let deadline = Instant::now() + Duration::from_secs(2);
        handle
            .shared
            .outgoing
            .send(Outgoing::WaitForRecentReport(SampleRequest {
                deadline,
                answer,
            }))
            .unwrap();

        let mut first = Sample::blank();
        first.positions = vec![0.1, 0.2];
        link.publish_sample(first);

        let sample = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(sample.positions, vec![0.1, 0.2]);
        link.close();
    }

    #[test]
    fn a_feedback_request_waits_for_a_fresh_sample_when_the_cached_sample_expired() {
        let now = Instant::now();
        let mut old = Sample::blank();
        old.positions = vec![0.1, 0.2];
        let mut hub = Hub {
            latest_sample: Some(old),
            latest_sample_at: Some(SampleReceipt {
                monotonic: now.checked_sub(Duration::from_secs(2)).unwrap(),
                unix: UnixNanos(0),
            }),
            ..Hub::default()
        };
        let pending_samples = AtomicUsize::new(1);
        let (answer, received) = sync_channel(1);
        hub.handle(
            Outgoing::WaitForRecentReport(SampleRequest {
                deadline: now + Duration::from_secs(2),
                answer,
            }),
            &pending_samples,
        );
        assert!(matches!(
            received.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));

        let mut fresh = Sample::blank();
        fresh.positions = vec![0.3, 0.4];
        hub.handle(Outgoing::Sample(fresh), &pending_samples);
        assert_eq!(received.try_recv().unwrap().positions, vec![0.3, 0.4]);
    }

    #[test]
    fn disable_sends_a_new_fence_even_without_a_reserved_run() {
        use crate::control_group_requests::{ControlGroupRequest, SingleControlGroupRequest};

        let config = ControllerConfig::parse(crate::config::TEST_CONFIG).unwrap();
        let (link, endpoint) = Link::new(&config, Arc::new(MotionAuthority::new())).unwrap();
        let handle = link.handle();
        let prior = handle.submission_generation();
        let authority = SubmissionAuthority {
            reservation: None,
            generation: std::slice::from_ref(&prior),
        };
        let prior_token = handle.fencing_token(std::slice::from_ref(&prior)).unwrap();
        let refusal = handle
            .submit_command_async(Command::Disable, authority, None, Some(1))
            .unwrap_err();
        assert_eq!(
            refusal.reason,
            hebbian_contracts::RejectionReason::StaleRevision
        );
        let _reply = handle
            .submit_command_async(Command::Disable, authority, None, Some(0))
            .unwrap();
        let Some(ControlGroupRequest::Single(SingleControlGroupRequest::Submit {
            command,
            fencing_token,
            ..
        })) = endpoint.inbox.next()
        else {
            panic!("Expected an admitted disable");
        };
        assert!(matches!(*command, Command::Disable));
        assert!(fencing_token > prior_token);
        let current = handle.submission_generation();
        assert_eq!(handle.fencing_token(&[current]), Some(fencing_token));
        link.close();
    }

    #[test]
    fn a_stop_ends_work_planned_before_or_after_an_earlier_stop() {
        let config = ControllerConfig::parse(crate::config::TEST_CONFIG).unwrap();
        let (link, _link_endpoint) = Link::new(&config, Arc::new(MotionAuthority::new())).unwrap();
        let handle = link.handle();
        let requested = handle.submission_generation();
        let _stopping = handle.interrupt_async(None).unwrap();
        assert!(handle.stop_and_continue(&requested, None).is_err());

        let (continued, _stopping) = handle
            .stop_and_continue(&handle.submission_generation(), None)
            .unwrap();
        let _stopping = handle.interrupt_async(None).unwrap();
        assert!(
            handle
                .submit_command_async(
                    Command::Enable,
                    SubmissionAuthority {
                        reservation: None,
                        generation: &[continued],
                    },
                    None,
                    None,
                )
                .is_err()
        );
        link.close();
    }

    #[test]
    fn cleanup_for_an_old_execution_leaves_the_next_command_admissible() {
        let config = ControllerConfig::parse(crate::config::TEST_CONFIG).unwrap();
        let (link, _link_endpoint) = Link::new(&config, Arc::new(MotionAuthority::new())).unwrap();
        let handle = link.handle();
        let previous_execution = handle.submission_generation();
        let _stop = handle.interrupt_async(None).unwrap();
        let current_execution = handle.submission_generation();

        assert!(handle.stop_run(&previous_execution).is_none());

        assert!(
            handle
                .submit_command_async(
                    Command::Enable,
                    SubmissionAuthority {
                        reservation: None,
                        generation: &[current_execution],
                    },
                    None,
                    None,
                )
                .is_ok()
        );
        link.close();
    }

    #[test]
    fn stationary_sibling_joints_checks_freshness_mode_pending_and_jaw() {
        let urdf = r#"<robot name="test_jaw">
            <link name="base"/><link name="arm"/>
            <link name="tip"><collision><origin xyz="0.3 0 0"/><geometry><box size="0.08 0.08 0.08"/></geometry></collision></link>
            <link name="jaw"><collision><origin xyz="0.16 0 0"/><geometry><box size="0.06 0.06 0.06"/></geometry></collision></link>
            <joint name="a" type="revolute"><parent link="base"/><child link="arm"/><axis xyz="0 0 1"/><limit lower="-2" upper="2" effort="10" velocity="3"/></joint>
            <joint name="b" type="revolute"><parent link="arm"/><child link="tip"/><axis xyz="0 0 1"/><limit lower="-2" upper="2" effort="10" velocity="3"/></joint>
            <joint name="jaw_joint" type="revolute"><parent link="tip"/><child link="jaw"/><origin xyz="0.3 0 0"/><axis xyz="0 0 1"/><limit lower="-1.6" upper="1.6" effort="10" velocity="3"/></joint>
        </robot>"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jaw.urdf");
        std::fs::write(&path, urdf).unwrap();
        let robot = Arc::new(
            crate::robot::Robot::load(&path, &["a".into(), "b".into(), "jaw_joint".into()])
                .unwrap(),
        );
        let guard =
            Arc::new(crate::self_collision::SelfCollisionGuard::new(robot, 0.003, &[]).unwrap());
        let geometry = crate::self_collision::CollisionParticipant {
            guard,
            base: nalgebra::Isometry3::identity(),
            gripper_angle: None,
        };
        let config = ControllerConfig::parse(crate::config::TEST_CONFIG).unwrap();
        let check = |mode, age, active_command: Option<&str>, has_pending_command, gripper| {
            let mut sample = Sample::blank();
            sample.mode = mode;
            sample.positions = vec![0.1, 0.2];
            sample.active_command = active_command.map(str::to_owned);
            sample.gripper_angle = gripper;
            let view = ControlGroupView {
                sample: Some(sample),
                sample_age: Some(age),
                sample_received_at: Some(UnixNanos(1)),
                active_record: None,
                last_record: None,
                has_pending_command,
            };
            stationary_sibling_joints(&view, &config, &geometry)
        };
        let fresh = Duration::from_millis(50);
        let stale = MAX_LIVE_FEEDBACK_AGE + Duration::from_millis(1);
        for mode in [ControlGroupMode::Holding, ControlGroupMode::Disabled] {
            assert_eq!(
                check(mode, fresh, None, false, Some(0.4)),
                Some(vec![0.1, 0.2, 0.4])
            );
        }
        for (mode, age, active, pending, jaw) in [
            (ControlGroupMode::Holding, stale, None, false, Some(0.4)),
            (ControlGroupMode::Moving, fresh, None, false, Some(0.4)),
            (
                ControlGroupMode::Holding,
                fresh,
                Some("cmd-1"),
                false,
                Some(0.4),
            ),
            (ControlGroupMode::Holding, fresh, None, true, Some(0.4)),
            (ControlGroupMode::Holding, fresh, None, false, None),
        ] {
            assert!(check(mode, age, active, pending, jaw).is_none());
        }
    }

    #[test]
    fn hub_tracks_pending_records_in_constant_time_across_updates_outages_and_eviction() {
        let mut hub = Hub::default();
        let pending_record = |id: &str| {
            CommandRecord::new(
                id.into(),
                "cmd",
                UnixNanos(1),
                hebbian_contracts::RecordedCommand::Control {
                    action: hebbian_contracts::ControlAction::Enable,
                },
            )
        };
        let finished_record = |id: &str| {
            let mut record = pending_record(id);
            record.phase = hebbian_contracts::CommandPhase::Finished {
                completion: hebbian_contracts::CommandCompletion {
                    finished_unix_nano: UnixNanos(2),
                    outcome: hebbian_contracts::KnownCommandOutcome::Completed,
                    detail: None,
                    gripper: None,
                },
                achieved: None,
            };
            record
        };
        assert!(!hub.current_view().has_pending_command);
        hub.log_event(Event::Record(pending_record("first")));
        hub.log_event(Event::Record(pending_record("first")));
        assert_eq!(hub.pending_records, 1);
        assert!(hub.current_view().has_pending_command);

        hub.log_event(Event::Record(pending_record("second")));
        assert_eq!(hub.pending_records, 2);
        hub.log_event(Event::Record(finished_record("first")));
        assert_eq!(hub.pending_records, 1);
        assert!(hub.current_view().has_pending_command);

        hub.controller_unavailable("link lost");
        assert_eq!(hub.pending_records, 0);
        assert!(!hub.current_view().has_pending_command);

        hub.log_event(Event::Record(pending_record("active")));
        for index in 0..=REMEMBERED_RECORDS {
            hub.log_event(Event::Record(finished_record(&format!("done-{index}"))));
        }
        assert_eq!(hub.records.len(), REMEMBERED_RECORDS);
        assert_eq!(hub.pending_records, 1);
        assert!(hub.current_view().has_pending_command);
        hub.log_event(Event::Record(finished_record("active")));
        assert_eq!(hub.pending_records, 0);
        assert!(!hub.current_view().has_pending_command);
    }
}
