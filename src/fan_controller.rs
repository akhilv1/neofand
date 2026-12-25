use std::{
    io::{IsTerminal, Write},
    path::PathBuf,
};

use crate::{
    config::{FanConfig, FanSource, GpuFanConfig, SpeedCurve},
    nvidia::FanTarget,
    error::{Error, Result},
};

/// One sampling round, shared by every fan.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Readings {
    /// Hottest GPU channel, °C.
    pub gpu: u8,
    /// CPU package, °C.
    pub cpu: u8,
    /// Hottest PSU (`Tp*`) channel, °C. 0 when unavailable.
    pub psu: u8,
    /// Every configured case sensor by SMC label, °C.
    pub case: Vec<(String, u8)>,
    /// Total system power from SMC `PSTR`, watts. 0.0 when unavailable.
    pub watts: f32,
}

#[derive(Debug)]
pub struct FanController {
    manual_file: std::fs::File,
    output_file: std::fs::File,
    config: FanConfig,
    /// Base sysfs path (`.../fanN`), kept so the status snapshot can read
    /// `fanN_input` back. Target and actual are both worth publishing: on
    /// MacPro7,1 `fan1_max` under-reports, so a fan that cannot reach what it
    /// was asked for is only visible by comparing the two.
    base_path: PathBuf,

    min_speed: u32,
    max_speed: u32,
    /// Floor enforced while the cover is off. See `FanConfig::cover_open_rpm`.
    cover_open_speed: u32,

    /// Smoothed target, tracked separately from the commanded speed so the
    /// filter has its own continuous state rather than being fed its own
    /// rate-limited output (which would compound the two lags).
    smoothed_target: std::cell::Cell<Option<f32>>,
    /// Last speed actually commanded, for hysteresis.
    ///
    /// `Cell` because the control loop holds the fans immutably and this is the
    /// only mutable state they need. Sound here because the loop is
    /// single-threaded by design (see `smc.rs`) and `FanController` is never
    /// shared across threads.
    last_commanded: std::cell::Cell<Option<u32>>,
}

/// Minimum change before the commanded speed moves at all.
///
/// Kills chatter, but on its own it cannot damp a large oscillation -- see
/// `SLEW_*` below.
const HYSTERESIS_RPM: u32 = 80;

/// Maximum change per poll, rising and falling.
///
/// This is what actually fixes oscillation, and it is asymmetric on purpose.
///
/// Measured on MacPro7,1: GPU temperature wobbles ~1 C between polls under a
/// bursty inference load, and with the logarithmic curve (`cbrt`, which is
/// near-vertical at the bottom of the ramp) that 1 C moved the target ~465 RPM,
/// reversing direction on 91% of samples. A deadband alone does not help --
/// each swing is far larger than any sane deadband. Rate-limiting does: a
/// signal that flips every poll can never traverse the full swing, so the fan
/// settles near the mean instead of chasing the noise.
///
/// Rising is allowed to move faster than falling because the failure modes are
/// not symmetric: being slow to speed up risks the hardware, being slow to slow
/// down only costs noise.
const SLEW_UP_RPM: u32 = 150;
const SLEW_DOWN_RPM: u32 = 60;

/// Smoothing factor for the target, applied per poll.
///
/// The output limits above were not enough on their own, and the measurement
/// says why: over an hour the *target* averaged 672 RPM of movement per sample
/// with 127 of 131 steps exceeding 200 RPM. Rate-limiting a signal that noisy
/// only slows the chase; it does not stop it. The fix has to smooth the input.
///
/// alpha = 0.08 at a 1 s poll is roughly a 12 s time constant: fast enough to
/// follow a real thermal trend, slow enough that a 1 C wobble crossing the ramp
/// threshold no longer reaches the fan.
const SMOOTH_ALPHA: f32 = 0.08;

/// A rise larger than this bypasses smoothing entirely.
///
/// Smoothing must never delay a genuine thermal event. Junction temperature has
/// been observed climbing 9 C in 4 s under a compute load on this hardware, and
/// waiting out a 12 s time constant for that is not acceptable. Noise crossing a
/// threshold is a few hundred RPM; a real excursion is much larger, so the size
/// of the jump distinguishes them.
const BYPASS_RISE_RPM: u32 = 400;

