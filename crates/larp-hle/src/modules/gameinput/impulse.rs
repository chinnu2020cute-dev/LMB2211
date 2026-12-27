//! Xbox impulse triggers: the motor in each trigger of an Xbox One or Xbox
//! Series pad (`LARP_XBOX_TRIGGERS`, default on; `controls.xbox_triggers` in the menus).
//!
//! Two things reach the triggers, whichever is stronger at the moment:
//!
//! - the trigger levels the title passes to GameInput's `SetRumble`, as they
//!   are;
//! - the PS5 trigger effects the title builds (`super::playstation` captures
//!   them for the DualSense), turned into vibration by [`Feel`]. An impulse
//!   trigger cannot push back, so resistance is felt only while the trigger
//!   moves inward, and a weapon's break point as a kick when the pull passes
//!   it.
//!
//! XInput has no trigger motors, and SDL drives Xbox pads through XInput on
//! Windows, so `SDL_RumbleGamepadTriggers` fails there. The levels go out
//! through `Windows.Gaming.Input` instead ([`host`]). Reading the pad and its
//! two body motors stay with SDL or XInput. A `Windows.Gaming.Input` write
//! sets all four motors, so it carries the body levels too, and it follows
//! every body write that could have cleared the triggers.
//!
//! `Windows.Gaming.Input` drives the motors only while a window of this
//! process has focus.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use super::playstation::{self, Trigger, Triggers};
use super::ps5_trigger::{self, Intensity};
use super::{Feedback, Motors, PADS, PadConnection, PadState, lock};

/// `LARP_XBOX_TRIGGERS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Off,
    /// The title's own trigger levels only.
    Game,
    /// Those, and its PS5 trigger effects as vibration.
    Full,
    /// Fixed effects on both triggers, to check a pad ([`test_effects`]).
    Test,
}

fn parse_mode(raw: Option<&str>) -> Mode {
    let value = raw.map(str::trim).unwrap_or_default();
    let is = |words: &[&str]| words.iter().any(|w| value.eq_ignore_ascii_case(w));
    if is(&["0", "off", "false", "no"]) {
        Mode::Off
    } else if is(&["game"]) {
        Mode::Game
    } else if is(&["test"]) {
        Mode::Test
    } else {
        Mode::Full
    }
}

/// The menu's switch: off, on, or not touched since the start.
static SWITCH: AtomicU8 = AtomicU8::new(UNTOUCHED);
const UNTOUCHED: u8 = 2;

/// Turns the triggers on or off while the game runs.
pub(crate) fn set_on(on: bool) {
    SWITCH.store(u8::from(on), Ordering::Release);
    if !on && !playstation::enabled() {
        // Nothing captures the title's effects now; an old one must not play
        // when the triggers come back on.
        playstation::clear_effects();
    }
}

fn switched(started: Mode, switch: u8) -> Mode {
    match switch {
        0 => Mode::Off,
        1 if started == Mode::Off => Mode::Full,
        _ => started,
    }
}

fn mode() -> Mode {
    static STARTED: LazyLock<Mode> =
        LazyLock::new(|| parse_mode(std::env::var("LARP_XBOX_TRIGGERS").ok().as_deref()));
    switched(*STARTED, SWITCH.load(Ordering::Acquire))
}

fn parse_strength(raw: Option<&str>) -> f32 {
    f32::from(playstation::encode_intensity(Intensity::parse(raw).unwrap_or(Intensity::Strong))) / 100.0
}

/// `LARP_XBOX_TRIGGER_STRENGTH`, 0 to 1.
fn strength() -> f32 {
    static STRENGTH: LazyLock<f32> =
        LazyLock::new(|| parse_strength(std::env::var("LARP_XBOX_TRIGGER_STRENGTH").ok().as_deref()));
    *STRENGTH
}

/// Whether trigger motors are driven at all.
pub(super) fn enabled() -> bool {
    cfg!(windows) && mode() != Mode::Off
}

/// Whether the title's PS5 trigger effects are wanted for Xbox pads.
pub(super) fn wants_effects() -> bool {
    cfg!(windows) && mode() == Mode::Full
}

/// A brake pedal's resistance on the left, a gun trigger on the right.
fn test_effects() -> Triggers {
    Triggers {
        left: playstation::title_presets::resistance(playstation::title_presets::VEH_BRAKE_HEAVY),
        right: ps5_trigger::encode(ps5_trigger::Trigger::Weapon { start: 2, end: 6, strength: 8 }),
    }
}

