use crate::kinematics::UNIT_QUATERNION_TOLERANCE;
use nalgebra::{DMatrix, DVector, Isometry3, Quaternion, UnitQuaternion, Vector3};

use crate::joint_limits::{JointRecoveryLimits, RecoveryRefusal};
use crate::kinematics::SerialChain;
use hebbian_contracts::{IkFailure, IkPose, IkResult, OrientationGoal};

pub const POSITION_TOLERANCE_METERS: f64 = 0.0005;
pub const ORIENTATION_TOLERANCE_RADIANS: f64 = 0.005;

const MAXIMUM_ITERATIONS: usize = 300;
const RESTARTS: usize = 24;
const RESTART_SEQUENCE_SEED: u64 = 0x5EED_1DE0_0000_0001;
const MAXIMUM_STEP_RADIANS: f64 = 0.3;
const POSTURE_WEIGHT: f64 = 1e-8;
// WHY: Free-orientation weighting breaks ties without sacrificing positional accuracy.
const FREE_ORIENTATION_WEIGHT: f64 = 0.01;
const INITIAL_DAMPING: f64 = 1e-3;
const MINIMUM_DAMPING: f64 = 1e-9;
const DAMPING_GROWTH: f64 = 4.0;
const DAMPING_DECAY: f64 = 3.0;
const TRIALS_PER_ITERATION: usize = 12;
const LIMIT_EPSILON: f64 = 1e-9;
const AT_LIMIT_RADIANS: f64 = 1e-6;
const PROGRESS_FLOOR: f64 = 1e-16;

#[derive(Debug, Clone, PartialEq)]
pub enum IkRefusal {
    WrongJointCount {
        expected: usize,
        got: usize,
    },
    NotFinite,
    SeedOutsideLimits {
        joint: usize,
        value: f64,
        lower: f64,
        upper: f64,
        tolerance: f64,
    },
    NotAUnitQuaternion,
}

impl std::fmt::Display for IkRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WrongJointCount { expected, got } => {
                write!(formatter, "Expected {expected} joints, got {got}")
            }
            Self::NotFinite => write!(formatter, "Positions and joints must be finite"),
            Self::SeedOutsideLimits {
                joint,
                value,
                lower,
                upper,
                tolerance,
            } => write!(
                formatter,
                "Seed joint {joint} is at {value:.4} rad; its limits are {lower:.4} to \
                 {upper:.4} rad (starting-pose tolerance {tolerance:.4} rad)"
            ),
            Self::NotAUnitQuaternion => write!(formatter, "The quaternion must be normalized"),
        }
    }
}

impl std::error::Error for IkRefusal {}

#[derive(Debug, Clone)]
pub struct IkSolver {
    chain: SerialChain,
    limits: JointRecoveryLimits,
}

struct Goal {
    position: Vector3<f64>,
    reference_rotation: UnitQuaternion<f64>,
    orientation: OrientationObjective,
    position_tolerance: f64,
}

enum OrientationObjective {
    Required { tolerance_radians: f64 },
    PreferHeld,
    PositionOnly,
}

impl OrientationObjective {
    fn weight(&self) -> f64 {
        match self {
            Self::Required { .. } => 1.0,
            Self::PreferHeld => FREE_ORIENTATION_WEIGHT,
            Self::PositionOnly => 0.0,
        }
    }

    fn accepts(&self, orientation_error_radians: f64) -> bool {
        match self {
            Self::Required { tolerance_radians } => orientation_error_radians < *tolerance_radians,
            Self::PreferHeld | Self::PositionOnly => true,
        }
    }
}

struct Visit {
    joints: DVector<f64>,
    tool: Isometry3<f64>,
    position_error: f64,
    orientation_error: f64,
}

enum Attempt {
    Reached(Visit),
    Fell { reason: IkFailure, best: Visit },
}

impl IkSolver {
    pub fn new(
        chain: SerialChain,
        lower: &[f64],
        upper: &[f64],
        seed_tolerance_radians: f64,
    ) -> anyhow::Result<Self> {
        let count = chain.joint_count();
        anyhow::ensure!(
            lower.len() == count && upper.len() == count,
            "The chain has {count} joints but {} lower and {} upper limits",
            lower.len(),
            upper.len()
        );
        let limits = JointRecoveryLimits::new(lower, upper, seed_tolerance_radians)?;
        Ok(Self { chain, limits })
    }

    #[must_use]
    pub fn chain(&self) -> &SerialChain {
        &self.chain
    }

    #[must_use]
    pub fn tool_pose(&self, joints: &[f64]) -> Isometry3<f64> {
        self.chain.tool_pose(joints)
    }

