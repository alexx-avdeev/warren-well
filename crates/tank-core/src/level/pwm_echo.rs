//! Echo-pulse decoding for PWM (trigger/echo) ultrasonic modules.
//!
//! Target part: GODIYMODULES "PWM DC5V Ultrasonic ranging Sensor"
//! (PWM-DC5VULT-001). Its listing gives only: 5 V input, ≤15 mA, blind zone
//! 0–3 cm, range 3–420 cm, PWM output. There is no datasheet for it, so the
//! protocol below is taken from the closest documented relatives and is
//! **unverified on the actual unit**:
//!
//! * DYP-ME007YY V2.0, PWM variant: a falling edge on the module's trigger
//!   input ("RX") starts one measurement, minimum trigger period ≈60 ms; the
//!   module's echo output ("TX") then gives one high pulse whose width is the
//!   round-trip time, distance cm ≈ width µs / 58 (no temperature
//!   compensation); no target → a fixed pulse of ≈35 ms.
//! * DYP A02YYMW (PWM variant of the A02 family): same idea, trigger idle
//!   high with a low pulse, period ≥70 ms, width / 57.5. DYP's "A02 Module
//!   Output Interface" sheet adds: the echo ("TX") is a "TTL level" high
//!   pulse that starts T1 = 10–17 ms after the trigger edge, flat-object
//!   width 0.18–35 ms, no target → a fixed ≈35 ms pulse; supply 3.1–5.25 V.
//! * DYP A25 sheet: "The communication level between the module's TX and RX
//!   pins is 3.3V" / "0V～3.3V". Neither sheet gives a VOH for the PWM echo,
//!   so the echo level of PWM-DC5VULT-001 on a 5 V supply must be measured
//!   (see the README "Wiring" section).
//!
//! Everything here is plain arithmetic on timestamps captured by the firmware
//! so it can be unit-tested on the host. The firmware only records *when* the
//! echo line rose and fell relative to the trigger edge.

/// Round-trip microseconds per centimetre (DYP-ME007YY). The A02YYMW sheet
/// says 57.5; the difference is <1 % and below the tank-level resolution we
/// care about. Unverified for PWM-DC5VULT-001.
pub const US_PER_CM: u32 = 58;
/// Readings closer than this are inside the blind zone (listing: 0–3 cm).
pub const BLIND_ZONE_MM: u16 = 30;
/// Listing maximum range (420 cm).
pub const MAX_RANGE_MM: u16 = 4200;
/// Pulses at least this long are the module's "no target" pulse (≈35 ms in
/// the DYP sheets). 4200 mm is only ≈24.4 ms, so anything from 30 ms up is
/// treated as no echo from a surface rather than a distance.
pub const NO_TARGET_MIN_US: u32 = 30_000;

/// Trigger waveform. The two reference sheets agree that the module starts a
/// measurement on a **falling edge** of its trigger input, but disagree on the
/// idle level (DYP: short high pulse; A02YYMW: idle high, low pulse). We idle
/// high and pulse low, which gives exactly one falling edge per measurement
/// either way. Unverified on PWM-DC5VULT-001.
pub const TRIGGER_IDLE_HIGH: bool = true;
/// How long the trigger is held at the active (non-idle) level.
pub const TRIGGER_PULSE_US: u32 = 100;
/// Whether the firmware enables the ESP32-C6's internal pull-down (≈45 kΩ
/// typical, C6 datasheet Table 5-4) on the echo GPIO. Off: on a 5 V supply
/// the echo reaches the GPIO through a level shifter or a resistor divider,
/// and that circuit sets the idle level. A BSS138 shifter board has a 10 kΩ
/// pull-up to 3V3 on its low side; with the internal pull-down as well, a
/// high would sit at only ≈2.7 V against a VIH minimum of 0.75 × 3.3 V =
/// 2.475 V (see `wiring_levels_have_margin`).
pub const ECHO_INTERNAL_PULL_DOWN: bool = false;
/// Gap between consecutive triggers; the sheets ask for ≥60 / ≥70 ms.
pub const TRIGGER_PERIOD_MS: u32 = 100;
/// How long to wait after the trigger edge for the echo line to go high.
/// The A02 sheet gives 10–17 ms; generous so a slow start is not mistaken
/// for no echo.
pub const ECHO_START_TIMEOUT_US: u32 = 100_000;
/// How long the echo line may stay high before we give up: the ≈35 ms
/// no-target pulse plus margin.
pub const ECHO_PULSE_TIMEOUT_US: u32 = 60_000;

