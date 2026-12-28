use super::{
    CollisionBody, CollisionHit, Hull, HullPlacement, SWEEP_DEPTH_LIMIT, SWEEP_INTERVAL_BUDGET,
    SWEEP_ROUNDING_METERS, sweep_clears_pair,
};
use anyhow::ensure;

// ROBOT-SAFETY: Start with independent joint errors, then narrow the
// accepted set if a close pass needs a smaller bound. A single allowance
// is shared by every pair and section of one admission.
#[derive(Clone, Copy, Debug)]
pub enum StationaryDrift {
    PerJoint(f64),
    Total(f64),
    Exact,
}

impl StationaryDrift {
    #[must_use]
    pub fn covers(self, previous: &[f64], measured: &[f64]) -> bool {
        let mut errors = previous.iter().zip(measured).map(|(a, b)| (a - b).abs());
        previous.len() == measured.len()
            && match self {
                Self::PerJoint(limit) => errors.all(|delta| delta <= limit),
                Self::Total(limit) => errors.sum::<f64>() <= limit,
                Self::Exact => previous == measured,
            }
    }
}

pub struct SweptBody<'a> {
    pub start: CollisionBody<'a>,
    pub end: &'a [f64],
    pub independent_jaw: bool,
    pub surface_floor: Option<f64>,
}

impl SweptBody<'_> {
    fn jaw(&self, index: usize) -> bool {
        self.independent_jaw && index + 1 == self.end.len()
    }

    fn joints(&self, progress: f64, jaw: f64) -> Vec<f64> {
        self.start
            .joints
            .iter()
            .zip(self.end)
            .enumerate()
            .map(|(index, (start, end))| {
                let fraction = if self.jaw(index) { jaw } else { progress };
                start + (end - start) * fraction
            })
            .collect()
    }

    fn place(&self, hull: &Hull, progress: f64, jaw: f64) -> anyhow::Result<HullPlacement> {
        let joints = self.joints(progress, jaw);
        let robot = &self.start.model.robot;
        ensure!(robot.accepts(&joints), "Invalid grouped sweep pose");
        Ok(hull.place(&(self.start.base * robot.link_poses(&joints)[hull.link])))
    }

    fn travel(&self, reach: impl Iterator<Item = f64>) -> [f64; 2] {
        let mut distance = [0.0; 2];
        for (index, radius) in reach.enumerate() {
            distance[usize::from(self.jaw(index))] +=
                radius * (self.end[index] - self.start.joints[index]).abs();
        }
        distance
    }

    fn hull_travel(&self, hull: &Hull) -> [f64; 2] {
        self.travel(
            hull.joint_reach
                .iter()
                .map(|reach| reach.unwrap_or_default()),
        )
    }
}

// ROBOT-SAFETY: Every pair depends on at most three independent coordinates:
// shared trajectory progress and one jaw per body. Checking the diagonal
// alone would miss a jaw arriving earlier or later than its arm.
struct Sweep<'a> {
    travel: [f64; 3],
    budget: &'a mut usize,
}