    #[must_use]
    pub fn tool_pose_and_model_points(&self, joints: &[f64]) -> (Isometry3<f64>, Vec<[f64; 3]>) {
        self.chain.tool_pose_and_model_points(joints)
    }

    pub fn solve(
        &self,
        position: [f64; 3],
        orientation: OrientationGoal,
        seed: &[f64],
    ) -> Result<IkResult, IkRefusal> {
        let seed = self.checked_seed(seed)?;
        if !position.iter().all(|value| value.is_finite()) {
            return Err(IkRefusal::NotFinite);
        }
        let position = Vector3::from(position);
        let (reference_rotation, orientation) = match orientation {
            OrientationGoal::Required { quaternion } => (
                required_rotation(quaternion)?,
                OrientationObjective::Required {
                    tolerance_radians: ORIENTATION_TOLERANCE_RADIANS,
                },
            ),
            OrientationGoal::Free => (
                self.chain.tool_pose(seed.as_slice()).rotation,
                OrientationObjective::PreferHeld,
            ),
        };
        let primary_goal = Goal {
            position,
            reference_rotation,
            orientation,
            position_tolerance: POSITION_TOLERANCE_METERS,
        };
        // WHY: With the orientation free, the held orientation is a preference that can
        // trap the search in a pose that is far from the target; if every start
        // falls short with it, the same starts run once more with no preference. The
        // reference rotation still defines the orientation error reported with the pose.
        let fallback_goal = matches!(primary_goal.orientation, OrientationObjective::PreferHeld)
            .then_some(Goal {
                orientation: OrientationObjective::PositionOnly,
                ..primary_goal
            });
        // CONSTRAINT: Beyond the arm's reach no start can succeed: the seed's and the middle's
        // searches stretch the arm toward the target, which is the closest pose.
        let out_of_reach = self
            .chain
            .out_of_reach(&position, POSITION_TOLERANCE_METERS);
        let (mut best_reason, mut best_visit) =
            match self.attempt(&primary_goal, seed.clone(), &seed) {
                Attempt::Reached(visit) => return Ok(IkResult::Solved(Self::pose(&visit))),
                Attempt::Fell { reason, best } => (reason, best),
            };
        let alternate_count = if out_of_reach { 1 } else { RESTARTS + 1 };
        let alternate_starts = || self.alternate_starts().take(alternate_count);
        let primary_attempts = alternate_starts().map(|start| (&primary_goal, start));
        let fallback_attempts = fallback_goal.iter().flat_map(|goal| {
            std::iter::once(seed.clone())
                .chain(alternate_starts())
                .map(move |start| (goal, start))
        });
        for (goal, start) in primary_attempts.chain(fallback_attempts) {
            let (reason, visit) = match self.attempt(goal, start, &seed) {
                Attempt::Reached(visit) => return Ok(IkResult::Solved(Self::pose(&visit))),
                Attempt::Fell { reason, best } => (reason, best),
            };
            if closer(&primary_goal, &visit, &best_visit) {
                best_reason = reason;
                best_visit = visit;
            }
        }
        Ok(IkResult::Failed {
            reason: if out_of_reach {
                IkFailure::OutOfReach
            } else {
                best_reason
            },
            best: Self::pose(&best_visit),
        })
    }

    pub fn refine_pose(
        &self,
        position: [f64; 3],
        quaternion: [f64; 4],
        seed: &[f64],
    ) -> Result<Option<IkPose>, IkRefusal> {
        let seed = self.checked_seed(seed)?;
        if !position.iter().all(|value| value.is_finite()) {
            return Err(IkRefusal::NotFinite);
        }
        let goal = Goal {
            position: Vector3::from(position),
            reference_rotation: required_rotation(quaternion)?,
            orientation: OrientationObjective::Required {
                tolerance_radians: ORIENTATION_TOLERANCE_RADIANS / 1000.0,
            },
            position_tolerance: POSITION_TOLERANCE_METERS / 1000.0,
        };
        Ok(match self.attempt(&goal, seed.clone(), &seed) {
            Attempt::Reached(visit) => Some(Self::pose(&visit)),
            Attempt::Fell { .. } => None,
        })
    }

