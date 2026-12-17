//! Settings-driven configuration (L6 owner clarification: "vinculado a los
//! settings para leer y ajustar todo").
//!
//! Nothing in the UI is hardcoded: the base URL, poll interval, slider
//! ranges, pressure bands and language all live here. The binary loads
//! defaults, applies environment overrides ([`DashboardSettings::from_env`])
//! and CLI arguments; an embedder constructs a [`DashboardSettings`]
//! directly. Adjustments made through the UI (slider values) are validated
//! against these ranges before they ever reach an `/admin` endpoint.

use std::time::Duration;

use crate::url;

/// UI language. Only Spanish ships (L8); the field exists so a fusion
/// embedder can see what the copy was written for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Language {
    /// Español — the only shipped language (L8).
    #[default]
    Es,
}

/// A slider range with its grid step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SliderRange {
    pub min: u64,
    pub max: u64,
    /// The grid step (− / + buttons and drag snapping). 0 = free integers.
    pub step: u64,
}

impl SliderRange {
    pub fn new(min: u64, max: u64, step: u64) -> Self {
        SliderRange { min, max, step }
    }

    pub fn clamp(&self, value: u64) -> u64 {
        value.clamp(self.min, self.max)
    }

    /// Move by `steps` grid steps, clamped and snapped (− / + and arrows).
    pub fn step_by(&self, value: u64, steps: i64) -> u64 {
        crate::actions::step_value(value, steps, self.min, self.max, self.step)
    }

    /// Map a drag fraction (0..1) to a snapped value.
    pub fn from_fraction(&self, fraction: f64) -> u64 {
        crate::actions::value_from_fraction(fraction, self.min, self.max, self.step)
    }
}

/// The pressure meter bands (design 06: nominal ≤ 0.35, elevated ≤ 0.75,
/// extreme above).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PressureBands {
    pub nominal_max: f64,
    pub elevated_max: f64,
}

