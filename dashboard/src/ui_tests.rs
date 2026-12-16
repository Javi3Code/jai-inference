//! Headless UI behavior tests for the dashboard view.
//!
//! These run on gpui's test platform: no window, no Metal, no server, no
//! live proxy. The proxy is replaced by a mock [`GatewayClient`] — the same
//! seam a fusion embedder would use — so every test exercises the real
//! render/input path (canvas painting, click dispatch, focus, keyboard) and
//! asserts on recorded actions and view state.
//!
//! Run with: `cargo test -p gateway-dashboard --features ui-tests`

use std::sync::{Arc, Mutex};

use gpui::{px, Modifiers, MouseButton, Size, TestAppContext, VisualTestContext};

use crate::actions::{Action, ActionKind};
use crate::client::{ClientError, GatewayClient};
use crate::settings::DashboardSettings;
use crate::stats::{EffectiveState, Snapshot};
use crate::view::{ConfirmKind, DashboardView, SliderId};

/// The mock proxy: records every action the UI sends and answers with a
/// canned effective-state receipt (the S10 readback).
#[derive(Default)]
struct MockClient {
    actions: Mutex<Vec<Action>>,
    receipt: Mutex<Option<EffectiveState>>,
}

impl MockClient {
    fn with_receipt(receipt: EffectiveState) -> Arc<Self> {
        Arc::new(Self {
            actions: Mutex::new(Vec::new()),
            receipt: Mutex::new(Some(receipt)),
        })
    }

    fn sent(&self) -> Vec<Action> {
        self.actions.lock().unwrap().clone()
    }
}

impl GatewayClient for MockClient {
    fn fetch_stats(&self) -> Result<Snapshot, ClientError> {
        // Tests drive snapshots directly through the view; the poller is
        // never started (stats_rx = None), so this is unreachable.
        Err(ClientError::Unavailable("mock has no poller".into()))
    }

    fn apply_action(&self, action: &Action) -> Result<EffectiveState, ClientError> {
        self.actions.lock().unwrap().push(*action);
        self.receipt
            .lock()
            .unwrap()
            .take()
            .map(Ok)
            .unwrap_or_else(|| Err(ClientError::Server("mock: no receipt configured".into())))
    }
}

/// A connected snapshot with an enabled adaptive controller, built through
/// the real `/stats` mapping (not a struct literal) so the UI tests also
/// cover the wire contract.
fn snapshot(max_concurrent: u64, effective: u64, pressure: f64) -> Snapshot {
    crate::stats::parse_stats(&format!(
        r#"{{"limiter":{{"in_use":2,"max_concurrent":{max_concurrent},"shed_total":1,"oldest_wait_ms":null,"enforced":true}},"adaptive":{{"enabled":true,"pressure_score":{pressure},"effective_max_concurrent":{effective},"effective_max_requests_per_minute":240,"paused":false}}}}"#
    ))
    .expect("test snapshot must parse")
}

fn receipt(max_concurrent: u64) -> EffectiveState {
    EffectiveState {
        max_concurrent: Some(max_concurrent),
        ..EffectiveState::default()
    }
}

/// Force the window to lay out. The test platform has no draw loop; layout
/// (and therefore `debug_bounds`) is triggered by window events. The window
/// is made tall enough that every panel is inside the visible area — hit
/// testing clips to the window bounds.
fn layout(cx: &mut VisualTestContext) {
    cx.simulate_resize(Size::new(px(1280.), px(2400.)));
    cx.run_until_parked();
}

/// An unavailable proxy must render the honest "sin conexión" state — the
/// view exists, paints, and never fabricates zeros.
#[gpui::test]
fn unavailable_proxy_renders_without_fabricating_zeros(cx: &mut TestAppContext) {
    let client = Arc::new(MockClient::default());
    let (view, cx) = cx.add_window_view(|window, cx| {
        DashboardView::new(window, cx, DashboardSettings::default(), client, None)
    });
    layout(cx);

    // The initial snapshot is the honest unavailable one.
    assert!(!cx.update(|_, cx| view.read(cx).snapshot.is_connected()));
    assert_eq!(cx.update(|_, cx| view.read(cx).snapshot.pressure), None);
    // The view painted: the focal action button exists in the render tree.
    assert!(cx.debug_bounds("btn-unblock").is_some());
}

/// A polled snapshot drives the focal read and the sliders (until touched).
#[gpui::test]
fn snapshot_drives_focal_read_and_sliders(cx: &mut TestAppContext) {
    let client = Arc::new(MockClient::default());
    let (view, cx) = cx.add_window_view(|window, cx| {
        DashboardView::new(window, cx, DashboardSettings::default(), client, None)
    });
    layout(cx);

    let snap = snapshot(8, 8, 0.42);
    cx.update(|_, cx| view.update(cx, |view, _cx| view.apply_snapshot(snap)));
    cx.run_until_parked();

    let state = cx.update(|_, cx| {
        (
            view.read(cx).snapshot.pressure,
            view.read(cx).maxc,
            view.read(cx).rpm,
        )
    });
    assert_eq!(state.0, Some(0.42), "focal read is adaptive.pressure_score");
    assert_eq!(state.1, 8, "slider follows the server until touched");
    assert_eq!(state.2, 240, "rpm slider follows the effective rpm");
}

