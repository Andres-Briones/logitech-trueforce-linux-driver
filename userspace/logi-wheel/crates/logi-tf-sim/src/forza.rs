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
//! | 8      | EngineMaxRpm          | f32     | rpm                     |
//! | 16     | CurrentEngineRpm      | f32     | rpm                     |
//! | 84     | TireSlipRatio[4]      | f32 x 4 | FL FR RL RR, normalized |
//! | 148    | SurfaceRumble[4]      | f32 x 4 | FL FR RL RR             |
//! | 224    | DrivetrainType        | s32     | 0 FWD, 1 RWD, 2 AWD     |
//! | 256    | Speed                 | f32     | m/s                     |
//! | 315    | Accel                 | u8      | 0..255                  |
//! | 316    | Brake                 | u8      | 0..255                  |
//! | 317    | Clutch                | u8      | 0..255                  |
//! | 319    | Gear                  | u8      | see [`gear_from_wire`]  |
//!
//! The documented fields end at byte 322; byte 323 is padding.
//!
//! The packet carries the redline (`EngineMaxRpm`), so the parser is pure
//! and needs no running state.
//!
//! Forza has no default Data Out port, and its documentation warns off
//! 5200 through 5300 because the game binds its own sockets there. The
//! daemon therefore listens on a port of its own, [`DEFAULT_PORT`], and the
//! user types that number into the game.
//!
//! UNVERIFIED: this decoder is written from the published layout and has
//! not been run against a live game by this project. The offsets are the
//! vendor's; what is a judgement is called out where it is made (the gear
//! origin, and how slip and surface rumble are scaled).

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
const OFF_MAX_RPM: usize = 8;
const OFF_RPM: usize = 16;
/// Four f32, front left, front right, rear left, rear right.
const OFF_SLIP_RATIO: usize = 84;
/// Four f32, in the same wheel order.
const OFF_SURFACE_RUMBLE: usize = 148;
const OFF_DRIVETRAIN: usize = 224;
const OFF_SPEED: usize = 256;
const OFF_ACCEL: usize = 315;
const OFF_BRAKE: usize = 316;
const OFF_CLUTCH: usize = 317;
const OFF_GEAR: usize = 319;

/// `DrivetrainType` values, from the vendor's documentation.
const DRIVETRAIN_FWD: i32 = 0;
const DRIVETRAIN_RWD: i32 = 1;

/// Reject engine rates above this as not a real Data Out sample.
const RPM_CEILING: f32 = 30_000.0;

fn f32_at(pkt: &[u8], off: usize) -> Option<f32> {
    Some(f32::from_le_bytes(pkt.get(off..off + 4)?.try_into().ok()?))
}

fn i32_at(pkt: &[u8], off: usize) -> Option<i32> {
    Some(i32::from_le_bytes(pkt.get(off..off + 4)?.try_into().ok()?))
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
/// zero: a ratio of 1 is 0 here and a ratio of 2 or more is 1. Feeding the
/// raw ratio instead would buzz through every ordinary acceleration.
///
/// Only the driven axle counts, chosen by `DrivetrainType`; a value the
/// documentation does not name is treated as all four wheels driven.
fn driven_wheel_slip(pkt: &[u8]) -> f32 {
    let ratios = wheels_at(pkt, OFF_SLIP_RATIO);
    let driven: &[f32] = match i32_at(pkt, OFF_DRIVETRAIN) {
        Some(DRIVETRAIN_FWD) => &ratios[..2],
        Some(DRIVETRAIN_RWD) => &ratios[2..],
        _ => &ratios,
    };
    let worst = driven.iter().fold(0.0f32, |acc, r| acc.max(r.abs()));
    (worst - 1.0).clamp(0.0, 1.0)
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

/// Parse one Forza Horizon Data Out packet.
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
    Some((
        ID,
        Telemetry {
            rpm,
            max_rpm,
            throttle: pedal(pkt, OFF_ACCEL),
            speed,
            gear: gear_from_wire(*pkt.get(OFF_GEAR)?),
            brake: pedal(pkt, OFF_BRAKE),
            clutch: pedal(pkt, OFF_CLUTCH),
            wheel_slip: driven_wheel_slip(pkt),
            surface_roughness: surface_roughness(pkt),
            // Data Out has no pit limiter, no ABS or traction lamp, no
            // impact magnitude and no DRS, so those stay inert. It does
            // carry suspension travel, from which "all four wheels at full
            // droop" could be read as airborne, but that is an inference
            // nobody has checked against the game, and a wrong one ducks
            // the road surface for the whole session. Left alone until a
            // capture shows what the field does over a jump.
            ..Default::default()
        },
    ))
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

    /// A driving packet with known engine values and everything else zero.
    fn packet(rpm: f32, max_rpm: f32, accel: u8, speed: f32) -> Vec<u8> {
        let mut pkt = vec![0u8; PACKET_LEN];
        put_i32(&mut pkt, OFF_IS_RACE_ON, 1);
        put_f32(&mut pkt, OFF_MAX_RPM, max_rpm);
        put_f32(&mut pkt, OFF_RPM, rpm);
        put_f32(&mut pkt, OFF_SPEED, speed);
        pkt[OFF_ACCEL] = accel;
        pkt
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
        assert_eq!(offset_of("EngineMaxRpm"), OFF_MAX_RPM);
        assert_eq!(offset_of("CurrentEngineRpm"), OFF_RPM);
        assert_eq!(offset_of("TireSlipRatio"), OFF_SLIP_RATIO);
        assert_eq!(offset_of("SurfaceRumble"), OFF_SURFACE_RUMBLE);
        assert_eq!(offset_of("DrivetrainType"), OFF_DRIVETRAIN);
        assert_eq!(offset_of("Speed"), OFF_SPEED);
        assert_eq!(offset_of("Accel"), OFF_ACCEL);
        assert_eq!(offset_of("Brake"), OFF_BRAKE);
        assert_eq!(offset_of("Clutch"), OFF_CLUTCH);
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
        for (ratio, want) in [(1.5, 0.5), (-1.5, 0.5), (2.0, 1.0), (9.0, 1.0)] {
            let mut pkt = packet(5000.0, 7000.0, 255, 30.0);
            put_i32(&mut pkt, OFF_DRIVETRAIN, 2);
            put_wheels(&mut pkt, OFF_SLIP_RATIO, [ratio; 4]);
            let (_, t) = parse(&pkt).unwrap();
            assert!((t.wheel_slip - want).abs() < 1e-6, "ratio {ratio} gave {}", t.wheel_slip);
        }
    }

    #[test]
    fn only_the_driven_axle_counts_as_traction_loss() {
        let fronts_spinning = [3.0, 3.0, 0.0, 0.0];
        let rears_spinning = [0.0, 0.0, 3.0, 3.0];
        let cases = [
            (DRIVETRAIN_FWD, fronts_spinning, 1.0),
            (DRIVETRAIN_FWD, rears_spinning, 0.0),
            (DRIVETRAIN_RWD, rears_spinning, 1.0),
            (DRIVETRAIN_RWD, fronts_spinning, 0.0),
            (2, fronts_spinning, 1.0),
            (2, rears_spinning, 1.0),
            // A drivetrain the documentation does not name: every wheel.
            (7, [0.0, 0.0, 0.0, 3.0], 1.0),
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
        put_wheels(&mut pkt, OFF_SLIP_RATIO, [0.0, 0.0, 0.2, 2.5]);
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
        assert!(!t.airborne);
        assert!(!t.drs_active);
        assert_eq!(t.impact_g, 0.0);
    }
}