impl Default for PressureBands {
    fn default() -> Self {
        PressureBands {
            nominal_max: 0.35,
            elevated_max: 0.75,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Band {
    Nominal,
    Elevated,
    Extreme,
}

impl PressureBands {
    pub fn band(&self, pressure: f64) -> Band {
        if pressure <= self.nominal_max {
            Band::Nominal
        } else if pressure <= self.elevated_max {
            Band::Elevated
        } else {
            Band::Extreme
        }
    }

    /// The Spanish label for a band (status via text+glyph, never color
    /// alone — L8 requirement 4).
    pub fn label_es(&self, band: Band) -> &'static str {
        match band {
            Band::Nominal => "● nominal",
            Band::Elevated => "▲ elevada",
            Band::Extreme => "▲ extrema",
        }
    }
}

/// Everything the dashboard reads and adjusts through.
#[derive(Debug, Clone, PartialEq)]
pub struct DashboardSettings {
    /// The proxy base URL. Must pass [`url::parse_loopback_url`]; the
    /// default is the omlx loopback forwarder on :8082.
    pub base_url: String,
    /// Bounded poll interval for `GET /stats`.
    pub poll_interval: Duration,
    /// Concurrency slider range (design 06: 1..=16, step 1).
    pub concurrency: SliderRange,
    /// RPM slider range (design 06: 30..=480, step 10).
    pub rpm: SliderRange,
    pub bands: PressureBands,
    pub language: Language,
    /// Initial slider positions (design 06 demo defaults: 8 huecos, 240
    /// RPM). The sliders follow the server's effective state until the user
    /// touches them (the view syncs while untouched).
    pub initial_concurrency: u64,
    pub initial_rpm: u64,
    /// Initial window size (width, height) in pixels.
    pub window_size: (u32, u32),
    /// Below this window width the layout stacks into one column (L8
    /// requirement 1: narrow = stacked, wide = two columns).
    pub narrow_below_px: u32,
}

impl Default for DashboardSettings {
    fn default() -> Self {
        DashboardSettings {
            base_url: "http://127.0.0.1:8082".to_string(),
            poll_interval: Duration::from_secs(2),
            concurrency: SliderRange::new(1, 16, 1),
            rpm: SliderRange::new(30, 480, 10),
            bands: PressureBands::default(),
            language: Language::Es,
            initial_concurrency: 8,
            initial_rpm: 240,
            window_size: (1280, 860),
            narrow_below_px: 880,
        }
    }
}

/// Environment overrides (local-only, no credentials). Policy: an invalid
/// value is ignored and the default stands rather than crashing the app at
/// startup (the same rule as `GATEWAY_DASHBOARD_BASE_URL` / `_POLL_MS`);
/// nothing is renamed or removed — every key is additive (S5).
///
/// - `GATEWAY_DASHBOARD_BASE_URL` — must pass the loopback guard.
/// - `GATEWAY_DASHBOARD_POLL_MS` — poll interval in milliseconds (≥ 250).
/// - `GATEWAY_DASHBOARD_CONCURRENCY_MIN` / `_MAX` / `_STEP` — concurrency
///   slider range (defaults 1 / 16 / 1). `MIN` must be ≥ 1, `MAX` ≥ `MIN`,
///   `STEP` ≥ 0 (0 = free integers). An unparseable component falls back to
///   its default; if the combined range is incoherent (`MIN` > `MAX`) the
///   whole default range stands.
/// - `GATEWAY_DASHBOARD_RPM_MIN` / `_MAX` / `_STEP` — RPM slider range
///   (defaults 30 / 480 / 10), same validation as the concurrency range.
/// - `GATEWAY_DASHBOARD_INITIAL_CONCURRENCY` / `_INITIAL_RPM` — initial
///   slider positions (defaults 8 / 240). Any `u64` is accepted; the view
///   clamps them into the (possibly overridden) ranges at construction.
/// - `GATEWAY_DASHBOARD_WINDOW_WIDTH` / `_HEIGHT` — initial window size in
///   pixels (defaults 1280 / 860); each must be ≥ 1.
/// - `GATEWAY_DASHBOARD_NARROW_BELOW_PX` — below this window width the
///   layout stacks into one column (default 880); must be ≥ 1.
impl DashboardSettings {
    pub fn from_env() -> Self {
        let mut settings = DashboardSettings::default();
        if let Ok(raw) = std::env::var("GATEWAY_DASHBOARD_BASE_URL") {
            if url::parse_loopback_url(&raw).is_ok() {
                settings.base_url = raw;
            }
        }
        if let Ok(raw) = std::env::var("GATEWAY_DASHBOARD_POLL_MS") {
            if let Ok(ms) = raw.parse::<u64>() {
                if ms >= 250 {
                    settings.poll_interval = Duration::from_millis(ms);
                }
            }
        }
        settings.concurrency = range_from_env(
            settings.concurrency,
            "GATEWAY_DASHBOARD_CONCURRENCY_MIN",
            "GATEWAY_DASHBOARD_CONCURRENCY_MAX",
            "GATEWAY_DASHBOARD_CONCURRENCY_STEP",
        );
        settings.rpm = range_from_env(
            settings.rpm,
            "GATEWAY_DASHBOARD_RPM_MIN",
            "GATEWAY_DASHBOARD_RPM_MAX",
            "GATEWAY_DASHBOARD_RPM_STEP",
        );
        if let Some(value) = env_u64("GATEWAY_DASHBOARD_INITIAL_CONCURRENCY") {
            settings.initial_concurrency = value;
        }
        if let Some(value) = env_u64("GATEWAY_DASHBOARD_INITIAL_RPM") {
            settings.initial_rpm = value;
        }
        if let Some(width) = env_u32_at_least_1("GATEWAY_DASHBOARD_WINDOW_WIDTH") {
            settings.window_size.0 = width;
        }
        if let Some(height) = env_u32_at_least_1("GATEWAY_DASHBOARD_WINDOW_HEIGHT") {
            settings.window_size.1 = height;
        }
        if let Some(px) = env_u32_at_least_1("GATEWAY_DASHBOARD_NARROW_BELOW_PX") {
            settings.narrow_below_px = px;
        }
        settings
    }
}

/// Parse a `u64` environment override; unparseable or unset → `None` (the
/// caller keeps its default).
fn env_u64(key: &str) -> Option<u64> {
    std::env::var(key).ok().and_then(|raw| raw.parse().ok())
}

/// Parse a `u32` environment override that must be ≥ 1; anything else
/// (unset, unparseable, zero, above `u32::MAX`) → `None`.
fn env_u32_at_least_1(key: &str) -> Option<u32> {
    env_u64(key)
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value >= 1)
}

/// Apply the `_MIN` / `_MAX` / `_STEP` overrides to a slider range. Each
/// unparseable component falls back to the default's component; if the
/// combined range is incoherent (`min` < 1 or `max` < `min`) the whole
/// default range stands rather than a half-applied override.
fn range_from_env(
    default: SliderRange,
    min_key: &str,
    max_key: &str,
    step_key: &str,
) -> SliderRange {
    let min = env_u64(min_key).unwrap_or(default.min);
    let max = env_u64(max_key).unwrap_or(default.max);
    let step = env_u64(step_key).unwrap_or(default.step);
    if min >= 1 && max >= min {
        SliderRange::new(min, max, step)
    } else {
        default
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn defaults_are_the_omlx_loopback_proxy_and_design_06_ranges() {
        let settings = DashboardSettings::default();
        assert_eq!(settings.base_url, "http://127.0.0.1:8082");
        assert!(url::parse_loopback_url(&settings.base_url).is_ok());
        assert_eq!(settings.poll_interval, Duration::from_secs(2));
        assert_eq!(settings.concurrency, SliderRange::new(1, 16, 1));
        assert_eq!(settings.rpm, SliderRange::new(30, 480, 10));
        assert_eq!(settings.bands.nominal_max, 0.35);
        assert_eq!(settings.bands.elevated_max, 0.75);
        assert_eq!(settings.language, Language::Es);
        assert_eq!(settings.initial_concurrency, 8);
        assert_eq!(settings.initial_rpm, 240);
        assert_eq!(settings.window_size, (1280, 860));
        assert_eq!(settings.narrow_below_px, 880);
    }

    #[test]
    fn bands_map_pressures_to_spanish_labels() {
        let bands = PressureBands::default();
        assert_eq!(bands.band(0.0), Band::Nominal);
        assert_eq!(bands.band(0.35), Band::Nominal);
        assert_eq!(bands.band(0.62), Band::Elevated);
        assert_eq!(bands.band(0.75), Band::Elevated);
        assert_eq!(bands.band(0.9), Band::Extreme);
        assert_eq!(bands.label_es(Band::Elevated), "▲ elevada");
    }

    #[test]
    fn slider_ranges_snap_and_clamp() {
        let concurrency = SliderRange::new(1, 16, 1);
        assert_eq!(concurrency.step_by(8, 1), 9);
        assert_eq!(concurrency.step_by(16, 1), 16);
        assert_eq!(
            concurrency.from_fraction(0.5),
            9,
            "midpoint of 1..16 is 8.5, rounds to 9"
        );
        let rpm = SliderRange::new(30, 480, 10);
        assert_eq!(rpm.step_by(240, -1), 230);
        assert_eq!(rpm.from_fraction(1.0), 480);
    }

    #[test]
    fn env_overrides_apply_and_invalid_values_are_ignored() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Valid override.
        std::env::set_var("GATEWAY_DASHBOARD_BASE_URL", "http://127.0.0.1:9999");
        std::env::set_var("GATEWAY_DASHBOARD_POLL_MS", "500");
        let settings = DashboardSettings::from_env();
        assert_eq!(settings.base_url, "http://127.0.0.1:9999");
        assert_eq!(settings.poll_interval, Duration::from_millis(500));

        // Invalid base URL (non-loopback) and too-fast poll: defaults stand.
        std::env::set_var("GATEWAY_DASHBOARD_BASE_URL", "http://10.0.0.1:8082");
        std::env::set_var("GATEWAY_DASHBOARD_POLL_MS", "1");
        let settings = DashboardSettings::from_env();
        assert_eq!(settings.base_url, "http://127.0.0.1:8082");
        assert_eq!(settings.poll_interval, Duration::from_secs(2));

        std::env::remove_var("GATEWAY_DASHBOARD_BASE_URL");
        std::env::remove_var("GATEWAY_DASHBOARD_POLL_MS");
        let settings = DashboardSettings::from_env();
        assert_eq!(settings.base_url, "http://127.0.0.1:8082");
    }

    const RANGE_ENV_KEYS: [&str; 11] = [
        "GATEWAY_DASHBOARD_CONCURRENCY_MIN",
        "GATEWAY_DASHBOARD_CONCURRENCY_MAX",
        "GATEWAY_DASHBOARD_CONCURRENCY_STEP",
        "GATEWAY_DASHBOARD_RPM_MIN",
        "GATEWAY_DASHBOARD_RPM_MAX",
        "GATEWAY_DASHBOARD_RPM_STEP",
        "GATEWAY_DASHBOARD_INITIAL_CONCURRENCY",
        "GATEWAY_DASHBOARD_INITIAL_RPM",
        "GATEWAY_DASHBOARD_WINDOW_WIDTH",
        "GATEWAY_DASHBOARD_WINDOW_HEIGHT",
        "GATEWAY_DASHBOARD_NARROW_BELOW_PX",
    ];

    fn clear_range_env() {
        for key in RANGE_ENV_KEYS {
            std::env::remove_var(key);
        }
    }

    #[test]
    fn env_overrides_apply_to_ranges_initials_window_and_breakpoint() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("GATEWAY_DASHBOARD_CONCURRENCY_MIN", "2");
        std::env::set_var("GATEWAY_DASHBOARD_CONCURRENCY_MAX", "32");
        std::env::set_var("GATEWAY_DASHBOARD_CONCURRENCY_STEP", "2");
        std::env::set_var("GATEWAY_DASHBOARD_RPM_MIN", "60");
        std::env::set_var("GATEWAY_DASHBOARD_RPM_MAX", "600");
        std::env::set_var("GATEWAY_DASHBOARD_RPM_STEP", "20");
        std::env::set_var("GATEWAY_DASHBOARD_INITIAL_CONCURRENCY", "4");
        std::env::set_var("GATEWAY_DASHBOARD_INITIAL_RPM", "120");
        std::env::set_var("GATEWAY_DASHBOARD_WINDOW_WIDTH", "1440");
        std::env::set_var("GATEWAY_DASHBOARD_WINDOW_HEIGHT", "900");
        std::env::set_var("GATEWAY_DASHBOARD_NARROW_BELOW_PX", "960");
        let settings = DashboardSettings::from_env();
        assert_eq!(settings.concurrency, SliderRange::new(2, 32, 2));
        assert_eq!(settings.rpm, SliderRange::new(60, 600, 20));
        assert_eq!(settings.initial_concurrency, 4);
        assert_eq!(settings.initial_rpm, 120);
        assert_eq!(settings.window_size, (1440, 900));
        assert_eq!(settings.narrow_below_px, 960);
        clear_range_env();
    }

