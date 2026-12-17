//! The GPUI dashboard view: one focal pressure read, honest headroom, four
//! action families wired to the real `/admin` endpoints, a persistent
//! Spanish legend and hover/focus tooltips on every technical term.
//!
//! Design authority: `design/gateway-control-dashboard/06-panel-escalable-es.html`
//! (the scalable Spanish panel), with the dark-instrument honesty of 04 and
//! the explainable-control semantics of 05. All UI copy is Spanish (L8);
//! `/stats` key names stay English as the wire contract (S9).
//!
//! Rendering is GPUI-native: the pressure meter and the sliders are drawn
//! with GPUI's own canvas (`paint_quad`) — no webview, no embedded HTML
//! (L6 owner clarification). No animations are used at all, so reduced
//! motion is respected by construction (L8 requirement 4). Status is always
//! text + glyph, never color alone.
//!
//! Fusion seam: [`DashboardView`] is a plain GPUI `Render` view constructed
//! from [`DashboardSettings`] + an `Arc<dyn GatewayClient>` + a stats
//! receiver. Nothing is coupled to `main()`: [`run`] is the thin shell the
//! binary uses; an embedder can mount the view in its own window instead.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    canvas, div, point, px, quad, rgb, transparent_black, Bounds, ClickEvent, Context, FocusHandle,
    FontWeight, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    Point, SharedString, Size, Window, WindowBounds, WindowOptions,
};
use postage::stream::Stream as _;

use crate::actions::{
    self, limits_action, pause_action, reset_action, resume_action, unblock_action, Action,
    RpmChoice,
};
use crate::client::{ClientError, GatewayClient, HttpGatewayClient};
use crate::legend;
use crate::poll;
use crate::settings::{Band, DashboardSettings, SliderRange};
use crate::stats::{Connection, EffectiveState, PressureSource, Snapshot};

// Headless UI behavior tests (gpui test platform). Declared inside `view`
// so they can exercise the view's private state transitions.
#[cfg(all(test, feature = "ui-tests"))]
#[path = "ui_tests.rs"]
mod ui_tests;

/// Register a `debug_bounds` selector for the headless UI tests. The
/// selector API only exists in gpui when its `test-support` feature is on
/// (which `ui-tests` enables) in a debug build; elsewhere this is a no-op,
/// so release builds pay nothing.
#[cfg(all(feature = "ui-tests", debug_assertions))]
fn with_debug_selector<E: gpui::InteractiveElement>(el: E, selector: &'static str) -> E {
    el.debug_selector(move || selector.to_string())
}

#[cfg(not(all(feature = "ui-tests", debug_assertions)))]
fn with_debug_selector<E>(el: E, _selector: &'static str) -> E {
    el
}

// ── Palette: direction 06 (WCAG-AA pairs computed by the design pass) ──
const BG: u32 = 0xeef0f3;
const PANEL: u32 = 0xfbfefd;
const PANEL_2: u32 = 0xe9ecf1;
const INK: u32 = 0x1c1e26;
const MUTED: u32 = 0x51565f;
const LINE: u32 = 0xd3d7de;
const LINE_SOFT: u32 = 0xe3e6eb;
const ACCENT: u32 = 0x1d4fd8;
const ACCENT_INK: u32 = 0x17368f;
const ACCENT_SOFT: u32 = 0xdde6fb;
const DANGER: u32 = 0x8f2618;
const DANGER_SOFT: u32 = 0xf2ddd7;
const WARN_BG: u32 = 0xf3e3c4;
const WARN_INK: u32 = 0x54400f;
const OK_BG: u32 = 0xdcebe2;
const OK_INK: u32 = 0x1d4a33;
const TIP_BG: u32 = 0x1c1e26;
const TIP_INK: u32 = 0xf5f6f8;
const TIP_TERM: u32 = 0x9db8f5;
const BAND_EXTREME: u32 = 0xeccfc6;

const MONO: &str = "Menlo";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SliderId {
    MaxConcurrent,
    Rpm,
}

