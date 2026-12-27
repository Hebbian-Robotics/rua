use super::{
    CollisionBody, CollisionHit, Hull, HullPlacement, SWEEP_DEPTH_LIMIT, SWEEP_INTERVAL_BUDGET,
    SWEEP_ROUNDING_METERS, sweep_clears_pair,
};
use anyhow::ensure;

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
        clears: &impl Fn([f64; 3], f64) -> anyhow::Result<bool>,
    ) -> anyhow::Result<bool> {
        if *self.budget == 0 {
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
            if !self.clear(sample, half, depth - 1, clears)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn verify(
        &mut self,
        clears: impl Fn([f64; 3], f64) -> anyhow::Result<bool>,
    ) -> anyhow::Result<bool> {
        self.clear([0.5; 3], [0.5; 3], SWEEP_DEPTH_LIMIT, &clears)
    }
}

// CONSTRAINT: Stationary siblings follow the participants. A sibling is checked
// against each participant because siblings can already touch one another.
pub fn grouped_clearance<'a>(
    bodies: &[SweptBody<'a>],
    participant_count: usize,
    inter_body_tolerance: f64,
) -> anyhow::Result<Option<CollisionHit<'a>>> {
    ensure!(
        participant_count <= bodies.len()
            && inter_body_tolerance.is_finite()
            && inter_body_tolerance >= 0.0,
        "Invalid grouped clearance parameters"
    );
    for body in bodies {
        let robot = &body.start.model.robot;
        ensure!(
            robot.accepts(body.start.joints) && robot.accepts(body.end),
            "Expected finite start and end values for every driven joint"
        );
    }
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
        let mut check = |other_index: usize,
                         first: &Hull,
                         second: &Hull,
                         travel: [f64; 3]|
         -> anyhow::Result<Option<CollisionHit<'a>>> {
            let other = &bodies[other_index];
            let same_body = index == other_index;
            let tolerance = if same_body {
                model.penetration_tolerance_meters
            } else {
                inter_body_tolerance
            };
            let mut sweep = Sweep {
                travel,
                budget: &mut budget,
            };
            let clear = sweep.verify(|[progress, jaw, other_jaw], travel| {
                let first_pose = body.place(first, progress, jaw)?;
                let second_pose =
                    other.place(second, progress, if same_body { jaw } else { other_jaw })?;
                sweep_clears_pair(
                    (first, &first_pose),
                    (second, &second_pose),
                    travel,
                    tolerance,
                )
            })?;
            Ok((!clear).then(|| CollisionHit {
                bodies: [index, other_index],
                links: [
                    model.robot.link_name(first.link),
                    other.start.model.robot.link_name(second.link),
                ],
            }))
        };
        for pair in &model.pairs {
            let [progress, jaw] = body.travel(pair.joint_reach.iter().copied());
            if let Some(hit) = check(
                index,
                &model.hulls[pair.first],
                &model.hulls[pair.second],
                [progress, jaw, 0.0],
            )? {
                return Ok(Some(hit));
            }
        }
        for (other_index, other) in bodies.iter().enumerate().skip(index + 1) {
            for first in &model.hulls {
                let [progress, jaw] = body.hull_travel(first);
                for second in &other.start.model.hulls {
                    let [other_progress, other_jaw] = other.hull_travel(second);
                    if let Some(hit) = check(
                        other_index,
                        first,
                        second,
                        [progress + other_progress, jaw, other_jaw],
                    )? {
                        return Ok(Some(hit));
                    }
                }
            }
        }
    }
    Ok(None)
}
