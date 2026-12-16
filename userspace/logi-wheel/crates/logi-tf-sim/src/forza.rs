// SPDX-License-Identifier: GPL-2.0-only
//! Forza Horizon "Data Out" UDP telemetry.
//!
//! Forza Horizon 4, 5 and 6 emit one fixed packet per rendered frame once
//! Data Out is switched on (Settings > HUD and Gameplay > Data Out, with an
//! IP address and a port of the user's choosing). The packet is 324 bytes,
//! packed and little-endian. Horizon 6's layout is published by the vendor
//! ("Forza Horizon 6 Data Out Documentation", support.forza.net), and it
//! is the layout Horizon 4 and 5 already used: the 232-byte "sled" block
//! every Forza title shares, twelve Horizon-only bytes, then the "dash"
//! block. The fields read here, from the packet start:
//!
//! | offset | field                 | type    | unit                    |
//! |--------|-----------------------|---------|-------------------------|
//! | 0      | IsRaceOn              | s32     | 1 driving, 0 otherwise  |
//! | 4      | TimestampMS           | u32     | ms, wraps               |
//! | 8      | EngineMaxRpm          | f32     | rpm                     |
//! | 16     | CurrentEngineRpm      | f32     | rpm                     |
//! | 20     | AccelerationX, Y, Z   | f32 x 3 | m/s^2, car's own axes   |
//! | 68     | NormalizedSuspensionTravel[4] | f32 x 4 | 0 droop .. 1 bump |
//! | 84     | TireSlipRatio[4]      | f32 x 4 | FL FR RL RR, normalized |
//! | 132    | WheelInPuddle[4]      | s32 x 4 | nonzero in standing water |
//! | 148    | SurfaceRumble[4]      | f32 x 4 | FL FR RL RR             |
//! | 224    | DrivetrainType        | s32     | 0 FWD, 1 RWD, 2 AWD     |
//! | 228    | NumCylinders          | s32     | 6 in a six-cylinder car |
//! | 256    | Speed                 | f32     | m/s                     |
//! | 315    | Accel                 | u8      | 0..255                  |
//! | 316    | Brake                 | u8      | 0..255                  |
//! | 317    | Clutch                | u8      | 0..255                  |
//! | 318    | HandBrake             | u8      | 0..255                  |
//! | 319    | Gear                  | u8      | see [`gear_from_wire`]  |
//!
//! The documented fields end at byte 322; byte 323 is padding.
//!
//! The packet carries the redline (`EngineMaxRpm`), so [`parse`] is pure.
//! Two things cannot be read from one packet, and [`Decoder`] adds them by
//! watching consecutive ones: the rev limiter, which the game places below
//! that redline, and an impact, which can be over in a single packet.
//!
//! Forza has no default Data Out port, and its documentation warns off
//! 5200 through 5300 because the game binds its own sockets there. The
//! daemon therefore listens on a port of its own, [`DEFAULT_PORT`], and the
//! user types that number into the game.
//!
//! Checked against two recordings of Horizon 6 (2026-12-16, 27 minutes,
//! three cars, about 60 packets a second): the length, the gear origin and
//! every field in the table behave as described here. The numbers quoted
//! below as "seen" are from those recordings. What is still a judgement is
//! called out where it is made (how slip, surface rumble and impacts are
//! scaled).

use crate::telemetry::Telemetry;

/// Game id for the Forza Horizon titles that share this packet.
pub const ID: &str = "forza-horizon";
/// Default Data Out listen port. Forza has none of its own; this one sits
/// beside the daemon's other ports and clear of the 5200-5300 range the
/// game's documentation says to avoid.
pub const DEFAULT_PORT: u16 = 20778;

/// The Horizon packet length (Horizon 4, 5 and 6).
pub const PACKET_LEN: usize = 324;

const OFF_IS_RACE_ON: usize = 0;
const OFF_TIMESTAMP_MS: usize = 4;
const OFF_MAX_RPM: usize = 8;
const OFF_RPM: usize = 16;
/// Three f32, x y z.
const OFF_ACCELERATION: usize = 20;
/// Four f32, front left, front right, rear left, rear right.
const OFF_SUSPENSION_TRAVEL: usize = 68;
/// Four f32, front left, front right, rear left, rear right.
const OFF_SLIP_RATIO: usize = 84;
/// Four s32, in the same wheel order.
const OFF_IN_PUDDLE: usize = 132;
/// Four f32, in the same wheel order.
const OFF_SURFACE_RUMBLE: usize = 148;
const OFF_DRIVETRAIN: usize = 224;
const OFF_CYLINDERS: usize = 228;
const OFF_SPEED: usize = 256;
const OFF_ACCEL: usize = 315;
const OFF_BRAKE: usize = 316;
const OFF_CLUTCH: usize = 317;
const OFF_HANDBRAKE: usize = 318;
const OFF_GEAR: usize = 319;

/// `DrivetrainType` values, from the vendor's documentation.
const DRIVETRAIN_FWD: i32 = 0;
const DRIVETRAIN_RWD: i32 = 1;

/// Reject engine rates above this as not a real Data Out sample.
const RPM_CEILING: f32 = 30_000.0;

/// The gear byte while reverse is selected.
const WIRE_GEAR_REVERSE: u8 = 0;

/// `TireSlipRatio` at which the traction layer is at full strength.
///
/// The game does not cap the ratio near 1: a launch runs to 10 and beyond,
/// and values past 100 were seen. Treating 2 as fully broken away, as this
/// decoder first did, left the layer at full strength for most of the time
/// it was audible at all.
const SLIP_FULL_RATIO: f32 = 4.0;

/// `TireSlipRatio` of a wheel that has stopped turning, as a magnitude.
/// Stopped wheels read -6.1 to -7.1 at every speed seen.
const LOCK_FULL_RATIO: f32 = 6.0;
/// Brake or handbrake travel below this is a resting foot, not braking.
const LOCK_MIN_PEDAL: f32 = 0.05;
/// Below this speed, in m/s, the ratio is the quotient of two small
/// numbers and a stopped wheel is simply a stopped car.
const LOCK_MIN_SPEED: f32 = 2.0;

/// `NormalizedSuspensionTravel` at or below which a wheel is hanging at
/// full droop. In the air all four read exactly 0.
const DROOP_TRAVEL: f32 = 0.001;

