//! Pure mapping from the proxy's `/stats` JSON and admin responses into
//! dashboard snapshots (S3/S7, L8 "unavailable ≠ zero").
//!
//! Wire contract: the `/stats` key names stay English (S9 — no renames).
//! This module reads them and produces an all-`Option` snapshot: a missing
//! or `null` field is `None` ("desconocido"), never a fabricated zero. An
//! unreachable or malformed scrape yields [`Snapshot::unavailable`], whose
//! every field is `None` — the UI must render "sin conexión", not 0.

/// Whether the dashboard has a live reading from the proxy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Connection {
    Connected,
    Unavailable { reason: String },
}

/// Where the focal pressure read comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressureSource {
    /// `adaptive.pressure_score` (the controller is enabled and has scored).
    AdaptiveScore,
    /// Fallback: limiter occupancy `in_use / max_concurrent`.
    LimiterOccupancy,
    /// No honest read available (unknown is never zero).
    Unknown,
}

/// One `/stats` scrape, mapped. Every numeric field is `Option`: `None`
/// means "not reported / unknown", never zero.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub connection: Connection,
    /// The focal read: `adaptive.pressure_score` when the controller is
    /// enabled, else limiter occupancy. `None` = unknown.
    pub pressure: Option<f64>,
    pub pressure_source: PressureSource,
    // limiter section
    pub in_use: Option<u64>,
    /// The LIVE effective concurrency from `/stats` (audit #3): the same
    /// source the admin responses use — after a runtime setter
    /// (`/admin/limits`, adaptive adaptation) it reports the new limit,
    /// never the startup-configured one.
    pub max_concurrent: Option<u64>,
    /// The effective RPM cap from `/stats` (additive since audit #3; the
    /// key the admin responses already carry). `None` when RPM limiting
    /// is off (`null`) or the key is missing — never a fabricated zero.
    pub rpm_limit: Option<u64>,
    pub shed_total: Option<u64>,
    pub timed_out_total: Option<u64>,
    pub oldest_wait_ms: Option<u64>,
    pub enforced: Option<bool>,
    // adaptive section (present only when the controller is enabled)
    pub adaptive_enabled: bool,
    pub effective_max_concurrent: Option<u64>,
    pub effective_rpm: Option<u64>,
    pub adaptive_paused: Option<bool>,
    pub sampler_status: Option<String>,
    // window section
    pub avg_ttft_ms: Option<u64>,
    pub min_ttft_ms: Option<u64>,
    pub avg_tok_s: Option<f64>,
    pub window_count: Option<u64>,
    // counters
    pub requests_served: Option<u64>,
    pub errors: Option<u64>,
    pub requests_total: Option<u64>,
    pub requests_failed_total: Option<u64>,
    pub requests_rejected_total: Option<u64>,
    // tokens section
    pub tokens_reserved: Option<u64>,
    pub tokens_max_per_minute: Option<u64>,
    pub completion_tokens_total: Option<u64>,
}

impl Snapshot {
    /// The honest "no reading" snapshot: every field `None`, pressure
    /// unknown. The UI renders this as "sin conexión" — never as zero
    /// pressure, never as zero counters.
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Snapshot {
            connection: Connection::Unavailable {
                reason: reason.into(),
            },
            pressure: None,
            pressure_source: PressureSource::Unknown,
            in_use: None,
            max_concurrent: None,
            rpm_limit: None,
            shed_total: None,
            timed_out_total: None,
            oldest_wait_ms: None,
            enforced: None,
            adaptive_enabled: false,
            effective_max_concurrent: None,
            effective_rpm: None,
            adaptive_paused: None,
            sampler_status: None,
            avg_ttft_ms: None,
            min_ttft_ms: None,
            avg_tok_s: None,
            window_count: None,
            requests_served: None,
            errors: None,
            requests_total: None,
            requests_failed_total: None,
            requests_rejected_total: None,
            tokens_reserved: None,
            tokens_max_per_minute: None,
            completion_tokens_total: None,
        }
    }

    pub fn is_connected(&self) -> bool {
        matches!(self.connection, Connection::Connected)
    }
}

/// The effective state an admin response reports (S10): the limiter's own
/// effective limits plus the adaptive section when enabled.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EffectiveState {
    pub in_use: Option<u64>,
    pub max_concurrent: Option<u64>,
    pub rpm_limit: Option<u64>,
    pub shed_total: Option<u64>,
    pub oldest_wait_ms: Option<u64>,
    pub enforced: Option<bool>,
    pub adaptive_enabled: Option<bool>,
    pub adaptive_paused: Option<bool>,
    pub effective_max_concurrent: Option<u64>,
    pub effective_rpm: Option<u64>,
}