/// A pad as the last poll read it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Live {
    connection: PadConnection,
    state: PadState,
    /// Our menu has the pad: its pulls are not the title's.
    blocked: bool,
}

static LIVE: Mutex<[Option<Live>; PADS]> = Mutex::new([None; PADS]);

/// The pads as this poll read them.
pub(super) fn polled(
    connections: &[Option<PadConnection>; PADS],
    pads: &[Option<PadState>; PADS],
    blocked: bool,
) {
    if !enabled() {
        return;
    }
    *lock(&LIVE) = std::array::from_fn(|slot| {
        // The native HID backend drives PlayStation pads; a script's pad has no motors.
        let connection = connections[slot]
            .filter(|c| matches!(c, PadConnection::XInput | PadConnection::Sdl(_)))?;
        Some(Live { connection, state: pads[slot]?, blocked })
    });
}

/// A resisted trigger is felt for about this long after it last moved inward.
const MOTION_FADE_MS: f32 = 90.0;
/// Inward travel that counts as moving, above a held finger's tremor.
const MOTION_STEP: f32 = 0.02;
/// Resistance at full strength, below a kick so the two can be told apart.
const RESISTANCE_LEVEL: f32 = 0.6;
/// Entering a zone at least this much stronger than the last is felt as a bump.
const BUMP_RISE: u8 = 2;
const BUMP: Duration = Duration::from_millis(35);
/// A weapon's break.
const KICK: Duration = Duration::from_millis(50);
/// The weakest kick that is still clearly one.
const KICK_MIN: f32 = 0.6;
/// How far back over the break point the trigger comes before it can break again.
const REARM: f32 = 0.08;
/// Vibration up to this rate (Hz) is pulsed; the motor cannot follow a faster
/// one, which is felt as a steady buzz.
const PULSE_MAX_HZ: u8 = 20;

/// One trigger's effect as an impulse trigger can play it.
#[derive(Default)]
struct Feel {
    /// Mode and shape of the effect playing (not its strength, which the
    /// title may vary while it holds).
    shape: Option<(u8, u16, u8)>,
    since: Option<Instant>,
    /// Where the pull last counted as moving inward, and when.
    anchor: f32,
    moved: Option<Instant>,
    /// The strength of the zone the pull was in.
    zone: u8,
    /// A weapon's trigger is in front of its break point.
    armed: bool,
    kick: Option<(Instant, f32)>,
}

impl Feel {
    /// The motor level, 0 to 1, for `effect` (the DualSense's bytes) with the
    /// trigger pulled to `pull` (0 to 1).
    fn level(&mut self, effect: &Trigger, pull: f32, now: Instant) -> f32 {
        let pull = if pull.is_finite() { pull.clamp(0.0, 1.0) } else { 0.0 };
        let mask = u16::from_le_bytes([effect[1], effect[2]]) & 0x3FF;
        // A DualSense numbers ten zones along the pull.
        let zone = ((pull * 10.0) as usize).min(9);
        let here = if matches!(effect[0], 0x21 | 0x26) && mask & (1 << zone) != 0 {
            let packed = u32::from_le_bytes([effect[3], effect[4], effect[5], effect[6]]);
            ((packed >> (3 * zone)) & 7) as u8 + 1
        } else {
            0
        };
        let breaks_at = (effect[0] == 0x25 && mask != 0)
            .then(|| (mask.trailing_zeros() as f32 / 10.0, mask.ilog2() as f32 / 10.0));

        let shape = match effect[0] {
            0x21 => Some((0x21, 0, 0)),
            0x25 => Some((0x25, mask, 0)),
            0x26 => Some((0x26, 0, effect[9])),
            _ => None,
        };
        if shape != self.shape {
            // A trigger already past the new break point does not kick.
            *self = Feel {
                shape,
                since: Some(now),
                anchor: pull,
                zone: here,
                armed: breaks_at.is_some_and(|(_, end)| pull < end),
                ..Feel::default()
            };
        }
        let pressing = pull >= self.anchor + MOTION_STEP;
        if pressing {
            self.moved = Some(now);
            self.anchor = pull;
        } else if pull < self.anchor {
            self.anchor = pull;
        }
        let was = std::mem::replace(&mut self.zone, here);
        if shape.is_none() || pull <= 0.0 {
            // Released: the trigger is back in front of any break point.
            self.armed = breaks_at.is_some();
            self.kick = None;
            return 0.0;
        }

        let steady = match effect[0] {
            0x21 => {
                let force = f32::from(here) / 8.0 * RESISTANCE_LEVEL;
                if here >= was + BUMP_RISE && pull >= self.anchor {
                    self.kick = Some((now + BUMP, f32::from(here) / 8.0));
                }
                let faded = self.moved.map_or(0.0, |at| {
                    (-(now.duration_since(at).as_secs_f32() * 1000.0) / MOTION_FADE_MS).exp()
                });
                force * faded
            }
            0x25 => {
                let force = f32::from((effect[3] & 7) + 1) / 8.0;
                let (start, end) = breaks_at.unwrap_or((1.0, 1.0));
                if self.armed && pull >= end {
                    self.armed = false;
                    self.kick = Some((now + KICK, force.max(KICK_MIN)));
                } else if pull < end - REARM {
                    self.armed = true;
                }
                if self.armed && pull >= start {
                    // Slack being taken up, stronger towards the break.
                    force * (0.12 + 0.2 * (pull - start) / (end - start).max(0.1))
                } else {
                    0.0
                }
            }
            _ => {
                let hz = effect[9];
                let beat = self.since.map_or(0.0, |at| now.duration_since(at).as_secs_f32()) * f32::from(hz);
                let on = hz > PULSE_MAX_HZ || beat.fract() < 0.5;
                if on { f32::from(here) / 8.0 } else { 0.0 }
            }
        };
        match self.kick {
            Some((until, kick)) if now < until => steady.max(kick),
            _ => {
                self.kick = None;
                steady
            }
        }
    }
}

