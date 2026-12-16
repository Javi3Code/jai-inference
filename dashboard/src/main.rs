//! Thin binary shell: parse args/env into settings, run the dashboard.
//! All UI state lives in the view, never here (fusion seam).

use gateway_dashboard::settings::DashboardSettings;

fn main() {
    let mut settings = DashboardSettings::from_env();
    // CLI override: `gateway-dashboard [BASE_URL]`.
    if let Some(raw) = std::env::args().nth(1) {
        settings.base_url = raw;
    }
    if let Err(err) = gateway_dashboard::run_dashboard(settings) {
        eprintln!("gateway-dashboard: {err}");
        std::process::exit(1);
    }
}
