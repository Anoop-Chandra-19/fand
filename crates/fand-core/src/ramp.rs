//! Hysteresis + ramp state machine: turns a raw curve output into the PWM
//! actually written each tick.
//!
//! - Hysteresis: ignore target changes smaller than the deadband.
//! - Ramp: asymmetric, fast up (heat is urgent), slow down (quiet decay).
//! - Floor: a fan never goes below min_pwm, which may be 0.
//!
//! A channel whose min_pwm is 0 can reach a dead stop, and the ramp alone
//! cannot get it back: stepping up 10 at a time never breaks static
//! friction. [`Spinup`] wraps the ramp and handles that case.

use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RampConfig {
    pub min_pwm: u8,
    pub max_step_up: u8,
    pub max_step_down: u8,
    pub deadband: u8,
}

/// Add a signed per-channel offset to a curve output, clamped to 0..=255.
/// This runs *before* the ramp's min_pwm floor, so the floor still wins —
/// a negative offset can never push a fan below its minimum duty.
pub fn apply_offset(raw: u8, offset: i16) -> u8 {
    (i32::from(raw) + i32::from(offset)).clamp(0, 255) as u8
}

#[derive(Debug, Clone)]
pub struct Ramp {
    cfg: RampConfig,
    current: u8,
}

impl Ramp {
    pub fn new(cfg: RampConfig, initial_pwm: u8) -> Self {
        Self {
            cfg,
            current: initial_pwm,
        }
    }

    pub fn current(&self) -> u8 {
        self.current
    }

    /// Tell the ramp where the fan actually is, when something other than
    /// `step` put it there.
    pub fn reset_to(&mut self, pwm: u8) {
        self.current = pwm;
    }

    /// Advance one tick toward `raw_target` (the curve/mix output) and
    /// return the PWM to write.
    pub fn step(&mut self, raw_target: u8) -> u8 {
        let cfg = self.cfg;
        let desired = raw_target.max(cfg.min_pwm);

        // Hysteresis: don't chase changes smaller than the deadband — but
        // never let it hold a value below the floor (the initial pwm comes
        // from firmware and may sit just under it).
        if self.current >= cfg.min_pwm && self.current.abs_diff(desired) < cfg.deadband {
            return self.current;
        }

        // Asymmetric ramp, never overshooting the target.
        self.current = if desired > self.current {
            self.current.saturating_add(cfg.max_step_up).min(desired)
        } else {
            self.current.saturating_sub(cfg.max_step_down).max(desired)
        }
        .max(cfg.min_pwm);
        self.current
    }
}

/// Full-blast rescue when `start_pwm` fails to move the fan.
const RESCUE_PWM: u8 = 255;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpinupOutcome {
    /// Normal control; the ramp decided this.
    Running(u8),
    /// Forcing a stopped fan. Above what the curve asked for, on purpose.
    Starting(u8),
    /// It never turned. The caller hands the header back to firmware auto.
    Faulted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Running,
    Kicking { since: Instant },
    Rescuing { since: Instant },
    Faulted,
}

/// The ramp plus the one thing the ramp cannot do: restart a fan that has
/// stopped.
///
/// While the tach reads 0 with a non-zero duty wanted, this writes
/// `start_pwm` directly (no ramp, no deadband), holds it for `patience`,
/// escalates to full once, and only then gives up. A fan at rest because
/// the curve asked for 0 is not stopped in this sense and is left alone.
#[derive(Debug, Clone)]
pub struct Spinup {
    ramp: Ramp,
    start_pwm: u8,
    patience: Duration,
    state: State,
}

impl Spinup {
    pub fn new(ramp: Ramp, start_pwm: u8, patience: Duration) -> Self {
        Self {
            ramp,
            start_pwm,
            patience,
            state: State::Running,
        }
    }

    pub fn current(&self) -> u8 {
        self.ramp.current()
    }

