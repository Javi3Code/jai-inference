//! The loopback-guarded admin control surface: limit setters, admission
//! unblock and the adaptive pause control.

use std::io::BufReader;
use std::net::{SocketAddr, TcpStream};

use serde_json::json;

use crate::config::Config;
use crate::http;
use jai_inference_rate_limiter_adapter::RateLimiter;

use super::adaptive::AdaptiveController;
use super::admission::{drain_announced_body, read_request_body};
use super::server::{write_json, ModelPool};
use super::telemetry::ProxyStats;

/// Dispatch one `/admin` request: guard the peer and the method, read the
/// body, run the operation, and answer with the effective state (200) or
/// the proxy's error shape (4xx). Local only: no lease, no upstream, no
/// serving-surface counter.
pub(super) fn handle_admin(
    client: &mut TcpStream,
    reader: &mut BufReader<TcpStream>,
    head: &http::RequestHead,
    config: &Config,
    limiter: &RateLimiter,
    stats: &ProxyStats,
    adaptive: Option<&AdaptiveController>,
) -> Result<(), String> {
    // S10: loopback-only. The listener binds 127.0.0.1 today; the guard is
    // explicit so a future non-loopback bind never exposes the surface.
    if !client
        .peer_addr()
        .map(|addr| peer_is_loopback(&addr))
        .unwrap_or(false)
    {
        let message = "admin endpoints are loopback-only".to_string();
        let _ = write_json(client, 403, &json!({"error": {"message": message}}));
        return Err(message);
    }
    // The surface is POST-only: a GET on an admin path is a mistake, never
    // a read endpoint (the read surface stays /healthz and /stats).
    if head.method != "POST" {
        let message = format!("admin endpoints accept POST only (got {})", head.method);
        let _ = write_json(client, 405, &json!({"error": {"message": message}}));
        return Err(message);
    }
    // The admin body is exempt from the in-flight budget (S10/F10): these
    // are local control operations — an operator tuning limits during an
    // overload must never be refused because client bodies hold the budget.
    let body = match read_request_body(
        reader,
        head,
        config.serve.max_body_bytes,
        config.serve.read_timeout,
        None,
    ) {
        Ok(read) => read.map(|(bytes, _guard)| bytes),
        Err(failure) => {
            // S5: drain the announced body before the refusal closes, so the
            // close is a clean FIN and the client receives the well-formed
            // refusal instead of an RST-truncated empty one.
            drain_announced_body(reader, head);
            let _ = write_json(client, failure.0, &json!({"error": {"message": failure.1}}));
            return Err(failure.1);
        }
    };
    let value = match parse_admin_body(body.as_deref()) {
        Ok(value) => value,
        Err((status, message)) => {
            let _ = write_json(client, status, &json!({"error": {"message": message}}));
            return Err(message);
        }
    };
    let path = head.path.split('?').next().unwrap_or("");
    // The affected pool (ODD omlx-per-model-limits T2): the two limits
    // endpoints accept an optional `model` field — absent is the default
    // pool (today's behavior), present is that configured pool; every
    // other endpoint keeps governing the default pool only (S6: the
    // adaptive controller never rewrites a per-model pool, and the
    // unblock/pause controls ride the same scope).
    let model_pool: Option<&ModelPool>;
    let result = match path {
        "/admin/limits" => {
            let (pool, target, _model) = match admin_limits_target(stats, limiter, &value) {
                Ok(target) => target,
                Err((status, message)) => {
                    let _ = write_json(client, status, &json!({"error": {"message": message}}));
                    return Err(message);
                }
            };
            model_pool = pool;
            admin_set_limits(target, &value)
        }
        "/admin/limits/reset" => {
            let (pool, target, model) = match admin_limits_target(stats, limiter, &value) {
                Ok(target) => target,
                Err((status, message)) => {
                    let _ = write_json(client, status, &json!({"error": {"message": message}}));
                    return Err(message);
                }
            };
            model_pool = pool;
            admin_reset_limits(config, target, adaptive, model.as_deref())
        }
        "/admin/admission/unblock" => {
            model_pool = None;
            admin_unblock(config, limiter, adaptive, &value)
        }
        "/admin/adaptive/pause" => {
            model_pool = None;
            admin_adaptive(adaptive, true)
        }
        "/admin/adaptive/resume" => {
            model_pool = None;
            admin_adaptive(adaptive, false)
        }
        _ => {
            let message = format!("unknown admin endpoint {path}");
            let _ = write_json(client, 404, &json!({"error": {"message": message}}));
            return Err(message);
        }
    };
    match result {
        Ok(()) => write_json(client, 200, &stats.admin_effective_state(model_pool)),
        Err((status, message)) => {
            let _ = write_json(client, status, &json!({"error": {"message": message}}));
            Err(message)
        }
    }
}

