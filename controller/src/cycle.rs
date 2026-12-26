// WHY: Fixed-rate cycles against absolute deadlines, so a late cycle does not push
// every later one back.

use std::time::{Duration, Instant};

// WHY: How much of each wait is spent spinning instead of sleeping, to land on the
// deadline despite the operating system's timer granularity.
const SPIN_MARGIN: Duration = Duration::from_micros(200);

#[cfg(target_os = "linux")]
const REALTIME_PRIORITY: libc::c_int = 50;

// WHY: Best effort: run the calling thread at real-time priority and lock the
// whole process's memory resident, so the scheduler and paging do not make cycles late. Not being
// permitted only costs a warning.
#[cfg(target_os = "linux")]
pub(crate) fn request_realtime_scheduling() {
    use nix::sys::mman::{MlockAllFlags, mlockall};

    let parameters = libc::sched_param {
        sched_priority: REALTIME_PRIORITY,
    };
    #[expect(unsafe_code, reason = "nix lacks sched_setscheduler")]
    // SAFETY: PID zero selects this thread and the kernel copies the live parameters during the call.
    let scheduled =
        unsafe { libc::sched_setscheduler(0, libc::SCHED_FIFO, &raw const parameters) == 0 };
    let locked = mlockall(MlockAllFlags::MCL_CURRENT | MlockAllFlags::MCL_FUTURE).is_ok();
    if !scheduled || !locked {
        tracing::warn!(
            sched_fifo = scheduled,
            mlockall = locked,
            "Real-time scheduling is not fully available; cycles may run late"
        );
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn request_realtime_scheduling() {
    tracing::warn!("Real-time scheduling is only supported on Linux; cycles may run late");
}

#[derive(Debug, PartialEq)]
pub(crate) struct DeadlineMissed {
    pub cycle: Duration,
    pub deadline: Duration,
}

pub(crate) struct CycleTimer {
    period: Duration,
    deadline: Duration,
    next_tick: Instant,
    previous_tick: Instant,
}

impl CycleTimer {
    pub(crate) fn restart(&mut self) {
        let now = Instant::now();
        self.next_tick = now;
        self.previous_tick = now;
    }

    #[must_use]
    pub fn start(period: Duration, deadline: Duration) -> Self {
        let now = Instant::now();
        Self {
            period,
            deadline,
            next_tick: now,
            previous_tick: now,
        }
    }

    pub(crate) fn tick(&mut self) -> Result<Duration, DeadlineMissed> {
        self.next_tick = self
            .next_tick
            .checked_add(self.period)
            .ok_or(DeadlineMissed {
                cycle: self.period,
                deadline: self.deadline,
            })?;
        let now = Instant::now();
        let wait = self
            .next_tick
            .saturating_duration_since(now)
            .saturating_sub(SPIN_MARGIN);
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
        while Instant::now() < self.next_tick {
            std::hint::spin_loop();
        }
        self.record_tick(Instant::now())
    }

    fn record_tick(&mut self, now: Instant) -> Result<Duration, DeadlineMissed> {
        let cycle = now - self.previous_tick;
        self.previous_tick = now;
        // WHY: A late cycle does not owe the missed ticks: restart from now.
        if now > self.next_tick + self.period {
            self.next_tick = now;
        }
        if cycle > self.deadline {
            return Err(DeadlineMissed {
                cycle,
                deadline: self.deadline,
            });
        }
        Ok(cycle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycles_track_their_period_and_reset_after_a_late_tick() {
        let mut timer = CycleTimer::start(Duration::from_millis(5), Duration::from_millis(50));
        let start = timer.previous_tick;
        for index in 1..=40 {
            timer.next_tick += timer.period;
            let tick = start + timer.period * index;
            assert_eq!(timer.record_tick(tick).unwrap(), timer.period);
        }
        timer.next_tick += timer.period;
        let late = timer.next_tick + timer.period * 2;
        assert!(timer.record_tick(late).is_ok());
        assert_eq!(timer.next_tick, late);
    }

    #[test]
    fn a_cycle_past_the_deadline_is_reported() {
        let mut timer = CycleTimer::start(Duration::from_millis(1), Duration::from_millis(2));
        let start = timer.previous_tick;
        timer.next_tick += timer.period;
        let missed = timer
            .record_tick(start + Duration::from_millis(10))
            .unwrap_err();
        assert_eq!(missed.cycle, Duration::from_millis(10));
    }
}