/// Why an admin response could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdminError {
    /// The proxy answered with an error shape: `{"error":{"message":...}}`.
    Server(u16, String),
    /// The body was not the expected shape.
    BadShape(String),
}

impl std::fmt::Display for AdminError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AdminError::Server(status, message) => write!(f, "HTTP {status}: {message}"),
            AdminError::BadShape(what) => write!(f, "respuesta inesperada del proxy: {what}"),
        }
    }
}

/// Map a `/stats` body into a [`Snapshot`]. Errors when the body is not a
/// JSON object or lacks the `limiter` section — a reachable proxy that
/// answers garbage is an error, never a zeroed snapshot.
pub fn parse_stats(raw: &str) -> Result<Snapshot, String> {
    let root: serde_json::Value =
        serde_json::from_str(raw).map_err(|err| format!("cuerpo no es JSON: {err}"))?;
    let root = root
        .as_object()
        .ok_or_else(|| "la raíz de /stats no es un objeto JSON".to_string())?;
    let limiter = root
        .get("limiter")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| "/stats no trae la sección 'limiter'".to_string())?;

    let u64_at = |obj: &serde_json::Map<String, serde_json::Value>, key: &str| -> Option<u64> {
        obj.get(key).and_then(serde_json::Value::as_u64)
    };
    let f64_at = |obj: &serde_json::Map<String, serde_json::Value>, key: &str| -> Option<f64> {
        obj.get(key).and_then(serde_json::Value::as_f64)
    };
    let bool_at = |obj: &serde_json::Map<String, serde_json::Value>, key: &str| -> Option<bool> {
        obj.get(key).and_then(serde_json::Value::as_bool)
    };
    let section = |key: &str| -> Option<&serde_json::Map<String, serde_json::Value>> {
        root.get(key).and_then(serde_json::Value::as_object)
    };

    let in_use = u64_at(limiter, "in_use");
    let max_concurrent = u64_at(limiter, "max_concurrent");

    // The focal read: adaptive.pressure_score when the controller is
    // enabled, else limiter occupancy. Unknown is never zero.
    let adaptive = section("adaptive");
    let adaptive_enabled = adaptive
        .and_then(|adaptive| adaptive.get("enabled"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let (pressure, pressure_source) = if adaptive_enabled {
        match adaptive.and_then(|adaptive| f64_at(adaptive, "pressure_score")) {
            Some(score) => (Some(score), PressureSource::AdaptiveScore),
            None => (None, PressureSource::Unknown),
        }
    } else {
        match (in_use, max_concurrent) {
            (Some(in_use), Some(max)) if max > 0 => (
                Some(in_use as f64 / max as f64),
                PressureSource::LimiterOccupancy,
            ),
            _ => (None, PressureSource::Unknown),
        }
    };

    let window = section("window");
    let common = section("common");
    let tokens = section("tokens");

    Ok(Snapshot {
        connection: Connection::Connected,
        pressure,
        pressure_source,
        in_use,
        max_concurrent,
        rpm_limit: u64_at(limiter, "rpm_limit"),
        shed_total: u64_at(limiter, "shed_total"),
        timed_out_total: u64_at(limiter, "timed_out_total"),
        oldest_wait_ms: u64_at(limiter, "oldest_wait_ms"),
        enforced: bool_at(limiter, "enforced"),
        adaptive_enabled,
        effective_max_concurrent: adaptive
            .and_then(|adaptive| u64_at(adaptive, "effective_max_concurrent")),
        effective_rpm: adaptive
            .and_then(|adaptive| u64_at(adaptive, "effective_max_requests_per_minute")),
        adaptive_paused: adaptive.and_then(|adaptive| bool_at(adaptive, "paused")),
        sampler_status: adaptive
            .and_then(|adaptive| adaptive.get("sampler_status"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        avg_ttft_ms: window.and_then(|window| u64_at(window, "avg_ttft_ms")),
        min_ttft_ms: window.and_then(|window| u64_at(window, "min_ttft_ms")),
        avg_tok_s: window.and_then(|window| f64_at(window, "avg_tok_s")),
        window_count: window.and_then(|window| u64_at(window, "count")),
        requests_served: u64_at(root, "requests_served"),
        errors: u64_at(root, "errors"),
        requests_total: common.and_then(|common| u64_at(common, "requests_total")),
        requests_failed_total: common.and_then(|common| u64_at(common, "requests_failed_total")),
        requests_rejected_total: common
            .and_then(|common| u64_at(common, "requests_rejected_total")),
        tokens_reserved: tokens.and_then(|tokens| u64_at(tokens, "reserved")),
        tokens_max_per_minute: tokens.and_then(|tokens| u64_at(tokens, "max_tokens_per_minute")),
        completion_tokens_total: tokens
            .and_then(|tokens| u64_at(tokens, "completion_tokens_total")),
    })
}

/// Map an admin response body (with its HTTP status) into the effective
/// state. A non-2xx status or an `error` member is [`AdminError::Server`].
pub fn parse_admin_response(status: u16, raw: &str) -> Result<EffectiveState, AdminError> {
    let root: serde_json::Value = serde_json::from_str(raw)
        .map_err(|err| AdminError::BadShape(format!("cuerpo no es JSON: {err}")))?;
    let root = root
        .as_object()
        .ok_or_else(|| AdminError::BadShape("la raíz no es un objeto JSON".to_string()))?;
    // The proxy's error shape: {"error":{"message":...}}.
    if let Some(error) = root.get("error") {
        let message = error
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("respuesta de error sin mensaje")
            .to_string();
        return Err(AdminError::Server(status, message));
    }
    if status != 200 {
        return Err(AdminError::Server(status, format!("HTTP {status}")));
    }
    let limiter = root
        .get("limiter")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| AdminError::BadShape("la respuesta no trae 'limiter'".to_string()))?;
    let u64_at = |obj: &serde_json::Map<String, serde_json::Value>, key: &str| -> Option<u64> {
        obj.get(key).and_then(serde_json::Value::as_u64)
    };
    let bool_at = |obj: &serde_json::Map<String, serde_json::Value>, key: &str| -> Option<bool> {
        obj.get(key).and_then(serde_json::Value::as_bool)
    };
    let adaptive = root.get("adaptive").and_then(serde_json::Value::as_object);
    Ok(EffectiveState {
        in_use: u64_at(limiter, "in_use"),
        max_concurrent: u64_at(limiter, "max_concurrent"),
        rpm_limit: u64_at(limiter, "rpm_limit"),
        shed_total: u64_at(limiter, "shed_total"),
        oldest_wait_ms: u64_at(limiter, "oldest_wait_ms"),
        enforced: bool_at(limiter, "enforced"),
        adaptive_enabled: adaptive.and_then(|adaptive| bool_at(adaptive, "enabled")),
        adaptive_paused: adaptive.and_then(|adaptive| bool_at(adaptive, "paused")),
        effective_max_concurrent: adaptive
            .and_then(|adaptive| u64_at(adaptive, "effective_max_concurrent")),
        effective_rpm: adaptive
            .and_then(|adaptive| u64_at(adaptive, "effective_max_requests_per_minute")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL_STATS: &str = r#"{
      "requests_served": 1284,
      "errors": 3,
      "common": {
        "requests_total": 1301,
        "requests_failed_total": 3,
        "requests_rejected_total": 14
      },
      "window": {
        "count": 42,
        "avg_ttft_ms": 840,
        "min_ttft_ms": 204,
        "avg_tok_s": 42.1
      },
      "limiter": {
        "in_use": 8,
        "max_concurrent": 8,
        "admitted_total": 1284,
        "shed_total": 12,
        "timed_out_total": 2,
        "shadow_blocked_total": 3,
        "wait_nanos_total": 812400000000,
        "oldest_wait_ms": 4200,
        "enforced": true
      },
      "tokens": {
        "reserved": 6,
        "max_tokens_per_minute": 24000,
        "prompt_tokens_total": 1842310,
        "completion_tokens_total": 412308,
        "reasoning_tokens_total": 0,
        "cached_tokens_total": 0
      },
      "adaptive": {
        "enabled": true,
        "pressure_score": 0.62,
        "raw_score": 0.58,
        "effective_max_concurrent": 8,
        "effective_max_requests_per_minute": 240,
        "paused": false,
        "consecutive_extreme": 0,
        "ticks": 142,
        "sampler_bin": null,
        "sampler_status": "ok",
        "sampler_readings": 142,
        "sampler_stale": false
      }
    }"#;

    #[test]
    fn full_stats_maps_every_field() {
        let snap = parse_stats(FULL_STATS).expect("full stats must parse");
        assert!(snap.is_connected());
        assert_eq!(snap.pressure, Some(0.62));
        assert_eq!(snap.pressure_source, PressureSource::AdaptiveScore);
        assert_eq!(snap.in_use, Some(8));
        assert_eq!(snap.max_concurrent, Some(8));
        assert_eq!(snap.shed_total, Some(12));
        assert_eq!(snap.timed_out_total, Some(2));
        assert_eq!(snap.oldest_wait_ms, Some(4200));
        assert_eq!(snap.enforced, Some(true));
        assert!(snap.adaptive_enabled);
        assert_eq!(snap.effective_max_concurrent, Some(8));
        assert_eq!(snap.effective_rpm, Some(240));
        assert_eq!(snap.adaptive_paused, Some(false));
        assert_eq!(snap.sampler_status.as_deref(), Some("ok"));
        assert_eq!(snap.avg_ttft_ms, Some(840));
        assert_eq!(snap.min_ttft_ms, Some(204));
        assert_eq!(snap.avg_tok_s, Some(42.1));
        assert_eq!(snap.window_count, Some(42));
        assert_eq!(snap.requests_served, Some(1284));
        assert_eq!(snap.errors, Some(3));
        assert_eq!(snap.requests_total, Some(1301));
        assert_eq!(snap.requests_failed_total, Some(3));
        assert_eq!(snap.requests_rejected_total, Some(14));
        assert_eq!(snap.tokens_reserved, Some(6));
        assert_eq!(snap.tokens_max_per_minute, Some(24000));
        assert_eq!(snap.completion_tokens_total, Some(412308));
    }

    #[test]
    fn missing_and_null_fields_are_none_never_zero() {
        // No adaptive section; nulls where the proxy reports "unknown".
        let raw = r#"{
          "requests_served": 0,
          "errors": 0,
          "common": {"requests_total": 0, "requests_failed_total": 0, "requests_rejected_total": 0},
          "window": {"count": 0, "avg_ttft_ms": null, "min_ttft_ms": null, "avg_tok_s": null},
          "limiter": {
            "in_use": 8, "max_concurrent": 8, "admitted_total": 0, "shed_total": 0,
            "timed_out_total": 0, "shadow_blocked_total": 0, "wait_nanos_total": 0,
            "oldest_wait_ms": null, "enforced": true
          },
          "tokens": {
            "reserved": 0, "max_tokens_per_minute": null, "prompt_tokens_total": 0,
            "completion_tokens_total": 0, "reasoning_tokens_total": 0, "cached_tokens_total": 0
          }
        }"#;
        let snap = parse_stats(raw).expect("stats without adaptive must parse");
        assert!(!snap.adaptive_enabled);
        assert_eq!(
            snap.oldest_wait_ms, None,
            "null oldest_wait_ms is unknown, not 0"
        );
        assert_eq!(snap.avg_ttft_ms, None);
        assert_eq!(snap.avg_tok_s, None);
        assert_eq!(snap.tokens_max_per_minute, None);
        assert_eq!(snap.adaptive_paused, None);
        // Focal read falls back to limiter occupancy: 8/8 = 1.0.
        assert_eq!(snap.pressure, Some(1.0));
        assert_eq!(snap.pressure_source, PressureSource::LimiterOccupancy);
        // A real zero stays a zero: requests_served was reported as 0.
        assert_eq!(snap.requests_served, Some(0));
    }

    #[test]
    fn adaptive_enabled_with_null_score_is_unknown_not_zero() {
        let raw = r#"{
          "requests_served": 5, "errors": 0,
          "common": {"requests_total": 5, "requests_failed_total": 0, "requests_rejected_total": 0},
          "window": {"count": 1, "avg_ttft_ms": 300, "min_ttft_ms": 300, "avg_tok_s": 10.0},
          "limiter": {"in_use": 2, "max_concurrent": 8, "admitted_total": 5, "shed_total": 0,
            "timed_out_total": 0, "shadow_blocked_total": 0, "wait_nanos_total": 0,
            "oldest_wait_ms": null, "enforced": true},
          "tokens": {"reserved": 100, "max_tokens_per_minute": 24000, "prompt_tokens_total": 0,
            "completion_tokens_total": 0, "reasoning_tokens_total": 0, "cached_tokens_total": 0},
          "adaptive": {"enabled": true, "pressure_score": null, "raw_score": null,
            "effective_max_concurrent": 8, "effective_max_requests_per_minute": 240,
            "paused": false, "consecutive_extreme": 0, "ticks": 0, "sampler_bin": null,
            "sampler_status": "unavailable", "sampler_readings": 0, "sampler_stale": false}
        }"#;
        let snap = parse_stats(raw).expect("adaptive stats must parse");
        assert!(snap.adaptive_enabled);
        assert_eq!(
            snap.pressure, None,
            "an enabled controller with no scored sample is unknown, not zero and not occupancy"
        );
        assert_eq!(snap.pressure_source, PressureSource::Unknown);
        assert_eq!(snap.sampler_status.as_deref(), Some("unavailable"));
    }

    #[test]
    fn occupancy_fallback_needs_positive_max_concurrent() {
        let base = r#"{
          "requests_served": 0, "errors": 0,
          "common": {"requests_total": 0, "requests_failed_total": 0, "requests_rejected_total": 0},
          "window": {"count": 0, "avg_ttft_ms": null, "min_ttft_ms": null, "avg_tok_s": null},
          "limiter": {"in_use": 0, "max_concurrent": %MAX%, "admitted_total": 0, "shed_total": 0,
            "timed_out_total": 0, "shadow_blocked_total": 0, "wait_nanos_total": 0,
            "oldest_wait_ms": null, "enforced": true},
          "tokens": {"reserved": 0, "max_tokens_per_minute": null, "prompt_tokens_total": 0,
            "completion_tokens_total": 0, "reasoning_tokens_total": 0, "cached_tokens_total": 0}
        }"#;
        let zero_max = base.replace("%MAX%", "0");
        let snap = parse_stats(&zero_max).expect("must parse");
        assert_eq!(
            snap.pressure, None,
            "occupancy over zero max is unknown, not 0"
        );
        assert_eq!(snap.pressure_source, PressureSource::Unknown);

        let missing_max = r#"{
          "requests_served": 0, "errors": 0,
          "common": {"requests_total": 0, "requests_failed_total": 0, "requests_rejected_total": 0},
          "window": {"count": 0, "avg_ttft_ms": null, "min_ttft_ms": null, "avg_tok_s": null},
          "limiter": {"in_use": 3, "admitted_total": 0, "shed_total": 0,
            "timed_out_total": 0, "shadow_blocked_total": 0, "wait_nanos_total": 0,
            "oldest_wait_ms": null, "enforced": true},
          "tokens": {"reserved": 0, "max_tokens_per_minute": null, "prompt_tokens_total": 0,
            "completion_tokens_total": 0, "reasoning_tokens_total": 0, "cached_tokens_total": 0}
        }"#;
        let snap = parse_stats(missing_max).expect("must parse");
        assert_eq!(snap.max_concurrent, None);
        assert_eq!(snap.pressure, None);
    }

    /// S3 (audit #3): `/stats.limiter.max_concurrent` is now the LIVE
    /// effective concurrency (the same source the admin responses use), so
    /// the mapper must treat it as effective — the occupancy fallback
    /// divides `in_use` by it — and must map the additive `rpm_limit`.
    #[test]
    fn live_limits_map_effective_max_and_rpm_limit() {
        let raw = r#"{
          "requests_served": 0, "errors": 0,
          "common": {"requests_total": 0, "requests_failed_total": 0, "requests_rejected_total": 0},
          "window": {"count": 0, "avg_ttft_ms": null, "min_ttft_ms": null, "avg_tok_s": null},
          "limiter": {"in_use": 3, "max_concurrent": 9, "rpm_limit": 120,
            "admitted_total": 0, "shed_total": 0, "timed_out_total": 0,
            "shadow_blocked_total": 0, "wait_nanos_total": 0,
            "oldest_wait_ms": null, "enforced": true},
          "tokens": {"reserved": 0, "max_tokens_per_minute": null, "prompt_tokens_total": 0,
            "completion_tokens_total": 0, "reasoning_tokens_total": 0, "cached_tokens_total": 0}
        }"#;
        let snap = parse_stats(raw).expect("stats with live limits must parse");
        assert_eq!(
            snap.max_concurrent,
            Some(9),
            "the live effective max, not a configured value"
        );
        assert_eq!(snap.rpm_limit, Some(120));
        // Occupancy/pressure divides by the LIVE max: 3/9.
        assert_eq!(snap.pressure, Some(3.0 / 9.0));
        assert_eq!(snap.pressure_source, PressureSource::LimiterOccupancy);
    }

    /// S3/S5: `rpm_limit` is additive — `null` (RPM off) or a missing key
    /// maps to `None`, never a fabricated zero.
    #[test]
    fn rpm_limit_null_or_missing_is_none_never_zero() {
        let base = r#"{
          "requests_served": 0, "errors": 0,
          "common": {"requests_total": 0, "requests_failed_total": 0, "requests_rejected_total": 0},
          "window": {"count": 0, "avg_ttft_ms": null, "min_ttft_ms": null, "avg_tok_s": null},
          "limiter": {"in_use": 1, "max_concurrent": 8, %RPM%,
            "admitted_total": 0, "shed_total": 0, "timed_out_total": 0,
            "shadow_blocked_total": 0, "wait_nanos_total": 0,
            "oldest_wait_ms": null, "enforced": true},
          "tokens": {"reserved": 0, "max_tokens_per_minute": null, "prompt_tokens_total": 0,
            "completion_tokens_total": 0, "reasoning_tokens_total": 0, "cached_tokens_total": 0}
        }"#;
        let null_rpm = base.replace("%RPM%", r#""rpm_limit": null"#);
        let snap = parse_stats(&null_rpm).expect("null rpm_limit must parse");
        assert_eq!(snap.rpm_limit, None, "RPM off (null) is unknown, not 0");
        let missing_rpm = base.replace("%RPM%,", "");
        let snap = parse_stats(&missing_rpm).expect("missing rpm_limit must parse");
        assert_eq!(
            snap.rpm_limit, None,
            "a missing rpm_limit key is unknown, not 0"
        );
        // The honest no-reading snapshot carries None too.
        assert_eq!(Snapshot::unavailable("x").rpm_limit, None);
    }

    #[test]
    fn unavailable_snapshot_is_all_none_never_zero() {
        let snap = Snapshot::unavailable("connection refused");
        assert!(!snap.is_connected());
        assert_eq!(snap.pressure, None);
        assert_eq!(snap.pressure_source, PressureSource::Unknown);
        assert_eq!(snap.in_use, None);
        assert_eq!(snap.shed_total, None);
        assert_eq!(snap.requests_served, None);
        assert_eq!(snap.tokens_reserved, None);
        match &snap.connection {
            Connection::Unavailable { reason } => assert!(reason.contains("refused")),
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[test]
    fn malformed_or_incomplete_stats_are_errors() {
        assert!(parse_stats("not json").is_err());
        assert!(parse_stats("{}").is_err(), "no limiter section is an error");
        assert!(
            parse_stats(r#"{"limiter": 5}"#).is_err(),
            "limiter must be an object"
        );
    }

    #[test]
    fn admin_response_maps_effective_state() {
        let raw = r#"{
          "ok": true,
          "limiter": {
            "in_use": 8, "max_concurrent": 10, "admitted_total": 1284, "shed_total": 12,
            "timed_out_total": 2, "shadow_blocked_total": 3, "wait_nanos_total": 0,
            "oldest_wait_ms": 0, "enforced": true, "rpm_limit": 240
          },
          "adaptive": {"enabled": true, "pressure_score": 0.4, "raw_score": 0.4,
            "effective_max_concurrent": 10, "effective_max_requests_per_minute": 240,
            "paused": false, "consecutive_extreme": 0, "ticks": 150, "sampler_bin": null,
            "sampler_status": "ok", "sampler_readings": 150, "sampler_stale": false}
        }"#;
        let eff = parse_admin_response(200, raw).expect("admin response must parse");
        assert_eq!(eff.max_concurrent, Some(10));
        assert_eq!(eff.rpm_limit, Some(240));
        assert_eq!(eff.in_use, Some(8));
        assert_eq!(eff.enforced, Some(true));
        assert_eq!(eff.adaptive_enabled, Some(true));
        assert_eq!(eff.adaptive_paused, Some(false));
        assert_eq!(eff.effective_max_concurrent, Some(10));
        assert_eq!(eff.effective_rpm, Some(240));
    }

    #[test]
    fn admin_error_shape_is_an_error_not_a_state() {
        let err = parse_admin_response(
            400,
            r#"{"error":{"message":"max_concurrent must be at least 1"}}"#,
        )
        .expect_err("error shape must not parse as state");
        match err {
            AdminError::Server(400, message) => {
                assert!(message.contains("at least 1"), "got: {message}")
            }
            other => panic!("expected Server(400, ..), got {other:?}"),
        }
        // A 200 without the limiter section is a shape error.
        assert!(parse_admin_response(200, r#"{"ok":true}"#).is_err());
    }
}