/// Motor levels, 0 to 1.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Levels {
    low: f32,
    high: f32,
    left: f32,
    right: f32,
}

/// Where the levels go.
trait Output: Send {
    /// Looks for pads now and then, so that one is known when it is needed.
    fn look(&mut self, live: &[Option<Live>; PADS], now: Instant);
    /// Sets all four motors of the pad in `slot`; `false` when it has none
    /// we can reach.
    fn set(&mut self, slot: usize, live: &[Option<Live>; PADS], levels: Levels) -> bool;
}

/// Steps between still and full. Finer ones are not felt and would only add
/// traffic, which costs a Bluetooth pad input latency.
const STEPS: f32 = 32.0;
/// Shortest time between two writes to a pad, but for a stop.
const GAP: Duration = Duration::from_millis(16);
/// A level that holds is written again this often: the pad drops it when the
/// window loses focus.
const REFRESH: Duration = Duration::from_millis(250);
/// The body motors are written by another thread within this time, which may
/// clear the triggers.
const BODY_SETTLES: Duration = Duration::from_millis(10);
/// Wait before a pad that could not be reached is tried again.
const RETRY: Duration = Duration::from_millis(100);

#[derive(Default)]
struct Slot {
    connection: Option<PadConnection>,
    /// The title's last trigger and body levels.
    triggers: Motors,
    body: Motors,
    /// When to write again because the body motors were.
    rewrite: Option<Instant>,
    feel: [Feel; 2],
    /// Levels the pad runs now, and when they were written.
    sent: Option<(Levels, Instant)>,
    retry: Option<Instant>,
}

/// Runs the trigger motors; belongs to the rumble thread.
pub(super) struct Driver {
    slots: [Slot; PADS],
    output: Box<dyn Output>,
}