impl SliderId {
    fn index(self) -> usize {
        match self {
            SliderId::MaxConcurrent => 0,
            SliderId::Rpm => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfirmKind {
    Reset,
    Pause,
}

#[derive(Debug, Clone)]
struct Tooltip {
    term: &'static str,
    at: Point<Pixels>,
}

/// The embeddable dashboard view.
pub struct DashboardView {
    settings: DashboardSettings,
    client: Arc<dyn GatewayClient>,
    stats_rx: Option<postage::mpsc::Receiver<Snapshot>>,
    poll_task_started: bool,
    snapshot: Snapshot,
    /// The server's effective-state response to the last action (the
    /// receipt, S10).
    receipt: Option<EffectiveState>,
    receipt_error: Option<String>,
    // slider state
    maxc: u64,
    rpm: u64,
    /// True once the user touched a slider: afterwards the sliders stop
    /// following the server's effective state.
    sliders_dirty: bool,
    dragging: Option<SliderId>,
    /// Absolute track bounds, captured by each slider canvas's prepaint so
    /// the drag maps the mouse x to a value (even slightly outside).
    track_cells: [Rc<Cell<Option<Bounds<Pixels>>>>; 2],
    // chrome state
    tooltip: Option<Tooltip>,
    mouse: Point<Pixels>,
    confirm: Option<ConfirmKind>,
    maxc_focus: FocusHandle,
    rpm_focus: FocusHandle,
}

impl DashboardView {
    /// Construct the view. `stats_rx` is the poller's channel (see
    /// [`crate::poll::spawn_poller`]); pass `None` to run without polling
    /// (e.g. an embedder feeding snapshots itself).
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        settings: DashboardSettings,
        client: Arc<dyn GatewayClient>,
        stats_rx: Option<postage::mpsc::Receiver<Snapshot>>,
    ) -> Self {
        let maxc_focus = cx.focus_handle();
        let rpm_focus = cx.focus_handle();
        window.focus(&maxc_focus, cx);
        let mut view = Self {
            settings,
            client,
            stats_rx,
            poll_task_started: false,
            snapshot: Snapshot::unavailable("el panel aún no ha leído el proxy"),
            receipt: None,
            receipt_error: None,
            maxc: 0,
            rpm: 0,
            sliders_dirty: false,
            dragging: None,
            track_cells: [Rc::new(Cell::new(None)), Rc::new(Cell::new(None))],
            tooltip: None,
            mouse: point(px(0.), px(0.)),
            confirm: None,
            maxc_focus,
            rpm_focus,
        };
        view.maxc = view
            .settings
            .concurrency
            .clamp(view.settings.initial_concurrency);
        view.rpm = view.settings.rpm.clamp(view.settings.initial_rpm);
        view
    }

    // ── state transitions ──────────────────────────────────────────────

    /// Apply one polled snapshot. While the user has not touched the
    /// sliders, they follow the server's effective state.
    fn apply_snapshot(&mut self, snapshot: Snapshot) {
        self.snapshot = snapshot;
        if !self.sliders_dirty {
            if let Some(value) = self
                .snapshot
                .effective_max_concurrent
                .or(self.snapshot.max_concurrent)
            {
                self.maxc = self.settings.concurrency.clamp(value);
            }
            if let Some(value) = self.snapshot.effective_rpm.or(self.snapshot.rpm_limit) {
                self.rpm = self.settings.rpm.clamp(value);
            }
        }
    }

    /// Apply the result of one `/admin` call: the receipt on success, the
    /// error message on failure. The receipt is the server's own
    /// effective-state response (S10) — never a client-side guess.
    fn apply_result(&mut self, result: Result<EffectiveState, ClientError>) {
        match result {
            Ok(state) => {
                self.receipt = Some(state.clone());
                self.receipt_error = None;
                if !self.sliders_dirty {
                    if let Some(value) = state.max_concurrent {
                        self.maxc = self.settings.concurrency.clamp(value);
                    }
                    if let Some(value) = state.rpm_limit.or(state.effective_rpm) {
                        self.rpm = self.settings.rpm.clamp(value);
                    }
                }
            }
            Err(err) => {
                self.receipt_error = Some(err.to_string());
            }
        }
    }

    /// Run one action off the UI thread and show the server's response.
    fn dispatch(&mut self, action: Action, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.apply_action(&action) })
                .await;
            // The view may already be released; nothing to update then.
            let _ = this.update(cx, |view, _cx| view.apply_result(result));
        })
        .detach();
    }

    /// Consume the poller channel on the main thread without ever blocking
    /// on it: the async task awaits the channel and updates the view.
    fn start_polling(&mut self, cx: &mut Context<Self>) {
        if self.poll_task_started {
            return;
        }
        let Some(rx) = self.stats_rx.take() else {
            return;
        };
        self.poll_task_started = true;
        cx.spawn(async move |this, cx| {
            let mut rx = rx;
            while let Some(snapshot) = rx.recv().await {
                // Stop the task once the view is released.
                if this
                    .update(cx, |view, _cx| view.apply_snapshot(snapshot))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    // ── slider logic ───────────────────────────────────────────────────

    fn range(&self, id: SliderId) -> SliderRange {
        match id {
            SliderId::MaxConcurrent => self.settings.concurrency,
            SliderId::Rpm => self.settings.rpm,
        }
    }

    fn focus_for(&self, id: SliderId) -> &FocusHandle {
        match id {
            SliderId::MaxConcurrent => &self.maxc_focus,
            SliderId::Rpm => &self.rpm_focus,
        }
    }

    fn value(&self, id: SliderId) -> u64 {
        match id {
            SliderId::MaxConcurrent => self.maxc,
            SliderId::Rpm => self.rpm,
        }
    }

    fn set_value(&mut self, id: SliderId, value: u64) {
        let value = self.range(id).clamp(value);
        match id {
            SliderId::MaxConcurrent => self.maxc = value,
            SliderId::Rpm => self.rpm = value,
        }
        self.sliders_dirty = true;
    }

    fn step(&mut self, id: SliderId, steps: i64) {
        let range = self.range(id);
        let value = range.step_by(self.value(id), steps);
        self.set_value(id, value);
    }

    /// Mouse down on the track: grab state + jump to the click position.
    fn slider_down(&mut self, id: SliderId, position: Point<Pixels>) {
        self.dragging = Some(id);
        self.slider_drag(id, position);
    }

    /// While grabbed: map the mouse x over the captured track bounds to a
    /// snapped value (clamped at both ends).
    fn slider_drag(&mut self, id: SliderId, position: Point<Pixels>) {
        let Some(track) = self.track_cells[id.index()].get() else {
            return;
        };
        let width = track.size.width.as_f32().max(1.0);
        let offset = (position.x.as_f32() - track.origin.x.as_f32()).clamp(0.0, width);
        let fraction = offset / width;
        let range = self.range(id);
        let value = range.from_fraction(fraction as f64);
        self.set_value(id, value);
    }

    fn slider_key(&mut self, id: SliderId, key: &str) {
        match key {
            "left" | "down" => self.step(id, -1),
            "right" | "up" => self.step(id, 1),
            _ => {}
        }
    }

    // ── previews (pure, from actions.rs) ───────────────────────────────

    fn preview_maxc(&self) -> String {
        actions::consequence_preview_maxc(
            self.maxc,
            self.snapshot.in_use,
            self.snapshot.oldest_wait_ms,
        )
    }

    fn preview_rpm(&self) -> String {
        let current = self
            .snapshot
            .effective_rpm
            .or_else(|| self.receipt.as_ref().and_then(|r| r.rpm_limit))
            .or(self.snapshot.rpm_limit);
        actions::consequence_preview_rpm(self.rpm, current)
    }

    /// The effective concurrency the UI currently knows about.
    fn effective_maxc(&self) -> Option<u64> {
        self.receipt
            .as_ref()
            .and_then(|r| r.max_concurrent)
            .or(self.snapshot.effective_max_concurrent)
            .or(self.snapshot.max_concurrent)
    }

    fn effective_rpm(&self) -> Option<u64> {
        self.receipt
            .as_ref()
            .and_then(|r| r.rpm_limit.or(r.effective_rpm))
            .or(self.snapshot.effective_rpm)
            .or(self.snapshot.rpm_limit)
    }
}

// ── formatting helpers ──────────────────────────────────────────────────

/// Thousands separated by spaces, the design's tabular-nums look.
fn fmt_num(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (digits.len() - idx) % 3 == 0 {
            out.push(' ');
        }
        out.push(ch);
    }
    out
}

/// `None` renders as "—" (unknown), never as 0.
fn fmt_opt(value: Option<u64>) -> String {
    value.map(fmt_num).unwrap_or_else(|| "—".into())
}

fn fmt_opt_bool(value: Option<bool>, yes: &str, no: &str) -> String {
    match value {
        Some(true) => yes.into(),
        Some(false) => no.into(),
        None => "—".into(),
    }
}

fn fmt_pressure(value: Option<f64>) -> String {
    match value {
        Some(value) => format!("{:.2}", value).replace('.', ","),
        None => "—".into(),
    }
}

fn fmt_opt_f64(value: Option<f64>) -> String {
    match value {
        Some(value) => format!("{value:.1}"),
        None => "—".into(),
    }
}

// ── rendering ───────────────────────────────────────────────────────────

impl Render for DashboardView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.start_polling(cx);
        let width = window.bounds().size.width.as_f32();
        let narrow = width < self.settings.narrow_below_px as f32;

        let mut root = div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .bg(rgb(BG))
            .text_color(rgb(INK))
            .p_4()
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _window, _cx| {
                this.mouse = ev.position;
            }))
            .child(self.render_header())
            .child(self.render_connection_banner());

        // The deck: two columns when wide, one stacked column when narrow
        // (L8 requirement 1 — density adapts, no fixed 1440 px composition).
        // `min_w(0)` on both columns: without it a flex item floors at its
        // min-content width and long Spanish sentences would blow the deck
        // out past the window instead of wrapping.
        let main_col = div()
            .flex()
            .flex_col()
            .gap_3()
            .flex_1()
            .min_w(px(0.))
            .child(self.render_pressure_panel(cx))
            .child(self.render_sliders_panel(window, cx))
            .child(self.render_other_actions_panel(cx))
            .child(self.render_read_panel(cx))
            .child(self.render_effective_panel(cx));

        let legend_col = div()
            .flex()
            .flex_col()
            .gap_3()
            .min_w(px(0.))
            .when(!narrow, |this| this.w(px(400.)))
            .child(self.render_legend_panel());

        let deck = if narrow {
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(main_col)
                .child(legend_col)
        } else {
            div()
                .flex()
                .flex_row()
                .gap_4()
                .items_start()
                .child(main_col)
                .child(legend_col)
        };
        root = root.child(deck);

        // Tooltip overlay (hover AND focus show the same copy).
        if let Some(tooltip) = self.tooltip.clone() {
            if let Some(term) = legend::term(tooltip.term) {
                let bounds = window.bounds().size;
                let x = (tooltip.at.x.as_f32() + 12.)
                    .min(bounds.width.as_f32() - 360.)
                    .max(8.);
                let y = (tooltip.at.y.as_f32() + 18.)
                    .min(bounds.height.as_f32() - 180.)
                    .max(8.);
                root = root.child(
                    div()
                        .absolute()
                        .left(px(x))
                        .top(px(y))
                        .max_w(px(340.))
                        .bg(rgb(TIP_BG))
                        .text_color(rgb(TIP_INK))
                        .rounded_md()
                        .p_3()
                        .text_size(px(13.))
                        .child(
                            div()
                                .font_family(MONO)
                                .text_color(rgb(TIP_TERM))
                                .font_weight(FontWeight::BOLD)
                                .child(SharedString::from(term.key)),
                        )
                        .child(format!("{} Si lo cambias: {}", term.what, term.if_changed)),
                );
            }
        }

        // Confirmation overlay for destructive actions (reset, pause).
        if let Some(kind) = self.confirm {
            root = root.child(self.render_confirm_overlay(kind, cx));
        }

        root
    }
}

