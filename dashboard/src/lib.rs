//! # gateway-dashboard
//!
//! Native GPUI control dashboard for the omlx gateway (ODD
//! gateway-control-dashboard T4, specs S3/S7/S8/S9).
//!
//! The dashboard reads the proxy's `GET /stats` and drives the additive,
//! loopback-guarded `POST /admin/*` control endpoints. All UI copy is in
//! Spanish (L8); the `/stats` key names stay English because they are a wire
//! contract (S9) — they are explained in Spanish, never renamed.
//!
//! ## Fusion seam (L6 owner clarification)
//!
//! The crate is structured so another GPUI app can embed the dashboard:
//!
//! - [`settings::DashboardSettings`] — every knob (base URL, poll interval,
//!   slider ranges, pressure bands, language) is settings-driven; nothing in
//!   the UI is hardcoded. [`settings::DashboardSettings::from_env`] layers
//!   the additive `GATEWAY_DASHBOARD_*` environment overrides on top of the
//!   defaults (invalid values are ignored, the default stands).
//! - [`client::GatewayClient`] — the UI talks to the proxy only through this
//!   trait; [`client::HttpGatewayClient`] is the loopback HTTP implementation,
//!   and an embedder can substitute its own.
//! - [`view::DashboardView`] — the GPUI `Render` view. Construct it with
//!   `DashboardView::new(settings, client, stats_receiver)` and mount it as
//!   any GPUI root view; [`run_dashboard`] is the thin binary shell that does
//!   exactly that plus the polling task.
//!
//! The binary (`src/main.rs`) is a thin shell: parse args/env into
//! [`settings::DashboardSettings`], then call [`run_dashboard`]. No UI state
//! lives in `main()` globals.
//!
//! ## Safety invariants (S9/S10)
//!
//! - Loopback only: [`url::parse_loopback_url`] refuses every non-loopback
//!   host, any `https` scheme (no TLS stack), userinfo (credentials) and
//!   path prefixes. The HTTP client never reads or sends an `Authorization`
//!   header.
//! - Unavailable is never zero: a failed or malformed scrape produces
//!   [`stats::Snapshot::unavailable`], whose fields are all `None` — the UI
//!   renders "sin conexión" / "—", never a fabricated 0.
//! - Destructive actions ([`actions::ActionKind::Reset`],
//!   [`actions::ActionKind::PauseAdaptive`]) require confirmation before the
//!   POST, and every call shows the server's effective-state response.

pub mod actions;
pub mod client;
pub mod http;
pub mod legend;
pub mod settings;
pub mod stats;
pub mod url;

#[cfg(feature = "app")]
pub mod poll;
#[cfg(feature = "app")]
pub mod view;

#[cfg(feature = "app")]
pub use view::DashboardView;

/// Open the dashboard window and run the app until it closes.
///
/// Thin shell over the fusion seam: builds the loopback client from
/// `settings.base_url`, spawns the bounded poller, opens one GPUI window
/// hosting [`DashboardView`], and wires the poll task. This is what the
/// binary calls; an embedder can instead mount [`DashboardView`] itself.
#[cfg(feature = "app")]
pub fn run_dashboard(settings: settings::DashboardSettings) -> gpui::Result<()> {
    view::run(settings)
}