impl Driver {
    /// Starts even with the triggers off: the menu can turn them on later.
    pub(super) fn start() -> Option<Driver> {
        tracing::info!(
            mode = ?mode(),
            strength = strength(),
            "impulse triggers: for Xbox pads (LARP_XBOX_TRIGGERS, LARP_XBOX_TRIGGER_STRENGTH)"
        );
        #[cfg(windows)]
        return Some(Driver::over(Box::new(host::Gamepads::default())));
        #[cfg(not(windows))]
        None
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    fn over(output: Box<dyn Output>) -> Driver {
        Driver { slots: Default::default(), output }
    }

    /// The title asked for these trigger levels.
    pub(super) fn triggers(&mut self, slot: usize, levels: Motors) {
        self.slots[slot].triggers = levels;
    }

    /// The body motors were just asked to run at these levels.
    pub(super) fn body(&mut self, slot: usize, levels: Motors, now: Instant) {
        self.slots[slot].body = levels;
        self.slots[slot].rewrite = Some(now + BODY_SETTLES);
    }

    pub(super) fn tick(&mut self, now: Instant) {
        let mode = mode();
        let live = *lock(&LIVE);
        if mode == Mode::Off {
            return self.rest(&live, now);
        }
        let effects = match mode {
            Mode::Full if Feedback::current().enabled() => playstation::title_effects(),
            Mode::Test => test_effects(),
            _ => Triggers::default(),
        };
        self.run(&live, effects, strength(), now);
    }

    /// Turned off: stops triggers that still run, then leaves the pads alone.
    fn rest(&mut self, live: &[Option<Live>; PADS], now: Instant) {
        if self.slots.iter().any(|slot| slot.sent.is_some()) {
            self.run(live, Triggers::default(), 0.0, now);
        }
    }

    fn run(&mut self, live: &[Option<Live>; PADS], effects: Triggers, strength: f32, now: Instant) {
        self.output.look(live, now);
        for (index, slot) in self.slots.iter_mut().enumerate() {
            let connection = live[index].map(|pad| pad.connection);
            if connection != slot.connection {
                *slot = Slot { connection, triggers: slot.triggers, body: slot.body, ..Slot::default() };
            }
            let Some(pad) = live[index] else { continue };
            let (left, right) = slot.triggers.speeds();
            let pulls = if pad.blocked {
                [0.0; 2]
            } else {
                [pad.state.left_trigger, pad.state.right_trigger]
            };
            let mut level = |side: usize, own: u16, effect: &Trigger| {
                let felt = slot.feel[side].level(effect, pulls[side], now);
                (unit(own).max(felt) * strength * STEPS).round() / STEPS
            };
            let (left, right) = (level(0, left, &effects.left), level(1, right, &effects.right));
            let (low, high) = slot.body.speeds();
            let wanted = Levels { low: unit(low), high: unit(high), left, right };

            let still = left == 0.0 && right == 0.0;
            let rewrite = slot.rewrite.is_some_and(|at| now >= at);
            if rewrite {
                slot.rewrite = None;
            }
            let due = match slot.sent {
                // Triggers at rest: the pad is the ordinary rumble's alone.
                None => !still,
                Some((sent, at)) => {
                    let age = now.duration_since(at);
                    let stop = still && (sent.left, sent.right) != (0.0, 0.0);
                    if rewrite && age < GAP && !stop {
                        slot.rewrite = Some(at + GAP);
                    }
                    stop || age >= GAP && (rewrite || sent != wanted) || age >= REFRESH
                }
            };
            if !due || slot.retry.is_some_and(|at| now < at) {
                continue;
            }
            if self.output.set(index, live, wanted) {
                slot.retry = None;
                slot.sent = (!still).then_some((wanted, now));
            } else {
                slot.retry = Some(now + RETRY);
                slot.sent = None;
            }
        }
    }
}

fn unit(speed: u16) -> f32 {
    f32::from(speed) / f32::from(u16::MAX)
}

/// Whether a pad read as `a` through SDL or XInput can be the one read as `b`
/// through `Windows.Gaming.Input`, a moment apart.
#[cfg_attr(not(windows), allow(dead_code))]
fn same_pad(a: &PadState, b: &PadState) -> bool {
    let near = |x: f32, y: f32| (x - y).abs() <= 0.15;
    a.buttons == b.buttons
        && near(a.left_trigger, b.left_trigger)
        && near(a.right_trigger, b.right_trigger)
        && near(a.left_x, b.left_x)
        && near(a.left_y, b.left_y)
        && near(a.right_x, b.right_x)
        && near(a.right_y, b.right_y)
}

/// Which of the pads `there` is the one in a slot that reads `state`: the only
/// one when that slot's is the only pad, else the only one that reads the
/// same, and only while the pad is being used (idle pads all read alike).
#[cfg_attr(not(windows), allow(dead_code))]
fn pick(state: &PadState, only_slot: bool, there: &[Option<PadState>]) -> Option<usize> {
    if only_slot && there.len() == 1 {
        return Some(0);
    }
    if !state.pressed() {
        return None;
    }
    let mut same = there
        .iter()
        .enumerate()
        .filter(|(_, other)| other.is_some_and(|other| same_pad(state, &other)));
    match (same.next(), same.next()) {
        (Some((index, _)), None) => Some(index),
        _ => None,
    }
}

/// Stops the triggers before the process ends.
pub(super) fn stop() {
    #[cfg(windows)]
    host::stop();
}

/// Pads through `Windows.Gaming.Input`.
#[cfg(windows)]
mod host {
    use std::sync::TryLockError;
    use std::sync::atomic::{AtomicBool, Ordering};