const STANDARD_GRAVITY: f32 = 9.806_65;
/// Acceleration below this is driving, not an impact. Horizon's cars
/// corner and brake at up to 3 g; hits and hard landings start above that.
const IMPACT_MIN_G: f32 = 4.0;
/// The game clips acceleration at about 20 g; nothing real is above this.
const IMPACT_CEILING_G: f32 = 25.0;
/// How long [`Decoder`] goes on reporting an impact. Most last under
/// 100 ms and some a single packet, while the daemon reads only the newest
/// packet of each of its 50 ms blocks, so an unheld impact is often never
/// seen.
const IMPACT_HOLD_MS: u32 = 100;

/// Throttle above which a falling engine speed can be the limiter's doing.
const LIMITER_MIN_THROTTLE: f32 = 0.9;
/// The limiter is not looked for below this fraction of `EngineMaxRpm`.
/// It was seen cutting at 0.92 to 0.95 depending on the car.
const LIMITER_MIN_FRACTION: f32 = 0.8;
/// A packet-to-packet fall in engine speed of at least this fraction, at
/// full throttle, is a cut.
const LIMITER_CUT_FRACTION: f32 = 0.004;
/// Two cuts are the limiter when they start this close together, in time
/// and in engine speed. The limiter cuts about ten times a second, always
/// from the same engine speed; wheelspin that finds grip also drops the
/// revs at full throttle, but not twice from the same place.
const LIMITER_BOUNCE_MS: u32 = 300;
const LIMITER_PEAK_TOLERANCE: f32 = 0.01;
/// How long the limiter stays reported after its last confirmed cut, which
/// bridges the climb back up between two cuts.
const LIMITER_HOLD_MS: u32 = 250;
/// Packets further apart than this are not consecutive (a pause, a menu).
const STREAM_GAP_MS: u32 = 200;

fn f32_at(pkt: &[u8], off: usize) -> Option<f32> {
    Some(f32::from_le_bytes(pkt.get(off..off + 4)?.try_into().ok()?))
}

fn i32_at(pkt: &[u8], off: usize) -> Option<i32> {
    Some(i32::from_le_bytes(pkt.get(off..off + 4)?.try_into().ok()?))
}

fn u32_at(pkt: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(pkt.get(off..off + 4)?.try_into().ok()?))
}

/// The four per-wheel f32 starting at `off`, in FL FR RL RR order. A value
/// that is not a number reads as zero, which for both fields read this way
/// means "nothing happening at that wheel".
fn wheels_at(pkt: &[u8], off: usize) -> [f32; 4] {
    let mut out = [0.0; 4];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = f32_at(pkt, off + i * 4).filter(|v| v.is_finite()).unwrap_or(0.0);
    }
    out
}

/// A pedal byte as 0..1.
fn pedal(pkt: &[u8], off: usize) -> f32 {
    pkt.get(off).map_or(0.0, |v| f32::from(*v) / 255.0)
}

/// Forza's gear byte in the normalized form (negative reverse, 0 neutral,
/// 1.. forward).
///
/// The vendor's documentation says only "current gear". That 0 is reverse
/// and 1 upward are the forward gears is the convention every published
/// Data Out reader uses. Anything past tenth gear reads as neutral here:
/// readers report 11 while no gear is engaged, and a value this decoder
/// cannot name is safer as "no gear" than as a gear nobody selected, since
/// the shift effect ignores changes into and out of neutral.
fn gear_from_wire(wire: u8) -> i8 {
    match wire {
        0 => -1,
        1..=10 => wire as i8,
        _ => 0,
    }
}

/// Driven-wheel slip as 0 none .. 1 fully broken away.
///
/// `TireSlipRatio` is normalized by the game so that 0 is full grip and a
/// magnitude above 1 is loss of grip. A tyre working below its limit has
/// not let go at all, so the level starts at the limit rather than at
/// zero: a ratio of 1 is 0 here and [`SLIP_FULL_RATIO`] or more is 1.
/// Feeding the raw ratio instead would buzz through every ordinary
/// acceleration.
///
/// Only a wheel turning faster than the road counts. A locked wheel under
/// braking reads about -7, and that is not the driven axle breaking
/// traction; counted as such, it was a fifth of everything this layer
/// played. In reverse the sign is the other way round.
///
/// Only the driven axle counts, chosen by `DrivetrainType`; a value the
/// documentation does not name is treated as all four wheels driven.
fn driven_wheel_slip(pkt: &[u8], reversing: bool) -> f32 {
    let ratios = wheels_at(pkt, OFF_SLIP_RATIO);
    let driven: &[f32] = match i32_at(pkt, OFF_DRIVETRAIN) {
        Some(DRIVETRAIN_FWD) => &ratios[..2],
        Some(DRIVETRAIN_RWD) => &ratios[2..],
        _ => &ratios,
    };
    let spinning = if reversing { -1.0 } else { 1.0 };
    let worst = driven.iter().fold(0.0f32, |acc, r| acc.max(r * spinning));
    ((worst - 1.0) / (SLIP_FULL_RATIO - 1.0)).clamp(0.0, 1.0)
}

/// How far the worst wheel is towards locked, 0 turning freely enough to
/// grip .. 1 stopped.
///
/// The same `TireSlipRatio` as [`driven_wheel_slip`], read the other way:
/// a wheel turning slower than the road. Like slip it starts at the grip
/// limit, a ratio of -1, and reaches 1 at [`LOCK_FULL_RATIO`]. Any wheel
/// counts, driven or not.
///
/// Only with the brake or the handbrake on. Lifting off in a low gear and
/// a slide both pass the limit for a moment with neither applied (about
/// 5 seconds in 27 minutes of the recordings), and those are not a
/// lock-up. Not in the air either, where a braked wheel stops at once and
/// means nothing.
fn wheel_lock(pkt: &[u8], reversing: bool, speed: f32) -> f32 {
    let braking = pedal(pkt, OFF_BRAKE).max(pedal(pkt, OFF_HANDBRAKE)) >= LOCK_MIN_PEDAL;
    if !braking || speed.abs() < LOCK_MIN_SPEED || airborne(pkt) {
        return 0.0;
    }
    let dragging = if reversing { 1.0 } else { -1.0 };
    let ratios = wheels_at(pkt, OFF_SLIP_RATIO);
    let worst = ratios.iter().fold(0.0f32, |acc, r| acc.max(r * dragging));
    ((worst - 1.0) / (LOCK_FULL_RATIO - 1.0)).clamp(0.0, 1.0)
}