/// Why a single trigger/echo cycle produced no distance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PulseError {
    /// The echo line was already high before we triggered (stuck high, a
    /// pull-up, or trigger/echo swapped).
    EchoStuckHigh,
    /// The echo line never went high after the trigger (no power, wrong pin,
    /// trigger not reaching the module, a module that does not run on its
    /// supply, or an echo level shifted/divided below the GPIO's high threshold).
    NoEcho,
    /// The echo went high but did not come back down within
    /// [`ECHO_PULSE_TIMEOUT_US`].
    PulseTimeout,
    /// The module's "no target" pulse (width in µs).
    NoTarget(u32),
    /// Distance inside the blind zone (mm); not trustworthy.
    BlindZone(u16),
    /// Distance beyond the rated range (mm).
    OutOfRange(u16),
}

/// Timestamps of one trigger/echo cycle, in µs relative to the trigger edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EchoCapture {
    /// Echo line level just before the trigger edge.
    pub high_before_trigger: bool,
    /// When the echo line went high, if it did within the start timeout.
    pub rise_us: Option<u64>,
    /// When it went low again, if it did within the pulse timeout.
    pub fall_us: Option<u64>,
}

impl EchoCapture {
    /// A clean capture of a pulse of `width_us` starting `delay_us` after the
    /// trigger (simulator and tests).
    pub const fn pulse(delay_us: u64, width_us: u64) -> Self {
        Self {
            high_before_trigger: false,
            rise_us: Some(delay_us),
            fall_us: Some(delay_us + width_us),
        }
    }
}

/// Convert an echo pulse width to millimetres, rounded to nearest.
pub const fn pulse_to_mm(width_us: u32) -> u32 {
    // mm = us * 10 / 58, rounded; u64 so huge widths cannot overflow.
    ((width_us as u64 * 10 + US_PER_CM as u64 / 2) / US_PER_CM as u64) as u32
}

/// Echo pulse width for a distance (inverse of [`pulse_to_mm`]).
pub const fn mm_to_pulse_us(mm: u16) -> u32 {
    (mm as u32 * US_PER_CM + 5) / 10
}

/// Validate one pulse width and turn it into a distance.
pub fn decode_width(width_us: u32) -> Result<u16, PulseError> {
    if width_us >= NO_TARGET_MIN_US {
        return Err(PulseError::NoTarget(width_us));
    }
    let mm = pulse_to_mm(width_us);
    let mm16 = mm.min(u16::MAX as u32) as u16;
    if mm16 < BLIND_ZONE_MM {
        Err(PulseError::BlindZone(mm16))
    } else if mm > MAX_RANGE_MM as u32 {
        Err(PulseError::OutOfRange(mm16))
    } else {
        Ok(mm16)
    }
}

