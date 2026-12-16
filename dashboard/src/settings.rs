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

/// Environment overrides (local-only, no credentials):
/// - `GATEWAY_DASHBOARD_BASE_URL` — must pass the loopback guard; an
///   invalid value is ignored (the default stands) rather than crashing the
///   app at startup.
/// - `GATEWAY_DASHBOARD_POLL_MS` — poll interval in milliseconds (≥ 250).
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
        settings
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
}