impl Sweep<'_> {
    fn clear(
        &mut self,
        centre: [f64; 3],
        radius: [f64; 3],
        depth: u32,
        reserve: usize,
        clears: &mut impl FnMut([f64; 3], f64) -> anyhow::Result<bool>,
    ) -> anyhow::Result<bool> {
        if *self.budget <= reserve {
            return Ok(false);
        }
        *self.budget -= 1;
        let mut split = 0;
        let mut bound = 0.0;
        for (axis, extent) in radius.iter().enumerate() {
            let travel = extent * self.travel[axis];
            bound += travel;
            if travel > radius[split] * self.travel[split] {
                split = axis;
            }
        }
        ensure!(bound.is_finite(), "Grouped sweep travel overflowed");
        if clears(centre, bound)? {
            return Ok(true);
        }
        if depth == 0 || bound == 0.0 {
            return Ok(false);
        }
        let mut half = radius;
        half[split] *= 0.5;
        for offset in [-half[split], half[split]] {
            let mut sample = centre;
            sample[split] += offset;
            if !self.clear(sample, half, depth - 1, reserve, clears)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn verify(
        &mut self,
        mut clears: impl FnMut([f64; 3], f64) -> anyhow::Result<bool>,
    ) -> anyhow::Result<bool> {
        self.clear([0.5; 3], [0.5; 3], SWEEP_DEPTH_LIMIT, 0, &mut clears)
    }

    fn verify_with_drift(
        &mut self,
        drift: &mut StationaryDrift,
        joint_reach: &[Option<f64>],
        mut clears: impl FnMut([f64; 3], f64) -> anyhow::Result<bool>,
    ) -> anyhow::Result<bool> {
        // ROBOT-SAFETY: Each point moves at most sum(reach_i * |delta_i|),
        // including the jaw. This uncertainty never shrinks on subdivision.
        // Retrying a smaller domain spends the same interval budget.
        loop {
            let reaches = joint_reach.iter().flatten().copied();
            let (margin, narrower, shares) = match *drift {
                StationaryDrift::PerJoint(limit) => (
                    limit * reaches.sum::<f64>(),
                    StationaryDrift::Total(limit),
                    4,
                ),
                StationaryDrift::Total(limit) => (
                    limit * reaches.fold(0.0, f64::max),
                    StationaryDrift::Exact,
                    3,
                ),
                StationaryDrift::Exact => return self.verify(clears),
            };
            ensure!(
                margin.is_finite() && margin >= 0.0,
                "Invalid stationary drift bound"
            );
            // ROBOT-SAFETY: Without a driven ancestor this hull has the same
            // pose in every drift domain. Check it once with the shared remaining
            // budget, preserving any restrictions imposed by other hulls.
            if joint_reach.iter().all(Option::is_none) {
                return self.verify(clears);
            }

            // WHY: Give each optional domain one share of the remaining
            // work and reserve two for the measured pose. Unused intervals
            // stay available to later attempts and hull pairs.
            let reserve = *self.budget - *self.budget / shares;
            if self.clear(
                [0.5; 3],
                [0.5; 3],
                SWEEP_DEPTH_LIMIT,
                reserve,
                &mut |centre, travel| clears(centre, travel + margin),
            )? {
                return Ok(true);
            }
            *drift = narrower;
        }
    }
}

fn validate_swept_bodies(
    bodies: &[SweptBody<'_>],
    inter_body_tolerance: f64,
) -> anyhow::Result<()> {
    ensure!(
        inter_body_tolerance.is_finite() && inter_body_tolerance >= 0.0,
        "Invalid grouped clearance parameters"
    );
    for body in bodies {
        let robot = &body.start.model.robot;
        ensure!(
            robot.accepts(body.start.joints) && robot.accepts(body.end),
            "Expected finite start and end values for every driven joint"
        );
    }
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "Keep hull pair indices, swept bodies, travel bounds, tolerance and budget explicit."
)]
fn check_swept_hulls<'a>(
    first_index: usize,
    first_body: &SweptBody<'a>,
    first: &Hull,
    second_index: usize,
    second_body: &SweptBody<'a>,
    second: &Hull,
    travel: [f64; 3],
    drift: &mut StationaryDrift,
    tolerance: f64,
    budget: &mut usize,
) -> anyhow::Result<Option<CollisionHit<'a>>> {
    let same_body = first_index == second_index;
    let mut sweep = Sweep { travel, budget };
    let clear = sweep.verify_with_drift(
        drift,
        &second.joint_reach,
        |[progress, jaw, other_jaw], travel| {
            let first_pose = first_body.place(first, progress, jaw)?;
            let second_pose =
                second_body.place(second, progress, if same_body { jaw } else { other_jaw })?;
            sweep_clears_pair(
                (first, &first_pose),
                (second, &second_pose),
                travel,
                tolerance,
            )
        },
    )?;
    Ok((!clear).then(|| CollisionHit {
        bodies: [first_index, second_index],
        links: [
            first_body.start.model.robot.link_name(first.link),
            second_body.start.model.robot.link_name(second.link),
        ],
    }))
}