    #[test]
    fn invalid_range_and_window_env_values_fall_back_to_defaults() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let defaults = DashboardSettings::default();

        // Unparseable values: the default stands for each knob.
        std::env::set_var("GATEWAY_DASHBOARD_CONCURRENCY_MAX", "abc");
        std::env::set_var("GATEWAY_DASHBOARD_RPM_MIN", "1.5");
        std::env::set_var("GATEWAY_DASHBOARD_WINDOW_WIDTH", "big");
        std::env::set_var("GATEWAY_DASHBOARD_NARROW_BELOW_PX", "-5");
        let settings = DashboardSettings::from_env();
        assert_eq!(settings.concurrency, defaults.concurrency);
        assert_eq!(settings.rpm, defaults.rpm);
        assert_eq!(settings.window_size, defaults.window_size);
        assert_eq!(settings.narrow_below_px, defaults.narrow_below_px);

        // Semantically invalid: concurrency min must be >= 1, window
        // dimensions and the breakpoint must be >= 1.
        std::env::set_var("GATEWAY_DASHBOARD_CONCURRENCY_MIN", "0");
        std::env::set_var("GATEWAY_DASHBOARD_WINDOW_HEIGHT", "0");
        std::env::set_var("GATEWAY_DASHBOARD_NARROW_BELOW_PX", "0");
        let settings = DashboardSettings::from_env();
        assert_eq!(settings.concurrency, defaults.concurrency);
        assert_eq!(settings.window_size, defaults.window_size);
        assert_eq!(settings.narrow_below_px, defaults.narrow_below_px);

        // Incoherent combination (min > max): the whole default range
        // stands, not a half-applied override.
        std::env::set_var("GATEWAY_DASHBOARD_CONCURRENCY_MIN", "20");
        std::env::set_var("GATEWAY_DASHBOARD_CONCURRENCY_MAX", "16");
        let settings = DashboardSettings::from_env();
        assert_eq!(settings.concurrency, defaults.concurrency);

        clear_range_env();
    }

    #[test]
    fn partial_range_overrides_keep_other_components_and_step_zero_is_free() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Only RPM max overridden: min and step keep their defaults.
        std::env::set_var("GATEWAY_DASHBOARD_RPM_MAX", "360");
        // Step 0 is the documented free-integer mode: valid.
        std::env::set_var("GATEWAY_DASHBOARD_CONCURRENCY_STEP", "0");
        let settings = DashboardSettings::from_env();
        assert_eq!(settings.rpm, SliderRange::new(30, 360, 10));
        assert_eq!(settings.concurrency, SliderRange::new(1, 16, 0));
        clear_range_env();
    }
}