/// Fraction of the way from `low` to `high`, clamped to 0.0..=1.0.
fn demand(temp: u8, low: u8, high: u8) -> f32 {
    if high <= low || temp <= low {
        return 0.0;
    }
    if temp >= high {
        return 1.0;
    }

    f32::from(temp - low) / f32::from(high - low)
}

/// Apply a fan curve to a 0.0..=1.0 demand.
fn shape(curve: SpeedCurve, raw: f32) -> f32 {
    match curve {
        SpeedCurve::Linear => raw,
        SpeedCurve::Exponential => raw * raw * raw,
        SpeedCurve::Logarithmic => raw.cbrt(),
    }
}

/// As [`demand`], for a watt reading against watt thresholds.
fn demand_watts(watts: f32, low: u16, high: u16) -> f32 {
    let low = f32::from(low);
    let high = f32::from(high);

    if high <= low || watts <= low {
        return 0.0;
    }
    if watts >= high {
        return 1.0;
    }

    (watts - low) / (high - low)
}

impl Readings {
    /// A case sensor's value, or 0 (no demand) for a label that was not found at
    /// startup, which is warned about there.
    fn case_temp(&self, label: &str) -> u8 {
        self.case.iter().find(|(l, _)| l == label).map_or(0, |(_, t)| *t)
    }
}

/// One signal feeding a fan's curve, with the thresholds it is measured against.
pub struct Input {
    pub name: String,
    pub unit: &'static str,
    pub value: f32,
    pub low: f32,
    pub high: f32,
    pub demand: f32,
}

impl Input {
    fn temp(name: &str, value: u8, low: u8, high: u8) -> Self {
        Self {
            name: name.to_owned(),
            unit: "C",
            value: f32::from(value),
            low: f32::from(low),
            high: f32::from(high),
            demand: demand(value, low, high),
        }
    }
}

/// Why a fan is where it is: its curve, its inputs, and which one won.
pub struct FanExplain {
    pub curve: String,
    pub always_full_speed: bool,
    pub cover_open_rpm: u32,
    /// The input with the highest demand -- the one that actually set the speed.
    pub deciding_input: String,
    pub inputs: Vec<Input>,
}

/// Duty cycle for a GPU's own fan, from that GPU's own temperature.
///
/// The ramp comes from the `target`, not from `config` directly: thresholds are
/// resolved per-card at startup, so a card whose ramp was auto-derived from its
/// own slowdown point keeps that ramp. See `GpuFanConfig::resolve_ramp`.
///
/// Shares [`demand`] and the curve shaping with the chassis fans so the two
/// behave identically; only the output unit differs (percent, not RPM).
pub fn gpu_fan_percent(target: &FanTarget, config: &GpuFanConfig) -> u8 {
    let raw = demand(target.temp, target.low, target.high);
    let shaped = match config.curve {
        SpeedCurve::Linear => raw,
        SpeedCurve::Exponential => raw * raw * raw,
        SpeedCurve::Logarithmic => raw.cbrt(),
    };

    let (min, max) = (config.min_percent, config.max_percent.max(config.min_percent));
    min + (shaped * f32::from(max - min)) as u8
}

