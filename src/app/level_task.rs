//! Sampler task: reads the sensor, filters, converts to a tank level, runs the
//! state machine and publishes `LevelSnapshot`s.
//!
//! The real sensor is a PWM trigger/echo ultrasonic module; the protocol and
//! what is still unverified about it live in `tank_core::level::pwm_echo`.
//! With the `sim-sensor` feature (default) the echo captures come from a
//! simulator and go through the same decoder.

use embassy_time::{Duration, Instant, Timer};
use log::{debug, info, warn};
use tank_core::level::filter::Median;
use tank_core::level::pwm_echo::{self, EchoCapture, PulseError};
use tank_core::level::{Event, StateMachine};

use crate::app::state::{CONFIG, EVENTS, LEVEL, LevelSnapshot, uptime_s};

/// Trigger/echo cycles per sample; their median is the sample.
const BURST_CYCLES: usize = 5;

/// One trigger/echo cycle of a distance sensor.
pub trait EchoSource {
    /// Trigger one measurement and capture the echo pulse timing.
    async fn capture(&mut self) -> EchoCapture;
}

// ---------------------------------------------------------------------------
// Real PWM module: trigger output + echo input
// ---------------------------------------------------------------------------

#[cfg_attr(feature = "sim-sensor", allow(dead_code))]
pub struct PwmEchoSource {
    trigger: esp_hal::gpio::Output<'static>,
    echo: esp_hal::gpio::Input<'static>,
}

#[cfg_attr(feature = "sim-sensor", allow(dead_code))]
impl PwmEchoSource {
    /// `trigger` must already sit at the idle level (`pwm_echo::TRIGGER_IDLE_HIGH`).
    pub fn new(trigger: esp_hal::gpio::Output<'static>, echo: esp_hal::gpio::Input<'static>) -> Self {
        Self { trigger, echo }
    }
}

/// Drive the trigger to its idle level (`active == false`) or the opposite.
fn set_trigger(pin: &mut esp_hal::gpio::Output<'static>, active: bool) {
    if active != pwm_echo::TRIGGER_IDLE_HIGH {
        pin.set_high();
    } else {
        pin.set_low();
    }
}

impl EchoSource for PwmEchoSource {
    async fn capture(&mut self) -> EchoCapture {
        use embassy_futures::join::join;
        use esp_hal::time::Instant as HwInstant;

        let Self { trigger, echo } = self;
        let mut cap = EchoCapture {
            high_before_trigger: echo.is_high(),
            ..Default::default()
        };
        if cap.high_before_trigger {
            return cap;
        }

        // Pulse the trigger. The module starts on the falling edge: with an
        // idle-high trigger that is the start of the pulse, otherwise its end.
        // `join` polls the echo wait first, so the rising-edge listener is
        // armed before the trigger moves and a fast echo cannot be missed.
        // Timestamps come from the 1 MHz system timer; the edge-to-wake latency
        // is similar on both edges and mostly cancels out of the width.
        let mut t0 = HwInstant::now();
        let (rose, ()) = join(
            embassy_time::with_timeout(
                Duration::from_micros(pwm_echo::ECHO_START_TIMEOUT_US as u64),
                echo.wait_for_rising_edge(),
            ),
            async {
                if pwm_echo::TRIGGER_IDLE_HIGH {
                    t0 = HwInstant::now();
                }
                set_trigger(trigger, true);
                Timer::after(Duration::from_micros(pwm_echo::TRIGGER_PULSE_US as u64)).await;
                if !pwm_echo::TRIGGER_IDLE_HIGH {
                    t0 = HwInstant::now();
                }
                set_trigger(trigger, false);
            },
        )
        .await;
        if rose.is_err() {
            return cap;
        }
        cap.rise_us = Some((HwInstant::now() - t0).as_micros());

        // Level wait (not edge) so a pulse that already ended is still seen.
        let fell = embassy_time::with_timeout(
            Duration::from_micros(pwm_echo::ECHO_PULSE_TIMEOUT_US as u64),
            echo.wait_for_low(),
        )
        .await;
        if fell.is_ok() {
            cap.fall_us = Some((HwInstant::now() - t0).as_micros());
        }
        cap
    }
}

// ---------------------------------------------------------------------------
// Simulated sensor
// ---------------------------------------------------------------------------

/// Simulates a slowly draining tank with sensor noise, an occasional wild
/// echo or "no target" pulse, and a refill when nearly empty. Produces echo
/// timings that go through the real decoder.
#[cfg_attr(not(feature = "sim-sensor"), allow(dead_code))]
pub struct SimSource {
    percent: f32,
    rng: u32,
}

#[cfg_attr(not(feature = "sim-sensor"), allow(dead_code))]
impl SimSource {
    pub fn new(seed: u32) -> Self {
        Self {
            percent: 82.0,
            rng: seed | 1,
        }
    }

    fn next_rand(&mut self) -> u32 {
        // xorshift32
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng = x;
        x
    }

    fn step(&mut self) -> u16 {
        let (empty_mm, full_mm) = {
            // Can't await here; use try_lock and fall back to defaults.
            match CONFIG.try_lock() {
                Ok(c) => (c.tank.empty_mm, c.tank.full_mm),
                Err(_) => (650, 50),
            }
        };
        // 0.5 % per sample (a sample is BURST_CYCLES captures), so the drain is visible.
        self.percent -= 0.5 / BURST_CYCLES as f32;
        if self.percent < 6.0 {
            info!("sim: refilling tank");
            self.percent = 95.0;
        }
        let span = empty_mm.saturating_sub(full_mm) as f32;
        let ideal = empty_mm as f32 - span * self.percent / 100.0;
        let noise = (self.next_rand() % 7) as f32 - 3.0; // ±3 mm
        let mut mm = (ideal + noise).max(0.0) as u16;
        if self.next_rand().is_multiple_of(23) {
            mm = 3000 + (self.next_rand() % 500) as u16; // wall echo outlier
        }
        mm
    }
}