/// Share of the wheels in standing water, 0 none .. 1 all four.
///
/// Horizon 6 sends a flag per wheel, 0 or 1. Any nonzero value counts, so
/// a title that sent a depth here instead would still read as wet.
fn water(pkt: &[u8]) -> f32 {
    let wet = (0..4).filter(|i| i32_at(pkt, OFF_IN_PUDDLE + i * 4).is_some_and(|v| v != 0));
    wet.count() as f32 / 4.0
}

/// Whether all four wheels are hanging at full droop, which is what the
/// suspension does with no ground under it. Every jump in the recordings
/// read this way from takeoff to landing, 0.1 to 4.5 seconds, and so did
/// the car lying on its roof, which is just as far from the road surface.
fn airborne(pkt: &[u8]) -> bool {
    (0..4).all(|i| {
        f32_at(pkt, OFF_SUSPENSION_TRAVEL + i * 4).is_some_and(|travel| travel <= DROOP_TRAVEL)
    })
}

/// This packet's acceleration in g where it is past anything driving
/// produces ([`IMPACT_MIN_G`]), otherwise 0.
///
/// Data Out has no collision flag. Acceleration serves: hitting a wall and
/// landing a jump both stand far clear of cornering and braking.
fn impact_g(pkt: &[u8]) -> f32 {
    let axis = |i: usize| f32_at(pkt, OFF_ACCELERATION + i * 4).unwrap_or(0.0);
    let g = (axis(0).powi(2) + axis(1).powi(2) + axis(2).powi(2)).sqrt() / STANDARD_GRAVITY;
    // Written so that a NaN fails the test and reads as no impact.
    if g >= IMPACT_MIN_G {
        g.min(IMPACT_CEILING_G)
    } else {
        0.0
    }
}

/// Surface roughness as 0 smooth .. 1 coarse: the mean of the four wheels'
/// `SurfaceRumble`, each taken as a magnitude and capped at 1.
///
/// The documentation gives the field no range, only that it is the
/// non-dimensional value the game feeds its own controller rumble, so the
/// cap is this decoder's and the level may want tuning once someone has
/// driven with it (the `effect_road_bumps` gain is there for that).
fn surface_roughness(pkt: &[u8]) -> f32 {
    let rumble = wheels_at(pkt, OFF_SURFACE_RUMBLE);
    rumble.iter().map(|r| r.abs().min(1.0)).sum::<f32>() / 4.0
}

/// Parse one Forza Horizon Data Out packet, on its own.
///
/// The daemon reads through [`Decoder`], which adds what takes more than
/// one packet to know.
///
/// Returns the [`ID`] and a sample, or `None` for a wrong length, a packet
/// sent while not driving (`IsRaceOn == 0`), or one with no usable engine
/// data.
pub fn parse(pkt: &[u8]) -> Option<(&'static str, Telemetry)> {
    if pkt.len() != PACKET_LEN {
        return None;
    }
    if i32_at(pkt, OFF_IS_RACE_ON)? == 0 {
        return None;
    }
    let rpm = f32_at(pkt, OFF_RPM)?;
    let max_rpm = f32_at(pkt, OFF_MAX_RPM)?;
    let speed = f32_at(pkt, OFF_SPEED)?;

    if !speed.is_finite() {
        return None;
    }
    // Both tests are written so that a NaN fails them and is rejected.
    let rpm_ok = (0.0..=RPM_CEILING).contains(&rpm);
    let redline_ok = max_rpm > 0.0 && max_rpm <= RPM_CEILING;
    if !rpm_ok || !redline_ok {
        return None;
    }
    let wire_gear = *pkt.get(OFF_GEAR)?;
    Some((
        ID,
        Telemetry {
            rpm,
            max_rpm,
            throttle: pedal(pkt, OFF_ACCEL),
            speed,
            gear: gear_from_wire(wire_gear),
            brake: pedal(pkt, OFF_BRAKE),
            clutch: pedal(pkt, OFF_CLUTCH),
            wheel_slip: driven_wheel_slip(pkt, wire_gear == WIRE_GEAR_REVERSE),
            airborne: airborne(pkt),
            surface_roughness: surface_roughness(pkt),
            impact_g: impact_g(pkt),
            wheel_lock: wheel_lock(pkt, wire_gear == WIRE_GEAR_REVERSE, speed),
            water: water(pkt),
            cylinders: cylinders(pkt),
            // Data Out has no pit limiter, no ABS or traction lamp and no
            // DRS, so those stay inert.
            ..Default::default()
        },
    ))
}

/// The engine's cylinder count, or 0 for a value no piston engine has
/// (an electric car, or a field this title fills differently).
fn cylinders(pkt: &[u8]) -> u8 {
    match i32_at(pkt, OFF_CYLINDERS) {
        Some(n @ 1..=16) => n as u8,
        _ => 0,
    }
}

/// The engine as the previous packet reported it.
struct Engine {
    at_ms: u32,
    wire_gear: u8,
    rpm: f32,
}

/// A fall in engine speed at full throttle that may be the limiter's.
struct Cut {
    at_ms: u32,
    /// Engine speed the fall started from.
    from_rpm: f32,
    /// Whether the engine has picked up again since.
    recovered: bool,
}

/// Forza Horizon Data Out, with what only consecutive packets show.
///
/// **The rev limiter.** The game cuts well below the `EngineMaxRpm` it
/// sends, at 0.92 to 0.95 of it depending on the car, and the engine then
/// bounces a few percent under that about ten times a second. Engine speed
/// against the redline therefore never finds this limiter. Its signature
/// does: at full throttle, in one gear, the revs fall, recover and fall
/// again from the same place. That is reported as
/// [`Telemetry::rev_limiter`].
///
/// **Impacts.** [`parse`] reports one for the packet it is in; this holds
/// it for [`IMPACT_HOLD_MS`] so that the daemon gets to see it.
///
/// Time is the packet's own `TimestampMS`, so a replayed recording decodes
/// exactly as the live game did.
#[derive(Default)]
pub struct Decoder {
    engine: Option<Engine>,
    cut: Option<Cut>,
    limiter_seen_ms: Option<u32>,
    /// When the held impact began, and its strength in g.
    impact: Option<(u32, f32)>,
}

impl Decoder {
    /// Forget everything (called when a stream is torn down).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Parse one packet; see [`parse`] for what is rejected.
    pub fn parse(&mut self, pkt: &[u8]) -> Option<(&'static str, Telemetry)> {
        let (id, mut tel) = parse(pkt)?;
        let now_ms = u32_at(pkt, OFF_TIMESTAMP_MS)?;
        tel.rev_limiter = self.on_the_limiter(now_ms, *pkt.get(OFF_GEAR)?, &tel);
        tel.impact_g = self.held_impact(now_ms, tel.impact_g);
        Some((id, tel))
    }