fn check_inter_body_swept_pair<'a>(
    first_index: usize,
    first_body: &SweptBody<'a>,
    second_index: usize,
    second_body: &SweptBody<'a>,
    inter_body_tolerance: f64,
    drift: &mut StationaryDrift,
    budget: &mut usize,
) -> anyhow::Result<Option<CollisionHit<'a>>> {
    for first in &first_body.start.model.hulls {
        let [progress, jaw] = first_body.hull_travel(first);
        for second in &second_body.start.model.hulls {
            let [other_progress, other_jaw] = second_body.hull_travel(second);
            if let Some(hit) = check_swept_hulls(
                first_index,
                first_body,
                first,
                second_index,
                second_body,
                second,
                [progress + other_progress, jaw, other_jaw],
                drift,
                inter_body_tolerance,
                budget,
            )? {
                return Ok(Some(hit));
            }
        }
    }
    Ok(None)
}

// CONSTRAINT: Checks one swept body against stationary or peer obstacles without
// repeating single-body self-collision or surface-floor checks.
pub fn swept_inter_body_clearance<'a>(
    moving: &SweptBody<'a>,
    obstacles: &[SweptBody<'a>],
    inter_body_tolerance: f64,
) -> anyhow::Result<Option<CollisionHit<'a>>> {
    swept_inter_body_clearance_with_drift(
        moving,
        obstacles,
        inter_body_tolerance,
        &mut StationaryDrift::Exact,
    )
}

pub fn swept_inter_body_clearance_with_drift<'a>(
    moving: &SweptBody<'a>,
    obstacles: &[SweptBody<'a>],
    inter_body_tolerance: f64,
    drift: &mut StationaryDrift,
) -> anyhow::Result<Option<CollisionHit<'a>>> {
    validate_swept_bodies(std::slice::from_ref(moving), inter_body_tolerance)?;
    validate_swept_bodies(obstacles, inter_body_tolerance)?;
    let mut budget = SWEEP_INTERVAL_BUDGET;
    for (obstacle_index, obstacle) in obstacles.iter().enumerate() {
        if let Some(hit) = check_inter_body_swept_pair(
            0,
            moving,
            obstacle_index + 1,
            obstacle,
            inter_body_tolerance,
            drift,
            &mut budget,
        )? {
            return Ok(Some(hit));
        }
    }
    Ok(None)
}

// ROBOT-SAFETY: Each bound is a maximum absolute joint speed times section
// duration, so multiplying by a progress radius bounds travel from the centre
// even across reversals. The optional last jaw moves independently.
pub fn sampled_stationary_clearance<'a>(
    moving: &SweptBody<'a>,
    obstacles: &[SweptBody<'a>],
    tolerance: f64,
    bounds: &[f64],
    sample: impl FnMut(f64, &mut [f64]),
) -> anyhow::Result<Option<CollisionHit<'a>>> {
    sampled_stationary_clearance_with_drift(
        moving,
        obstacles,
        tolerance,
        bounds,
        sample,
        &mut StationaryDrift::Exact,
    )
}