/// The unblock button posts `/admin/admission/unblock` and shows the
/// server's effective-state receipt (S10).
#[gpui::test]
fn unblock_button_posts_and_shows_the_receipt(cx: &mut TestAppContext) {
    let client = MockClient::with_receipt(receipt(16));
    let (view, cx) = cx.add_window_view(|window, cx| {
        DashboardView::new(
            window,
            cx,
            DashboardSettings::default(),
            client.clone(),
            None,
        )
    });
    layout(cx);

    let bounds = cx
        .debug_bounds("btn-unblock")
        .expect("the unblock button must render");
    cx.simulate_click(bounds.center(), Modifiers::default());
    cx.run_until_parked();

    let sent = client.sent();
    assert_eq!(sent.len(), 1, "exactly one POST");
    assert_eq!(sent[0].kind, ActionKind::Unblock);
    // The receipt is the server's answer, shown and applied to the slider.
    let receipt = cx.update(|_, cx| view.read(cx).receipt.clone());
    assert_eq!(receipt.and_then(|r| r.max_concurrent), Some(16));
    assert_eq!(cx.update(|_, cx| view.read(cx).maxc), 16);
}

/// Destructive actions require confirmation: the first click only opens the
/// overlay, nothing is posted until the confirm button.
#[gpui::test]
fn reset_requires_confirmation_before_posting(cx: &mut TestAppContext) {
    let client = MockClient::with_receipt(receipt(8));
    let (view, cx) = cx.add_window_view(|window, cx| {
        DashboardView::new(
            window,
            cx,
            DashboardSettings::default(),
            client.clone(),
            None,
        )
    });
    layout(cx);

    // First click: opens the confirmation overlay, posts nothing.
    let bounds = cx
        .debug_bounds("btn-defaults")
        .expect("the reset button must render");
    cx.simulate_click(bounds.center(), Modifiers::default());
    cx.run_until_parked();
    assert_eq!(
        cx.update(|_, cx| view.read(cx).confirm),
        Some(ConfirmKind::Reset)
    );
    assert!(client.sent().is_empty(), "no POST before confirmation");

    // Confirm: now the reset is posted and the overlay closes.
    layout(cx);
    let confirm = cx
        .debug_bounds("btn-confirm")
        .expect("the confirm button must appear in the overlay");
    cx.simulate_click(confirm.center(), Modifiers::default());
    cx.run_until_parked();

    let sent = client.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].kind, ActionKind::Reset);
    assert_eq!(cx.update(|_, cx| view.read(cx).confirm), None);
}

/// Keyboard equivalents step the sliders (S8: sliders with keyboard
/// equivalents), and the step buttons do the same through the real click
/// path.
#[gpui::test]
fn keyboard_and_step_buttons_move_the_sliders(cx: &mut TestAppContext) {
    let client = Arc::new(MockClient::default());
    let (view, cx) = cx.add_window_view(|window, cx| {
        DashboardView::new(window, cx, DashboardSettings::default(), client, None)
    });
    layout(cx);
    assert_eq!(cx.update(|_, cx| view.read(cx).maxc), 8);

    // Keyboard: the focused concurrency track steps with the arrow keys.
    cx.simulate_keystrokes("right");
    assert_eq!(cx.update(|_, cx| view.read(cx).maxc), 9);
    cx.simulate_keystrokes("left left");
    assert_eq!(cx.update(|_, cx| view.read(cx).maxc), 7);

    // Step buttons: the same movement through real clicks.
    let up = cx
        .debug_bounds("step-maxc-up")
        .expect("the step-up button must render");
    cx.simulate_click(up.center(), Modifiers::default());
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| view.read(cx).maxc), 8);

    // Touching a slider marks it dirty: later snapshots no longer move it.
    cx.update(|_, cx| {
        view.update(cx, |view, _cx| {
            view.apply_snapshot(snapshot(4, 4, 0.1));
        })
    });
    assert_eq!(
        cx.update(|_, cx| view.read(cx).maxc),
        8,
        "a touched slider keeps the user's value"
    );
    // The keyboard mapping itself (private handler) covers every named key.
    cx.update(|_, cx| {
        view.update(cx, |view, _cx| {
            view.slider_key(SliderId::Rpm, "up");
            view.slider_key(SliderId::Rpm, "down");
            view.slider_key(SliderId::Rpm, "ignored");
        })
    });
    assert_eq!(
        cx.update(|_, cx| view.read(cx).rpm),
        240,
        "up then down cancel"
    );
}