    use windows::Gaming::Input::{Gamepad, GamepadVibration};

    use super::*;

    /// Between two looks at which pads there are.
    const LOOK: Duration = Duration::from_secs(1);
    /// Our 14 buttons, which are `GamepadButtons`' own bits; the rest are paddles.
    const BUTTONS: u32 = 0x3FFF;

    /// Per slot, the pad found for the connection in it.
    static BOUND: Mutex<[Option<(PadConnection, Gamepad)>; PADS]> = Mutex::new([const { None }; PADS]);
    static STOPPING: AtomicBool = AtomicBool::new(false);

    #[derive(Default)]
    pub(super) struct Gamepads {
        pads: Vec<Gamepad>,
        looked: Option<Instant>,
        /// `Windows.Gaming.Input` failed (said once).
        failed: bool,
    }

    fn list() -> windows::core::Result<Vec<Gamepad>> {
        let pads = Gamepad::Gamepads()?;
        (0..pads.Size()?).map(|i| pads.GetAt(i)).collect()
    }

    fn read(pad: &Gamepad) -> Option<PadState> {
        let r = pad.GetCurrentReading().ok()?;
        Some(PadState {
            buttons: r.Buttons.0 & BUTTONS,
            left_trigger: r.LeftTrigger as f32,
            right_trigger: r.RightTrigger as f32,
            left_x: r.LeftThumbstickX as f32,
            left_y: r.LeftThumbstickY as f32,
            right_x: r.RightThumbstickX as f32,
            right_y: r.RightThumbstickY as f32,
        })
    }

    impl Output for Gamepads {
        fn look(&mut self, live: &[Option<Live>; PADS], now: Instant) {
            if live.iter().all(Option::is_none)
                || self.looked.is_some_and(|at| now.duration_since(at) < LOOK)
            {
                return;
            }
            self.looked = Some(now);
            match list() {
                Ok(pads) => self.pads = pads,
                Err(e) => {
                    self.pads.clear();
                    if !std::mem::replace(&mut self.failed, true) {
                        tracing::warn!(error = %e, "impulse triggers: Windows.Gaming.Input lists no pads; the triggers stay still");
                    }
                }
            }
            for (slot, bound) in lock(&BOUND).iter_mut().enumerate() {
                if bound.as_ref().is_some_and(|(connection, pad)| {
                    live[slot].is_none_or(|l| l.connection != *connection) || !self.pads.contains(pad)
                }) {
                    *bound = None;
                }
            }
        }

        fn set(&mut self, slot: usize, live: &[Option<Live>; PADS], levels: Levels) -> bool {
            let Some(pad) = live[slot] else { return false };
            let mut bound = lock(&BOUND);
            // Under the lock: after `stop` has its turn nothing starts again.
            if STOPPING.load(Ordering::Acquire) {
                return false;
            }
            if bound[slot].as_ref().is_none_or(|(connection, _)| *connection != pad.connection) {
                bound[slot] = None;
                let free: Vec<&Gamepad> = self
                    .pads
                    .iter()
                    .filter(|pad| !bound.iter().flatten().any(|(_, taken)| taken == *pad))
                    .collect();
                let only_slot = live.iter().flatten().count() == 1;
                let there: Vec<_> = free.iter().map(|pad| read(pad)).collect();
                let Some(index) = pick(&pad.state, only_slot, &there) else {
                    return false;
                };
                bound[slot] = Some((pad.connection, free[index].clone()));
                tracing::info!(slot, "impulse triggers: driving this pad's trigger motors");
            }
            let Some((_, target)) = &bound[slot] else { return false };
            let vibration = GamepadVibration {
                LeftMotor: levels.low.into(),
                RightMotor: levels.high.into(),
                LeftTrigger: levels.left.into(),
                RightTrigger: levels.right.into(),
            };
            match target.SetVibration(vibration) {
                Ok(()) => true,
                Err(e) => {
                    if !std::mem::replace(&mut self.failed, true) {
                        tracing::warn!(slot, error = %e, "impulse triggers: a pad refused its trigger levels");
                    }
                    bound[slot] = None;
                    false
                }
            }
        }
    }

