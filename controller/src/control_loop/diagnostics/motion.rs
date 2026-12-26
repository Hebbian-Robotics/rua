use std::time::Duration;

// WHY: Ignore encoder jitter while allowing slow travel to accumulate across cycles.
const TRAVEL_THRESHOLD_RADIANS: f64 = 0.01;
const MOTION_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Default, Clone, Copy)]
pub(super) struct Motion {
    pub(super) travel: f64,
    pub(super) duration: Duration,
    pub(super) tracking_error: f64,
}

#[derive(Default)]
struct Joint {
    anchor: f64,
    target: Option<f64>,
}

pub(super) struct ControlGroup {
    joints: Box<[Joint]>,
    initialized: bool,
    interval: Duration,
    moved: bool,
}

impl ControlGroup {
    pub(super) fn new(count: usize) -> Self {
        Self {
            joints: (0..count).map(|_| Joint::default()).collect(),
            initialized: false,
            interval: Duration::ZERO,
            moved: false,
        }
    }

    pub(super) fn reset(&mut self) {
        self.initialized = false;
        self.interval = Duration::ZERO;
        self.moved = false;
    }

    pub(super) fn observe(
        &mut self,
        positions: &[f64],
        command: Option<&[f64]>,
        cycle: Duration,
        motion: &mut Motion,
    ) {
        if positions.len() != self.joints.len() || !positions.iter().all(|value| value.is_finite())
        {
            self.reset();
            return;
        }
        if cycle > super::STALE_FEEDBACK {
            self.reset();
        }
        for (index, (joint, &position)) in self.joints.iter_mut().zip(positions).enumerate() {
            if self.initialized {
                if let Some(target) = joint.target {
                    motion.tracking_error = motion.tracking_error.max((position - target).abs());
                }
                let travel = (position - joint.anchor).abs();
                if travel >= TRAVEL_THRESHOLD_RADIANS {
                    motion.travel += travel;
                    self.moved = true;
                    joint.anchor = position;
                }
            } else {
                joint.anchor = position;
            }
            joint.target = command
                .and_then(|values| values.get(index))
                .copied()
                .filter(|value| value.is_finite());
        }
        if self.initialized {
            self.interval += cycle;
            if self.interval >= MOTION_INTERVAL {
                if self.moved {
                    motion.duration += self.interval;
                }
                self.interval = Duration::ZERO;
                self.moved = false;
            }
        }
        self.initialized = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn measures_travel_once_per_joint_and_time_once_per_control_group() {
        let mut control_group = ControlGroup::new(2);
        let mut motion = Motion::default();
        let cycle = Duration::from_millis(50);
        control_group.observe(&[0., 0.], None, cycle, &mut motion);
        control_group.observe(&[0.004, 0.], None, cycle, &mut motion);
        control_group.observe(&[0.008, 0.], Some(&[0.5, 0.]), cycle, &mut motion);
        assert_eq!(motion.duration, Duration::ZERO);
        assert_eq!(motion.travel, 0.);
        control_group.observe(&[0.012, 0.25], None, cycle, &mut motion);
        control_group.observe(&[0.012, 0.25], None, cycle, &mut motion);
        assert_eq!(motion.duration, MOTION_INTERVAL);
        assert!((motion.travel - 0.262).abs() < 1e-9);
        assert!((motion.tracking_error - 0.488).abs() < 1e-9);
        control_group.reset();
        control_group.observe(&[1., 1.], None, cycle, &mut motion);
        assert!((motion.travel - 0.262).abs() < 1e-9);
    }
}