impl DashboardView {
    fn render_header(&self) -> impl IntoElement {
        let connected = self.snapshot.is_connected();
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .flex_wrap()
            .border_b_2()
            .border_color(rgb(INK))
            .pb_2()
            .child(
                div()
                    .text_size(px(20.))
                    .font_weight(FontWeight::BOLD)
                    .child("Panel de control del gateway"),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(rgb(MUTED))
                    .child(format!(
                        "stack de inferencia local · GET /stats · {} · solo local (loopback), sin credenciales",
                        self.settings.base_url
                    )),
            )
            .child(self.chip(
                if connected { "● en línea" } else { "● sin conexión" },
                if connected { OK_BG } else { DANGER_SOFT },
                if connected { OK_INK } else { DANGER },
            ))
    }

    fn render_connection_banner(&self) -> impl IntoElement {
        match &self.snapshot.connection {
            Connection::Connected => div(),
            Connection::Unavailable { reason } => div()
                .bg(rgb(WARN_BG))
                .border_1()
                .border_color(rgb(0xd6bf8d))
                .rounded_md()
                .px_3()
                .py_2()
                .text_size(px(13.5))
                .text_color(rgb(WARN_INK))
                .child(format!(
                    "Sin conexión con el proxy ({reason}). Los valores no son cero: son desconocidos (—). El panel reintenta solo."
                )),
        }
    }