pub fn sampled_stationary_clearance_with_drift<'a>(
    moving: &SweptBody<'a>,
    obstacles: &[SweptBody<'a>],
    tolerance: f64,
    bounds: &[f64],
    mut sample: impl FnMut(f64, &mut [f64]),
    drift: &mut StationaryDrift,
) -> anyhow::Result<Option<CollisionHit<'a>>> {
    validate_swept_bodies(std::slice::from_ref(moving), tolerance)?;
    validate_swept_bodies(obstacles, tolerance)?;
    let count = bounds.len();
    ensure!(
        (count == moving.end.len() && !moving.independent_jaw
            || count + 1 == moving.end.len()
                && (moving.independent_jaw || moving.start.joints.last() == moving.end.last()))
            && bounds.iter().all(|v| v.is_finite() && *v >= 0.0),
        "Invalid sampled sweep travel bounds"
    );
    let mut budget = SWEEP_INTERVAL_BUDGET;
    let robot = &moving.start.model.robot;
    let mut joints = moving.start.joints.to_vec();
    for (index, obstacle) in obstacles.iter().enumerate() {
        ensure!(
            obstacle.start.joints == obstacle.end,
            "Expected stationary obstacle"
        );
        let poses = obstacle.start.model.robot.link_poses(obstacle.start.joints);
        for second in &obstacle.start.model.hulls {
            let fixed = second.place(&(obstacle.start.base * poses[second.link]));
            for first in &moving.start.model.hulls {
                let mut travel = [0.0; 3];
                for (joint, reach) in first.joint_reach.iter().enumerate() {
                    let distance = bounds
                        .get(joint)
                        .copied()
                        .unwrap_or_else(|| (moving.end[joint] - moving.start.joints[joint]).abs());
                    travel[usize::from(moving.jaw(joint))] += reach.unwrap_or_default() * distance;
                }
                let mut sweep = Sweep {
                    travel,
                    budget: &mut budget,
                };
                if !sweep.verify_with_drift(
                    drift,
                    &second.joint_reach,
                    |[progress, jaw, _], bound| {
                        sample(progress, &mut joints[..count]);
                        if moving.independent_jaw {
                            let start = moving.start.joints[count];
                            joints[count] = start + (moving.end[count] - start) * jaw;
                        }
                        ensure!(robot.accepts(&joints), "Invalid sampled sweep pose");
                        let pose = first
                            .place(&(moving.start.base * robot.link_poses(&joints)[first.link]));
                        sweep_clears_pair((first, &pose), (second, &fixed), bound, tolerance)
                    },
                )? {
                    return Ok(Some(CollisionHit {
                        bodies: [0, index + 1],
                        links: [
                            robot.link_name(first.link),
                            obstacle.start.model.robot.link_name(second.link),
                        ],
                    }));
                }
            }
        }
    }
    Ok(None)
}

// CONSTRAINT: Stationary siblings follow the participants. A sibling is checked
// against each participant because siblings can already touch one another.
pub fn grouped_clearance<'a>(
    bodies: &[SweptBody<'a>],
    participant_count: usize,
    inter_body_tolerance: f64,
) -> anyhow::Result<Option<CollisionHit<'a>>> {
    grouped_clearance_with_drift(
        bodies,
        participant_count,
        inter_body_tolerance,
        &mut StationaryDrift::Exact,
    )
}