/// True for the loopback peers the admin surface serves: 127.0.0.0/8 and
/// ::1. The listener binds 127.0.0.1 today; this guard is the explicit
/// S10 backstop.
pub(super) fn peer_is_loopback(addr: &SocketAddr) -> bool {
    addr.ip().is_loopback()
}

/// Parse an admin request body: absent or whitespace-only is an empty
/// object; anything else must be a JSON object.
pub(super) fn parse_admin_body(body: Option<&[u8]>) -> Result<serde_json::Value, (u16, String)> {
    let Some(body) = body else {
        return Ok(json!({}));
    };
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    let value: serde_json::Value = serde_json::from_slice(body)
        .map_err(|err| (400u16, format!("invalid JSON body: {err}")))?;
    if !value.is_object() {
        return Err((400, "the admin body must be a JSON object".to_string()));
    }
    Ok(value)
}

/// Read one optional non-negative integer member of an admin body.
pub(super) fn admin_u64_member(
    value: &serde_json::Value,
    key: &str,
    what: &str,
) -> Result<Option<usize>, (u16, String)> {
    match value.get(key) {
        None => Ok(None),
        Some(serde_json::Value::Null) => Err((
            400,
            format!("{key} must be a positive integer (null is not accepted)"),
        )),
        Some(number) => {
            let raw = number.as_u64().ok_or((
                400u16,
                format!("{key} must be a non-negative integer or null ({what})"),
            ))?;
            Ok(Some(
                usize::try_from(raw).map_err(|_| (400u16, format!("{key} is too large")))?,
            ))
        }
    }
}

/// The resolved target of a limits admin call: the optional named pool
/// (`None` = the default pool), the limiter to operate on, and the model
/// name as sent.
type PoolResolution<'a> = (Option<&'a ModelPool>, &'a RateLimiter, Option<String>);

/// Resolve the target of a limits admin call (ODD omlx-per-model-limits
/// T2): the `model` member plus the pool it names (`None` = the default
/// pool) and the limiter to operate on, or the refusal for a malformed or
/// unknown model — nothing changes on refusal.
fn admin_limits_target<'a>(
    stats: &'a ProxyStats,
    default: &'a RateLimiter,
    value: &serde_json::Value,
) -> Result<PoolResolution<'a>, (u16, String)> {
    let model = admin_model_member(value)?;
    let pool = admin_model_pool(stats, model.as_deref())?;
    let limiter = pool.map_or(default, |pool| &*pool.limiter);
    Ok((pool, limiter, model))
}

/// Read the optional `model` member of an admin body (ODD
/// omlx-per-model-limits T2): absent is `None` — the default pool, today's
/// behavior — and present must be a non-empty string naming a configured
/// model. Anything else (null, a non-string, an empty string) is a 400.
pub(super) fn admin_model_member(
    value: &serde_json::Value,
) -> Result<Option<String>, (u16, String)> {
    match value.get("model") {
        None => Ok(None),
        Some(serde_json::Value::String(model)) if !model.is_empty() => Ok(Some(model.clone())),
        Some(_) => Err((
            400,
            "model must be a non-empty string naming a configured model".to_string(),
        )),
    }
}

/// Resolve the admin body's `model` member to its configured pool: absent
/// is the default pool (`None`); present must name a configured model — an
/// unknown id is a 400 naming it, and nothing changes. The pools are
/// config-declared (L2): the map can never be minted from a request body.
pub(super) fn admin_model_pool<'a>(
    stats: &'a ProxyStats,
    model: Option<&str>,
) -> Result<Option<&'a ModelPool>, (u16, String)> {
    let Some(model) = model else {
        return Ok(None);
    };
    stats
        .model_pools()
        .and_then(|pools| pools.pool_for(model))
        .map(Some)
        .ok_or((
            400u16,
            format!("unknown model {model:?}: it is not configured under limits.models"),
        ))
}

/// `POST /admin/limits` — set max_concurrent and/or
/// max_requests_per_minute. The adapter's own validation is the gate
/// (zero concurrency and `Some(0)` RPM are refused, nothing changes); a
/// rejected call rolls the whole thing back, so a partial pair never
/// lands. An explicit `null` RPM disables rate limiting (the adapter's
/// documented `None` semantics).
pub(super) fn admin_set_limits(
    limiter: &RateLimiter,
    value: &serde_json::Value,
) -> Result<(), (u16, String)> {
    let concurrency = admin_u64_member(value, "max_concurrent", "concurrency")?;
    let rpm = match value.get("max_requests_per_minute") {
        None => None,
        Some(serde_json::Value::Null) => Some(None),
        Some(number) => Some(Some(
            number
                .as_u64()
                .ok_or((
                    400u16,
                    "max_requests_per_minute must be a non-negative integer or null".to_string(),
                ))?
                .try_into()
                .map_err(|_| (400u16, "max_requests_per_minute is too large".to_string()))?,
        )),
    };
    if concurrency.is_none() && rpm.is_none() {
        return Err((
            400,
            "provide max_concurrent and/or max_requests_per_minute".to_string(),
        ));
    }
    // The adapter validates (zero is refused, nothing changes); a rejected
    // second setter rolls the first back, so the call is all-or-nothing.
    let previous = limiter.stats().max_concurrent;
    if let Some(value) = concurrency {
        limiter
            .set_max_concurrent(value)
            .map_err(|err| (400u16, err.to_string()))?;
    }
    if let Some(value) = rpm {
        if let Err(err) = limiter.set_max_requests_per_minute(value) {
            let _ = limiter.set_max_concurrent(previous);
            return Err((400u16, err.to_string()));
        }
    }
    Ok(())
}