    fn on_the_limiter(&mut self, now_ms: u32, wire_gear: u8, tel: &Telemetry) -> bool {
        let previous = self.engine.replace(Engine { at_ms: now_ms, wire_gear, rpm: tel.rpm });
        let flat_out = tel.throttle >= LIMITER_MIN_THROTTLE
            && tel.rpm >= tel.max_rpm * LIMITER_MIN_FRACTION;
        let previous = match previous {
            Some(p)
                if flat_out
                    && p.wire_gear == wire_gear
                    && now_ms.wrapping_sub(p.at_ms) <= STREAM_GAP_MS =>
            {
                p
            }
            _ => {
                self.cut = None;
                self.limiter_seen_ms = None;
                return false;
            }
        };

        if self.cut.as_ref().is_some_and(|c| now_ms.wrapping_sub(c.at_ms) > LIMITER_BOUNCE_MS) {
            self.cut = None;
        }
        if tel.rpm < previous.rpm * (1.0 - LIMITER_CUT_FRACTION) {
            match &self.cut {
                // Still the fall already noted.
                Some(c) if !c.recovered => {}
                earlier => {
                    let same_place = earlier.as_ref().is_some_and(|c| {
                        (previous.rpm - c.from_rpm).abs() <= c.from_rpm * LIMITER_PEAK_TOLERANCE
                    });
                    if same_place {
                        self.limiter_seen_ms = Some(now_ms);
                    }
                    self.cut =
                        Some(Cut { at_ms: now_ms, from_rpm: previous.rpm, recovered: false });
                }
            }
        } else if tel.rpm > previous.rpm {
            if let Some(c) = &mut self.cut {
                c.recovered = true;
            }
        }
        self.limiter_seen_ms.is_some_and(|seen| now_ms.wrapping_sub(seen) < LIMITER_HOLD_MS)
    }