    fn chip(&self, label: impl Into<SharedString>, bg: u32, ink: u32) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded_full()
            .bg(rgb(bg))
            .text_color(rgb(ink))
            .border_1()
            .border_color(rgb(LINE))
            .text_size(px(12.5))
            .font_weight(FontWeight::BOLD)
            .child(label.into())
    }

    /// A panel with a title, an optional subtitle and an optional chip.
    fn panel(
        &self,
        title: impl Into<SharedString>,
        subtitle: Option<impl Into<SharedString>>,
        chip: Option<(String, u32, u32)>,
        body: impl IntoElement,
    ) -> impl IntoElement {
        let mut head = div()
            .flex()
            .flex_row()
            .items_start()
            .justify_between()
            .gap_2()
            .flex_wrap()
            .child(
                div().flex().flex_col().child(
                    div()
                        .text_size(px(15.))
                        .font_weight(FontWeight::BOLD)
                        .child(title.into()),
                ),
            );
        if let Some(subtitle) = subtitle {
            head = head.child(
                div().flex().flex_col().child(
                    div()
                        .text_size(px(12.5))
                        .text_color(rgb(MUTED))
                        .child(subtitle.into()),
                ),
            );
        }
        if let Some((label, bg, ink)) = chip {
            head = head.child(self.chip(&label, bg, ink));
        }
        div()
            .bg(rgb(PANEL))
            .border_1()
            .border_color(rgb(LINE))
            .rounded_lg()
            .p_4()
            .flex()
            .flex_col()
            .gap_2()
            .child(head)
            .child(body)
    }

    /// A hint term: monospace key with a hover tooltip (the same copy the
    /// persistent legend carries). Keyboard users read the legend, which is
    /// always visible.
    fn hint(&mut self, key: &'static str, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self
            .tooltip
            .as_ref()
            .is_some_and(|tooltip| tooltip.term == key);
        div()
            .font_family(MONO)
            .text_size(px(13.))
            .text_color(rgb(ACCENT_INK))
            .border_b_1()
            .border_color(rgb(ACCENT))
            .rounded_sm()
            .px_1()
            .when(active, |this| this.bg(rgb(ACCENT_SOFT)))
            .cursor_pointer()
            .id(format!("hint-{key}"))
            .on_hover(cx.listener(move |this, entered: &bool, _window, _cx| {
                if *entered {
                    this.tooltip = Some(Tooltip {
                        term: key,
                        at: this.mouse,
                    });
                } else if this
                    .tooltip
                    .as_ref()
                    .is_some_and(|tooltip| tooltip.term == key)
                {
                    this.tooltip = None;
                }
            }))
            .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _window, _cx| {
                this.mouse = ev.position;
                if let Some(tooltip) = &mut this.tooltip {
                    if tooltip.term == key {
                        tooltip.at = ev.position;
                    }
                }
            }))
            .child(format!("{key} ⓘ"))
    }

    fn render_pressure_panel(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        // Copy the wire values out first: the hint/fact builders below take
        // &mut self, so no borrow of self.snapshot may stay live.
        let pressure = self.snapshot.pressure;
        let pressure_source = self.snapshot.pressure_source;
        let in_use = self.snapshot.in_use;
        let max_concurrent = self.snapshot.max_concurrent;
        let shed_total = self.snapshot.shed_total;
        let oldest_wait_ms = self.snapshot.oldest_wait_ms;
        let tokens_reserved = self.snapshot.tokens_reserved;
        let tokens_max = self.snapshot.tokens_max_per_minute;
        let connected = self.snapshot.is_connected();
        let (chip_label, chip_bg, chip_ink) = match (connected, pressure) {
            (false, _) => ("● sin datos".to_string(), WARN_BG, WARN_INK),
            (true, None) => ("— sin lectura".to_string(), PANEL_2, MUTED),
            (true, Some(pressure)) => {
                let band = self.settings.bands.band(pressure);
                (
                    self.settings.bands.label_es(band).to_string(),
                    match band {
                        Band::Nominal => OK_BG,
                        Band::Elevated => WARN_BG,
                        Band::Extreme => BAND_EXTREME,
                    },
                    match band {
                        Band::Nominal => OK_INK,
                        Band::Elevated => WARN_INK,
                        Band::Extreme => DANGER,
                    },
                )
            }
        };
        let source_note = match pressure_source {
            PressureSource::AdaptiveScore => "fuente: adaptive.pressure_score",
            PressureSource::LimiterOccupancy => {
                "fuente: ocupación del límite (in_use / max_concurrent)"
            }
            PressureSource::Unknown => "fuente: desconocida — nunca se muestra como 0",
        };

        let bands = self.settings.bands;
        let meter = canvas(
            move |bounds, _window, _cx| bounds,
            move |bounds, _prepared, window, _cx| {
                let height = bounds.size.height;
                let track_h = px(16.);
                let track = Bounds::new(
                    point(bounds.origin.x, bounds.origin.y + (height - track_h) / 2.),
                    Size::new(bounds.size.width, track_h),
                );
                let split = |fraction: f64| track.origin.x + track.size.width * fraction as f32;
                // Bands: nominal ≤ 0.35, elevated ≤ 0.75, extreme above.
                window.paint_quad(quad(
                    Bounds::new(
                        point(track.origin.x, track.origin.y),
                        Size::new(split(bands.nominal_max) - track.origin.x, track_h),
                    ),
                    px(8.),
                    rgb(OK_BG),
                    px(0.),
                    transparent_black(),
                    Default::default(),
                ));
                window.paint_quad(quad(
                    Bounds::new(
                        point(split(bands.nominal_max), track.origin.y),
                        Size::new(
                            split(bands.elevated_max) - split(bands.nominal_max),
                            track_h,
                        ),
                    ),
                    px(0.),
                    rgb(WARN_BG),
                    px(0.),
                    transparent_black(),
                    Default::default(),
                ));
                window.paint_quad(quad(
                    Bounds::new(
                        point(split(bands.elevated_max), track.origin.y),
                        Size::new(
                            track.origin.x + track.size.width - split(bands.elevated_max),
                            track_h,
                        ),
                    ),
                    px(8.),
                    rgb(BAND_EXTREME),
                    px(0.),
                    transparent_black(),
                    Default::default(),
                ));
                // The marker: where the pressure sits right now.
                if let Some(pressure) = pressure {
                    let marker_x = split(pressure.clamp(0.0, 1.0));
                    window.paint_quad(quad(
                        Bounds::new(
                            point(marker_x - px(1.5), track.origin.y - px(3.)),
                            Size::new(px(3.), track_h + px(6.)),
                        ),
                        px(1.5),
                        rgb(INK),
                        px(0.),
                        transparent_black(),
                        Default::default(),
                    ));
                }
                // Border.
                window.paint_quad(quad(
                    track,
                    px(8.),
                    transparent_black(),
                    px(1.),
                    rgb(LINE),
                    Default::default(),
                ));
            },
        )
        .h(px(28.))
        .flex_1();

        let waiting_note = oldest_wait_ms
            .filter(|ms| *ms > 0)
            .map(|ms| format!(" (la más antigua lleva {ms} ms esperando)"))
            .unwrap_or_default();

        let oldest_wait_text = oldest_wait_ms
            .map(|ms| format!("{ms} ms"))
            .unwrap_or_else(|| "—".into());
        let shed_text = fmt_opt(shed_total);
        let in_use_text = format!("{}/{}", fmt_opt(in_use), fmt_opt(max_concurrent));
        let tokens_text = format!("{}/{}", fmt_opt(tokens_reserved), fmt_opt(tokens_max));
        let facts = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap_4()
            .child(self.fact("oldest_wait_ms", oldest_wait_text, cx))
            .child(self.fact("shed_total", shed_text, cx))
            .child(self.fact("in_use", in_use_text, cx))
            .child(self.fact("tokens.reserved", tokens_text, cx));

        let body = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_4()
                    .flex_wrap()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(self.hint("pressure_score", cx))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_baseline()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(40.))
                                            .font_weight(FontWeight::BOLD)
                                            .font_family(MONO)
                                            .child(fmt_pressure(pressure)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(14.))
                                            .text_color(rgb(MUTED))
                                            .child("/ 1,00"),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(rgb(MUTED))
                                    .child(source_note),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(220.))
                            .child(meter)
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .text_size(px(11.5))
                                    .text_color(rgb(MUTED))
                                    .child(div().flex_1().child("nominal ≤ 0,35"))
                                    .child(div().flex_1().child("elevada"))
                                    .child(div().flex_1().child("extrema > 0,75")),
                            ),
                    ),
            )
            .child(facts)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .flex_wrap()
                    .border_t_1()
                    .border_color(rgb(LINE_SOFT))
                    .pt_3()
                    .child(self.button(
                        "btn-unblock",
                        "Desatascar admisiones: subir la concurrencia al techo",
                        ACCENT,
                        rgb(PANEL),
                        cx.listener(|this, _event: &ClickEvent, _window, cx| {
                            this.dispatch(unblock_action(None), cx);
                        }),
                    ))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.5))
                            .text_color(rgb(MUTED))
                            .child(format!(
                                "Qué hace: el límite sube, así que las peticiones en espera entran al instante{waiting_note}. No existe una cola que vaciar: subir el límite es el desbloqueo. Coste: más peticiones a la vez, el Mac trabaja más y cada una puede ir algo más lenta."
                            )),
                    ),
            );

        self.panel(
            "Presión ahora mismo",
            Some("qué tan fuerte se empuja el sistema, de 0 a 1"),
            Some((chip_label, chip_bg, chip_ink)),
            body,
        )
    }

    /// One honest-headroom fact: a hint term + a tabular value.
    fn fact(
        &mut self,
        key: &'static str,
        value: String,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .flex_row()
            .items_baseline()
            .gap_1()
            .text_size(px(13.))
            .text_color(rgb(MUTED))
            .child(self.hint(key, cx))
            .child(
                div()
                    .font_family(MONO)
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(INK))
                    .child(value),
            )
    }

    fn render_sliders_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let body = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(self.render_slider(SliderId::MaxConcurrent, "huecos", window, cx))
            .child(self.render_slider(SliderId::Rpm, "/ min", window, cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .flex_wrap()
                    .border_t_1()
                    .border_color(rgb(LINE_SOFT))
                    .pt_3()
                    .child(self.button(
                        "btn-apply",
                        "Aplicar ambos",
                        ACCENT,
                        rgb(PANEL),
                        cx.listener(|this, _event: &ClickEvent, _window, cx| {
                            let action =
                                limits_action(Some(this.maxc), Some(RpmChoice::Value(this.rpm)));
                            this.dispatch(action, cx);
                        }),
                    ))
                    .child(self.button(
                        "btn-reset-sliders",
                        "Volver a los actuales",
                        PANEL,
                        rgb(ACCENT_INK),
                        cx.listener(|this, _event: &ClickEvent, _window, _cx| {
                            this.sliders_dirty = false;
                            if let Some(value) = this.effective_maxc() {
                                this.maxc = this.settings.concurrency.clamp(value);
                            }
                            if let Some(value) = this.effective_rpm() {
                                this.rpm = this.settings.rpm.clamp(value);
                            }
                        }),
                    )),
            );
        self.panel(
            "Ajustar los límites — arrastra o usa − / +",
            Some("arrastra el control, o pulsa − / + (o las flechas con el foco). Una vista previa en vivo muestra la consecuencia antes de confirmar."),
            None,
            body,
        )
    }

    fn render_slider(
        &mut self,
        id: SliderId,
        unit: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let range = self.range(id);
        let value = self.value(id);
        let fraction = (value - range.min) as f32 / (range.max - range.min).max(1) as f32;
        let grabbed = self.dragging == Some(id);
        let focused = self.focus_for(id).is_focused(window);
        let (term, preview) = match id {
            SliderId::MaxConcurrent => ("max_concurrent", self.preview_maxc()),
            SliderId::Rpm => ("max_requests_per_minute", self.preview_rpm()),
        };
        let cell = self.track_cells[id.index()].clone();

        let (down_id, up_id) = match id {
            SliderId::MaxConcurrent => ("step-maxc-down", "step-maxc-up"),
            SliderId::Rpm => ("step-rpm-down", "step-rpm-up"),
        };
        let track_id = match id {
            SliderId::MaxConcurrent => "track-maxc",
            SliderId::Rpm => "track-rpm",
        };
        let track_canvas = canvas(
            move |bounds, _window, _cx| {
                // Capture the absolute track bounds for the drag mapping.
                cell.set(Some(bounds));
                bounds
            },
            move |bounds, _prepared, window, _cx| {
                let height = bounds.size.height;
                let track_h = px(8.);
                let track = Bounds::new(
                    point(bounds.origin.x, bounds.origin.y + (height - track_h) / 2.),
                    Size::new(bounds.size.width, track_h),
                );
                window.paint_quad(quad(
                    track,
                    px(4.),
                    rgb(PANEL_2),
                    px(1.),
                    rgb(LINE),
                    Default::default(),
                ));
                let fill_w = track.size.width * fraction;
                window.paint_quad(quad(
                    Bounds::new(track.origin, Size::new(fill_w, track_h)),
                    px(4.),
                    rgb(ACCENT),
                    px(0.),
                    transparent_black(),
                    Default::default(),
                ));
                // Thumb: a circle; enlarged with a ring while grabbed.
                let center = point(track.origin.x + fill_w, track.origin.y + track_h / 2.);
                let radius = if grabbed { px(13.) } else { px(11.) };
                if grabbed {
                    window.paint_quad(quad(
                        Bounds::centered_at(
                            center,
                            Size::new(radius * 2. + px(6.), radius * 2. + px(6.)),
                        ),
                        radius + px(3.),
                        rgb(ACCENT_SOFT),
                        px(0.),
                        transparent_black(),
                        Default::default(),
                    ));
                }
                window.paint_quad(quad(
                    Bounds::centered_at(center, Size::new(radius * 2., radius * 2.)),
                    radius,
                    rgb(PANEL),
                    px(3.),
                    rgb(ACCENT),
                    Default::default(),
                ));
            },
        )
        .size_full();

        div()
            .flex()
            .flex_col()
            .gap_1()
            .py_2()
            .border_b_1()
            .border_color(rgb(LINE_SOFT))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .child(div().text_color(rgb(MUTED)).child("⠿"))
                    .child(self.hint(term, cx))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_baseline()
                            .gap_1()
                            .ml_auto()
                            .child(
                                div()
                                    .font_family(MONO)
                                    .text_size(px(17.))
                                    .font_weight(FontWeight::BOLD)
                                    .child(fmt_num(value)),
                            )
                            .child(div().text_size(px(12.)).text_color(rgb(MUTED)).child(unit)),
                    )
                    .child(self.step_button(down_id, "−", id, -1, cx))
                    .child(self.step_button(up_id, "+", id, 1, cx)),
            )
            .child(
                div()
                    .id(track_id)
                    .flex_1()
                    .h(px(28.))
                    .min_w(px(140.))
                    .when(grabbed, |this| this.cursor_grabbing())
                    .when(!grabbed, |this| this.cursor_grab())
                    .when(focused, |this| {
                        this.border_2().border_color(rgb(ACCENT)).rounded_sm()
                    })
                    .child(track_canvas)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, _window, _cx| {
                            this.slider_down(id, ev.position);
                        }),
                    )
                    .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _window, _cx| {
                        this.mouse = ev.position;
                        if this.dragging == Some(id) {
                            this.slider_drag(id, ev.position);
                        }
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _ev: &MouseUpEvent, _window, _cx| {
                            this.dragging = None;
                        }),
                    )
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(|this, _ev: &MouseUpEvent, _window, _cx| {
                            this.dragging = None;
                        }),
                    )
                    .focusable()
                    .track_focus(self.focus_for(id))
                    .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _window, _cx| {
                        this.slider_key(id, &ev.keystroke.key);
                    })),
            )
            .child(
                div()
                    .bg(rgb(PANEL_2))
                    .border_1()
                    .border_color(rgb(LINE))
                    .rounded_md()
                    .px_3()
                    .py_2()
                    .text_size(px(13.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(MUTED))
                            .child("VISTA PREVIA — NADA ENVIADO AÚN"),
                    )
                    .child(preview),
            )
    }

    fn step_button(
        &self,
        id: &'static str,
        label: &'static str,
        slider: SliderId,
        steps: i64,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        with_debug_selector(
            div()
                .id(id)
                .size(px(30.))
                .flex()
                .items_center()
                .justify_center()
                .border_1()
                .border_color(rgb(LINE))
                .rounded_md()
                .bg(rgb(PANEL_2))
                .text_size(px(15.))
                .font_weight(FontWeight::BOLD)
                .cursor_pointer()
                .hover(|this| this.border_color(rgb(ACCENT)).text_color(rgb(ACCENT_INK)))
                .on_click(cx.listener(move |this, _event, _window, _cx| {
                    this.step(slider, steps);
                }))
                .child(label),
            id,
        )
    }

    fn render_other_actions_panel(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let adaptive_enabled = self.snapshot.adaptive_enabled;
        let paused = self.snapshot.adaptive_paused == Some(true);
        let pause_label = if paused {
            "Reanudar lo adaptativo"
        } else {
            "Pausar lo adaptativo"
        };
        let body = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .flex_wrap()
                    .child(self.button(
                        "btn-defaults",
                        "Restaurar valores por defecto…",
                        DANGER_SOFT,
                        rgb(DANGER),
                        cx.listener(|this, _event: &ClickEvent, _window, _cx| {
                            this.confirm = Some(ConfirmKind::Reset);
                        }),
                    ))
                    .child(self.button(
                        "btn-pause",
                        pause_label,
                        PANEL,
                        rgb(ACCENT_INK),
                        cx.listener(move |this, _event: &ClickEvent, _window, cx| {
                            if paused {
                                this.dispatch(resume_action(), cx);
                            } else {
                                this.confirm = Some(ConfirmKind::Pause);
                            }
                        }),
                    ))
                    .when(!adaptive_enabled, |this| {
                        this.child(
                            div()
                                .text_size(px(12.5))
                                .text_color(rgb(MUTED))
                                .child("el controlador adaptativo no está activo (el proxy lo responde 409)"),
                        )
                    }),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(rgb(MUTED))
                    .child("Pausar no detiene nada: las peticiones en marcha terminan y las admisiones nuevas se sujetan a un suelo (concurrencia 1 + un RPM mínimo) hasta que baje la presión o reanudes. No es el interruptor de límites: desactivar limiter.enforced (set_enforced(false)) desactivaría todos los límites — es lo contrario de una pausa. Restaurar valores por defecto devuelve la concurrencia y el RPM a los de arranque; la presión elevada podría hacer rechazarse de nuevo a las peticiones en espera. Ambos piden confirmación."),
            );
        self.panel(
            "Otras acciones",
            Some("restaurar los valores por defecto y pausar / reanudar el controlador adaptativo"),
            None,
            body,
        )
    }

    fn render_read_panel(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let served = fmt_opt(self.snapshot.requests_served);
        let errors = fmt_opt(self.snapshot.errors);
        let rejected = fmt_opt(self.snapshot.requests_rejected_total);
        let ttft = self
            .snapshot
            .avg_ttft_ms
            .map(|ms| format!("{ms} ms"))
            .unwrap_or_else(|| "—".into());
        let tok_s = fmt_opt_f64(self.snapshot.avg_tok_s);
        let completion = fmt_opt(self.snapshot.completion_tokens_total);
        let body = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap_5()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(280.))
                    .child(self.read_item("requests_served", served, cx))
                    .child(self.read_item("errors", errors, cx))
                    .child(self.read_item("requests_rejected_total", rejected, cx)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(280.))
                    .child(self.read_item("avg_ttft_ms", ttft, cx))
                    .child(self.read_item("avg_tok_s", tok_s, cx))
                    .child(self.read_item("completion_tokens_total", completion, cx)),
            );
        self.panel(
            "Lectura rápida",
            Some("los contadores de GET /stats — las claves son un contrato con los clientes y se quedan en inglés; aquí se explican en español"),
            None,
            body,
        )
    }

    fn read_item(
        &mut self,
        key: &'static str,
        value: String,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .flex_row()
            .items_baseline()
            .justify_between()
            .gap_2()
            .py_1()
            .border_b_1()
            .border_color(rgb(LINE_SOFT))
            .child(self.hint(key, cx))
            .child(
                div()
                    .font_family(MONO)
                    .font_weight(FontWeight::BOLD)
                    .child(value),
            )
    }

    fn render_effective_panel(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let enforced = self
            .receipt
            .as_ref()
            .and_then(|receipt| receipt.enforced)
            .or(self.snapshot.enforced);
        let (chip_label, chip_bg, chip_ink) = match enforced {
            Some(true) => ("✓ límites activos".to_string(), OK_BG, OK_INK),
            Some(false) => ("✗ límites desactivados".to_string(), DANGER_SOFT, DANGER),
            None => ("— desconocido".to_string(), PANEL_2, MUTED),
        };
        let effective_maxc = self
            .receipt
            .as_ref()
            .and_then(|receipt| receipt.effective_max_concurrent.or(receipt.max_concurrent))
            .or(self.snapshot.effective_max_concurrent)
            .or(self.snapshot.max_concurrent);
        let effective_rpm = self.effective_rpm();
        let paused = self
            .receipt
            .as_ref()
            .and_then(|receipt| receipt.adaptive_paused)
            .or(self.snapshot.adaptive_paused);

        let mut body = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .gap_3()
                    .py_1()
                    .child(self.hint("enforced", cx))
                    .child(
                        div()
                            .font_family(MONO)
                            .text_size(px(13.5))
                            .child(fmt_opt_bool(enforced, "sí", "no")),
                    ),
            )
            .child(self.eff_row("adaptive.effective_max_concurrent", fmt_opt(effective_maxc)))
            .child(self.eff_row(
                "adaptive.effective_max_requests_per_minute",
                fmt_opt(effective_rpm),
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .gap_3()
                    .py_1()
                    .child(self.hint("paused", cx))
                    .child(
                        div()
                            .font_family(MONO)
                            .text_size(px(13.5))
                            .child(fmt_opt_bool(paused, "sí (en el suelo)", "no")),
                    ),
            );

        // The receipt: the server's own effective-state response to the
        // last action (S10) — never a client-side guess.
        match (&self.receipt, &self.receipt_error) {
            (Some(receipt), _) => {
                body = body.child(
                    div()
                        .mt_2()
                        .bg(rgb(OK_BG))
                        .border_1()
                        .border_color(rgb(0x9dc3ac))
                        .rounded_md()
                        .px_3()
                        .py_2()
                        .text_size(px(13.))
                        .text_color(rgb(OK_INK))
                        .child(format!(
                            "✓ Recibo del servidor: concurrencia {}, RPM {}, límites {}.",
                            fmt_opt(receipt.max_concurrent),
                            fmt_opt(receipt.rpm_limit.or(receipt.effective_rpm)),
                            fmt_opt_bool(receipt.enforced, "activos", "desactivados"),
                        )),
                );
            }
            (None, Some(error)) => {
                body = body.child(
                    div()
                        .mt_2()
                        .bg(rgb(DANGER_SOFT))
                        .border_1()
                        .border_color(rgb(0xd8a99d))
                        .rounded_md()
                        .px_3()
                        .py_2()
                        .text_size(px(13.))
                        .text_color(rgb(DANGER))
                        .child(format!("✗ La última acción no se aplicó: {error}")),
                );
            }
            (None, None) => {
                body = body.child(
                    div()
                        .mt_2()
                        .text_size(px(12.5))
                        .text_color(rgb(MUTED))
                        .child("Cada acción informa aquí con la respuesta efectiva del servidor."),
                );
            }
        }
        self.panel(
            "Estado efectivo — el recibo",
            Some("qué se aplica ahora mismo; cada acción informa aquí"),
            Some((chip_label, chip_bg, chip_ink)),
            body,
        )
    }

    fn eff_row(&self, label: impl Into<SharedString>, value: String) -> impl IntoElement {
        div()
            .flex()
            .flex_row()
            .justify_between()
            .gap_3()
            .py_1()
            .child(
                div()
                    .font_family(MONO)
                    .text_size(px(12.5))
                    .text_color(rgb(MUTED))
                    .child(label.into()),
            )
            .child(div().font_family(MONO).text_size(px(13.5)).child(value))
    }

    fn render_legend_panel(&self) -> impl IntoElement {
        let mut legend = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(rgb(MUTED))
                    .child("Pasa el ratón o enfoca (teclado) cualquier término punteado para ver la misma explicación. Las claves en monoespaciada son las claves reales de GET /stats: son un contrato con los clientes, se quedan en inglés y aquí se explican en español. No hace falta saber qué es un semáforo."),
            );
        for term in legend::legend_terms() {
            let mut head = div()
                .flex()
                .flex_row()
                .items_baseline()
                .gap_2()
                .flex_wrap()
                .child(
                    div()
                        .font_family(MONO)
                        .text_size(px(13.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(ACCENT_INK))
                        .child(term.key),
                );
            if let Some(chip) = term.chip {
                head = head.child(self.chip(chip, PANEL_2, MUTED));
            }
            legend = legend.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(LINE_SOFT))
                    .child(head)
                    .child(
                        div()
                            .text_size(px(13.))
                            .child(format!("Qué es: {}", term.what)),
                    )
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(rgb(MUTED))
                            .child(format!("Si lo cambias: {}", term.if_changed)),
                    ),
            );
        }
        self.panel(
            "Leyenda en lenguaje claro",
            Some("cada término técnico: qué es y qué pasa si lo cambias"),
            None,
            legend,
        )
    }

    fn render_confirm_overlay(
        &self,
        kind: ConfirmKind,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (title, text, confirm_label, action) = match kind {
            ConfirmKind::Reset => (
                "¿Restaurar los valores por defecto?",
                format!(
                    "Devuelve la concurrencia y el RPM a los valores de arranque del proxy (hoy efectivos: {} / {}). La presión puede estar elevada: las peticiones en espera podrían rechazarse otra vez.",
                    fmt_opt(self.effective_maxc()),
                    fmt_opt(self.effective_rpm())
                ),
                "Restaurar valores",
                reset_action(),
            ),
            ConfirmKind::Pause => (
                "¿Pausar el controlador adaptativo?",
                "Las peticiones en marcha terminan con normalidad. Las admisiones nuevas se sujetan a un suelo — concurrencia 1 y un RPM mínimo — hasta que reanudes. No es el interruptor de límites: los límites siguen activos, solo sujetos al suelo.".to_string(),
                "Pausar en el suelo",
                pause_action(),
            ),
        };
        div()
            .absolute()
            .top(px(0.))
            .left(px(0.))
            .size_full()
            .bg(transparent_black().opacity(0.5))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(460.))
                    .max_w(px(560.))
                    .bg(rgb(PANEL))
                    .border_1()
                    .border_color(rgb(LINE))
                    .rounded_lg()
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::BOLD)
                            .child(title),
                    )
                    .child(div().text_size(px(13.5)).text_color(rgb(MUTED)).child(text))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .child(self.button(
                                "btn-cancel",
                                "Cancelar",
                                PANEL,
                                rgb(ACCENT_INK),
                                cx.listener(|this, _event: &ClickEvent, _window, _cx| {
                                    this.confirm = None;
                                }),
                            ))
                            .child(self.button(
                                "btn-confirm",
                                confirm_label,
                                if kind == ConfirmKind::Reset {
                                    DANGER_SOFT
                                } else {
                                    ACCENT
                                },
                                if kind == ConfirmKind::Reset {
                                    rgb(DANGER)
                                } else {
                                    rgb(PANEL)
                                },
                                cx.listener(move |this, _event: &ClickEvent, _window, cx| {
                                    this.confirm = None;
                                    this.dispatch(action, cx);
                                }),
                            )),
                    ),
            )
    }

    /// A button: filled or outlined, per the palette triples. `id` makes
    /// it a stateful interactive element (click listeners need an id).
    fn button(
        &self,
        id: &'static str,
        label: &'static str,
        bg: u32,
        ink: impl Into<gpui::Hsla>,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
    ) -> impl IntoElement {
        let border = if bg == PANEL { ACCENT } else { bg };
        with_debug_selector(
            div()
                .id(id)
                .px_4()
                .py_2()
                .rounded_md()
                .border_1()
                .border_color(rgb(border))
                .bg(rgb(bg))
                .text_color(ink.into())
                .text_size(px(14.))
                .font_weight(FontWeight::BOLD)
                .cursor_pointer()
                .hover(|this| this.opacity(0.9))
                .on_click(on_click)
                .child(label),
            id,
        )
    }
}

/// Open the dashboard window and run the app until it closes (the binary
/// shell; an embedder can mount [`DashboardView`] in its own window).
pub fn run(settings: DashboardSettings) -> gpui::Result<()> {
    let client = HttpGatewayClient::new(&settings.base_url)
        .map_err(|err| anyhow::anyhow!("base URL no válida: {err}"))?;
    let (stats_rx, _poll_thread) = poll::spawn_poller(
        client.clone(),
        settings.poll_interval,
        Arc::new(AtomicBool::new(false)),
    );
    let (width, height) = settings.window_size;
    gpui_platform::application().run(move |cx: &mut gpui::App| {
        let bounds = Bounds::centered(None, Size::new(px(width as f32), px(height as f32)), cx);
        let settings = settings.clone();
        let client = client.clone();
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            move |window, cx| {
                cx.new(|cx| {
                    DashboardView::new(window, cx, settings.clone(), client.clone(), Some(stats_rx))
                })
            },
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
    Ok(())
}