    pub fn step(&mut self, raw_target: u8, rpm: u32, now: Instant) -> SpinupOutcome {
        if self.state == State::Faulted {
            return SpinupOutcome::Faulted;
        }
        // A fan is only "stopped" if we are asking it to turn. Sitting at
        // rest under a zero target is the fan doing as it was told.
        let wanted = raw_target.max(self.ramp.cfg.min_pwm);
        if rpm > 0 || wanted == 0 {
            self.state = State::Running;
            return SpinupOutcome::Running(self.ramp.step(raw_target));
        }

        let (state, pwm) = match self.state {
            State::Running => (State::Kicking { since: now }, self.start_pwm),
            State::Kicking { since } if now.duration_since(since) >= self.patience => {
                (State::Rescuing { since: now }, RESCUE_PWM)
            }
            State::Kicking { .. } => (self.state, self.start_pwm),
            State::Rescuing { since } if now.duration_since(since) >= self.patience => {
                (State::Faulted, 0)
            }
            State::Rescuing { .. } => (self.state, RESCUE_PWM),
            State::Faulted => unreachable!("handled above"),
        };
        self.state = state;
        if state == State::Faulted {
            return SpinupOutcome::Faulted;
        }
        // The ramp has to believe the fan is where we just forced it, or it
        // would step up from a stale low value once control returns.
        self.ramp.reset_to(pwm);
        SpinupOutcome::Starting(pwm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> RampConfig {
        RampConfig {
            min_pwm: 60,
            max_step_up: 10,
            max_step_down: 3,
            deadband: 3,
        }
    }

    #[test]
    fn ramps_up_by_max_step_up() {
        let mut r = Ramp::new(cfg(), 100);
        assert_eq!(r.step(200), 110);
        assert_eq!(r.step(200), 120);
    }

    #[test]
    fn ramps_down_by_max_step_down() {
        let mut r = Ramp::new(cfg(), 200);
        assert_eq!(r.step(100), 197);
        assert_eq!(r.step(100), 194);
    }

    #[test]
    fn never_overshoots_target() {
        // Up: 5 away with step 10 lands exactly on target.
        let mut r = Ramp::new(cfg(), 100);
        assert_eq!(r.step(105), 105);
        // Down: 3 away with step 3 lands exactly on target.
        let mut r = Ramp::new(cfg(), 105);
        assert_eq!(r.step(102), 102);
    }

    #[test]
    fn deadband_holds_small_changes() {
        let mut r = Ramp::new(cfg(), 100);
        assert_eq!(r.step(102), 100);
        assert_eq!(r.step(98), 100);
        // At exactly the deadband it moves.
        assert_eq!(r.step(103), 103);
    }

    #[test]
    fn reaches_target_over_many_ticks() {
        let mut r = Ramp::new(cfg(), 80);
        let mut last = 0;
        for _ in 0..30 {
            last = r.step(255);
        }
        assert_eq!(last, 255);
    }

    #[test]
    fn low_target_clamps_to_floor() {
        let mut r = Ramp::new(cfg(), 70);
        // Raw target 20 is below min_pwm 60 → floor, approached by ramp.
        assert_eq!(r.step(20), 67);
        for _ in 0..10 {
            r.step(20);
        }
        // Settles within the deadband of the floor (61: the last 1-unit gap
        // is deliberately ignored by hysteresis) and never below it.
        assert!(r.current() >= 60 && r.current() <= 62);
        assert!(r.step(0) >= 60);
    }

    #[test]
    fn starting_below_the_floor_recovers_to_it() {
        // Initial pwm comes from whatever firmware left behind; even if
        // that reads low, one step lands at/above the floor.
        let mut r = Ramp::new(cfg(), 0);
        assert!(r.step(70) >= 60);
    }

    #[test]
    fn deadband_cannot_hold_a_value_below_the_floor() {
        // Firmware left the fan at 58; floor 60 is within the deadband of
        // 58, but "close enough" never applies below the floor.
        let mut r = Ramp::new(cfg(), 58);
        assert_eq!(r.step(20), 60, "recovers to the floor, not held at 58");
        // At/above the floor the deadband behaves as usual again.
        assert_eq!(r.step(61), 60);
    }

    fn stoppable() -> RampConfig {
        RampConfig { min_pwm: 0, ..cfg() }
    }

    fn spinup(patience_s: u64) -> Spinup {
        Spinup::new(
            Ramp::new(stoppable(), 0),
            90,
            Duration::from_secs(patience_s),
        )
    }

    #[test]
    fn a_fan_at_rest_under_a_zero_target_is_left_alone() {
        let mut s = spinup(10);
        assert_eq!(s.step(0, 0, Instant::now()), SpinupOutcome::Running(0));
    }

    #[test]
    fn a_stopped_fan_is_kicked_straight_to_start_pwm() {
        let mut s = spinup(10);
        // The ramp on its own would have crawled to 10.
        assert_eq!(s.step(120, 0, Instant::now()), SpinupOutcome::Starting(90));
    }

    #[test]
    fn control_returns_from_the_kick_value_once_it_spins() {
        let mut s = spinup(10);
        let t = Instant::now();
        assert_eq!(s.step(120, 0, t), SpinupOutcome::Starting(90));
        // 90 → 100, not 0 → 10: the ramp took the kick as its position.
        assert_eq!(s.step(120, 400, t), SpinupOutcome::Running(100));
    }

    #[test]
    fn start_pwm_escalates_to_full_then_faults() {
        let mut s = spinup(10);
        let t0 = Instant::now();
        assert_eq!(s.step(120, 0, t0), SpinupOutcome::Starting(90));
        assert_eq!(
            s.step(120, 0, t0 + Duration::from_secs(4)),
            SpinupOutcome::Starting(90),
            "still inside the patience window"
        );
        assert_eq!(
            s.step(120, 0, t0 + Duration::from_secs(10)),
            SpinupOutcome::Starting(255)
        );
        assert_eq!(
            s.step(120, 0, t0 + Duration::from_secs(19)),
            SpinupOutcome::Starting(255),
            "the rescue gets its own full window"
        );
        assert_eq!(
            s.step(120, 0, t0 + Duration::from_secs(20)),
            SpinupOutcome::Faulted
        );
        assert_eq!(
            s.step(120, 400, t0 + Duration::from_secs(30)),
            SpinupOutcome::Faulted,
            "faulted is terminal; only a reload rebuilds the channel"
        );
    }

    #[test]
    fn the_rescue_saves_a_start_pwm_that_was_too_low() {
        let mut s = spinup(10);
        let t0 = Instant::now();
        s.step(120, 0, t0);
        assert_eq!(
            s.step(120, 0, t0 + Duration::from_secs(10)),
            SpinupOutcome::Starting(255)
        );
        assert_eq!(
            s.step(120, 300, t0 + Duration::from_secs(12)),
            SpinupOutcome::Running(252),
            "back under the ramp, descending from the rescue"
        );
    }

    /// A dead fan on a channel that never stops looks the same, and gets the
    /// same treatment: kick, rescue, then say so.
    #[test]
    fn a_floored_channel_whose_fan_dies_also_spins_up() {
        let mut s = Spinup::new(Ramp::new(cfg(), 100), 90, Duration::from_secs(10));
        assert_eq!(s.step(100, 0, Instant::now()), SpinupOutcome::Starting(90));
    }

    #[test]
    fn offset_shifts_and_clamps() {
        assert_eq!(apply_offset(100, 20), 120);
        assert_eq!(apply_offset(100, -30), 70);
        assert_eq!(apply_offset(250, 20), 255, "clamps at the top");
        assert_eq!(
            apply_offset(10, -50),
            0,
            "clamps at the bottom, not the floor"
        );
    }

    #[test]
    fn saturates_at_255() {
        let mut r = Ramp::new(
            RampConfig {
                max_step_up: 200,
                ..cfg()
            },
            250,
        );
        assert_eq!(r.step(255), 255);
        assert_eq!(r.step(255), 255);
    }
}