impl FanController {
    pub fn new(path: PathBuf, config: FanConfig) -> Result<Self> {
        fn join_suffix(mut path: PathBuf, suffix: &str) -> PathBuf {
            let file_name = path.file_name().unwrap().to_str().unwrap();
            path.set_file_name(format!("{file_name}{suffix}"));
            path
        }

        let min_speed = std::fs::read_to_string(join_suffix(path.clone(), "_min"))
            .map_err(Error::MinSpeedRead)?
            .trim()
            .parse()
            .map_err(Error::MinSpeedParse)?;

        // Read per-fan rather than assuming a shared ceiling: on MacPro7,1 fan1
        // (PSU) reports ~1200 while fan2-4 report 2500.
        let hardware_max: u32 = std::fs::read_to_string(join_suffix(path.clone(), "_max"))
            .map_err(Error::MaxSpeedRead)?
            .trim_end()
            .parse()
            .map_err(Error::MaxSpeedParse)?;

        // A configured ceiling wins over the hardware's. `fan1_max` under-reports
        // (see `FanConfig::max_rpm`) and also drifts a few RPM between reads,
        // which would otherwise make the computed top speed wobble.
        let max_speed = if config.max_rpm > 0 {
            config.max_rpm.max(min_speed)
        } else {
            hardware_max
        };

        let mut open_options = std::fs::OpenOptions::new();
        open_options.write(true).truncate(true);

        let manual_file = open_options
            .open(join_suffix(path.clone(), "_manual"))
            .map_err(Error::FanOpen)?;

        let output_file = open_options
            .open(join_suffix(path.clone(), "_output"))
            .map_err(Error::FanOpen)?;

        // Default to 90% of maximum, which is where the T2 puts fans 2-4 during
        // its own cover-off ramp (2250 of 2500).
        let cover_open_speed = if config.cover_open_rpm > 0 {
            config.cover_open_rpm.clamp(min_speed, max_speed)
        } else {
            (max_speed * 9 / 10).clamp(min_speed, max_speed)
        };

        let this = Self {
            manual_file,
            output_file,
            config: config.clone(),
            base_path: path,
            min_speed,
            max_speed,
            smoothed_target: std::cell::Cell::new(None),
            last_commanded: std::cell::Cell::new(None),
            cover_open_speed,
        };

        let thresholds = match config.source {
            FanSource::Gpu => format!("gpu {}-{} C", config.gpu_low_temp, config.gpu_high_temp),
            FanSource::Cpu => format!("cpu {}-{} C", config.cpu_low_temp, config.cpu_high_temp),
            FanSource::Psu => format!(
                "psu {}-{} C, power {}-{} W",
                config.psu_low_temp,
                config.psu_high_temp,
                config.power_low_watts,
                config.power_high_watts
            ),
            FanSource::GpuCpu => format!(
                "gpu {}-{} C, cpu {}-{} C",
                config.gpu_low_temp,
                config.gpu_high_temp,
                config.cpu_low_temp,
                config.cpu_high_temp
            ),
        };

        println!(
            "neofand: fan {}-{} RPM{}, source={}, {}, {}{}, cover-open floor {} RPM",
            this.min_speed,
            this.max_speed,
            if config.max_rpm > 0 {
                format!(" (max overridden from {hardware_max})")
            } else {
                String::new()
            },
            config.source,
            thresholds,
            config.speed_curve,
            if config.always_full_speed {
                ", ALWAYS FULL"
            } else {
                ""
            },
            this.cover_open_speed
        );
        for s in &config.case_sensors {
            println!("neofand:   + case {} {}-{} C, linear", s.label, s.low, s.high);
        }
        Ok(this)
    }

    /// Current RPM from `fanN_input`, for the status snapshot.
    ///
    /// `None` rather than an error on a failed read: a status field that cannot
    /// be populated must not be able to interrupt fan control.
    pub fn actual_rpm(&self) -> Option<u32> {
        let mut path = self.base_path.clone();
        let name = path.file_name()?.to_str()?.to_owned();
        path.set_file_name(format!("{name}_input"));
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    }

    pub fn source(&self) -> String {
        self.config.source.to_string()
    }

    /// How this fan's target was arrived at this poll: which sensor(s) its
    /// `source` selects, the thresholds in play, the live value of each, and the
    /// resulting 0.0-1.0 demand.
    ///
    /// Published so a fan sitting at an unexpected speed can be explained
    /// without re-deriving the curve by hand -- the mapping from source to
    /// thresholds is the part that is easy to get wrong when reading a config.
    pub fn explain(&self, readings: &Readings) -> FanExplain {
        let c = &self.config;
        let mut inputs = match c.source {
            FanSource::Gpu => vec![Input::temp("gpu", readings.gpu, c.gpu_low_temp, c.gpu_high_temp)],
            FanSource::Cpu => vec![Input::temp("cpu", readings.cpu, c.cpu_low_temp, c.cpu_high_temp)],
            FanSource::GpuCpu => vec![
                Input::temp("gpu", readings.gpu, c.gpu_low_temp, c.gpu_high_temp),
                Input::temp("cpu", readings.cpu, c.cpu_low_temp, c.cpu_high_temp),
            ],
            FanSource::Psu => vec![
                Input::temp("psu_temp", readings.psu, c.psu_low_temp, c.psu_high_temp),
                Input {
                    name: "system_power".to_owned(),
                    unit: "W",
                    value: readings.watts,
                    low: f32::from(c.power_low_watts),
                    high: f32::from(c.power_high_watts),
                    demand: demand_watts(readings.watts, c.power_low_watts, c.power_high_watts),
                },
            ],
        };

        let curved = inputs.len();
        for s in &c.case_sensors {
            inputs.push(Input::temp(&s.label, readings.case_temp(&s.label), s.low, s.high));
        }

        // Whichever input asks for most is the one that set the speed. That is
        // the whole point of the multi-signal sources, and it is invisible from
        // the resulting RPM alone.
        //
        // Compared after the curve, because that is what reaches the fan: a cubic
        // curve can shrink a large GPU demand below a small linear case one. On a
        // tie (usually everything idle) the fan's own source is reported.
        let mut winner = ("none", -1.0);
        for (i, input) in inputs.iter().enumerate() {
            let effective = if i < curved { shape(c.speed_curve, input.demand) } else { input.demand };
            if effective > winner.1 {
                winner = (input.name.as_str(), effective);
            }
        }
        let winner = winner.0.to_owned();

        FanExplain {
            curve: c.speed_curve.to_string(),
            always_full_speed: c.always_full_speed,
            cover_open_rpm: self.cover_open_speed,
            deciding_input: winner,
            inputs,
        }
    }