/// `POST /admin/limits/reset` — restore the startup defaults from
/// `config.limits` (the values the limiter was built from) and clear any
/// adaptive override: the controller's pause flags reset, and its next
/// tick adapts from the restored limits (the limiter is the source of
/// truth, so the restored values are never overwritten by a stale one).
///
/// ODD omlx-per-model-limits T2: `model` names the configured pool a
/// model reset restores — the model's effective limits from the config,
/// exactly the values the pool was built from. The adaptive controller
/// governs only the default pool (S6): a model reset never touches it, and
/// only a default reset clears the pause.
pub(super) fn admin_reset_limits(
    config: &Config,
    limiter: &RateLimiter,
    adaptive: Option<&AdaptiveController>,
    model: Option<&str>,
) -> Result<(), (u16, String)> {
    let limits = match model {
        Some(model) => config.limits.limits_for_model(model),
        None => config.limits.clone(),
    };
    // The configured limits passed startup validation, so the setters
    // cannot refuse them; the 500 is a defensive backstop, never a path —
    // and a rejected second setter rolls the first back, so the call is
    // all-or-nothing like the limits setter above.
    let previous = limiter.stats().max_concurrent;
    limiter
        .set_max_concurrent(limits.max_concurrent)
        .map_err(|err| (500u16, err.to_string()))?;
    if let Err(err) = limiter.set_max_requests_per_minute(limits.max_requests_per_minute) {
        let _ = limiter.set_max_concurrent(previous);
        return Err((500u16, err.to_string()));
    }
    if model.is_none() {
        if let Some(controller) = adaptive {
            controller.manual_resume();
        }
    }
    Ok(())
}

/// `POST /admin/admission/unblock` — "desatascar la cola": raise the
/// effective concurrency through `set_max_concurrent`, which signals the
/// parked waiters the new capacity admits. There is no queue to flush:
/// backpressure is blocking admission, and raising the limit is what
/// releases it. With no caller-supplied value the target is the configured
/// ceiling — the adaptive band ceiling when the controller is enabled, the
/// configured `max_concurrent` otherwise.
pub(super) fn admin_unblock(
    config: &Config,
    limiter: &RateLimiter,
    adaptive: Option<&AdaptiveController>,
    value: &serde_json::Value,
) -> Result<(), (u16, String)> {
    let ceiling = adaptive
        .map(|controller| controller.concurrency_ceiling())
        .unwrap_or(config.limits.max_concurrent);
    let target = match value.get("max_concurrent") {
        None | Some(serde_json::Value::Null) => ceiling,
        Some(number) => {
            let raw = number.as_u64().ok_or((
                400u16,
                "max_concurrent must be a positive integer".to_string(),
            ))?;
            let target = usize::try_from(raw)
                .map_err(|_| (400u16, "max_concurrent is too large".to_string()))?;
            if target == 0 {
                return Err((400, "max_concurrent must be at least 1".to_string()));
            }
            target
        }
    };
    limiter
        .set_max_concurrent(target)
        .map_err(|err| (400u16, err.to_string()))?;
    Ok(())
}

/// `POST /admin/adaptive/pause` and `/admin/adaptive/resume` — the
/// controller's manual pause control. Pause forces the controller's floor
/// (concurrency 1, the pause RPM) and holds it until an explicit resume:
/// it never calls `set_enforced` (the kill switch that DISABLES
/// enforcement — the opposite of pausing). Resume clears the pause so the
/// next control tick recomputes the limits from the live evidence; it does
/// not touch the limits itself. Both only mean something with the
/// controller enabled: without one they refuse with 409.
pub(super) fn admin_adaptive(
    adaptive: Option<&AdaptiveController>,
    pause: bool,
) -> Result<(), (u16, String)> {
    let Some(controller) = adaptive else {
        return Err((
            409,
            "adaptive overload control is not enabled; there is no controller to control"
                .to_string(),
        ));
    };
    if pause {
        controller.manual_pause();
    } else {
        controller.manual_resume();
    }
    Ok(())
}