pub fn grouped_clearance_with_drift<'a>(
    bodies: &[SweptBody<'a>],
    participant_count: usize,
    inter_body_tolerance: f64,
    drift: &mut StationaryDrift,
) -> anyhow::Result<Option<CollisionHit<'a>>> {
    ensure!(
        participant_count <= bodies.len(),
        "Invalid grouped clearance parameters"
    );
    validate_swept_bodies(bodies, inter_body_tolerance)?;
    let mut budget = SWEEP_INTERVAL_BUDGET;
    for (index, body) in bodies.iter().take(participant_count).enumerate() {
        let model = body.start.model;
        if let Some(floor) = body.surface_floor
            && body.independent_jaw
            && body.start.joints.last() != body.end.last()
        {
            let [progress, jaw] = body.travel(model.robot.surface_joint_reach().into_iter());
            let mut sweep = Sweep {
                travel: [progress, jaw, 0.0],
                budget: &mut budget,
            };
            ensure!(
                sweep.verify(|[progress, jaw, _], travel| {
                    let height = model.robot.lowest_point(&body.joints(progress, jaw))?;
                    Ok(height >= floor + travel + SWEEP_ROUNDING_METERS)
                })?,
                "Cannot verify table clearance during grouped gripper motion"
            );
        }
        for pair in &model.pairs {
            let [progress, jaw] = body.travel(pair.joint_reach.iter().copied());
            if let Some(hit) = check_swept_hulls(
                index,
                body,
                &model.hulls[pair.first],
                index,
                body,
                &model.hulls[pair.second],
                [progress, jaw, 0.0],
                &mut StationaryDrift::Exact,
                model.penetration_tolerance_meters,
                &mut budget,
            )? {
                return Ok(Some(hit));
            }
        }
        let mut peer_drift = StationaryDrift::Exact;
        for (other_index, other) in bodies.iter().enumerate().skip(index + 1) {
            if let Some(hit) = check_inter_body_swept_pair(
                index,
                body,
                other_index,
                other,
                inter_body_tolerance,
                if other_index >= participant_count {
                    drift
                } else {
                    &mut peer_drift
                },
                &mut budget,
            )? {
                return Ok(Some(hit));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_base_uses_remaining_intervals_without_changing_drift() {
        for initial in [
            StationaryDrift::PerJoint(0.0002),
            StationaryDrift::Total(0.0002),
            StationaryDrift::Exact,
        ] {
            for remaining in [0, 4094, 4095] {
                let mut drift = initial;
                let mut budget = remaining;
                let mut calls = 0;
                let clear = Sweep {
                    travel: [1.0, 0.0, 0.0],
                    budget: &mut budget,
                }
                .verify_with_drift(&mut drift, &[None; 6], |_, bound| {
                    calls += 1;
                    Ok(bound <= 0.0004)
                })
                .unwrap();
                assert_eq!(clear, remaining == 4095);
                assert_eq!(calls, remaining);
                assert_eq!(budget, 0);
                assert_eq!(
                    std::mem::discriminant(&drift),
                    std::mem::discriminant(&initial)
                );
            }
        }
    }

    #[test]
    fn fixed_base_still_rejects_nonfinite_drift() {
        let mut budget = SWEEP_INTERVAL_BUDGET;
        let mut sweep = Sweep {
            travel: [0.0; 3],
            budget: &mut budget,
        };
        let mut drift = StationaryDrift::PerJoint(f64::INFINITY);
        assert!(
            sweep
                .verify_with_drift(&mut drift, &[None; 2], |_, _| Ok(true))
                .is_err()
        );
        assert_eq!(budget, SWEEP_INTERVAL_BUDGET);
    }

    #[test]
    fn fixed_base_preserves_driven_hull_restrictions_in_either_order() {
        let fixed = [None; 2];
        let driven = [Some(1.0); 2];
        for order in [[fixed, driven], [driven, fixed]] {
            let mut drift = StationaryDrift::PerJoint(0.0002);
            let mut budget = SWEEP_INTERVAL_BUDGET;
            for reach in order {
                let mut sweep = Sweep {
                    travel: [0.0; 3],
                    budget: &mut budget,
                };
                assert!(
                    sweep
                        .verify_with_drift(&mut drift, &reach, |_, bound| Ok(bound <= 0.0003))
                        .unwrap()
                );
            }
            assert!(drift.covers(&[0.0; 2], &[0.0002, 0.0]));
            assert!(!drift.covers(&[0.0; 2], &[0.0002; 2]));
            assert_eq!(budget, SWEEP_INTERVAL_BUDGET - 3);
        }
    }

    #[test]
    fn drift_budget_reserves_exact_work_and_refuses_an_incomplete_tree() {
        // WHY: With unit travel the depth-d bound is 0.5 / 2^d. At
        // 0.0006 the exact tree needs 2047 intervals and both wider
        // domains need more. At 0.0004 even Exact needs 4095.
        for (gap, expected, visits) in [(0.0006, true, 4095), (0.0004, false, 4096)] {
            let mut budget = SWEEP_INTERVAL_BUDGET;
            let mut calls = 0;
            let mut drift = StationaryDrift::PerJoint(0.0002);
            let mut sweep = Sweep {
                travel: [1.0, 0.0, 0.0],
                budget: &mut budget,
            };
            let clear = sweep
                .verify_with_drift(&mut drift, &[Some(1.0); 2], |_, bound| {
                    calls += 1;
                    Ok(bound <= gap)
                })
                .unwrap();
            assert_eq!(clear, expected);
            assert!(matches!(drift, StationaryDrift::Exact));
            assert_eq!(calls, visits);
            assert_eq!(budget + calls, SWEEP_INTERVAL_BUDGET);
        }
    }
}