    // WHY: Start from the midpoint before sampling alternate elbow/wrist branches.
    // Deterministic restarts make failures reproducible.
    fn alternate_starts(&self) -> impl Iterator<Item = DVector<f64>> + '_ {
        let middle = DVector::from_iterator(
            self.limits.lower().len(),
            self.limits
                .lower()
                .iter()
                .zip(self.limits.upper())
                .map(|(lower, upper)| (lower + upper) / 2.0),
        );
        let mut state = RESTART_SEQUENCE_SEED;
        let spread = (0..RESTARTS).map(move |_| {
            DVector::from_fn(self.limits.lower().len(), |joint, _| {
                let fraction = next_fraction(&mut state);
                self.limits.lower()[joint]
                    + (self.limits.upper()[joint] - self.limits.lower()[joint]) * fraction
            })
        });
        std::iter::once(middle).chain(spread)
    }

    fn checked_seed(&self, seed: &[f64]) -> Result<DVector<f64>, IkRefusal> {
        self.limits
            .clamp(seed)
            .map(DVector::from_vec)
            .map_err(|refusal| match refusal {
                RecoveryRefusal::WrongJointCount { expected, got } => {
                    IkRefusal::WrongJointCount { expected, got }
                }
                RecoveryRefusal::NotFinite { .. } => IkRefusal::NotFinite,
                RecoveryRefusal::OutsideRecovery { joint, value } => IkRefusal::SeedOutsideLimits {
                    joint,
                    value,
                    lower: self.limits.lower()[joint],
                    upper: self.limits.upper()[joint],
                    tolerance: self.limits.tolerance(),
                },
            })
    }

    fn pose(visit: &Visit) -> IkPose {
        let position = visit.tool.translation.vector;
        let rotation = visit.tool.rotation;
        IkPose {
            joints: visit.joints.iter().copied().collect(),
            tool_position: [position.x, position.y, position.z],
            tool_quaternion: [rotation.i, rotation.j, rotation.k, rotation.w],
            position_error_meters: visit.position_error,
            orientation_error_radians: visit.orientation_error,
        }
    }

    fn visit(&self, goal: &Goal, joints: DVector<f64>) -> Visit {
        let tool = self.chain.tool_pose(joints.as_slice());
        let (position, rotation) = residual(goal, &tool);
        Visit {
            joints,
            tool,
            position_error: position.norm(),
            orientation_error: rotation.norm(),
        }
    }

    fn cost(goal: &Goal, visit: &Visit, seed: &DVector<f64>) -> f64 {
        f64::midpoint(
            squared_task_error(goal, visit),
            POSTURE_WEIGHT * (&visit.joints - seed).norm_squared(),
        )
    }

    fn reached(goal: &Goal, visit: &Visit) -> bool {
        visit.position_error < goal.position_tolerance
            && goal.orientation.accepts(visit.orientation_error)
    }

    fn attempt(&self, goal: &Goal, start: DVector<f64>, seed: &DVector<f64>) -> Attempt {
        let mut current = self.visit(goal, start);
        let mut best = Visit {
            joints: current.joints.clone(),
            tool: current.tool,
            position_error: current.position_error,
            orientation_error: current.orientation_error,
        };
        let mut damping = INITIAL_DAMPING;
        let orientation_weight = goal.orientation.weight();
        for _ in 0..MAXIMUM_ITERATIONS {
            if Self::reached(goal, &current) {
                return Attempt::Reached(current);
            }
            if closer(goal, &current, &best) {
                best = Visit {
                    joints: current.joints.clone(),
                    tool: current.tool,
                    position_error: current.position_error,
                    orientation_error: current.orientation_error,
                };
            }
            let frames = self.chain.frames(current.joints.as_slice());
            let (position_residual, rotation_residual) = residual(goal, &frames.tool);
            let mut jacobian = self.chain.jacobian(&frames);
            for column in 0..jacobian.ncols() {
                for row in 3..6 {
                    jacobian[(row, column)] *= orientation_weight;
                }
            }
            let mut error = DVector::zeros(6);
            error.fixed_rows_mut::<3>(0).copy_from(&position_residual);
            error
                .fixed_rows_mut::<3>(3)
                .copy_from(&(rotation_residual * orientation_weight));
            let count = jacobian.ncols();
            let hessian =
                jacobian.tr_mul(&jacobian) + DMatrix::identity(count, count) * POSTURE_WEIGHT;
            let gradient = jacobian.tr_mul(&error) - (&current.joints - seed) * POSTURE_WEIGHT;
            let cost = Self::cost(goal, &current, seed);

            let mut improved = None;
            for _ in 0..TRIALS_PER_ITERATION {
                let step = self.bounded_step(&hessian, &gradient, damping, &current.joints);
                let trial = self.visit(goal, self.trial(&current.joints, &step));
                if Self::cost(goal, &trial, seed) < cost - PROGRESS_FLOOR {
                    improved = Some(trial);
                    damping = (damping / DAMPING_DECAY).max(MINIMUM_DAMPING);
                    break;
                }
                damping *= DAMPING_GROWTH;
            }
            if let Some(next) = improved {
                current = next;
            } else {
                let at_limit = (0..count).any(|joint| {
                    best.joints[joint] - self.limits.lower()[joint] < AT_LIMIT_RADIANS
                        || self.limits.upper()[joint] - best.joints[joint] < AT_LIMIT_RADIANS
                });
                let reason = if at_limit {
                    IkFailure::AtJointLimit
                } else {
                    IkFailure::Stalled
                };
                return Attempt::Fell { reason, best };
            }
        }
        if Self::reached(goal, &current) {
            return Attempt::Reached(current);
        }
        if closer(goal, &current, &best) {
            best = current;
        }
        Attempt::Fell {
            reason: IkFailure::IterationLimit,
            best,
        }
    }

    // INVARIANT: Active-set steps pin outward-moving joints at their limits, then solve the remaining
    // joints together; no post-solve clamping can distort the task step.
    fn trial(&self, joints: &DVector<f64>, step: &DVector<f64>) -> DVector<f64> {
        // CONSTRAINT: A step pinned to a limit is `limit - joint`, and adding it back can
        // round a unit past the limit; the clamp lands it on the limit.
        let mut trial = joints + step;
        for joint in 0..trial.len() {
            trial[joint] =
                trial[joint].clamp(self.limits.lower()[joint], self.limits.upper()[joint]);
        }
        trial
    }

    fn bounded_step(
        &self,
        hessian: &DMatrix<f64>,
        gradient: &DVector<f64>,
        damping: f64,
        joints: &DVector<f64>,
    ) -> DVector<f64> {
        let count = joints.len();
        let mut pinned: Vec<Option<f64>> = (0..count)
            .map(|joint| {
                let at_lower = joints[joint] - self.limits.lower()[joint] <= LIMIT_EPSILON;
                let at_upper = self.limits.upper()[joint] - joints[joint] <= LIMIT_EPSILON;
                ((at_lower && gradient[joint] < 0.0) || (at_upper && gradient[joint] > 0.0))
                    .then_some(0.0)
            })
            .collect();
        let mut step = DVector::zeros(count);
        for _ in 0..=count {
            step = solve_free(hessian, gradient, damping, &pinned);
            let mut violated = false;
            for joint in 0..count {
                if pinned[joint].is_some() {
                    continue;
                }
                let target = joints[joint] + step[joint];
                if target < self.limits.lower()[joint] {
                    pinned[joint] = Some(self.limits.lower()[joint] - joints[joint]);
                    violated = true;
                } else if target > self.limits.upper()[joint] {
                    pinned[joint] = Some(self.limits.upper()[joint] - joints[joint]);
                    violated = true;
                }
            }
            if !violated {
                break;
            }
        }
        let largest = step.amax();
        if largest > MAXIMUM_STEP_RADIANS {
            step *= MAXIMUM_STEP_RADIANS / largest;
        }
        step
    }
}