    pub fn min_speed(&self) -> u32 {
        self.min_speed
    }

    pub fn max_speed(&self) -> u32 {
        self.max_speed
    }

    pub fn set_manual(&self, enabled: bool) -> Result<()> {
        (&self.manual_file)
            .write_all(if enabled { b"1" } else { b"0" })
            .map_err(Error::FanWrite)
    }

    pub fn set_speed(&self, mut speed: u32) -> Result<()> {
        if speed < self.min_speed {
            speed = self.min_speed;
        } else if speed > self.max_speed {
            speed = self.max_speed;
        }

        {
            let mut stdout = std::io::stdout().lock();
            if stdout.is_terminal() {
                print!("\x1b[1K\rSetting fan speed to {speed}");
                let _ = stdout.flush();
            }
        }

        write!(&self.output_file, "{speed}").map_err(Error::FanWrite)?;
        Ok(())
    }

    /// Demand for this fan, from whichever sensors its `source` selects.
    ///
    /// Each source keeps its own threshold pair rather than sharing one, because
    /// the sane operating points differ wildly: 90 C junction on gfx906 is near
    /// its 100 C limit, while 90 C on the CPU package means something is quite
    /// wrong, and a PSU is unhappy well below either.
    ///
    /// Where a source has two signals the higher demand wins, so the PSU fan
    /// responds to a power step immediately without waiting for the PSU sensors
    /// to catch up, yet still ramps if temperature rises for any other reason.
    /// `cover_open` raises the result to at least this fan's cover-open floor.
    /// The curve is still evaluated and still wins if it asks for more, which is
    /// the whole advantage over handing control back to the SMC.
    pub fn calc_speed(&self, readings: &Readings, cover_open: bool) -> u32 {
        if self.config.always_full_speed {
            return self.max_speed;
        }

        let floor = if cover_open {
            self.cover_open_speed
        } else {
            self.min_speed
        };

        let config = &self.config;
        let gpu = || demand(readings.gpu, config.gpu_low_temp, config.gpu_high_temp);
        let cpu = || demand(readings.cpu, config.cpu_low_temp, config.cpu_high_temp);

        let raw = match config.source {
            FanSource::Gpu => gpu(),
            FanSource::Cpu => cpu(),
            FanSource::GpuCpu => gpu().max(cpu()),
            FanSource::Psu => demand(readings.psu, config.psu_low_temp, config.psu_high_temp).max(
                demand_watts(
                    readings.watts,
                    config.power_low_watts,
                    config.power_high_watts,
                ),
            ),
        };

        // Curves are applied to the normalised demand, so they stay within
        // 0.0..=1.0 for any threshold pair. Upstream applied `log` directly to a
        // temperature delta, which is non-monotonic below 1 and can go negative.
        let shaped = shape(config.speed_curve, raw);

        // Case heat stays linear whatever the fan's curve is. The SMC starts
        // cutting slot power at a fixed temperature, and a cubic curve would
        // still be near idle a few degrees below it.
        let shaped = config
            .case_sensors
            .iter()
            .map(|s| demand(readings.case_temp(&s.label), s.low, s.high))
            .fold(shaped, f32::max);

        let curved = self.min_speed + (shaped * (self.max_speed - self.min_speed) as f32) as u32;
        curved.max(floor)
    }

