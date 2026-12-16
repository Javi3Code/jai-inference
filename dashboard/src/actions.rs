//! Pure control-action model: slider value → POST body, confirmation
//! policy, and the live consequence preview shown BEFORE anything is sent
//! (S7, L8 requirement 2).
//!
//! The bodies match the proxy's admin contract exactly (T2):
//! `/admin/limits` takes `max_concurrent` and/or `max_requests_per_minute`
//! (`null` RPM disables rate limiting); `/admin/admission/unblock` takes an
//! optional `max_concurrent` (≥ 1); `/admin/limits/reset`,
//! `/admin/adaptive/pause` and `/admin/adaptive/resume` take no body.

use serde_json::{json, Value};

/// The RPM member of a limits payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpmChoice {
    /// A concrete requests-per-minute ceiling.
    Value(u64),
    /// `null`: rate limiting disabled (the adapter's documented `None`).
    Disable,
}

/// The four action families (S7): unblock, set limits, restore defaults,
/// pause/resume adaptive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    Unblock,
    SetLimits,
    Reset,
    PauseAdaptive,
    ResumeAdaptive,
}

/// One control action: the kind plus the optional payload members.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Action {
    pub kind: ActionKind,
    /// `max_concurrent` for Unblock and SetLimits.
    pub max_concurrent: Option<u64>,
    /// RPM for SetLimits.
    pub rpm: Option<RpmChoice>,
}

impl Action {
    /// The admin path this action POSTs to.
    pub fn path(&self) -> &'static str {
        match self.kind {
            ActionKind::Unblock => "/admin/admission/unblock",
            ActionKind::SetLimits => "/admin/limits",
            ActionKind::Reset => "/admin/limits/reset",
            ActionKind::PauseAdaptive => "/admin/adaptive/pause",
            ActionKind::ResumeAdaptive => "/admin/adaptive/resume",
        }
    }

    /// The JSON body for the POST, matching the proxy's contract.
    pub fn body(&self) -> Value {
        match self.kind {
            ActionKind::Unblock => match self.max_concurrent {
                Some(target) => json!({ "max_concurrent": target }),
                None => json!({}),
            },
            ActionKind::SetLimits => {
                let mut map = serde_json::Map::new();
                if let Some(value) = self.max_concurrent {
                    map.insert("max_concurrent".into(), json!(value));
                }
                match self.rpm {
                    Some(RpmChoice::Value(value)) => {
                        map.insert("max_requests_per_minute".into(), json!(value));
                    }
                    Some(RpmChoice::Disable) => {
                        map.insert("max_requests_per_minute".into(), Value::Null);
                    }
                    None => {}
                }
                Value::Object(map)
            }
            // Reset / pause / resume take no body; the proxy ignores it.
            ActionKind::Reset | ActionKind::PauseAdaptive | ActionKind::ResumeAdaptive => {
                json!({})
            }
        }
    }

    /// Destructive actions require an explicit confirmation before the POST
    /// (L8 requirement 2): restore defaults and pause adaptive.
    pub fn requires_confirmation(&self) -> bool {
        matches!(self.kind, ActionKind::Reset | ActionKind::PauseAdaptive)
    }

    /// The Spanish button label for this action.
    pub fn label_es(&self) -> &'static str {
        match self.kind {
            ActionKind::Unblock => "Desatascar admisiones",
            ActionKind::SetLimits => "Aplicar límites",
            ActionKind::Reset => "Restaurar valores por defecto",
            ActionKind::PauseAdaptive => "Pausar lo adaptativo",
            ActionKind::ResumeAdaptive => "Reanudar lo adaptativo",
        }
    }
}

/// Build the unblock action: raise effective concurrency to `target`
/// (`None` = the server's ceiling). There is no queue to flush — raising
/// the limit IS the unblock.
pub fn unblock_action(target: Option<u64>) -> Action {
    Action {
        kind: ActionKind::Unblock,
        max_concurrent: target,
        rpm: None,
    }
}

/// Build a set-limits action from the slider values.
pub fn limits_action(max_concurrent: Option<u64>, rpm: Option<RpmChoice>) -> Action {
    Action {
        kind: ActionKind::SetLimits,
        max_concurrent,
        rpm,
    }
}

/// The confirmation-free actions.
pub fn reset_action() -> Action {
    Action {
        kind: ActionKind::Reset,
        max_concurrent: None,
        rpm: None,
    }
}

pub fn pause_action() -> Action {
    Action {
        kind: ActionKind::PauseAdaptive,
        max_concurrent: None,
        rpm: None,
    }
}

pub fn resume_action() -> Action {
    Action {
        kind: ActionKind::ResumeAdaptive,
        max_concurrent: None,
        rpm: None,
    }
}