#[expect(
    clippy::expect_used,
    reason = "Shifting a u64 by 40 leaves at most 24 bits, which fit in u32."
)]
fn next_fraction(state: &mut u64) -> f64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut mixed = *state;
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    mixed ^= mixed >> 31;
    f64::from(u32::try_from(mixed >> 40).expect("24-bit value fits in u32"))
        / f64::from(1_u32 << 24)
}

fn squared_task_error(goal: &Goal, visit: &Visit) -> f64 {
    visit.position_error.powi(2) + (goal.orientation.weight() * visit.orientation_error).powi(2)
}

// WHY: Report the best task error, excluding the seed penalty, so regularization cannot
// make a less accurate pose look like the best achievable target.
fn closer(goal: &Goal, visit: &Visit, held: &Visit) -> bool {
    squared_task_error(goal, visit).sqrt() < squared_task_error(goal, held).sqrt()
}

fn residual(goal: &Goal, tool: &Isometry3<f64>) -> (Vector3<f64>, Vector3<f64>) {
    (
        goal.position - tool.translation.vector,
        (goal.reference_rotation * tool.rotation.inverse()).scaled_axis(),
    )
}

fn required_rotation(quaternion: [f64; 4]) -> Result<UnitQuaternion<f64>, IkRefusal> {
    if !quaternion.iter().all(|value| value.is_finite()) {
        return Err(IkRefusal::NotFinite);
    }
    let norm = quaternion
        .iter()
        .map(|value| value * value)
        .sum::<f64>()
        .sqrt();
    if (norm - 1.0).abs() > UNIT_QUATERNION_TOLERANCE {
        return Err(IkRefusal::NotAUnitQuaternion);
    }
    let [x, y, z, w] = quaternion;
    Ok(UnitQuaternion::from_quaternion(Quaternion::new(w, x, y, z)))
}