    fn held_impact(&mut self, now_ms: u32, g: f32) -> f32 {
        match self.impact {
            Some((at_ms, held)) if now_ms.wrapping_sub(at_ms) < IMPACT_HOLD_MS && held >= g => held,
            _ => {
                self.impact = (g > 0.0).then_some((now_ms, g));
                g
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_f32(pkt: &mut [u8], off: usize, v: f32) {
        pkt[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn put_i32(pkt: &mut [u8], off: usize, v: i32) {
        pkt[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn put_wheels(pkt: &mut [u8], off: usize, v: [f32; 4]) {
        for (i, w) in v.into_iter().enumerate() {
            put_f32(pkt, off + i * 4, w);
        }
    }

    /// A driving packet with known engine values, in third gear, the car
    /// resting on its suspension, and everything else zero.
    fn packet(rpm: f32, max_rpm: f32, accel: u8, speed: f32) -> Vec<u8> {
        let mut pkt = vec![0u8; PACKET_LEN];
        put_i32(&mut pkt, OFF_IS_RACE_ON, 1);
        put_wheels(&mut pkt, OFF_SUSPENSION_TRAVEL, [0.5; 4]);
        pkt[OFF_GEAR] = 3;
        put_f32(&mut pkt, OFF_MAX_RPM, max_rpm);
        put_f32(&mut pkt, OFF_RPM, rpm);
        put_f32(&mut pkt, OFF_SPEED, speed);
        pkt[OFF_ACCEL] = accel;
        pkt
    }

    #[test]
    fn the_cylinder_count_is_passed_on_when_it_is_one_an_engine_can_have() {
        let with = |n: i32| {
            let mut pkt = packet(3000.0, 7000.0, 128, 20.0);
            put_i32(&mut pkt, OFF_CYLINDERS, n);
            parse(&pkt).unwrap().1.cylinders
        };
        assert_eq!(with(6), 6, "as recorded from a six-cylinder car in Horizon 6");
        assert_eq!(with(0), 0, "an electric car has none");
        assert_eq!(with(-1), 0);
        assert_eq!(with(400), 0);
    }

    /// The offsets, derived a second time from the vendor's field list
    /// rather than copied from the constants: each entry is a field's size
    /// in bytes, in documented order. If a constant above is mistyped, this
    /// is the test that says which.
    #[test]
    fn the_offsets_follow_from_the_published_field_order() {
        // (name, size); only the names the decoder reads are looked up.
        let mut fields: Vec<(&str, usize)> = vec![
            ("IsRaceOn", 4),
            ("TimestampMS", 4),
            ("EngineMaxRpm", 4),
            ("EngineIdleRpm", 4),
            ("CurrentEngineRpm", 4),
        ];
        // Acceleration, velocity, angular velocity (x y z each), then yaw,
        // pitch, roll.
        fields.extend(std::iter::repeat(("motion", 4)).take(12));
        fields.extend(std::iter::repeat(("NormalizedSuspensionTravel", 4)).take(4));
        fields.extend(std::iter::repeat(("TireSlipRatio", 4)).take(4));
        fields.extend(std::iter::repeat(("WheelRotationSpeed", 4)).take(4));
        fields.extend(std::iter::repeat(("WheelOnRumbleStrip", 4)).take(4));
        fields.extend(std::iter::repeat(("WheelInPuddle", 4)).take(4));
        fields.extend(std::iter::repeat(("SurfaceRumble", 4)).take(4));
        fields.extend(std::iter::repeat(("TireSlipAngle", 4)).take(4));
        fields.extend(std::iter::repeat(("TireCombinedSlip", 4)).take(4));
        fields.extend(std::iter::repeat(("SuspensionTravelMeters", 4)).take(4));
        fields.extend([
            ("CarOrdinal", 4),
            ("CarClass", 4),
            ("CarPerformanceIndex", 4),
            ("DrivetrainType", 4),
            ("NumCylinders", 4),
            ("CarGroup", 4),
            ("SmashableVelDiff", 4),
            ("SmashableMass", 4),
            ("PositionX", 4),
            ("PositionY", 4),
            ("PositionZ", 4),
            ("Speed", 4),
            ("Power", 4),
            ("Torque", 4),
        ]);
        fields.extend(std::iter::repeat(("TireTemp", 4)).take(4));
        fields.extend([
            ("Boost", 4),
            ("Fuel", 4),
            ("DistanceTraveled", 4),
            ("BestLap", 4),
            ("LastLap", 4),
            ("CurrentLap", 4),
            ("CurrentRaceTime", 4),
            ("LapNumber", 2),
            ("RacePosition", 1),
            ("Accel", 1),
            ("Brake", 1),
            ("Clutch", 1),
            ("HandBrake", 1),
            ("Gear", 1),
            ("Steer", 1),
            ("NormalizedDrivingLine", 1),
            ("NormalizedAIBrakeDifference", 1),
        ]);
        assert_eq!(fields.len(), 88, "the documentation lists 88 fields");

        let offset_of = |name: &str| -> usize {
            let mut off = 0;
            for (n, size) in &fields {
                if *n == name {
                    return off;
                }
                off += size;
            }
            panic!("{name} is not in the field list");
        };
        assert_eq!(offset_of("IsRaceOn"), OFF_IS_RACE_ON);
        assert_eq!(offset_of("TimestampMS"), OFF_TIMESTAMP_MS);
        assert_eq!(offset_of("EngineMaxRpm"), OFF_MAX_RPM);
        assert_eq!(offset_of("CurrentEngineRpm"), OFF_RPM);
        // The first of the twelve motion fields is AccelerationX.
        assert_eq!(offset_of("motion"), OFF_ACCELERATION);
        assert_eq!(offset_of("NormalizedSuspensionTravel"), OFF_SUSPENSION_TRAVEL);
        assert_eq!(offset_of("TireSlipRatio"), OFF_SLIP_RATIO);
        assert_eq!(offset_of("WheelInPuddle"), OFF_IN_PUDDLE);
        assert_eq!(offset_of("SurfaceRumble"), OFF_SURFACE_RUMBLE);
        assert_eq!(offset_of("DrivetrainType"), OFF_DRIVETRAIN);
        assert_eq!(offset_of("NumCylinders"), OFF_CYLINDERS);
        assert_eq!(offset_of("Speed"), OFF_SPEED);
        assert_eq!(offset_of("Accel"), OFF_ACCEL);
        assert_eq!(offset_of("Brake"), OFF_BRAKE);
        assert_eq!(offset_of("Clutch"), OFF_CLUTCH);
        assert_eq!(offset_of("HandBrake"), OFF_HANDBRAKE);
        assert_eq!(offset_of("Gear"), OFF_GEAR);

        // The documented fields come to 323 bytes; the packet is 324.
        let documented: usize = fields.iter().map(|(_, size)| size).sum();
        assert_eq!(documented + 1, PACKET_LEN);
    }

    #[test]
    fn a_driving_packet_parses() {
        let (id, t) = parse(&packet(5200.0, 7500.0, 255, 41.5)).unwrap();
        assert_eq!(id, ID);
        assert_eq!(t.rpm, 5200.0);
        assert_eq!(t.max_rpm, 7500.0, "the redline comes from the packet");
        assert_eq!(t.throttle, 1.0);
        assert!((t.speed - 41.5).abs() < 1e-6);
    }

    #[test]
    fn the_pedals_scale_from_a_byte() {
        let mut pkt = packet(3000.0, 7000.0, 128, 20.0);
        pkt[OFF_BRAKE] = 51;
        pkt[OFF_CLUTCH] = 255;
        let (_, t) = parse(&pkt).unwrap();
        assert!((t.throttle - 128.0 / 255.0).abs() < 1e-6);
        assert!((t.brake - 0.2).abs() < 1e-6);
        assert_eq!(t.clutch, 1.0);

        let (_, lifted) = parse(&packet(3000.0, 7000.0, 0, 20.0)).unwrap();
        assert_eq!((lifted.throttle, lifted.brake, lifted.clutch), (0.0, 0.0, 0.0));
    }

    #[test]
    fn gear_is_rebased_so_that_zero_is_neutral() {
        for (wire, want) in [(0u8, -1i8), (1, 1), (6, 6), (10, 10), (11, 0), (66, 0), (255, 0)] {
            let mut pkt = packet(3000.0, 7000.0, 100, 20.0);
            pkt[OFF_GEAR] = wire;
            let (_, t) = parse(&pkt).unwrap();
            assert_eq!(t.gear, want, "wire gear {wire}");
        }
    }

    #[test]
    fn menus_wrong_lengths_and_dead_engines_are_rejected() {
        let mut stopped = packet(3000.0, 7000.0, 100, 20.0);
        put_i32(&mut stopped, OFF_IS_RACE_ON, 0);
        assert!(parse(&stopped).is_none(), "IsRaceOn 0");

        assert!(parse(&[]).is_none(), "empty");
        let good = packet(3000.0, 7000.0, 100, 20.0);
        assert!(parse(&good[..PACKET_LEN - 1]).is_none(), "323 bytes");
        let mut long = good.clone();
        long.push(0);
        assert!(parse(&long).is_none(), "325 bytes");
        // The other Forza formats must not be read with Horizon's offsets:
        // Motorsport 7's sled and dash, and Motorsport (2023)'s dash.
        for len in [232, 311, 331] {
            let mut other = vec![0u8; len];
            put_i32(&mut other, OFF_IS_RACE_ON, 1);
            put_f32(&mut other, OFF_MAX_RPM, 7000.0);
            put_f32(&mut other, OFF_RPM, 3000.0);
            assert!(parse(&other).is_none(), "{len} bytes");
        }

        assert!(parse(&packet(3000.0, 0.0, 100, 20.0)).is_none(), "no redline");
        assert!(parse(&packet(-1.0, 7000.0, 100, 20.0)).is_none(), "negative rpm");
        assert!(parse(&packet(40_000.0, 7000.0, 100, 20.0)).is_none(), "absurd rpm");
        assert!(parse(&packet(3000.0, 40_000.0, 100, 20.0)).is_none(), "absurd redline");
        assert!(parse(&packet(f32::NAN, 7000.0, 100, 20.0)).is_none(), "NaN rpm");
        assert!(parse(&packet(3000.0, f32::NAN, 100, 20.0)).is_none(), "NaN redline");
        assert!(parse(&packet(3000.0, 7000.0, 100, f32::INFINITY)).is_none(), "infinite speed");
    }

    #[test]
    fn an_idling_engine_at_rest_is_a_valid_sample() {
        // Stationary on the start line: the stream must open here, not wait
        // for the car to move.
        let (_, t) = parse(&packet(850.0, 7000.0, 0, 0.0)).unwrap();
        assert_eq!(t.rpm, 850.0);
        assert_eq!(t.speed, 0.0);
    }

    #[test]
    fn slip_below_the_limit_of_grip_is_no_slip() {
        for ratio in [0.0, 0.3, -0.6, 1.0, -1.0] {
            let mut pkt = packet(5000.0, 7000.0, 255, 30.0);
            put_i32(&mut pkt, OFF_DRIVETRAIN, 2);
            put_wheels(&mut pkt, OFF_SLIP_RATIO, [ratio; 4]);
            let (_, t) = parse(&pkt).unwrap();
            assert_eq!(t.wheel_slip, 0.0, "ratio {ratio}");
        }
    }

    #[test]
    fn slip_past_the_limit_rises_to_one_and_stops_there() {
        for (ratio, want) in [(2.5, 0.5), (SLIP_FULL_RATIO, 1.0), (9.0, 1.0), (110.0, 1.0)] {
            let mut pkt = packet(5000.0, 7000.0, 255, 30.0);
            put_i32(&mut pkt, OFF_DRIVETRAIN, 2);
            put_wheels(&mut pkt, OFF_SLIP_RATIO, [ratio; 4]);
            let (_, t) = parse(&pkt).unwrap();
            assert!((t.wheel_slip - want).abs() < 1e-6, "ratio {ratio} gave {}", t.wheel_slip);
        }
    }

    #[test]
    fn a_locked_wheel_is_not_the_driven_axle_breaking_traction() {
        // What hard braking looked like in the recordings.
        let mut pkt = packet(3000.0, 7000.0, 0, 30.0);
        put_i32(&mut pkt, OFF_DRIVETRAIN, 2);
        put_wheels(&mut pkt, OFF_SLIP_RATIO, [-7.0; 4]);
        let (_, t) = parse(&pkt).unwrap();
        assert_eq!(t.wheel_slip, 0.0);
    }

    #[test]
    fn a_wheel_stopped_under_braking_is_a_lock_up() {
        // One front wheel part of the way there, then stopped, as the
        // recordings had it; the others still gripping.
        for (ratio, want) in [(-0.6, 0.0), (-1.0, 0.0), (-3.5, 0.5), (-6.1, 1.0), (-7.1, 1.0)] {
            let mut pkt = packet(3000.0, 7000.0, 0, 30.0);
            pkt[OFF_BRAKE] = 140;
            put_wheels(&mut pkt, OFF_SLIP_RATIO, [ratio, -0.4, -0.5, -0.2]);
            let (_, t) = parse(&pkt).unwrap();
            assert!((t.wheel_lock - want).abs() < 1e-6, "ratio {ratio} gave {}", t.wheel_lock);
        }
    }

    #[test]
    fn the_handbrake_locks_wheels_as_well_as_the_pedal_does() {
        let mut pkt = packet(3000.0, 7000.0, 0, 30.0);
        pkt[OFF_HANDBRAKE] = 255;
        put_wheels(&mut pkt, OFF_SLIP_RATIO, [-0.3, -0.3, -7.0, -6.8]);
        let (_, t) = parse(&pkt).unwrap();
        assert_eq!(t.wheel_lock, 1.0);
    }

    #[test]
    fn a_slow_wheel_is_only_a_lock_up_on_the_ground_under_brakes_at_speed() {
        let stopped = |change: fn(&mut Vec<u8>)| {
            let mut pkt = packet(3000.0, 7000.0, 0, 30.0);
            pkt[OFF_BRAKE] = 255;
            put_wheels(&mut pkt, OFF_SLIP_RATIO, [-7.0; 4]);
            change(&mut pkt);
            parse(&pkt).unwrap().1.wheel_lock
        };
        assert_eq!(stopped(|_| {}), 1.0);
        // Engine braking in a low gear, or a slide.
        assert_eq!(stopped(|pkt| pkt[OFF_BRAKE] = 0), 0.0, "no brake applied");
        assert_eq!(stopped(|pkt| put_wheels(pkt, OFF_SUSPENSION_TRAVEL, [0.0; 4])), 0.0, "in the air");
        assert_eq!(stopped(|pkt| put_f32(pkt, OFF_SPEED, 0.5)), 0.0, "at a standstill");
        // Wheelspin against the brake is the other effect's.
        assert_eq!(stopped(|pkt| put_wheels(pkt, OFF_SLIP_RATIO, [9.0; 4])), 0.0, "spinning");
    }

    #[test]
    fn in_reverse_a_locked_wheel_reads_positive() {
        let mut pkt = packet(3000.0, 7000.0, 0, -8.0);
        pkt[OFF_GEAR] = WIRE_GEAR_REVERSE;
        pkt[OFF_BRAKE] = 255;
        put_wheels(&mut pkt, OFF_SLIP_RATIO, [7.0; 4]);
        assert_eq!(parse(&pkt).unwrap().1.wheel_lock, 1.0);

        put_wheels(&mut pkt, OFF_SLIP_RATIO, [-7.0; 4]);
        assert_eq!(parse(&pkt).unwrap().1.wheel_lock, 0.0);
    }

    #[test]
    fn water_is_the_share_of_wheels_standing_in_it() {
        let mut pkt = packet(3000.0, 7000.0, 100, 20.0);
        assert_eq!(parse(&pkt).unwrap().1.water, 0.0);

        put_i32(&mut pkt, OFF_IN_PUDDLE, 1);
        put_i32(&mut pkt, OFF_IN_PUDDLE + 8, 1);
        assert_eq!(parse(&pkt).unwrap().1.water, 0.5);

        for wheel in 0..4 {
            put_i32(&mut pkt, OFF_IN_PUDDLE + wheel * 4, 1);
        }
        assert_eq!(parse(&pkt).unwrap().1.water, 1.0);

        // A depth rather than a flag, as other Forza titles document it.
        put_wheels(&mut pkt, OFF_IN_PUDDLE, [0.25, 0.0, 0.0, 0.0]);
        assert_eq!(parse(&pkt).unwrap().1.water, 0.25);
    }

    #[test]
    fn in_reverse_a_spinning_wheel_reads_negative() {
        let mut pkt = packet(5000.0, 7000.0, 255, 5.0);
        put_i32(&mut pkt, OFF_DRIVETRAIN, 2);
        pkt[OFF_GEAR] = WIRE_GEAR_REVERSE;
        put_wheels(&mut pkt, OFF_SLIP_RATIO, [-9.0; 4]);
        let (_, spinning) = parse(&pkt).unwrap();
        assert_eq!(spinning.wheel_slip, 1.0);

        put_wheels(&mut pkt, OFF_SLIP_RATIO, [9.0; 4]);
        let (_, braking) = parse(&pkt).unwrap();
        assert_eq!(braking.wheel_slip, 0.0);
    }

    #[test]
    fn only_the_driven_axle_counts_as_traction_loss() {
        let fronts_spinning = [5.0, 5.0, 0.0, 0.0];
        let rears_spinning = [0.0, 0.0, 5.0, 5.0];
        let cases = [
            (DRIVETRAIN_FWD, fronts_spinning, 1.0),
            (DRIVETRAIN_FWD, rears_spinning, 0.0),
            (DRIVETRAIN_RWD, rears_spinning, 1.0),
            (DRIVETRAIN_RWD, fronts_spinning, 0.0),
            (2, fronts_spinning, 1.0),
            (2, rears_spinning, 1.0),
            // A drivetrain the documentation does not name: every wheel.
            (7, [0.0, 0.0, 0.0, 5.0], 1.0),
        ];
        for (drivetrain, ratios, want) in cases {
            let mut pkt = packet(5000.0, 7000.0, 255, 30.0);
            put_i32(&mut pkt, OFF_DRIVETRAIN, drivetrain);
            put_wheels(&mut pkt, OFF_SLIP_RATIO, ratios);
            let (_, t) = parse(&pkt).unwrap();
            assert_eq!(t.wheel_slip, want, "drivetrain {drivetrain} ratios {ratios:?}");
        }
    }

    #[test]
    fn one_spinning_driven_wheel_is_enough() {
        let mut pkt = packet(5000.0, 7000.0, 255, 30.0);
        put_i32(&mut pkt, OFF_DRIVETRAIN, DRIVETRAIN_RWD);
        put_wheels(&mut pkt, OFF_SLIP_RATIO, [0.0, 0.0, 0.2, 6.0]);
        let (_, t) = parse(&pkt).unwrap();
        assert_eq!(t.wheel_slip, 1.0);
    }

    #[test]
    fn surface_roughness_is_the_mean_of_the_four_wheels() {
        let cases = [
            ([0.0; 4], 0.0),
            ([0.4; 4], 0.4),
            // Two wheels on the rough, two on the road.
            ([0.8, 0.0, 0.8, 0.0], 0.4),
            // A sign is a direction, not an absence.
            ([-0.4; 4], 0.4),
            // Each wheel caps at 1 before the mean, so one wild value
            // cannot stand in for four.
            ([50.0, 0.0, 0.0, 0.0], 0.25),
            ([50.0; 4], 1.0),
        ];
        for (rumble, want) in cases {
            let mut pkt = packet(5000.0, 7000.0, 255, 30.0);
            put_wheels(&mut pkt, OFF_SURFACE_RUMBLE, rumble);
            let (_, t) = parse(&pkt).unwrap();
            assert!(
                (t.surface_roughness - want).abs() < 1e-6,
                "rumble {rumble:?} gave {}",
                t.surface_roughness
            );
        }
    }

    #[test]
    fn a_wheel_value_that_is_not_a_number_reads_as_nothing() {
        let mut pkt = packet(5000.0, 7000.0, 255, 30.0);
        put_i32(&mut pkt, OFF_DRIVETRAIN, 2);
        put_wheels(&mut pkt, OFF_SLIP_RATIO, [f32::NAN, f32::INFINITY, 0.0, 0.0]);
        put_wheels(&mut pkt, OFF_SURFACE_RUMBLE, [f32::NAN, f32::NEG_INFINITY, 0.0, 0.0]);
        let (_, t) = parse(&pkt).unwrap();
        assert_eq!(t.wheel_slip, 0.0);
        assert_eq!(t.surface_roughness, 0.0);
    }

    #[test]
    fn what_data_out_does_not_carry_stays_inert() {
        // Every byte set, so that anything read from the wrong place would
        // show up as a lit flag.
        let mut pkt = vec![0xFFu8; PACKET_LEN];
        put_i32(&mut pkt, OFF_IS_RACE_ON, 1);
        put_f32(&mut pkt, OFF_MAX_RPM, 7000.0);
        put_f32(&mut pkt, OFF_RPM, 3000.0);
        put_f32(&mut pkt, OFF_SPEED, 20.0);
        let (_, t) = parse(&pkt).unwrap();
        assert!(!t.pit_limiter);
        assert!(!t.abs_active);
        assert!(!t.traction_control);
        assert!(!t.drs_active);
        // Carried, but every one of them is not a number here.
        assert!(!t.airborne);
        assert_eq!(t.impact_g, 0.0);
    }

    #[test]
    fn all_four_wheels_at_full_droop_is_airborne() {
        let mut pkt = packet(5000.0, 7000.0, 255, 40.0);
        assert!(!parse(&pkt).unwrap().1.airborne, "resting on its suspension");

        put_wheels(&mut pkt, OFF_SUSPENSION_TRAVEL, [0.0; 4]);
        assert!(parse(&pkt).unwrap().1.airborne);

        // Cresting a rise unloads one axle; the other is still on the road.
        put_wheels(&mut pkt, OFF_SUSPENSION_TRAVEL, [0.0, 0.0, 0.3, 0.2]);
        assert!(!parse(&pkt).unwrap().1.airborne);
    }

    fn put_acceleration(pkt: &mut [u8], g: [f32; 3]) {
        for (i, axis) in g.into_iter().enumerate() {
            put_f32(pkt, OFF_ACCELERATION + i * 4, axis * STANDARD_GRAVITY);
        }
    }

    #[test]
    fn acceleration_past_what_driving_produces_is_an_impact() {
        let mut pkt = packet(5000.0, 7000.0, 255, 40.0);
        // Hard cornering while braking: about 3.2 g, still driving.
        put_acceleration(&mut pkt, [2.5, 0.0, -2.0]);
        assert_eq!(parse(&pkt).unwrap().1.impact_g, 0.0);

        // Into a wall.
        put_acceleration(&mut pkt, [0.0, 0.0, -12.0]);
        assert!((parse(&pkt).unwrap().1.impact_g - 12.0).abs() < 1e-3);

        // Landing a jump: the direction does not matter.
        put_acceleration(&mut pkt, [0.0, 6.0, 0.0]);
        assert!((parse(&pkt).unwrap().1.impact_g - 6.0).abs() < 1e-3);

        put_acceleration(&mut pkt, [f32::INFINITY, 0.0, 0.0]);
        assert_eq!(parse(&pkt).unwrap().1.impact_g, IMPACT_CEILING_G);
        put_acceleration(&mut pkt, [f32::NAN, 0.0, 0.0]);
        assert_eq!(parse(&pkt).unwrap().1.impact_g, 0.0);
    }

    /// Feed `decoder` one packet per entry of `rpm`, `step_ms` apart from
    /// `*clock_ms` on, at full throttle with a redline of 10000, and return
    /// what it said about the limiter for each.
    fn rev(decoder: &mut Decoder, clock_ms: &mut u32, step_ms: u32, rpm: &[f32]) -> Vec<bool> {
        rpm.iter()
            .map(|rpm| {
                let mut pkt = packet(*rpm, 10_000.0, 255, 40.0);
                pkt[OFF_TIMESTAMP_MS..OFF_TIMESTAMP_MS + 4].copy_from_slice(&clock_ms.to_le_bytes());
                *clock_ms = clock_ms.wrapping_add(step_ms);
                decoder.parse(&pkt).unwrap().1.rev_limiter
            })
            .collect()
    }

    /// One bounce of the limiter as a car with a redline of 10000 showed
    /// it, a packet every 17 ms.
    const BOUNCE: [f32; 6] = [9480.0, 9360.0, 9200.0, 9120.0, 9090.0, 9290.0];

    #[test]
    fn the_limiter_is_found_by_its_bounce_well_below_the_redline() {
        let mut decoder = Decoder::default();
        let mut clock = 1000;
        let climb = rev(&mut decoder, &mut clock, 17, &[8800.0, 9000.0, 9200.0, 9400.0]);
        assert!(climb.iter().all(|on| !on), "a climbing engine is not on the limiter");

        let first = rev(&mut decoder, &mut clock, 17, &BOUNCE);
        assert!(first.iter().all(|on| !on), "one fall could be anything");

        let second = rev(&mut decoder, &mut clock, 17, &BOUNCE);
        assert_eq!(second, [false, true, true, true, true, true], "the second cut confirms it");

        let third = rev(&mut decoder, &mut clock, 17, &BOUNCE);
        assert!(third.iter().all(|on| *on), "and it holds through the climb between cuts");
    }

    #[test]
    fn the_limiter_is_found_across_a_timestamp_wrap() {
        let mut decoder = Decoder::default();
        let mut clock = u32::MAX - 150;
        rev(&mut decoder, &mut clock, 17, &BOUNCE);
        rev(&mut decoder, &mut clock, 17, &BOUNCE);
        let wrapped = rev(&mut decoder, &mut clock, 17, &BOUNCE);
        assert!(clock < 1000, "the clock was meant to wrap");
        assert!(wrapped.iter().all(|on| *on));
    }

    #[test]
    fn the_limiter_lets_go_once_the_bouncing_stops() {
        let mut decoder = Decoder::default();
        let mut clock = 0;
        rev(&mut decoder, &mut clock, 17, &BOUNCE);
        rev(&mut decoder, &mut clock, 17, &BOUNCE);
        // Held steady just under the cut for half a second.
        let steady = rev(&mut decoder, &mut clock, 17, &[9300.0; 30]);
        assert!(steady[0], "still held just after the last cut");
        assert!(!steady[29], "but not half a second later");
    }

    #[test]
    fn revs_that_fall_twice_from_different_places_are_not_the_limiter() {
        // Wheelspin finding grip, twice: full throttle, revs dropping, but
        // from wherever they happened to be.
        let mut decoder = Decoder::default();
        let mut clock = 0;
        let said = rev(
            &mut decoder,
            &mut clock,
            17,
            &[9400.0, 9200.0, 9000.0, 9050.0, 9100.0, 8900.0, 8700.0, 8750.0, 8500.0, 8300.0],
        );
        assert!(said.iter().all(|on| !on), "{said:?}");
    }

    #[test]
    fn lifting_changing_gear_or_pausing_ends_the_limiter() {
        let limiting = |decoder: &mut Decoder, clock: &mut u32| {
            rev(decoder, clock, 17, &BOUNCE);
            assert!(rev(decoder, clock, 17, &BOUNCE)[5]);
        };
        let at = |clock: u32, gear: u8, accel: u8| {
            let mut pkt = packet(9300.0, 10_000.0, accel, 40.0);
            pkt[OFF_GEAR] = gear;
            pkt[OFF_TIMESTAMP_MS..OFF_TIMESTAMP_MS + 4].copy_from_slice(&clock.to_le_bytes());
            pkt
        };

        let (mut decoder, mut clock) = (Decoder::default(), 0);
        limiting(&mut decoder, &mut clock);
        assert!(!decoder.parse(&at(clock, 3, 100)).unwrap().1.rev_limiter, "lifted");

        let (mut decoder, mut clock) = (Decoder::default(), 0);
        limiting(&mut decoder, &mut clock);
        assert!(!decoder.parse(&at(clock, 4, 255)).unwrap().1.rev_limiter, "changed up");

        let (mut decoder, mut clock) = (Decoder::default(), 0);
        limiting(&mut decoder, &mut clock);
        assert!(!decoder.parse(&at(clock + 5000, 3, 255)).unwrap().1.rev_limiter, "paused");

        let (mut decoder, mut clock) = (Decoder::default(), 0);
        limiting(&mut decoder, &mut clock);
        decoder.reset();
        assert!(!decoder.parse(&at(clock, 3, 255)).unwrap().1.rev_limiter, "reset");
    }

    #[test]
    fn an_impact_that_lasts_one_packet_is_held_long_enough_to_be_read() {
        let at = |clock: u32, g: f32| {
            let mut pkt = packet(5000.0, 7000.0, 255, 40.0);
            pkt[OFF_TIMESTAMP_MS..OFF_TIMESTAMP_MS + 4].copy_from_slice(&clock.to_le_bytes());
            put_acceleration(&mut pkt, [0.0, 0.0, -g]);
            pkt
        };
        let mut decoder = Decoder::default();
        let mut impact = |clock: u32, g: f32| decoder.parse(&at(clock, g)).unwrap().1.impact_g;

        assert_eq!(impact(0, 1.0), 0.0);
        assert!((impact(17, 12.0) - 12.0).abs() < 1e-3);
        // The game is already back to ordinary driving; the hit is still
        // reported, at its strength, until the daemon has had a block to
        // read it in.
        assert!((impact(34, 1.0) - 12.0).abs() < 1e-3);
        assert!((impact(17 + IMPACT_HOLD_MS - 1, 1.0) - 12.0).abs() < 1e-3);
        assert_eq!(impact(17 + IMPACT_HOLD_MS, 1.0), 0.0);

        // A harder one inside the hold replaces it at once.
        assert!((impact(1000, 6.0) - 6.0).abs() < 1e-3);
        assert!((impact(1017, 15.0) - 15.0).abs() < 1e-3);
    }
}