    pub(super) fn stop() {
        STOPPING.store(true, Ordering::Release);
        // A crash may have stopped the thread that holds the lock.
        let mut bound = match BOUND.try_lock() {
            Ok(bound) => bound,
            Err(TryLockError::Poisoned(bound)) => bound.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        for (_, pad) in bound.iter_mut().filter_map(Option::take) {
            let _ = pad.SetVibration(GamepadVibration::default());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ps5_trigger::{Trigger as Effect, encode};

    const TICK: Duration = Duration::from_millis(2);

    /// Pulls from `from` to `to` in `ms`; the level at every tick.
    fn pull(feel: &mut Feel, effect: Effect, now: &mut Instant, from: f32, to: f32, ms: u32) -> Vec<f32> {
        let effect = encode(effect);
        let ticks = ms / 2;
        (1..=ticks)
            .map(|i| {
                *now += TICK;
                feel.level(&effect, from + (to - from) * i as f32 / ticks as f32, *now)
            })
            .collect()
    }

    fn peak(levels: &[f32]) -> f32 {
        levels.iter().copied().fold(0.0, f32::max)
    }

    #[test]
    fn a_weapon_kicks_once_at_its_break_and_again_after_it_is_let_back() {
        let gun = Effect::Weapon { start: 2, end: 6, strength: 8 };
        let (mut feel, mut now) = (Feel::default(), Instant::now());
        assert_eq!(peak(&pull(&mut feel, gun, &mut now, 0.0, 0.18, 40)), 0.0);
        let slack = pull(&mut feel, gun, &mut now, 0.2, 0.58, 80);
        assert!(slack[0] > 0.0 && slack.last() > slack.first() && peak(&slack) < 0.4, "{slack:?}");
        assert_eq!(peak(&pull(&mut feel, gun, &mut now, 0.58, 0.7, 20)), 1.0);
        // Held past the break: the kick ends and nothing follows.
        pull(&mut feel, gun, &mut now, 0.7, 0.7, 60);
        assert_eq!(peak(&pull(&mut feel, gun, &mut now, 0.7, 1.0, 100)), 0.0);
        // Not far enough back to break again.
        pull(&mut feel, gun, &mut now, 1.0, 0.57, 20);
        assert!(peak(&pull(&mut feel, gun, &mut now, 0.57, 0.8, 20)) < 0.4);
        pull(&mut feel, gun, &mut now, 0.8, 0.4, 20);
        assert_eq!(peak(&pull(&mut feel, gun, &mut now, 0.4, 0.8, 20)), 1.0);
    }

    #[test]
    fn a_pull_within_one_tick_still_kicks_but_a_weapon_drawn_with_the_trigger_down_does_not() {
        let gun = encode(Effect::Weapon { start: 2, end: 6, strength: 1 });
        let start = Instant::now();
        let mut feel = Feel::default();
        assert_eq!(feel.level(&gun, 0.0, start), 0.0);
        assert_eq!(feel.level(&gun, 1.0, start + TICK), KICK_MIN);
        let mut held = Feel::default();
        assert_eq!(held.level(&gun, 1.0, start), 0.0);
        assert_eq!(held.level(&gun, 1.0, start + TICK), 0.0);
    }

    #[test]
    fn resistance_is_felt_while_pressing_and_fades_when_held_or_let_go() {
        let brake = Effect::Feedback { position: 0, strength: 8 };
        let (mut feel, mut now) = (Feel::default(), Instant::now());
        pull(&mut feel, brake, &mut now, 0.0, 0.3, 60);
        let pressing = pull(&mut feel, brake, &mut now, 0.3, 0.6, 60);
        assert!(peak(&pressing[20..]) > 0.5, "{pressing:?}");
        let held = pull(&mut feel, brake, &mut now, 0.6, 0.6, 500);
        assert!(*held.last().unwrap() < 0.01);
        assert!(peak(&pull(&mut feel, brake, &mut now, 0.6, 0.1, 100)) < 0.01);
        // Weaker resistance, weaker buzz.
        let light = Effect::Feedback { position: 0, strength: 2 };
        let (mut feel, mut now) = (Feel::default(), Instant::now());
        pull(&mut feel, light, &mut now, 0.0, 0.3, 60);
        let light = pull(&mut feel, light, &mut now, 0.3, 0.6, 60);
        assert!(peak(&light) > 0.0 && peak(&light) < peak(&pressing) / 2.0);
    }

    #[test]
    fn a_wall_inside_the_pull_is_felt_as_a_bump() {
        let notch = Effect::MultiFeedback([0, 0, 0, 0, 0, 0, 0, 8, 0, 0]);
        let (mut feel, mut now) = (Feel::default(), Instant::now());
        assert_eq!(peak(&pull(&mut feel, notch, &mut now, 0.0, 0.68, 60)), 0.0);
        assert_eq!(peak(&pull(&mut feel, notch, &mut now, 0.68, 0.75, 10)), 1.0);
    }

    #[test]
    fn slow_vibration_pulses_and_fast_vibration_is_steady_from_its_zone_on() {
        let slow = Effect::Vibration { position: 4, amplitude: 8, frequency: 10 };
        let (mut feel, mut now) = (Feel::default(), Instant::now());
        assert_eq!(peak(&pull(&mut feel, slow, &mut now, 0.3, 0.3, 100)), 0.0);
        let levels = pull(&mut feel, slow, &mut now, 0.5, 0.5, 1000);
        let beats = levels.windows(2).filter(|w| w[0] == 0.0 && w[1] == 1.0).count();
        assert!((9..=10).contains(&beats), "{beats} beats in a second");
        let fast = Effect::Vibration { position: 4, amplitude: 4, frequency: 40 };
        let levels = pull(&mut feel, fast, &mut now, 0.5, 0.5, 100);
        assert!(levels.iter().all(|&l| l == 0.5), "{levels:?}");
    }

    #[test]
    fn no_effect_a_released_trigger_and_bad_readings_are_still() {
        let now = Instant::now();
        let mut feel = Feel::default();
        for effect in [[0; 11], encode(Effect::Off)] {
            assert_eq!(feel.level(&effect, 1.0, now), 0.0);
        }
        let buzz = encode(Effect::Vibration { position: 0, amplitude: 8, frequency: 40 });
        assert_eq!(feel.level(&buzz, 0.0, now), 0.0);
        assert_eq!(feel.level(&buzz, f32::NAN, now), 0.0);
    }

    type Writes = std::sync::Arc<Mutex<Vec<(usize, Levels)>>>;

    struct Recorder(Writes, bool);

    impl Output for Recorder {
        fn look(&mut self, _: &[Option<Live>; PADS], _: Instant) {}
        fn set(&mut self, slot: usize, _: &[Option<Live>; PADS], levels: Levels) -> bool {
            lock(&self.0).push((slot, levels));
            self.1
        }
    }

    fn driver(reachable: bool) -> (Driver, Writes) {
        let writes = Writes::default();
        (Driver::over(Box::new(Recorder(writes.clone(), reachable))), writes)
    }

    fn xbox(right_trigger: f32) -> [Option<Live>; PADS] {
        let state = PadState { right_trigger, ..PadState::default() };
        [Some(Live { connection: PadConnection::Sdl(1), state, blocked: false }), None, None, None]
    }

    fn motors(a: u16, b: u16) -> Motors {
        Feedback::default().motors(a, b)
    }

    #[test]
    fn the_menu_switch_keeps_the_started_mode_and_turning_off_stops_the_motors_once() {
        for started in [Mode::Off, Mode::Game, Mode::Full, Mode::Test] {
            assert_eq!(switched(started, UNTOUCHED), started);
            assert_eq!(switched(started, 0), Mode::Off);
        }
        assert_eq!(switched(Mode::Off, 1), Mode::Full);
        assert_eq!(switched(Mode::Game, 1), Mode::Game);
        assert_eq!(switched(Mode::Test, 1), Mode::Test);

        let (mut driver, writes) = driver(true);
        let (live, now) = (xbox(1.0), Instant::now());
        driver.rest(&live, now);
        assert!(lock(&writes).is_empty(), "off from the start leaves the pad alone");
        driver.triggers(0, motors(0, u16::MAX));
        driver.run(&live, Triggers::default(), 1.0, now);
        assert_eq!(lock(&writes).last().unwrap().1.right, 1.0);
        for ms in 1..600 {
            driver.rest(&live, now + Duration::from_millis(ms));
        }
        let writes = lock(&writes);
        assert_eq!(writes.len(), 2);
        assert_eq!((writes[1].1.left, writes[1].1.right), (0.0, 0.0));
    }

    #[test]
    fn the_titles_trigger_levels_reach_the_pad_with_its_body_levels_and_stop() {
        let (mut driver, writes) = driver(true);
        let start = Instant::now();
        let none = Triggers::default();
        driver.body(0, motors(u16::MAX, 0), start);
        driver.run(&xbox(0.0), none, 1.0, start);
        assert!(lock(&writes).is_empty(), "body rumble alone is not ours to write");
        driver.triggers(0, motors(0, u16::MAX));
        driver.run(&xbox(0.0), none, 0.5, start + TICK);
        let on = Levels { low: 1.0, high: 0.0, left: 0.0, right: 0.5 };
        assert_eq!(*lock(&writes), [(0, on)]);
        driver.triggers(0, motors(0, 0));
        driver.run(&xbox(0.0), none, 0.5, start + 2 * TICK);
        assert_eq!(lock(&writes)[1..], [(0, Levels { right: 0.0, ..on })]);
        driver.run(&xbox(0.0), none, 0.5, start + 2 * REFRESH);
        assert_eq!(lock(&writes).len(), 2, "a stopped pad is left alone");
    }

    #[test]
    fn a_held_level_is_refreshed_and_follows_a_body_write_without_flooding_the_pad() {
        let (mut driver, writes) = driver(true);
        let start = Instant::now();
        driver.triggers(0, motors(0, u16::MAX));
        let mut run = |from: u32, to: u32, body: Option<u32>| {
            let before = lock(&writes).len();
            for tick in from..to {
                let now = start + tick * TICK;
                if body == Some(tick) {
                    driver.body(0, motors(u16::MAX, 0), now);
                }
                driver.run(&xbox(1.0), Triggers::default(), 1.0, now);
            }
            lock(&writes).len() - before
        };
        assert_eq!(run(0, 500, None), 4, "once, then every 250 ms");
        // The new body level at once, then again once the other thread wrote it.
        assert_eq!(run(510, 530, Some(510)), 2);
        assert_eq!(lock(&writes).last().unwrap().1.low, 1.0);
    }

    #[test]
    fn an_unreachable_pad_is_retried_slowly_and_an_empty_slot_never() {
        let (mut driver, writes) = driver(false);
        let start = Instant::now();
        driver.triggers(0, motors(0, u16::MAX));
        driver.triggers(1, motors(0, u16::MAX));
        for tick in 0..250 {
            driver.run(&xbox(1.0), Triggers::default(), 1.0, start + tick * TICK);
        }
        assert_eq!(lock(&writes).len(), 5);
        assert!(lock(&writes).iter().all(|(slot, _)| *slot == 0));
    }

    #[test]
    fn effects_play_on_the_pull_of_the_trigger_they_are_for_unless_our_menu_has_the_pad() {
        let (mut driver, writes) = driver(true);
        let effects = test_effects();
        let start = Instant::now();
        driver.run(&xbox(0.0), effects, 1.0, start);
        let mut menu = xbox(1.0);
        menu[0].as_mut().unwrap().blocked = true;
        driver.run(&menu, effects, 1.0, start + TICK);
        assert!(lock(&writes).is_empty());
        driver.run(&xbox(1.0), effects, 1.0, start + 2 * TICK);
        assert_eq!(*lock(&writes), [(0, Levels { right: 1.0, ..Levels::default() })]);
    }

    #[test]
    fn a_pad_is_found_by_being_the_only_one_or_by_what_it_reads() {
        let idle = PadState::default();
        let pulled = PadState { right_trigger: 0.8, ..idle };
        let nearly = PadState { right_trigger: 0.72, ..idle };
        assert_eq!(pick(&idle, true, &[Some(idle)]), Some(0));
        assert_eq!(pick(&idle, true, &[]), None);
        assert_eq!(pick(&idle, false, &[Some(idle)]), None, "idle pads read alike");
        assert_eq!(pick(&pulled, false, &[Some(idle), Some(nearly)]), Some(1));
        assert_eq!(pick(&pulled, false, &[Some(pulled), Some(nearly)]), None);
        assert_eq!(pick(&PadState { buttons: super::super::A, ..pulled }, false, &[Some(pulled)]), None);
    }

    #[test]
    fn settings_parse() {
        for (raw, mode) in [
            (None, Mode::Full),
            (Some(""), Mode::Full),
            (Some("1"), Mode::Full),
            (Some(" OFF "), Mode::Off),
            (Some("0"), Mode::Off),
            (Some("game"), Mode::Game),
            (Some("test"), Mode::Test),
        ] {
            assert_eq!(parse_mode(raw), mode, "{raw:?}");
        }
        assert_eq!(parse_strength(None), 1.0);
        assert_eq!(parse_strength(Some("50")), 0.5);
        assert_eq!(parse_strength(Some("off")), 0.0);
        assert_eq!(parse_strength(Some("loud")), 1.0);
    }
}