    /// The last speed this controller commanded, without advancing anything.
    ///
    /// Read-only on purpose: `commanded_speed` is a state machine that steps
    /// once per control tick, so telemetry and the status snapshot must observe
    /// it rather than call it. Calling it from the 10 s telemetry path as well
    /// as the 1 s control path would step the slew limiter twice per cycle and
    /// silently double the ramp rate.
    pub fn last_commanded_rpm(&self) -> Option<u32> {
        self.last_commanded.get()
    }

    /// The speed to actually write, after hysteresis and slew limiting.
    ///
    /// `calc_speed` stays pure so the raw curve target can be published
    /// alongside what was really commanded -- seeing both is how you tell a fan
    /// that is being damped from one that cannot reach its target.
    ///
    /// Safety floors bypass damping entirely: with the cover off there is no
    /// chassis static pressure, and ramping gently towards the floor is not a
    /// tradeoff worth making.
    pub fn commanded_speed(&self, readings: &Readings, cover_open: bool) -> u32 {
        let target = self.calc_speed(readings, cover_open);
        let floor = if cover_open {
            self.cover_open_speed
        } else {
            self.min_speed
        };

        // Smooth the target BEFORE damping. Order matters: the exponential filter
        // removes the oscillation, and the deadband and slew limits then guard
        // against whatever survives it.
        let smoothed = match self.smoothed_target.get() {
            None => f32::from(u16::try_from(target).unwrap_or(u16::MAX)),
            Some(previous) => {
                let raw = f32::from(u16::try_from(target).unwrap_or(u16::MAX));
                if raw > previous && raw - previous > BYPASS_RISE_RPM as f32 {
                    // A real thermal excursion, not threshold chatter: take it now.
                    raw
                } else {
                    previous + SMOOTH_ALPHA * (raw - previous)
                }
            }
        };
        self.smoothed_target.set(Some(smoothed));
        let target = smoothed as u32;

        let Some(last) = self.last_commanded.get() else {
            self.last_commanded.set(Some(target));
            return target;
        };

        let next = damp(last, target, floor, self.max_speed);
        self.last_commanded.set(Some(next));
        next
    }
}

/// One step of the damping state machine.
///
/// Free function so it can be tested without a real fan behind it.
fn damp(last: u32, target: u32, floor: u32, ceiling: u32) -> u32 {
    let next = if target > last {
        if target - last < HYSTERESIS_RPM {
            last
        } else {
            last + (target - last).min(SLEW_UP_RPM)
        }
    } else if target < last {
        if last - target < HYSTERESIS_RPM {
            last
        } else {
            last - (last - target).min(SLEW_DOWN_RPM)
        }
    } else {
        last
    };

    // A floor is a safety limit, not a preference: never damp below it.
    next.clamp(floor, ceiling)
}

#[cfg(test)]
mod damp_tests {
    use super::{damp, HYSTERESIS_RPM, SLEW_DOWN_RPM, SLEW_UP_RPM};

    #[test]
    fn small_moves_are_ignored() {
        // The chatter this exists to kill.
        assert_eq!(damp(900, 900 + HYSTERESIS_RPM - 1, 500, 2500), 900);
        assert_eq!(damp(900, 900 - HYSTERESIS_RPM + 1, 500, 2500), 900);
    }

    #[test]
    fn large_moves_are_rate_limited_and_asymmetric() {
        // Rising is allowed to move faster than falling: being slow to speed up
        // risks the hardware, being slow to slow down only costs noise.
        assert_eq!(damp(500, 2500, 500, 2500), 500 + SLEW_UP_RPM);
        assert_eq!(damp(2500, 500, 500, 2500), 2500 - SLEW_DOWN_RPM);
        assert!(SLEW_UP_RPM > SLEW_DOWN_RPM);
    }

    #[test]
    fn a_floor_is_never_damped_through() {
        // Cover opens: the floor jumps to 1350 and must apply at once, not
        // ramp towards it 60 RPM at a time.
        assert_eq!(damp(500, 1350, 1350, 2500), 1350);
    }