// CONSTRAINT: A singular reduced system leaves its free joints still rather than emitting an
// undefined step.
fn solve_free(
    hessian: &DMatrix<f64>,
    gradient: &DVector<f64>,
    damping: f64,
    pinned: &[Option<f64>],
) -> DVector<f64> {
    let count = pinned.len();
    let free: Vec<usize> = (0..count)
        .filter(|joint| pinned[*joint].is_none())
        .collect();
    let mut step = DVector::from_fn(count, |joint, _| pinned[joint].unwrap_or(0.0));
    if free.is_empty() {
        return step;
    }
    let size = free.len();
    let matrix = DMatrix::from_fn(size, size, |row, column| {
        hessian[(free[row], free[column])] + if row == column { damping } else { 0.0 }
    });
    let right = DVector::from_fn(size, |row, _| {
        let joint = free[row];
        let pulled: f64 = (0..count)
            .filter_map(|other| pinned[other].map(|change| hessian[(joint, other)] * change))
            .sum();
        gradient[joint] - pulled
    });
    if let Some(factor) = matrix.cholesky() {
        let solution = factor.solve(&right);
        for (row, joint) in free.iter().enumerate() {
            step[*joint] = solution[row];
        }
    }
    step
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinematics::ChainJoint;
    use approx::assert_abs_diff_eq;
    use nalgebra::Unit;

    struct Sequence(u64);

    impl Sequence {
        fn next(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            f64::from(u32::try_from(self.0 >> 40).expect("24-bit value fits in u32"))
                / f64::from(1_u32 << 24)
        }

        fn between(&mut self, lower: f64, upper: f64) -> f64 {
            lower + (upper - lower) * self.next()
        }
    }

    fn translate(x: f64, y: f64, z: f64) -> Isometry3<f64> {
        Isometry3::translation(x, y, z)
    }

    fn joint(before: Isometry3<f64>, axis: [f64; 3]) -> ChainJoint {
        ChainJoint {
            before,
            axis: Unit::new_normalize(Vector3::from(axis)),
        }
    }

    fn planar_chain() -> IkSolver {
        let joints = (0..7)
            .map(|_| joint(translate(1.0, 0.0, 0.0), [0.0, 0.0, 1.0]))
            .collect();
        IkSolver::new(
            SerialChain::new(joints, Isometry3::identity()),
            &[-1.0; 7],
            &[1.0; 7],
            0.01,
        )
        .unwrap()
    }

    fn so101_like() -> IkSolver {
        let joints = vec![
            joint(translate(0.0, 0.0, 0.1), [0.0, 0.0, 1.0]),
            joint(translate(0.03, 0.0, 0.06), [0.0, 1.0, 0.0]),
            joint(translate(0.115, 0.0, 0.03), [0.0, 1.0, 0.0]),
            joint(translate(0.135, 0.0, 0.0), [0.0, 1.0, 0.0]),
            joint(translate(0.06, 0.0, 0.0), [1.0, 0.0, 0.0]),
        ];
        IkSolver::new(
            SerialChain::new(joints, translate(0.1, 0.0, 0.0)),
            &[-1.9, -1.75, -1.7, -1.65, -2.75],
            &[1.9, 1.75, 1.55, 1.65, 2.85],
            0.01,
        )
        .unwrap()
    }

    fn solved(result: Result<IkResult, IkRefusal>) -> IkPose {
        match result.unwrap() {
            IkResult::Solved(pose) => pose,
            IkResult::Failed { reason, best } => {
                panic!("not solved ({reason:?}): {best:?}")
            }
        }
    }

    fn required(solver: &IkSolver, joints: &[f64]) -> ([f64; 3], OrientationGoal) {
        let tool = solver.chain.tool_pose(joints);
        let rotation = tool.rotation;
        (
            [
                tool.translation.vector.x,
                tool.translation.vector.y,
                tool.translation.vector.z,
            ],
            OrientationGoal::Required {
                quaternion: [rotation.i, rotation.j, rotation.k, rotation.w],
            },
        )
    }

    #[test]
    fn the_analytic_planar_pose_is_reached_within_half_a_millimetre() {
        let solver = planar_chain();
        let angle = 0.05_f64;
        let target = [1.0 + 6.0 * angle.cos(), 6.0 * angle.sin(), 0.0];
        let quaternion = [0.0, 0.0, (angle / 2.0).sin(), (angle / 2.0).cos()];
        let pose =
            solved(solver.solve(target, OrientationGoal::Required { quaternion }, &[0.0; 7]));
        assert!(pose.position_error_meters < POSITION_TOLERANCE_METERS);
        assert!(pose.orientation_error_radians < ORIENTATION_TOLERANCE_RADIANS);
        assert!(pose.joints.iter().all(|angle| (-1.0..=1.0).contains(angle)));
    }

    #[test]
    fn a_placed_arm_solves_poses_in_the_world_frame_it_is_placed_in() {
        let base = Isometry3::from_parts(
            nalgebra::Translation3::new(0.4, -0.2, 0.05),
            UnitQuaternion::from_euler_angles(0.0, 0.0, 0.7),
        );
        let unplaced = so101_like();
        let placed = IkSolver {
            chain: unplaced.chain.clone().placed_at(base),
            ..unplaced.clone()
        };
        let goal = [0.3, -0.4, 0.6, 0.2, 0.5];
        let world_tool = base * unplaced.chain.tool_pose(&goal);
        let rotation = world_tool.rotation;
        let pose = solved(placed.solve(
            world_tool.translation.vector.into(),
            OrientationGoal::Required {
                quaternion: [rotation.i, rotation.j, rotation.k, rotation.w],
            },
            &[0.0; 5],
        ));
        let reached = base * unplaced.chain.tool_pose(&pose.joints);
        assert!(
            (reached.translation.vector - world_tool.translation.vector).norm()
                < POSITION_TOLERANCE_METERS
        );
    }

    #[test]
    fn a_swing_across_the_whole_roll_range_converges() {
        let solver = so101_like();
        let start = [0.0, -0.5, 0.5, 0.0, -2.65];
        let goal = [0.0, -0.5, 0.5, 0.0, 2.75];
        let (position, orientation) = required(&solver, &goal);
        let pose = solved(solver.solve(position, orientation, &start));
        assert!(pose.position_error_meters < POSITION_TOLERANCE_METERS);
        assert!(pose.orientation_error_radians < ORIENTATION_TOLERANCE_RADIANS);
    }

    #[test]
    fn the_planar_chain_swings_across_its_whole_range_too() {
        let solver = planar_chain();
        let mut start = [0.0; 7];
        start[3] = -0.9;
        let mut goal = [0.0; 7];
        goal[3] = 0.9;
        let (position, orientation) = required(&solver, &goal);
        let pose = solved(solver.solve(position, orientation, &start));
        assert!(pose.position_error_meters < POSITION_TOLERANCE_METERS);
    }

    #[test]
    fn nearby_targets_are_reached_from_the_seed_without_leaving_it_far_behind() {
        let solver = so101_like();
        let mut numbers = Sequence(7);
        let mut solved_count = 0;
        for _ in 0..300 {
            let goal: Vec<f64> = (0..5)
                .map(|joint| {
                    numbers.between(
                        solver.limits.lower()[joint] + 0.1,
                        solver.limits.upper()[joint] - 0.1,
                    )
                })
                .collect();
            let seed: Vec<f64> = goal
                .iter()
                .enumerate()
                .map(|(joint, value)| {
                    (value + numbers.between(-0.5, 0.5))
                        .clamp(solver.limits.lower()[joint], solver.limits.upper()[joint])
                })
                .collect();
            let (position, orientation) = required(&solver, &goal);
            if let IkResult::Solved(pose) = solver.solve(position, orientation, &seed).unwrap() {
                solved_count += 1;
                assert!(pose.position_error_meters < POSITION_TOLERANCE_METERS);
                for ((found, asked), start) in pose.joints.iter().zip(&goal).zip(&seed) {
                    assert!(
                        (found - start).abs() <= 1.0 || (found - asked).abs() <= 1.0,
                        "a solution left the seed behind: {found} from {start}, goal {asked}"
                    );
                }
            }
        }
        assert!(solved_count >= 290, "only {solved_count} of 300 solved");
    }

    #[test]
    fn every_returned_joint_is_inside_its_limits() {
        let solver = so101_like();
        let mut numbers = Sequence(11);
        for _ in 0..200 {
            let target = [
                numbers.between(-0.4, 0.4),
                numbers.between(-0.4, 0.4),
                numbers.between(-0.1, 0.45),
            ];
            let result = solver
                .solve(target, OrientationGoal::Free, &[0.0, -0.5, 0.5, 0.0, 0.0])
                .unwrap();
            let pose = match result {
                IkResult::Solved(pose) | IkResult::Failed { best: pose, .. } => pose,
            };
            for (joint, value) in pose.joints.iter().enumerate() {
                assert!(
                    *value >= solver.limits.lower()[joint]
                        && *value <= solver.limits.upper()[joint]
                );
            }
        }
    }

    #[test]
    fn a_step_pinned_to_a_limit_lands_on_it_and_not_past_it() {
        // CONSTRAINT: A step pinned to a limit is `limit - joint`, and `joint + (limit - joint)`
        // can round one unit past `limit`: here to 0.20326983630657217, from a
        // case where the solver handed the planner a joint past its limit.
        let upper = 0.203_269_836_306_572_14;
        let joint_value = -0.083_387_674_458_780_12;
        assert!(joint_value + (upper - joint_value) > upper);
        let joints = vec![joint(Isometry3::identity(), [0.0, 0.0, 1.0])];
        let solver = IkSolver::new(
            SerialChain::new(joints, Isometry3::identity()),
            &[-1.0],
            &[upper],
            0.0,
        )
        .unwrap();
        // WHY: A pull far past the limit, so the step is pinned to it.
        let hessian = DMatrix::from_element(1, 1, 1.0);
        let gradient = DVector::from_element(1, 10.0);
        let current = DVector::from_element(1, joint_value);
        let step = solver.bounded_step(&hessian, &gradient, 0.0, &current);
        assert_eq!(solver.trial(&current, &step)[0], upper);
    }

    #[test]
    fn a_pose_past_a_limit_fails_instead_of_being_squeezed_in() {
        let joints = vec![joint(Isometry3::identity(), [0.0, 0.0, 1.0])];
        let solver = IkSolver::new(
            SerialChain::new(joints, Isometry3::identity()),
            &[-1.0],
            &[1.0],
            0.01,
        )
        .unwrap();
        let angle = 1.05_f64;
        let orientation = OrientationGoal::Required {
            quaternion: [0.0, 0.0, (angle / 2.0).sin(), (angle / 2.0).cos()],
        };
        match solver.solve([0.0, 0.0, 0.0], orientation, &[0.0]).unwrap() {
            IkResult::Failed { reason, best } => {
                assert_eq!(reason, IkFailure::AtJointLimit);
                assert_abs_diff_eq!(best.joints[0], 1.0, epsilon = 1e-6);
                assert!(best.orientation_error_radians > ORIENTATION_TOLERANCE_RADIANS);
            }
            IkResult::Solved(pose) => panic!("solved outside the limit: {pose:?}"),
        }
    }

    #[test]
    fn a_joint_at_its_limit_does_not_stall_the_others() {
        // WHY: Reaching a point the planar chain can only get to by bending the other
        // joints further, with the first joint held at its limit by the seed.
        let solver = planar_chain();
        let seed = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let goal = [1.0, -0.4, 0.3, -0.2, 0.1, 0.0, 0.0];
        let (position, orientation) = required(&solver, &goal);
        let pose = solved(solver.solve(position, orientation, &seed));
        assert!(pose.position_error_meters < POSITION_TOLERANCE_METERS);
    }

    #[test]
    fn a_free_orientation_reaches_a_position_a_fixed_one_cannot() {
        let solver = so101_like();
        let seed = [0.0, -0.5, 0.8, 0.6, 0.0];
        // CONSTRAINT: Straight down with the tool above the table is out of this arm's reach
        // here, while some other orientation gets the position.
        let target = [0.2, 0.0, 0.15];
        let down = OrientationGoal::Required {
            quaternion: [0.0, 1.0, 0.0, 0.0],
        };
        let fixed = solver.solve(target, down, &seed).unwrap();
        let free = solver.solve(target, OrientationGoal::Free, &seed).unwrap();
        let free_error = match &free {
            IkResult::Solved(pose) | IkResult::Failed { best: pose, .. } => {
                pose.position_error_meters
            }
        };
        let fixed_error = match &fixed {
            IkResult::Solved(pose) | IkResult::Failed { best: pose, .. } => {
                pose.position_error_meters
            }
        };
        assert!(free_error < 0.005, "free error {free_error}");
        assert!(free_error <= fixed_error + 1e-9);
    }

    #[test]
    fn an_unreachable_target_reports_the_closest_pose_found() {
        let solver = so101_like();
        let result = solver
            .solve([5.0, 0.0, 0.0], OrientationGoal::Free, &[0.0; 5])
            .unwrap();
        match result {
            IkResult::Failed { best, .. } => {
                assert!(best.position_error_meters > 4.0);
                assert!(best.position_error_meters < 5.0);
            }
            IkResult::Solved(pose) => panic!("reached 5 m: {pose:?}"),
        }
    }

    #[test]
    fn a_target_past_the_links_laid_end_to_end_is_out_of_reach_and_the_arm_stretches_toward_it() {
        // CONSTRAINT: The planar chain's first joint is at x = 1 and six metre links follow it.
        let solver = planar_chain();
        let seed = [0.3, -0.2, 0.1, 0.0, 0.0, 0.0, 0.0];
        let inside = solver.solve([6.99, 0.0, 0.0], OrientationGoal::Free, &seed);
        assert!(matches!(inside, Ok(IkResult::Solved(_))), "{inside:?}");
        match solver.solve([7.5, 0.0, 0.0], OrientationGoal::Free, &seed) {
            Ok(IkResult::Failed { reason, best }) => {
                assert_eq!(reason, IkFailure::OutOfReach);
                assert_abs_diff_eq!(best.position_error_meters, 0.5, epsilon = 1e-3);
            }
            other => panic!("reached past the arm: {other:?}"),
        }
    }

    #[test]
    fn a_seed_just_outside_a_limit_is_clamped_and_one_far_outside_is_refused() {
        let solver = so101_like();
        let (position, orientation) = required(&solver, &[0.0, -0.5, 0.5, 0.0, 0.0]);
        let near = [1.9 + 0.01, -0.5, 0.5, 0.0, 0.0];
        assert!(solver.solve(position, orientation, &near).is_ok());
        let far = [1.9 + 0.1, -0.5, 0.5, 0.0, 0.0];
        assert!(matches!(
            solver.solve(position, orientation, &far),
            Err(IkRefusal::SeedOutsideLimits { joint: 0, .. })
        ));
    }

    #[test]
    fn malformed_requests_are_refused_before_solving() {
        let solver = so101_like();
        let free = OrientationGoal::Free;
        assert_eq!(
            solver.solve([0.2, 0.0, 0.1], free, &[0.0; 4]),
            Err(IkRefusal::WrongJointCount {
                expected: 5,
                got: 4
            })
        );
        assert_eq!(
            solver.solve([0.2, 0.0, 0.1], free, &[0.0, f64::NAN, 0.0, 0.0, 0.0]),
            Err(IkRefusal::NotFinite)
        );
        assert_eq!(
            solver.solve([f64::INFINITY, 0.0, 0.1], free, &[0.0; 5]),
            Err(IkRefusal::NotFinite)
        );
        let tilted = OrientationGoal::Required {
            quaternion: [0.0, 0.0, 0.0, 2.0],
        };
        assert_eq!(
            solver.solve([0.2, 0.0, 0.1], tilted, &[0.0; 5]),
            Err(IkRefusal::NotAUnitQuaternion)
        );
    }

    #[test]
    fn a_solve_gives_the_same_answer_every_time() {
        let solver = so101_like();
        let (position, orientation) = required(&solver, &[0.3, -0.6, 0.9, 0.2, 0.4]);
        let first = solver.solve(position, orientation, &[0.0; 5]).unwrap();
        let second = solver.solve(position, orientation, &[0.0; 5]).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn the_jacobian_matches_finite_differences_of_the_tool_pose() {
        let solver = so101_like();
        let joints = DVector::from_column_slice(&[0.3, -0.6, 0.9, 0.2, 0.4]);
        let frames = solver.chain.frames(joints.as_slice());
        let jacobian = solver.chain.jacobian(&frames);
        let step = 1e-6;
        for column in 0..5 {
            let mut shifted = joints.clone();
            shifted[column] += step;
            let moved = solver.chain.frames(shifted.as_slice()).tool;
            let linear = (moved.translation.vector - frames.tool.translation.vector) / step;
            let angular = (moved.rotation * frames.tool.rotation.inverse()).scaled_axis() / step;
            for row in 0..3 {
                assert_abs_diff_eq!(jacobian[(row, column)], linear[row], epsilon = 1e-5);
                assert_abs_diff_eq!(jacobian[(row + 3, column)], angular[row], epsilon = 1e-5);
            }
        }
    }

    #[test]
    #[ignore = "wall-clock performance check for a dedicated machine"]
    fn a_solve_is_fast() {
        let solver = so101_like();
        let (position, orientation) = required(&solver, &[0.3, -0.6, 0.9, 0.2, 0.4]);
        let started = std::time::Instant::now();
        for _ in 0..100 {
            let _ = solver.solve(position, orientation, &[0.0, -0.5, 0.5, 0.0, 0.0]);
        }
        assert!(started.elapsed() / 100 < std::time::Duration::from_millis(10));
    }
}