/// Move a slider value by `steps` grid steps (the − / + buttons and the
/// arrow keys), clamped to the range and snapped to its grid.
pub fn step_value(value: u64, steps: i64, min: u64, max: u64, step: u64) -> u64 {
    if step == 0 {
        return value.saturating_add(steps as u64).clamp(min, max);
    }
    let delta = (step as i64).saturating_mul(steps);
    let next = (value as i64).saturating_add(delta);
    let base = min as i64;
    let snapped = base + (next - base).div_euclid(step as i64) * step as i64;
    snapped.clamp(min as i64, max as i64) as u64
}

/// Map a drag fraction (0..1 across the track) to a snapped slider value.
pub fn value_from_fraction(fraction: f64, min: u64, max: u64, step: u64) -> u64 {
    let fraction = fraction.clamp(0.0, 1.0);
    let raw = min as f64 + fraction * (max - min) as f64;
    if step == 0 {
        return raw.round() as u64;
    }
    let steps = ((raw - min as f64) / step as f64).round();
    (min as f64 + steps * step as f64) as u64
}

/// The live consequence preview for the concurrency slider, in Spanish,
/// shown BEFORE the POST (L8 requirement 2). Honest: no parked-waiter count
/// is invented — `/stats` reports `oldest_wait_ms`, not a queue length.
pub fn consequence_preview_maxc(
    new: u64,
    in_use: Option<u64>,
    oldest_wait_ms: Option<u64>,
) -> String {
    let waiting = oldest_wait_ms
        .filter(|ms| *ms > 0)
        .map(|ms| format!(" (la más antigua lleva {ms} ms esperando)"))
        .unwrap_or_default();
    match in_use {
        None => format!(
            "Vista previa: {new} huecos. Nada se ha enviado todavía — el proxy no ha reportado cuántos huecos están ocupados ahora mismo."
        ),
        Some(in_use) if new > in_use => {
            let gain = new - in_use;
            format!(
                "Vista previa: {new} huecos (ahora {in_use}): +{gain} peticiones más pueden correr a la vez{waiting}. Las peticiones en espera entrarían al instante. No existe una cola que vaciar: subir el límite es el desbloqueo. Coste: el Mac trabaja más y cada petición puede ir algo más lenta."
            )
        }
        Some(in_use) if new == in_use => format!(
            "Vista previa: {new} huecos — igual que ahora ({in_use} ocupados). Nada cambia en cuántas peticiones corren a la vez."
        ),
        Some(in_use) => {
            let loss = in_use - new;
            format!(
                "Vista previa: {new} huecos — {loss} menos que los {in_use} ocupados. Las peticiones en marcha terminan, pero no se admite ninguna nueva hasta que in_use baje de {new}. Las que esperan esperan más.{waiting}"
            )
        }
    }
}