    #[test]
    fn oscillation_settles_instead_of_chasing() {
        // The measured failure: target flips 500 <-> 965 every poll. Undamped
        // that is a 465 RPM swing each tick; damped it must converge.
        let mut rpm = 500;
        for i in 0..40 {
            rpm = damp(rpm, if i % 2 == 0 { 965 } else { 500 }, 500, 2500);
        }
        let swing_after = damp(rpm, 965, 500, 2500).abs_diff(damp(rpm, 500, 500, 2500));
        assert!(swing_after <= SLEW_UP_RPM + SLEW_DOWN_RPM,
                "per-tick swing {swing_after} should be bounded by the slew limits");
        assert!(rpm > 500 && rpm < 965, "should settle between the extremes, got {rpm}");
    }
}

#[cfg(test)]
mod case_tests {
    use super::{FanController, Readings};
    use crate::config::{FanConfig, FanSource, SpeedCurve};

    fn fan(tag: &str, case: &[&str]) -> FanController {
        let dir = std::env::temp_dir().join(format!("neofand-slot-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, value) in [("min", "500"), ("max", "2500"), ("manual", "0"), ("output", "0")] {
            std::fs::write(dir.join(format!("fan2_{name}")), value).unwrap();
        }
        let config = FanConfig {
            gpu_low_temp: 54,
            gpu_high_temp: 79,
            cpu_low_temp: 70,
            cpu_high_temp: 92,
            psu_low_temp: 50,
            psu_high_temp: 75,
            power_low_watts: 350,
            power_high_watts: 1100,
            source: FanSource::Gpu,
            speed_curve: SpeedCurve::Exponential,
            always_full_speed: false,
            cover_open_rpm: 0,
            max_rpm: 0,
            case_sensors: case.iter().map(|s| s.parse().unwrap()).collect(),
        };
        let fan = FanController::new(dir.join("fan2"), config).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        fan
    }

    fn readings(ts1a: u8, ts2e: u8) -> Readings {
        Readings {
            gpu: 59,
            cpu: 63,
            psu: 49,
            case: vec![("TS1a".to_owned(), ts1a), ("TS2e".to_owned(), ts2e)],
            watts: 498.0,
        }
    }

    const BOTH: &[&str] = &["TS1a:42-56", "TS2e:85-105"];

    // 2026-12-24: dies at 59 C, slots at 68 C, fans at ~500 RPM, cards braked to half speed.
    #[test]
    fn hot_slots_ramp_the_fan_even_when_the_dies_are_cool() {
        let hot = readings(68, 80);
        assert!(fan("off", &[]).calc_speed(&hot, false) < 600);
        let on = fan("on", BOTH);
        assert_eq!(on.calc_speed(&hot, false), 2500);
        assert_eq!(on.explain(&hot).deciding_input, "TS1a");
    }

    #[test]
    fn each_sensor_uses_its_own_range() {
        // 80 C would be flat out on TS1a's range but is normal for TS2e.
        let normal = readings(40, 80);
        assert_eq!(
            fan("cool", BOTH).calc_speed(&normal, false),
            fan("cool0", &[]).calc_speed(&normal, false)
        );
        let on = fan("ts2e", BOTH);
        assert_eq!(on.calc_speed(&readings(40, 95), false), 1500);
        assert_eq!(on.explain(&readings(40, 95)).deciding_input, "TS2e");
    }

    #[test]
    fn the_reported_winner_is_the_one_that_set_the_speed() {
        // Live 2026-12-24: GPU 60 C has the larger raw demand (0.24 vs 0.21), but
        // the cubic curve cuts it to 0.01, so TS1a at 45 C is what moves the fan.
        let on = fan("win", BOTH);
        let mut r = readings(45, 74);
        r.gpu = 60;
        assert_eq!(on.explain(&r).deciding_input, "TS1a");
        r.gpu = 30;
        r.case[0].1 = 30;
        assert_eq!(on.explain(&r).deciding_input, "gpu");
    }

    #[test]
    fn an_unknown_label_asks_for_nothing() {
        let r = readings(40, 80);
        assert_eq!(
            fan("unk", &["XXXX:10-20"]).calc_speed(&r, false),
            fan("unk0", &[]).calc_speed(&r, false)
        );
    }
}