impl EchoSource for SimSource {
    async fn capture(&mut self) -> EchoCapture {
        let mm = self.step();
        let width: u64 = if self.next_rand().is_multiple_of(41) {
            35_000 // the module's "no target" pulse
        } else {
            pwm_echo::mm_to_pulse_us(mm) as u64
        };
        Timer::after(Duration::from_micros(500 + width)).await;
        EchoCapture::pulse(500, width)
    }
}

// ---------------------------------------------------------------------------
// Sampler
// ---------------------------------------------------------------------------

/// Run a short burst of trigger/echo cycles and return their median distance,
/// or the last cycle error if none gave a distance.
async fn read_burst<S: EchoSource>(src: &mut S) -> Result<u16, PulseError> {
    let mut burst = Median::<BURST_CYCLES>::new();
    let mut last_err = PulseError::NoEcho;

    for i in 0..BURST_CYCLES {
        if i > 0 {
            Timer::after(Duration::from_millis(pwm_echo::TRIGGER_PERIOD_MS as u64)).await;
        }
        let cap = src.capture().await;
        match pwm_echo::interpret(&cap) {
            Ok(mm) => {
                burst.push(mm);
            }
            Err(e) => {
                debug!("echo cycle {i}: {e:?} ({cap:?})");
                last_err = e;
            }
        }
    }

    burst.median().ok_or(last_err)
}

async fn run<S: EchoSource>(mut src: S) -> ! {
    let publish = LEVEL.sender();
    let mut smooth = Median::<5>::new();
    let mut sm = StateMachine::new();
    let mut sample_no: u32 = 0;
    let mut snapshot = LevelSnapshot::default();

    info!("sampler: started");
    loop {
        let (tank, thresholds, interval) = {
            let cfg = CONFIG.lock().await;
            (
                cfg.tank,
                cfg.thresholds(),
                Duration::from_secs(cfg.sample_interval_s as u64),
            )
        };
        let started = Instant::now();

        sample_no = sample_no.wrapping_add(1);
        let mut event: Option<Event> = None;

        match read_burst(&mut src).await {
            Ok(raw_mm) => {
                let mm = smooth.push(raw_mm).unwrap_or(raw_mm);
                let level = tank.level(mm);
                if tank.is_calibrated() {
                    event = sm.update(level.percent, &thresholds);
                }
                snapshot = LevelSnapshot {
                    raw_mm: Some(mm),
                    level: Some(level),
                    state: sm.state(),
                    last_event: event.or(snapshot.last_event),
                    sample_no,
                    uptime_s: uptime_s(),
                };
                // Heartbeat at info level once a minute; every sample at debug.
                if sample_no % 6 == 1 {
                    info!(
                        "level: {mm} mm, depth {} mm, {:.1} %, {:.1} L, {:?} (sample #{sample_no})",
                        level.depth_mm, level.percent, level.litres, sm.state()
                    );
                } else {
                    debug!(
                        "sample #{sample_no}: raw {raw_mm} mm → {mm} mm, depth {} mm, {:.1} %, {:.1} L, {:?}",
                        level.depth_mm, level.percent, level.litres, sm.state()
                    );
                }
            }
            Err(e) => {
                event = sm.invalid(&thresholds);
                snapshot = LevelSnapshot {
                    raw_mm: snapshot.raw_mm,
                    level: snapshot.level,
                    state: sm.state(),
                    last_event: event.or(snapshot.last_event),
                    sample_no,
                    uptime_s: uptime_s(),
                };
                warn!("sample #{sample_no}: no valid reading ({e:?}), state {:?}", sm.state());
            }
        }

        publish.send(snapshot);
        if let Some(ev) = event {
            info!("level event: {ev:?}");
            let _ = EVENTS.try_send(ev);
        }

        let elapsed = started.elapsed();
        if elapsed < interval {
            Timer::after(interval - elapsed).await;
        }
    }
}

#[cfg(feature = "sim-sensor")]
#[embassy_executor::task]
pub async fn level_task(seed: u32) -> ! {
    info!("sampler: using SIMULATED sensor (feature sim-sensor)");
    run(SimSource::new(seed)).await
}

#[cfg(not(feature = "sim-sensor"))]
#[embassy_executor::task]
pub async fn level_task(
    trigger: esp_hal::gpio::Output<'static>,
    echo: esp_hal::gpio::Input<'static>,
) -> ! {
    info!(
        "sampler: PWM ultrasonic module, trigger GPIO{} (idle {}, {} us pulse), echo GPIO{}, {} us/cm",
        crate::app::level_task::TRIGGER_GPIO,
        if pwm_echo::TRIGGER_IDLE_HIGH { "high" } else { "low" },
        pwm_echo::TRIGGER_PULSE_US,
        crate::app::level_task::ECHO_GPIO,
        pwm_echo::US_PER_CM
    );
    run(PwmEchoSource::new(trigger, echo)).await
}

/// GPIO numbers used for the module, for logs and docs (the pins themselves
/// are taken in `main.rs`; keep the two in step).
#[cfg_attr(feature = "sim-sensor", allow(dead_code))]
pub const TRIGGER_GPIO: u8 = 3;
#[cfg_attr(feature = "sim-sensor", allow(dead_code))]
pub const ECHO_GPIO: u8 = 2;