/// Interpret one captured trigger/echo cycle.
pub fn interpret(c: &EchoCapture) -> Result<u16, PulseError> {
    if c.high_before_trigger {
        return Err(PulseError::EchoStuckHigh);
    }
    let Some(rise) = c.rise_us else {
        return Err(PulseError::NoEcho);
    };
    let Some(fall) = c.fall_us else {
        return Err(PulseError::PulseTimeout);
    };
    let width = fall.saturating_sub(rise);
    if width > ECHO_PULSE_TIMEOUT_US as u64 {
        return Err(PulseError::PulseTimeout);
    }
    decode_width(width as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversion_matches_datasheet_formula() {
        // 58 µs per cm round trip → 1 m = 5800 µs.
        assert_eq!(pulse_to_mm(5800), 1000);
        assert_eq!(pulse_to_mm(58), 10);
        assert_eq!(pulse_to_mm(0), 0);
        // Rounds to nearest mm: 29 µs = 5.0 mm, 26 µs = 4.48 mm.
        assert_eq!(pulse_to_mm(29), 5);
        assert_eq!(pulse_to_mm(26), 4);
        // No overflow on absurd widths.
        assert_eq!(pulse_to_mm(u32::MAX), 740_511_603);
    }

    #[test]
    fn round_trip_within_one_mm() {
        for mm in (BLIND_ZONE_MM..=MAX_RANGE_MM).step_by(7) {
            let back = pulse_to_mm(mm_to_pulse_us(mm)) as i32;
            assert!((back - mm as i32).abs() <= 1, "{mm} -> {back}");
        }
    }

    #[test]
    fn valid_range() {
        assert_eq!(decode_width(mm_to_pulse_us(650)), Ok(650));
        assert_eq!(decode_width(mm_to_pulse_us(30)), Ok(30));
        assert_eq!(decode_width(mm_to_pulse_us(4200)), Ok(4200));
    }

    #[test]
    fn blind_zone_and_range_limits() {
        assert_eq!(decode_width(mm_to_pulse_us(29)), Err(PulseError::BlindZone(29)));
        assert_eq!(decode_width(0), Err(PulseError::BlindZone(0)));
        assert_eq!(decode_width(mm_to_pulse_us(4300)), Err(PulseError::OutOfRange(4300)));
    }

    #[test]
    fn no_target_pulse() {
        assert_eq!(decode_width(35_000), Err(PulseError::NoTarget(35_000)));
        assert_eq!(decode_width(NO_TARGET_MIN_US), Err(PulseError::NoTarget(NO_TARGET_MIN_US)));
        // Just below the no-target threshold is still a (too far) distance.
        assert_eq!(decode_width(NO_TARGET_MIN_US - 1), Err(PulseError::OutOfRange(5172)));
    }

    #[test]
    fn interpret_captures() {
        assert_eq!(interpret(&EchoCapture::pulse(800, 5800)), Ok(1000));
        assert_eq!(
            interpret(&EchoCapture { high_before_trigger: true, ..EchoCapture::pulse(800, 5800) }),
            Err(PulseError::EchoStuckHigh)
        );
        assert_eq!(interpret(&EchoCapture::default()), Err(PulseError::NoEcho));
        assert_eq!(
            interpret(&EchoCapture { rise_us: Some(500), ..Default::default() }),
            Err(PulseError::PulseTimeout)
        );
        // Fall later than the pulse timeout (capture clock overran).
        assert_eq!(
            interpret(&EchoCapture::pulse(0, ECHO_PULSE_TIMEOUT_US as u64 + 1)),
            Err(PulseError::PulseTimeout)
        );
        // Fall timestamp before rise (should not happen) → zero width → blind zone.
        assert_eq!(
            interpret(&EchoCapture { high_before_trigger: false, rise_us: Some(900), fall_us: Some(800) }),
            Err(PulseError::BlindZone(0))
        );
        assert_eq!(interpret(&EchoCapture::pulse(300, 35_000)), Err(PulseError::NoTarget(35_000)));
    }

    /// Voltage at the echo GPIO for a high echo, in mV, through a divider
    /// `r_top` / `r_bottom` (Ω), with an optional pull-down in parallel.
    fn divided_mv(v_in_mv: u32, r_top: u32, r_bottom: u32, pull_down: Option<u32>) -> u32 {
        let bottom = match pull_down {
            Some(pd) => (r_bottom as u64 * pd as u64 / (r_bottom as u64 + pd as u64)) as u32,
            None => r_bottom,
        };
        (v_in_mv as u64 * bottom as u64 / (r_top as u64 + bottom as u64)) as u32
    }

    #[test]
    fn wiring_levels_have_margin() {
        // ESP32-C6 datasheet Table 5-4 at VDD = 3.3 V: VIH ≥ 0.75 × VDD,
        // absolute maximum 3.6 V; internal pull-down ≈45 kΩ typical.
        const VIH_MIN_MV: u32 = 2475;
        const ABS_MAX_MV: u32 = 3600;
        const INTERNAL_PD: u32 = 45_000;
        let pd = if ECHO_INTERNAL_PULL_DOWN { Some(INTERNAL_PD) } else { None };

        // BSS138 board: low side is a 10 kΩ pull-up to 3V3 (a "divider" from
        // 3.3 V with the pull-down as the bottom leg). Needs ≥0.5 V margin.
        let bss138 = match pd {
            Some(pd) => divided_mv(3300, 10_000, pd, None),
            None => 3300,
        };
        assert!(bss138 >= VIH_MIN_MV + 500, "BSS138 high {bss138} mV");
        // The same board with the pull-down on would be marginal: this is
        // why ECHO_INTERNAL_PULL_DOWN is off.
        assert!(divided_mv(3300, 10_000, INTERNAL_PD, None) < VIH_MIN_MV + 300);

        // Documented dividers (README): 10 k / 20 k and 1 k / 2 k from a 5 V
        // echo, with 5.25 V as the module's highest supply (A02 sheet).
        for (top, bottom) in [(10_000, 20_000), (1_000, 2_000)] {
            let high = divided_mv(5000, top, bottom, pd);
            assert!(high >= VIH_MIN_MV + 500, "{top}/{bottom}: {high} mV");
            assert!(divided_mv(5250, top, bottom, pd) <= ABS_MAX_MV);
        }
        // A 3.3 V echo through the same divider is below VIH: the divider is
        // only for an echo measured at 5 V.
        assert!(divided_mv(3300, 10_000, 20_000, pd) < VIH_MIN_MV);
    }

    #[test]
    fn timing_constants_are_consistent() {
        // Trigger period respects both reference sheets (≥60 ms, ≥70 ms).
        assert!(TRIGGER_PERIOD_MS >= 70);
        // The pulse timeout covers the ≈35 ms no-target pulse.
        assert!(ECHO_PULSE_TIMEOUT_US > 35_000);
        // The start timeout covers the A02 sheet's 10–17 ms trigger-to-echo delay.
        assert!(ECHO_START_TIMEOUT_US > 17_000);
        // The max-range pulse is below the no-target threshold.
        assert!(mm_to_pulse_us(MAX_RANGE_MM) < NO_TARGET_MIN_US);
    }
}