/// The live consequence preview for the RPM slider, in Spanish, shown
/// BEFORE the POST.
pub fn consequence_preview_rpm(new: u64, current: Option<u64>) -> String {
    match current {
        None => format!(
            "Vista previa: {new} peticiones/min permitidas. Nada se ha enviado todavía — el proxy no ha reportado el RPM efectivo (aparece tras la primera acción o con el controlador adaptativo activo)."
        ),
        Some(current) if new > current => {
            let gain = new - current;
            format!(
                "Vista previa: {new} peticiones nuevas/min permitidas (ahora {current}): +{gain} más pueden empezar cada minuto. Si el modelo se atrasa, la latencia del primer token (avg_ttft_ms) sube."
            )
        }
        Some(current) if new == current => {
            format!("Vista previa: {new} peticiones/min — igual que ahora.")
        }
        Some(current) => {
            let loss = current - new;
            format!(
                "Vista previa: {new} peticiones/min (ahora {current}): {loss} menos pueden empezar cada minuto. El sistema se protege, pero shed_total puede subir al rechazarse peticiones."
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unblock_action_matches_the_proxy_contract() {
        let action = unblock_action(None);
        assert_eq!(action.path(), "/admin/admission/unblock");
        assert_eq!(action.body(), json!({}));
        let action = unblock_action(Some(10));
        assert_eq!(action.body(), json!({"max_concurrent": 10}));
        assert!(!action.requires_confirmation());
    }

    #[test]
    fn limits_action_bodies_match_the_proxy_contract() {
        let action = limits_action(Some(10), Some(RpmChoice::Value(240)));
        assert_eq!(action.path(), "/admin/limits");
        assert_eq!(
            action.body(),
            json!({"max_concurrent": 10, "max_requests_per_minute": 240})
        );
        // null RPM disables rate limiting (the adapter's None semantics).
        let action = limits_action(None, Some(RpmChoice::Disable));
        assert_eq!(action.body(), json!({"max_requests_per_minute": null}));
        // Only concurrency.
        let action = limits_action(Some(4), None);
        assert_eq!(action.body(), json!({"max_concurrent": 4}));
        assert!(!action.requires_confirmation());
    }

    #[test]
    fn reset_and_adaptive_actions_take_no_body() {
        let reset = reset_action();
        assert_eq!(reset.path(), "/admin/limits/reset");
        assert_eq!(reset.body(), json!({}));
        assert!(reset.requires_confirmation(), "reset is destructive");
        let pause = pause_action();
        assert_eq!(pause.path(), "/admin/adaptive/pause");
        assert_eq!(pause.body(), json!({}));
        assert!(pause.requires_confirmation(), "pause is destructive");
        let resume = resume_action();
        assert_eq!(resume.path(), "/admin/adaptive/resume");
        assert_eq!(resume.body(), json!({}));
        assert!(!resume.requires_confirmation());
    }

    #[test]
    fn slider_stepping_clamps_and_snaps() {
        // concurrency: 1..=16 step 1
        assert_eq!(step_value(8, 1, 1, 16, 1), 9);
        assert_eq!(step_value(16, 1, 1, 16, 1), 16, "clamped at max");
        assert_eq!(step_value(1, -1, 1, 16, 1), 1, "clamped at min");
        // rpm: 30..=480 step 10
        assert_eq!(step_value(240, 1, 30, 480, 10), 250);
        assert_eq!(step_value(480, 1, 30, 480, 10), 480);
        assert_eq!(step_value(30, -1, 30, 480, 10), 30);
        assert_eq!(step_value(35, 1, 30, 480, 10), 40, "snaps to the grid");
    }

    #[test]
    fn drag_fraction_maps_to_snapped_values() {
        assert_eq!(value_from_fraction(0.0, 1, 16, 1), 1);
        assert_eq!(value_from_fraction(1.0, 1, 16, 1), 16);
        assert_eq!(
            value_from_fraction(0.5, 1, 16, 1),
            9,
            "midpoint of 1..16 is 8.5, rounds to 9"
        );
        assert_eq!(value_from_fraction(-3.0, 1, 16, 1), 1, "clamped low");
        assert_eq!(value_from_fraction(9.0, 1, 16, 1), 16, "clamped high");
        assert_eq!(value_from_fraction(0.5, 30, 480, 10), 260, "rpm midpoint");
    }

    #[test]
    fn consequence_preview_is_honest_and_spanish() {
        // Raising above occupancy: names the unblock truth, no invented queue.
        let text = consequence_preview_maxc(10, Some(8), Some(4200));
        assert!(text.contains("10") && text.contains("8"), "got: {text}");
        assert!(
            text.contains("No existe una cola que vaciar"),
            "must state the no-queue truth: {text}"
        );
        assert!(
            text.contains("4200 ms"),
            "must use the real wait, not a count: {text}"
        );
        // Equal to occupancy: nothing changes.
        let text = consequence_preview_maxc(8, Some(8), None);
        assert!(text.contains("igual que ahora"), "got: {text}");
        // Below occupancy: no new admission.
        let text = consequence_preview_maxc(5, Some(8), None);
        assert!(text.contains("no se admite ninguna nueva"), "got: {text}");
        // Unknown occupancy: never pretends to know.
        let text = consequence_preview_maxc(10, None, None);
        assert!(text.contains("no ha reportado"), "got: {text}");
    }

    #[test]
    fn rpm_preview_shows_the_delta_before_sending() {
        let text = consequence_preview_rpm(300, Some(240));
        assert!(text.contains("+60"), "got: {text}");
        assert!(text.contains("avg_ttft_ms"), "got: {text}");
        let text = consequence_preview_rpm(240, Some(240));
        assert!(text.contains("igual que ahora"), "got: {text}");
        let text = consequence_preview_rpm(120, Some(240));
        assert!(text.contains("shed_total"), "got: {text}");
        let text = consequence_preview_rpm(300, None);
        assert!(text.contains("no ha reportado"), "got: {text}");
    }

    #[test]
    fn no_action_body_ever_carries_credentials() {
        // The bodies are pure JSON built from slider values; assert the
        // full set contains no credential-shaped member.
        let actions = [
            unblock_action(Some(10)),
            limits_action(Some(10), Some(RpmChoice::Value(240))),
            limits_action(None, Some(RpmChoice::Disable)),
            reset_action(),
            pause_action(),
            resume_action(),
        ];
        for action in actions {
            let raw = action.body().to_string();
            assert!(
                !raw.to_lowercase().contains("auth")
                    && !raw.to_lowercase().contains("token")
                    && !raw.to_lowercase().contains("key"),
                "body must never carry credentials: {raw}"
            );
        }
    }
}
