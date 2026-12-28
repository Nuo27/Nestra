//! Background worker that resets 5-hour quota windows for "keep awake"
//! endpoints. z.ai resets the 5h window on the NEXT request after expiry
//! (not on a fixed timer). The worker exploits that: it polls each
//! enabled endpoint's quota on a slow interval and fires one minimal
//! ping when it observes an expired 5h item — the ping IS the "next
//! request" that triggers the reset.
//!
//! The worker only runs while Nestra is alive (the hidden tray window
//! counts as alive). Quit via the tray menu flips `SHOULD_EXIT` so the
//! loop unwinds cleanly. The first tick after launch observes + reacts,
//! so any window that expired while Nestra was closed is reset promptly.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::db::{self, EndpointRow, ProtocolEntry};
use crate::endpoint_quota::{self, QuotaItem};
use crate::error::{AppError, AppResult};
use crate::secrets;

/// Setting key persisted in `setting_kv`.
pub const SETTINGS_KEY: &str = "quota_refresh";

/// Poll cadence. z.ai resets on next request, so we don't need a precise
/// wake-at-expiry — observing within this window is good enough.
const POLL_INTERVAL: Duration = Duration::from_secs(180);

/// Max ping attempts before giving up this cycle. The ping is a 1-token
/// freshness nudge; over-retrying a flaky provider wastes cycles.
const MAX_ATTEMPTS: u32 = 3;
const RETRY_DELAY: Duration = Duration::from_secs(5);

/// Exit flag polled by the worker loop. Toggled by tray "Quit".
static SHOULD_EXIT: AtomicBool = AtomicBool::new(false);

pub fn request_exit() {
    SHOULD_EXIT.store(true, Ordering::SeqCst);
}

/// Per-endpoint config persisted via `setting_kv`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StoredEndpointConfig {
    pub enabled: bool,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// Name of the `QuotaItem` the worker should track (e.g. "5h-token",
    /// "weekly-token"). `None` falls back to the "5h-name match" so
    /// older endpoints keep working without re-configuration.
    #[serde(default)]
    pub target_quota_name: Option<String>,
    #[serde(default)]
    pub last_status: Option<String>,
    /// Worker observation cadence for this endpoint, in seconds. The global
    /// worker tick runs at POLL_INTERVAL; we additionally skip an endpoint
    /// until `check_rate_secs` has elapsed since its last check.
    #[serde(default = "default_check_rate_secs")]
    pub check_rate_secs: u32,
    /// Grace buffer added on top of the provider's `nextResetTime` before
    /// the worker fires its reset ping. z.ai's server-side reset lags the
    /// reported reset time by a few minutes; pinging during that lag gets
    /// rejected as quota-exceeded. We wait this many seconds past the
    /// reported reset before pinging, showing "resetting" in between.
    #[serde(default = "default_reset_grace_secs")]
    pub reset_grace_secs: u32,
    /// User-configured custom quota extractor (field mapping). When enabled
    /// it takes priority over the built-in provider fetch. **Legacy** — kept
    /// for deserialize-compat with older setting blobs; new writes express
    /// the same intent via `query_plan: Custom(_)`. [`resolve_plan`] reads
    /// this when `query_plan` is `None`.
    #[serde(default)]
    pub extractor: Option<crate::endpoint_quota::QuotaExtractorConfig>,
    /// Explicit query plan — the canonical "how is quota queried" choice.
    /// `None` here means "use the legacy resolution" (extractor.enabled or
    /// host detection) via [`resolve_plan`]. Set by the UI's plan picker and
    /// stamped by `endpoint_create_with_preset` for preset-borne queries.
    #[serde(default)]
    pub query_plan: Option<crate::endpoint_quota::QuotaQueryPlan>,
    /// True once any fetch has returned data for the current plan. The
    /// keep-alive worker refuses to ping until this is set, and the UI gates
    /// both the keep-alive switch and the quota bars on it. Cleared when the
    /// plan changes so a re-verify is required.
    #[serde(default)]
    pub provisioned: Option<bool>,
    /// OpenCode Go dashboard workspace ID (non-secret). Paired with the
    /// `auth` cookie stored in `secrets.rs` under `opencode-go-cookie-{id}`;
    /// together they authenticate the dashboard scrape. Only consulted when
    /// the resolved plan is `Preset { OpencodeGo }`.
    #[serde(default)]
    pub opencode_workspace_id: Option<String>,
    /// Which quota windows the provider-card preview shows (multi-select).
    /// `None` (legacy) falls back to the 5h-name heuristic; an explicit empty
    /// list means "show nothing". Display-only — independent of the keep-alive
    /// `target_quota_name` (the ping target). Set from the Quota page's
    /// settings dialog.
    #[serde(default)]
    pub preview_windows: Option<Vec<String>>,
    /// True when the endpoint authenticates through the Nestra ChatGPT
    /// login instead of an API key (SIWC token sharing). Stamped at create
    /// time by the preset's login path; drives the provider card's OAuth
    /// badge (no "no key" state for these endpoints).
    #[serde(default)]
    pub login_based: bool,
    /// User-entered absolute reset times (epoch ms) for the 5h / weekly
    /// windows, entered as countdowns in the quota settings dialog and
    /// frozen at save time. SIWC endpoints get no usage data from OpenAI,
    /// so these — plus the fixed cadence when absent — are the scheduling
    /// input for keep-alive. Entries already in the past are ignored.
    #[serde(default)]
    pub manual_reset_5h_ms: Option<i64>,
    #[serde(default)]
    pub manual_reset_weekly_ms: Option<i64>,
}

/// SIWC fixed keep-alive cadence: one reset ping every 5h5m — the 5h
/// rolling window plus 5 minutes of redundancy for server-side reset lag.
/// The fallback when no user-entered manual reset time is available
/// (OpenAI exposes no usage data to subscription-sharing tokens).
pub const SIWC_PING_INTERVAL_MS: i64 = 5 * 3_600_000 + 5 * 60_000;

/// Status prefix the tick's usage-limit arm writes — the settings dialog
/// keys its "usage limited" banner on the same prefix.
const USAGE_LIMIT_STATUS: &str = "usage limit";

/// Pure: the SIWC keep-alive fire decision. A live usage-limit hold (see
/// `KeepAliveState::limit_hold_until`) is a floor — recomputing from the
/// stale anchor would refire while the window is still spent — that only a
/// manual reset EARLIER than it preempts. Without one the schedule is
/// re-derived from the inputs every tick, so a reset time the user just
/// entered or cleared takes effect on the next tick.
fn siwc_fire_at(
    hold_until: Option<i64>,
    manual: [Option<i64>; 2],
    last_success_at: Option<i64>,
    now_ms: i64,
    grace_secs: u32,
) -> i64 {
    match hold_until {
        Some(f) if f > now_ms => {
            manual_fire_at(manual, now_ms, grace_secs).map_or(f, |m| m.min(f))
        }
        _ => siwc_next_fire(manual, last_success_at, now_ms, grace_secs),
    }
}

/// Pure: the earliest still-future manual reset (5h / weekly) + grace.
fn manual_fire_at(manual: [Option<i64>; 2], now_ms: i64, grace_secs: u32) -> Option<i64> {
    manual
        .into_iter()
        .flatten()
        .filter(|ms| *ms > now_ms)
        .min()
        .map(|ms| ms + (grace_secs as i64) * 1000)
}

/// Pure: the next SIWC keep-alive fire time (epoch ms). The earliest
/// still-future manual reset (5h / weekly) + grace wins over the fixed
/// cadence (`last_success + 5h5m`); a `None` last success fires
/// immediately, re-establishing the window after a restart. Past manual
/// entries are dropped — that window already reset, and the fixed
/// cadence takes over from the last successful ping.
fn siwc_next_fire(
    manual: [Option<i64>; 2],
    last_success_at: Option<i64>,
    now_ms: i64,
    grace_secs: u32,
) -> i64 {
    let manual_fire = manual_fire_at(manual, now_ms, grace_secs);
    let fixed_fire = last_success_at.map_or(now_ms, |l| l + SIWC_PING_INTERVAL_MS);
    match manual_fire {
        // Manual schedule with no anchor yet → wait for the manual time:
        // an immediate bootstrap ping could start a fresh window and
        // invalidate the user's countdown.
        Some(m) if last_success_at.is_none() => m,
        Some(m) => m.min(fixed_fire),
        None => fixed_fire,
    }
}

/// Pure: the phase to publish while a SIWC ping is not yet due. Under a
/// usage-limit hold the failed ping's phase (retrying, warning) survives —
/// Idle would paint an endpoint the router is currently benching green.
fn siwc_waiting_phase(in_hold: bool) -> KeepAlivePhase {
    if in_hold { KeepAlivePhase::Retrying } else { KeepAlivePhase::Idle }
}

/// Load the OpenCode Go dashboard credentials for an endpoint: the workspace
/// ID (from the settings blob) + the `auth` cookie (from `secrets.rs`).
/// Returns `None` if either is missing — callers surface a clear "creds not
/// set" snapshot. `pub` so both the worker (`tick`) and the
/// `endpoint_fetch_quota` command go through one loader.
pub fn load_opencode_creds(
    endpoint_id: &str,
    cfg: &StoredEndpointConfig,
) -> Option<(String, String)> {
    let ws = cfg.opencode_workspace_id.as_deref()?.trim();
    if ws.is_empty() {
        return None;
    }
    let cookie = secrets::get(&format!("opencode-go-cookie-{endpoint_id}"))
        .ok()
        .flatten()?;
    if cookie.is_empty() {
        return None;
    }
    Some((cookie, ws.to_string()))
}

/// Apply a workspace-ID edit from the creds editor to the settings blob,
/// mirroring the editor's rules: trimmed; blank clears the field; any change
/// re-locks the gate (`provisioned = false` so a fetch must re-confirm data
/// before the bars/keep-alive unlock). Extracted from `opencode_set_creds` so
/// the trim/clear rule is unit-testable.
pub fn set_opencode_workspace_id(
    settings: &mut RefreshSettings,
    endpoint_id: &str,
    workspace_id: &str,
) {
    let ws = workspace_id.trim();
    let entry = settings.endpoints.entry(endpoint_id.to_string()).or_default();
    entry.opencode_workspace_id = if ws.is_empty() { None } else { Some(ws.to_string()) };
    entry.provisioned = Some(false);
}

fn default_check_rate_secs() -> u32 {
    180
}

fn default_reset_grace_secs() -> u32 {
    180
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RefreshSettings {
    #[serde(default)]
    pub endpoints: HashMap<String, StoredEndpointConfig>,
}

/// Resolve the effective [`QuotaQueryPlan`] for an endpoint, honouring
/// backward compatibility with older setting blobs. Priority:
/// 1. Explicit `cfg.query_plan` (the canonical field; `Some(None)` means the
///    user explicitly disabled the query).
/// 2. Legacy `cfg.extractor` with `enabled` → `Custom`.
/// 3. Host detection ([`endpoint_quota::provider_kind_for`]) on the
///    endpoint's quota URL → `Preset`. This backfills endpoints created
///    before the query-plan concept so existing z.ai / MiniMax / OpenRouter
///    setups keep working without re-configuration.
/// 4. Otherwise `None`.
///
/// This is the single source of truth for "which plan does this endpoint
/// use" — both the worker (`tick`) and the `endpoint_fetch_quota` command go
/// through it.
pub fn resolve_plan(cfg: &StoredEndpointConfig, endpoint: &EndpointRow) -> crate::endpoint_quota::QuotaQueryPlan {
    use crate::endpoint_quota::QuotaQueryPlan;
    if let Some(plan) = &cfg.query_plan {
        return plan.clone();
    }
    if let Some(ex) = &cfg.extractor {
        if ex.enabled {
            return QuotaQueryPlan::Custom(ex.clone());
        }
    }
    let url = crate::db::pick_quota_url(&endpoint.protocols).unwrap_or_default();
    match crate::endpoint_quota::provider_kind_for(&url) {
        Some(kind) => QuotaQueryPlan::Preset { kind },
        None => QuotaQueryPlan::None,
    }
}

/// Resolve the target quota item's reset timestamp, or `None` when the
/// chosen window doesn't exist. `target = None` falls back to the
/// "any 5h-named item" rule so endpoints configured before the per-item
/// pick still work.
fn target_reset_ms(items: &[QuotaItem], target: Option<&str>) -> Option<i64> {
    let pick = |i: &QuotaItem| -> bool {
        match target {
            Some(name) if !name.is_empty() => i.name == name,
            _ => i.name == "5h-token" || i.name.ends_with("/5h"),
        }
    };
    items.iter().find(|i| pick(i)).and_then(|i| i.resets_at_ms)
}

/// Strict window expiry: true the instant the reported reset time passes,
/// ignoring any grace buffer. Used to enter the "resetting" window before
/// the grace-extended ping actually fires.
pub fn window_expired_for(items: &[QuotaItem], target: Option<&str>, now_ms: i64) -> bool {
    target_reset_ms(items, target).is_some_and(|reset_ms| now_ms >= reset_ms)
}

/// True when the grace-extended reset point has passed — i.e. it's safe
/// to fire the reset ping. `needs_reset_for = window_expired_for` plus
/// `reset_grace_secs` of slack for the provider's laggy server-side reset.
pub fn needs_reset_for(
    items: &[QuotaItem],
    target: Option<&str>,
    now_ms: i64,
    grace_secs: u32,
) -> bool {
    target_reset_ms(items, target)
        .is_some_and(|reset_ms| now_ms >= reset_ms + (grace_secs as i64) * 1000)
}

/// Resolve the tracked quota item itself (the entry `target_reset_ms`
/// derives its reset time from). `None` when the chosen window isn't
/// present in the response. Used by the exhaustion fallback below.
fn tracked_item<'a>(items: &'a [QuotaItem], target: Option<&str>) -> Option<&'a QuotaItem> {
    let pick = |i: &QuotaItem| -> bool {
        match target {
            Some(name) if !name.is_empty() => i.name == name,
            _ => i.name == "5h-token" || i.name.ends_with("/5h"),
        }
    };
    items.iter().find(|i| pick(i))
}

/// True when the tracked item reports itself exhausted by percentage
/// (`pct >= 100`) — independent of any clock-based reset time. Test-only
/// today: the worker inlines the same check.
#[cfg(test)]
pub fn is_item_exhausted(items: &[QuotaItem], target: Option<&str>) -> bool {
    tracked_item(items, target)
        .is_some_and(|i| i.pct >= 100.0)
}

/// True when the worker should fire a ping for this endpoint right now.
/// Combines the clock-based gate (`needs_reset_for`) with two fallbacks for
/// providers that don't expose a reset timestamp, so every expired window
/// still gets its reset ping:
///   • exhaustion fallback — the tracked item reports `pct >= 100`;
///   • idle-window fallback — the tracked item reads `pct <= 0` with no
///     reset time. z.ai returns `nextResetTime: 0` + `percentage: 0` once
///     the 5h window lapses with no traffic: the clock gate can never fire
///     (no reset_ms) and the exhaustion fallback never fires (pct < 100),
///     so without this the window would stay un-pinged forever. An idle
///     window with no reset time IS an expired window.
///
/// Balance-based items (`is_balance`, e.g. OpenRouter credits / Moonshot
/// balance) are excluded from both fallbacks: a monetary balance has no
/// reset window and a ping can't "reset" it — firing would only burn tokens
/// (a fresh account reads pct 0, a depleted one pct 100, both non-window).
pub fn should_fire_ping(
    items: &[QuotaItem],
    target: Option<&str>,
    now_ms: i64,
    grace_secs: u32,
) -> bool {
    needs_reset_for(items, target, now_ms, grace_secs)
        // Fallback: tracked item is present but carries no reset time, and
        // it reports exhaustion by percentage → ping to trigger the reset.
        || (target_reset_ms(items, target).is_none()
            && tracked_item(items, target)
                .is_some_and(|i| !i.is_balance && i.pct >= 100.0))
        // Fallback: tracked item present, no reset time, and the window
        // reads idle (0% used) → ping to re-establish the lapsed window.
        || (target_reset_ms(items, target).is_none()
            && tracked_item(items, target)
                .is_some_and(|i| !i.is_balance && i.pct <= 0.0))
}

/// Pure helper — resolve a ping model id. Priority:
/// 1. Explicit override. 2. `models.default` from stored `models_json`.
/// 3. `None` — caller skips the endpoint.
pub fn resolve_model(endpoint: &EndpointRow, override_model: Option<&str>) -> Option<String> {
    if let Some(m) = override_model {
        let trimmed = m.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let json = endpoint.models_json.as_deref()?;
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let s = v.get("default").and_then(|d| d.as_str())?;
    if s.is_empty() { None } else { Some(s.to_string()) }
}

/// Pick the protocol + base URL. Priority:
/// `anthropic > openai > custom`. Returns `None` if no supported protocol
/// row exists.
pub fn select_protocol<'a>(
    protocols: &'a [ProtocolEntry],
    override_protocol: Option<&str>,
) -> Option<&'a ProtocolEntry> {
    if let Some(name) = override_protocol {
        if let Some(p) = protocols.iter().find(|p| p.protocol == name) {
            return Some(p);
        }
    }
    ["anthropic", "openai-comp", "custom"]
        .iter()
        .find_map(|name| protocols.iter().find(|p| p.protocol == *name))
}

/// Redacted placeholder shown in the preview UI in place of the real key.
pub const REDACTED_KEY: &str = "<KEY>";

/// Render of the request `fire_ping` would send for this endpoint + cfg.
/// The Authorization / x-api-key header values are replaced with
/// [`REDACTED_KEY`] so the UI can show the shape of the request without
/// leaking secrets. Used by the keep-alive preview dialog.
#[derive(Debug, Clone, Serialize)]
pub struct PingPreview {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub protocol: String,
    pub model: String,
}

pub fn build_ping_preview(
    endpoint: &EndpointRow,
    cfg: &StoredEndpointConfig,
) -> AppResult<PingPreview> {
    let model = resolve_model(endpoint, cfg.model.as_deref())
        .ok_or_else(|| AppError::Validation("no model id (set endpoint default model)".into()))?;
    let ping = resolve_ping_request(endpoint, cfg, &model)
        .map_err(AppError::Validation)?;
    let body = serde_json::to_string_pretty(&ping_body(&model, ping.wire))
        .map_err(|e| AppError::Internal(format!("serialize body: {e}")))?;

    let mut headers: Vec<(String, String)> = vec![
        ("content-type".into(), "application/json".into()),
        ("accept".into(), "application/json".into()),
    ];
    if ping.wire == crate::config_writer::ProviderKind::Anthropic {
        headers.push(("x-api-key".into(), REDACTED_KEY.into()));
        headers.push(("anthropic-version".into(), "2023-06-01".into()));
    } else {
        headers.push(("Authorization".into(), format!("Bearer {REDACTED_KEY}")));
    }

    Ok(PingPreview {
        method: "POST".into(),
        url: ping.url,
        headers,
        body,
        protocol: ping.protocol,
        model,
    })
}

/// Pull a human-readable reason out of an error body. Providers differ:
/// OpenAI/z.ai use `{"error":{"message":"..."}}`, Anthropic
/// `{"error":{"type":"...","message":"..."}}`. Fall back to a truncated
/// snippet when there's no JSON shape we recognise.
fn extract_reason(body: &str) -> String {
    let trim: String = body.trim().chars().take(300).collect();
    let parsed: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => {
            return if trim.is_empty() {
                "no body".into()
            } else {
                trim
            }
        }
    };
    let msg = parsed
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let full = match msg {
        Some(m) => m,
        None => {
            return if trim.is_empty() {
                "no message".into()
            } else {
                trim
            }
        }
    };
    if full.chars().count() <= 300 { full } else { full.chars().take(300).collect() }
}

/// Failure of a reset ping, tagged by whether the caller should retry.
/// `transient = true` means the failure is expected to clear on its own
/// (provider quota lag, rate-limit, network blip) — the worker keeps the
/// "retrying" status and tries again next tick. `transient = false` means
/// a permanent rejection (bad model id, bad key) — surfaced as a hard
/// error so the user fixes the config. `quota_exhausted` refines the
/// transient case: the provider answered with quota/rate-limit language
/// (429 or a quota-style 4xx body), i.e. the window is active but spent —
/// the SIWC fixed-cadence branch re-anchors on this instead of refiring
/// every tick.
#[derive(Debug, Clone)]
pub struct PingFailure {
    pub message: String,
    pub transient: bool,
    pub quota_exhausted: bool,
}

/// Coarse failure kind for retry decisions. `Short` transient failures
/// (network, 5xx) are retried inside the attempt loop with `RETRY_DELAY`;
/// `Long` transient failures (quota lag — the provider's reset hasn't
/// landed yet, which takes minutes) break out immediately so the worker
/// doesn't burn 15s per tick waiting for a server-side clock.
enum FailKind {
    Short,
    Long,
    Permanent,
}

impl FailKind {
    fn is_transient(&self) -> bool {
        !matches!(self, FailKind::Permanent)
    }
}

/// Classify an HTTP status + body into a retry kind. Quota/rate-limit
/// language in a 4xx body is treated as `Long` transient because z.ai
/// keeps returning it for the few minutes its reset lags the reported
/// `nextResetTime`.
fn classify_status(status: u16, body: &str) -> FailKind {
    if (500..600).contains(&status) {
        return FailKind::Short;
    }
    if status == 429 {
        return FailKind::Long;
    }
    if (400..500).contains(&status) {
        let low = body.to_ascii_lowercase();
        const MARKERS: [&str; 6] = ["quota", "rate", "limit", "exceed", "throttl", "余额"];
        return if MARKERS.iter().any(|m| low.contains(m)) {
            FailKind::Long
        } else {
            FailKind::Permanent
        };
    }
    FailKind::Permanent
}

/// The resolved ping request shape shared by `fire_ping` and the preview.
struct PingRequest {
    url: String,
    wire: crate::config_writer::ProviderKind,
    /// The protocol row name the URL was built from (preview display).
    protocol: String,
}

/// Resolve the ping wire for `(endpoint, ping model)`. Mirrors the router's
/// `wire_for_model`: the model's pinned wire (`model_abilities_json` →
/// `api`) beats the protocol-row preference — SIWC subscription models are
/// pinned to the Responses wire, and the openai-comp chat row 401s a
/// ChatGPT token. Without a pin, fall back to the row preference.
fn resolve_ping_request(
    endpoint: &EndpointRow,
    cfg: &StoredEndpointConfig,
    model: &str,
) -> Result<PingRequest, String> {
    let pinned = crate::model_abilities::parse_overrides(endpoint.model_abilities_json.as_deref())
        .get(model)
        .and_then(|a| a.api.clone());
    let pinned_name = match pinned.as_deref() {
        Some(n @ ("response-api" | "openai-comp" | "anthropic")) => Some(n),
        _ => None,
    };
    let proto = pinned_name
        .and_then(|name| endpoint.protocols.iter().find(|p| p.protocol == name))
        .or_else(|| select_protocol(&endpoint.protocols, cfg.protocol.as_deref()))
        .ok_or_else(|| "no supported protocol".to_string())?;
    let wire = match proto.protocol.as_str() {
        "anthropic" => crate::config_writer::ProviderKind::Anthropic,
        "response-api" => crate::config_writer::ProviderKind::Responses,
        "openai-comp" | "custom" => crate::config_writer::ProviderKind::Openai,
        other => return Err(format!("unsupported protocol '{other}'")),
    };
    let url = crate::protocol_url::join_protocol_path(&proto.base_url, wire);
    Ok(PingRequest { url, wire, protocol: proto.protocol.clone() })
}

/// Minimal request body per wire. The Responses wire (codex stack — SIWC
/// tokens land there) is strict: `input` must be a MESSAGE LIST (a bare
/// string 400s "Input must be a list"), `store: false` is mandatory, and
/// streaming is the codex-native mode — requesting it is accepted by both
/// the codex stack and the standard Responses API, and the ping only reads
/// the status line. Output is capped at the 16-token API floor so a
/// reasoning model can't overspend on a ping.
fn ping_body(model: &str, wire: crate::config_writer::ProviderKind) -> serde_json::Value {
    match wire {
        crate::config_writer::ProviderKind::Responses => serde_json::json!({
            "model": model,
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "ping"}]
                }
            ],
            "stream": true,
            "store": false,
            "max_output_tokens": 16,
        }),
        _ => serde_json::json!({
            "model": model,
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "ping"}]
        }),
    }
}

/// Classify a received error response (direct, or wrapped by ureq's
/// `Error::Status`) into a PingFailure plus the in-loop retry verdict:
/// `true` = keep the short retry (5xx/network-ish), `false` = stop (quota
/// lag or permanent — neither clears in 5s).
fn classify_response(status: u16, body_text: &str) -> (PingFailure, bool) {
    let reason = extract_reason(body_text);
    let kind = classify_status(status, body_text);
    (
        PingFailure {
            message: format!("HTTP {status}: {reason}"),
            transient: kind.is_transient(),
            // Only a SPENT usage window re-anchors the cadence and benches
            // the endpoint in the router — not every `Long`. A burst 429
            // (`rate_limit_exceeded`) or a 4xx that merely mentions
            // "rate"/"limit" clears on its own and retries next tick.
            quota_exhausted: matches!(kind, FailKind::Long) && is_usage_limit_body(body_text),
        },
        matches!(kind, FailKind::Short),
    )
}

/// Pure: whether an error body says the usage WINDOW is spent — the ChatGPT
/// plan limit that resets on OpenAI's clock — as opposed to a short rate
/// limit. The Responses API tags it `usage_limit_reached`; the message is
/// matched too because some stacks surface only the message.
fn is_usage_limit_body(body: &str) -> bool {
    let low = body.to_ascii_lowercase();
    low.contains("usage_limit_reached") || low.contains("usage limit")
}

/// Fire one minimal ping (`max_tokens: 1`) at the resolved endpoint to
/// trigger the provider's reset-on-next-request.
///
/// Retries short transient failures (5xx, network) in-loop. Quota-lag
/// failures (429, quota-style 4xx) and permanent 4xx rejections break out
/// immediately — the former clears on the provider's timeline, not ours,
/// so the worker retries on its next tick instead of stalling here.
fn fire_ping(
    endpoint: &EndpointRow,
    cfg: &StoredEndpointConfig,
    key: &str,
) -> Result<(), PingFailure> {
    let model = resolve_model(endpoint, cfg.model.as_deref())
        .ok_or_else(|| PingFailure {
            message: "no model id (set endpoint default model)".into(),
            transient: false,
            quota_exhausted: false,
        })?;
    let ping = resolve_ping_request(endpoint, cfg, &model).map_err(|message| PingFailure {
        message,
        transient: false,
        quota_exhausted: false,
    })?;
    let body = ping_body(&model, ping.wire).to_string();

    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(20))
        // Never follow redirects: custom auth headers (x-api-key / Bearer)
        // would be forwarded cross-host on a 3xx, leaking the credential.
        .redirects(0)
        .build();
    let mut last = PingFailure {
        message: "no attempt made".into(),
        transient: false,
        quota_exhausted: false,
    };
    for attempt in 0..MAX_ATTEMPTS {
        let mut req = agent.post(&ping.url);
        if ping.wire == crate::config_writer::ProviderKind::Anthropic {
            req = req
                .set("x-api-key", key)
                .set("anthropic-version", "2023-06-01");
        } else {
            req = req.set("Authorization", &format!("Bearer {key}"));
        }
        req = req
            .set("content-type", "application/json")
            .set("accept", "application/json");
        match req.send_string(&body) {
            Ok(resp) if (200..300).contains(&resp.status()) => return Ok(()),
            Ok(resp) => {
                let status = resp.status();
                let body_text = resp.into_string().unwrap_or_default();
                let (f, keep_retrying) = classify_response(status, &body_text);
                last = f;
                // Quota lag and permanent 4xx won't clear in 5s — stop and
                // let the next worker tick (or the user) re-evaluate.
                if !keep_retrying {
                    break;
                }
            }
            // ureq surfaces HTTP error statuses as Err(Error::Status) —
            // classify them like a received response, not a network
            // failure: a 401 must not retry, and a 429 usage-limit must
            // reach the worker's quota-exhausted arm.
            Err(ureq::Error::Status(status, resp)) => {
                let body_text = resp.into_string().unwrap_or_default();
                let (f, keep_retrying) = classify_response(status, &body_text);
                last = f;
                if !keep_retrying {
                    break;
                }
            }
            Err(e) => {
                last = PingFailure {
                    message: format!("network: {e}"),
                    transient: true,
                    quota_exhausted: false,
                };
            }
        }
        if attempt + 1 < MAX_ATTEMPTS {
            std::thread::sleep(RETRY_DELAY);
        }
    }
    Err(PingFailure {
        message: format!("ping failed: {}", last.message),
        transient: last.transient,
        quota_exhausted: last.quota_exhausted,
    })
}

/// Imperative variant of `fire_ping` used by the `[test]` TermLink in the
/// keep-alive popover. Carries the same `transient` flag so the command
/// layer can distinguish "retrying" from a hard "error".
pub fn try_ping(
    endpoint: &EndpointRow,
    cfg: &StoredEndpointConfig,
    key: &str,
) -> Result<(), PingFailure> {
    fire_ping(endpoint, cfg, key)
}

// ---- Runtime keep-alive state ----

/// Runtime per-endpoint keep-alive state, refreshed by the worker each tick
/// and by manual pings. In-memory only — never persisted (cross-launch intent
/// lives in the stored `last_status`, which stays untouched). Exposed to the
/// UI via the `quota_keepalive_status` command so the indicator can show
/// phase / last success / next fire / error / attempts without DB reads.
pub static KEEPALIVE_STATE: std::sync::LazyLock<std::sync::Mutex<HashMap<String, KeepAliveState>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Last worker heartbeat (epoch ms), stamped at the top of every `tick()`.
/// The worker is a single detached thread, so one timestamp covers every
/// endpoint. A stale value (> 2× `POLL_INTERVAL` old) means the thread is
/// either dead (panicked past the supervisor — should be impossible now) or
/// the process is suspended. Exposed per-endpoint via `KeepAliveState` and
/// via `last_heartbeat_ms()` for command/UI consumers.
static LAST_HEARTBEAT_MS: std::sync::LazyLock<std::sync::Mutex<i64>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(0));

/// Last worker panic recovered by the supervisor (epoch ms), or `0` if the
/// worker has never panicked (or has since ticked successfully). Mirrored
/// into `KeepAliveState::last_panic_at` for UI surfacing.
static LAST_PANIC_MS: std::sync::LazyLock<std::sync::Mutex<i64>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(0));

/// Read the most recent worker heartbeat (epoch ms). `0` means the worker
/// has never completed a tick this session — distinct from a stale-but-once
/// alive heartbeat.
pub fn last_heartbeat_ms() -> i64 {
    LAST_HEARTBEAT_MS.lock().map(|v| *v).unwrap_or(0)
}

/// Read the most recent worker panic timestamp (epoch ms). `0` means no
/// panic has been observed since startup.
pub fn last_panic_ms() -> i64 {
    LAST_PANIC_MS.lock().map(|v| *v).unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeepAlivePhase {
    /// Endpoint not configured for keep-alive (switch off).
    #[default]
    Disabled,
    /// Keep-alive enabled but no query plan is configured. The worker can't
    /// observe quota without a plan, so it stays parked until the user picks
    /// one (Preset or Custom) in the Quota settings.
    NotConfigured,
    /// A query plan is configured but no fetch has verified data yet (or the
    /// last verify failed). The worker self-verifies on its next tick; once a
    /// fetch returns items it stamps `provisioned` and proceeds to [`Self::Idle`].
    Unverified,
    /// Enabled, monitoring, target window not expired — nothing to do.
    Idle,
    /// Reported reset passed; within the grace buffer — ping held.
    Resetting,
    /// Reset ping in flight.
    Pinging,
    /// Last ping failed transiently; worker retries next tick.
    Retrying,
    /// Last ping failed permanently — config needs attention.
    Error,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct KeepAliveState {
    pub phase: KeepAlivePhase,
    /// Epoch ms of the last successful reset ping.
    pub last_success_at: Option<i64>,
    /// Epoch ms when the next reset ping is scheduled, when computable from
    /// the last quota observation (reset time + grace buffer).
    pub next_fire_at: Option<i64>,
    /// Epoch ms until which the SIWC cadence is held because a ping hit the
    /// usage limit (the window is spent and resets on OpenAI's clock).
    /// Unlike `next_fire_at` — re-derived every tick — this is a hard floor
    /// that only a manual reset EARLIER than it preempts. Cleared by the
    /// next successful ping.
    #[serde(default)]
    pub limit_hold_until: Option<i64>,
    /// Message from the last failed ping.
    pub last_error: Option<String>,
    /// Consecutive failed pings since the last success.
    pub attempts: u32,
    /// Epoch ms of the most recent worker heartbeat (one stamp per tick).
    /// Lets the UI distinguish "alive but idle" (recent heartbeat) from
    /// "worker dead / never started" (stale or `None`). Bumped at the top of
    /// every `tick()`, shared across all endpoints since the worker is a
    /// single thread.
    #[serde(default)]
    pub last_heartbeat_at: Option<i64>,
    /// Epoch ms of the last worker panic recovered by the supervisor, when
    /// any. `None` once a subsequent tick succeeds. Surfaces so the user can
    /// see "the worker panicked at HH:MM but recovered" instead of a silent
    /// recovery.
    #[serde(default)]
    pub last_panic_at: Option<i64>,
}

/// Read the current runtime state for an endpoint (defaults to Disabled).
/// Always overlays the shared worker heartbeat + last-panic timestamps so
/// the UI can show worker health alongside per-endpoint phase — the worker
/// is a single thread, so these are the same value for every endpoint.
pub fn keepalive_state(endpoint_id: &str) -> KeepAliveState {
    let mut s = KEEPALIVE_STATE
        .lock()
        .map(|m| m.get(endpoint_id).cloned().unwrap_or_default())
        .unwrap_or_default();
    s.last_heartbeat_at = {
        let hb = last_heartbeat_ms();
        if hb > 0 { Some(hb) } else { None }
    };
    s.last_panic_at = {
        let p = last_panic_ms();
        if p > 0 { Some(p) } else { None }
    };
    s
}

/// Mutate the runtime state for an endpoint under the lock.
pub fn update_keepalive(endpoint_id: &str, f: impl FnOnce(&mut KeepAliveState)) {
    if let Ok(mut m) = KEEPALIVE_STATE.lock() {
        f(m.entry(endpoint_id.to_string()).or_default());
    }
}

/// Record a ping outcome (worker + manual ping share this path). On success
/// resets attempts/last_error; on failure tags the phase by transience and
/// bumps the attempt counter.
pub fn record_ping_outcome(endpoint_id: &str, res: &Result<(), PingFailure>) {
    let now_ms = chrono::Utc::now().timestamp_millis();
    match res {
        Ok(()) => update_keepalive(endpoint_id, |s| {
            s.phase = KeepAlivePhase::Idle;
            s.last_success_at = Some(now_ms);
            s.next_fire_at = None;
            s.limit_hold_until = None;
            s.last_error = None;
            s.attempts = 0;
        }),
        Err(f) => update_keepalive(endpoint_id, |s| {
            s.phase = if f.transient { KeepAlivePhase::Retrying } else { KeepAlivePhase::Error };
            s.last_error = Some(f.message.clone());
            s.attempts = s.attempts.saturating_add(1);
        }),
    }
}

/// Last observation timestamp per endpoint, in epoch millis. Module-scoped
/// because the worker's lifetime matches the process — there's no need to
/// persist this across launches (the first tick after launch observes
/// every endpoint once, which is the right reset behaviour anyway).
static LAST_CHECK_MS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, i64>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

fn should_check_now(id: &str, rate_secs: u32, now_ms: i64) -> bool {
    let Ok(mut map) = LAST_CHECK_MS.lock() else {
        return true;
    };
    let last = map.get(id).copied().unwrap_or(0);
    if now_ms - last >= (rate_secs as i64) * 1000 {
        map.insert(id.to_string(), now_ms);
        true
    } else {
        false
    }
}

/// Run one observe-then-react pass over every enabled endpoint. Stamps the
/// shared heartbeat at entry so callers/the UI can distinguish a live worker
/// from a dead one. `quota` is the gateway's reactive quota store; a
/// successful reset ping clears the endpoint's exhaustion there so the
/// router un-skips it without waiting for a real gateway request.
fn tick(db: &Mutex<rusqlite::Connection>, quota: &crate::orchestration::quota_state::QuotaState) {
    let now_ms = chrono::Utc::now().timestamp_millis();
    if let Ok(mut hb) = LAST_HEARTBEAT_MS.lock() {
        *hb = now_ms;
    }
    let (settings, endpoints) = match load_endpoints(db) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "quota worker tick: load_endpoints failed");
            return;
        }
    };
    let enabled_count = endpoints
        .iter()
        .filter(|e| {
            // Login-based endpoints (ChatGPT login) run keep-alive without
            // a key — count them alongside keyed endpoints.
            let login_based = settings.endpoints.get(&e.id).is_some_and(|c| c.login_based);
            (e.has_api_key || login_based)
                && settings.endpoints.get(&e.id).is_some_and(|c| c.enabled)
        })
        .count();
    tracing::debug!(
        endpoints = endpoints.len(),
        enabled = enabled_count,
        "quota worker heartbeat"
    );

    for ep in endpoints.iter() {
        let cfg = match settings.endpoints.get(&ep.id) {
            Some(c) if c.enabled => c.clone(),
            _ => {
                update_keepalive(&ep.id, |s| s.phase = KeepAlivePhase::Disabled);
                continue;
            }
        };
        // Honor the per-endpoint check rate. Endpoints with longer
        // configured rates simply observe less often than the global tick.
        if !should_check_now(&ep.id, cfg.check_rate_secs, now_ms) {
            continue;
        }
        let plan = resolve_plan(&cfg, ep);
        if !plan.is_active() {
            // Enabled but no query plan — the worker can't observe quota
            // without one, so park here. Surfaces a distinct phase so the UI
            // can say "select a query plan first" instead of a bare idle.
            update_keepalive(&ep.id, |s| s.phase = KeepAlivePhase::NotConfigured);
            continue;
        }
        // SIWC (ChatGPT subscription-sharing) exposes NO usage data (see
        // `fetch_with_plan`'s OpenaiBusiness arm) — there is nothing to
        // observe, so keep-alive runs on a schedule instead: user-entered
        // reset countdowns (5h / weekly) when present, else a FIXED 5h5m
        // cadence anchored on the last successful ping. Polling the quota
        // here would be a keychain read per tick that always returns the
        // same notice, so no fetch happens on this path. The ping itself
        // authenticates with the OAuth access token (no API key exists).
        if cfg.login_based {
            if !crate::chatgpt_oauth::has_login(&ep.id) {
                update_keepalive(&ep.id, |s| {
                    s.phase = KeepAlivePhase::Unverified;
                    s.last_error = Some("ChatGPT login not completed".into());
                });
                continue;
            }
            // The login IS the verification on this path — no usage fetch
            // exists to provision from, so stamp it directly to unlock the
            // keep-alive switch.
            if !cfg.provisioned.unwrap_or(false) {
                mark_provisioned(db, &ep.id);
            }
            let state = keepalive_state(&ep.id);
            let in_hold = state.limit_hold_until.is_some_and(|f| f > now_ms);
            let fire_at = siwc_fire_at(
                state.limit_hold_until,
                [cfg.manual_reset_5h_ms, cfg.manual_reset_weekly_ms],
                state.last_success_at,
                now_ms,
                cfg.reset_grace_secs,
            );
            if now_ms < fire_at {
                update_keepalive(&ep.id, |s| {
                    s.phase = siwc_waiting_phase(in_hold);
                    s.next_fire_at = Some(fire_at);
                });
                continue;
            }
            let token = match crate::chatgpt_oauth::credential_for(&ep.id) {
                Ok(Some(t)) if !t.is_empty() => t,
                _ => {
                    update_keepalive(&ep.id, |s| {
                        s.phase = KeepAlivePhase::Error;
                        s.last_error =
                            Some("ChatGPT token unavailable — re-sign in on the provider page".into());
                    });
                    continue;
                }
            };
            update_keepalive(&ep.id, |s| s.phase = KeepAlivePhase::Pinging);
            let res = fire_ping(ep, &cfg, &token);
            record_ping_outcome(&ep.id, &res);
            match res {
                Ok(()) => {
                    info!(endpoint = %ep.id, "SIWC fixed-cadence reset ping ok");
                    quota.clear_exhausted(&ep.id);
                    let _ = set_status(db, &ep.id, "ok");
                }
                // Usage limit reached (429 / quota-language 4xx): the window
                // is ACTIVE but exhausted, and it resets on OpenAI's clock —
                // within ≤5h5m by construction (the window must have started
                // after our last anchor). A rejected ping can't clear it, so
                // re-anchor the fixed cadence on this attempt (one ping per
                // 5h5m instead of one per tick) and mark the gateway's
                // reactive state so the router migrates traffic away until
                // the reset lands. A successful ping (ours or the gateway's)
                // clears the exhaustion again.
                Err(f) if f.quota_exhausted => {
                    warn!(endpoint = %ep.id, error = %f.message, "SIWC ping hit usage limit; re-anchored for 5h5m");
                    quota.mark_exhausted(&ep.id, Some(f.message.clone()));
                    let hold = now_ms + SIWC_PING_INTERVAL_MS;
                    update_keepalive(&ep.id, |s| {
                        s.limit_hold_until = Some(hold);
                        s.next_fire_at = Some(hold);
                    });
                    let _ = set_status(db, &ep.id, &format!("{USAGE_LIMIT_STATUS}: {}", f.message));
                }
                Err(f) if f.transient => {
                    warn!(endpoint = %ep.id, error = %f.message, "SIWC reset ping transient; retrying next tick");
                    let _ = set_status(db, &ep.id, &format!("retrying: {}", f.message));
                }
                Err(f) => {
                    warn!(endpoint = %ep.id, error = %f.message, "SIWC reset ping failed permanently");
                    let _ = set_status(db, &ep.id, &format!("error: {}", f.message));
                }
            }
            continue;
        }
        let key = match secrets::get(&ep.id) {
            Ok(Some(k)) if !k.is_empty() => k,
            _ => continue,
        };
        // OpenCode Go authenticates its dashboard scrape with a session cookie
        // + workspace ID (not the API key). Load them only for that plan.
        let opencode = if matches!(
            plan,
            endpoint_quota::QuotaQueryPlan::Preset { kind: endpoint_quota::BuiltinKind::OpencodeGo }
        ) {
            load_opencode_creds(&ep.id, &cfg)
        } else {
            None
        };
        let quota_obs = endpoint_quota::fetch_with_plan(
            ep,
            &key,
            &plan,
            opencode.as_ref().map(|(c, w)| (c.as_str(), w.as_str())),
        );
        // Provisioning gate: the worker must observe at least one successful
        // fetch (data returned) before it is allowed to fire reset pings.
        // Until then it self-verifies each tick and surfaces Unverified +
        // the fetch error so the user sees why. Once provisioned, transient
        // fetch failures just fall through to the normal idle decision
        // (provisioning is "ever verified", not "currently healthy").
        let provisioned = cfg.provisioned.unwrap_or(false);
        if quota_obs.ok && !quota_obs.items.is_empty() {
            if !provisioned {
                mark_provisioned(db, &ep.id);
            }
        } else if !provisioned {
            update_keepalive(&ep.id, |s| {
                s.phase = KeepAlivePhase::Unverified;
                s.last_error = quota_obs.error.clone();
            });
            continue;
        }
        let target = cfg.target_quota_name.as_deref();
        // OpenCode Go's windows reset on a fixed schedule (the dashboard shows
        // a clock reset time), not on-next-request like z.ai. A keep-alive ping
        // would NOT reset the window — it would just burn one of the user's Go
        // requests. So observe-only: never ping, regardless of arming.
        if matches!(
            plan,
            endpoint_quota::QuotaQueryPlan::Preset { kind: endpoint_quota::BuiltinKind::OpencodeGo }
        ) {
            update_keepalive(&ep.id, |s| {
                s.phase = KeepAlivePhase::Idle;
                s.next_fire_at = None;
            });
            continue;
        }
        // Next fire, when the quota observation yields a reset time: reset
        // time + grace. Re-derived each tick; None when no target item is
        // visible (nothing to ping for yet).
        let next_fire_at = target_reset_ms(&quota_obs.items, target)
            .map(|reset_ms| reset_ms + (cfg.reset_grace_secs as i64) * 1000);
        // Grace window: the reported reset time has passed but the
        // provider's server-side reset is still landing. Surface a neutral
        // "resetting" state and hold the ping until the grace buffer elapses.
        // Skipped when the target carries no reset timestamp (then there is
        // no "reported reset has passed" boundary to surface).
        if target_reset_ms(&quota_obs.items, target).is_some()
            && window_expired_for(&quota_obs.items, target, now_ms)
            && !needs_reset_for(&quota_obs.items, target, now_ms, cfg.reset_grace_secs)
        {
            update_keepalive(&ep.id, |s| {
                s.phase = KeepAlivePhase::Resetting;
                s.next_fire_at = next_fire_at;
            });
            let _ = set_status(db, &ep.id, "resetting");
            continue;
        }
        if !should_fire_ping(&quota_obs.items, target, now_ms, cfg.reset_grace_secs) {
            update_keepalive(&ep.id, |s| {
                s.phase = KeepAlivePhase::Idle;
                s.next_fire_at = next_fire_at;
            });
            continue;
        }
        update_keepalive(&ep.id, |s| s.phase = KeepAlivePhase::Pinging);
        let res = fire_ping(ep, &cfg, &key);
        record_ping_outcome(&ep.id, &res);
        match res {
            Ok(()) => {
                info!(endpoint = %ep.id, "5h reset ping ok");
                // Clear the gateway's reactive exhaustion for this endpoint
                // so the router un-skips it without waiting for a real
                // proxied request to land. The worker's ping bypasses the
                // gateway, so the gateway would otherwise never observe the
                // success itself.
                quota.clear_exhausted(&ep.id);
                let _ = set_status(db, &ep.id, "ok");
            }
            Err(f) if f.transient => {
                warn!(endpoint = %ep.id, error = %f.message, "5h reset ping transient; retrying next tick");
                let _ = set_status(db, &ep.id, &format!("retrying: {}", f.message));
            }
            Err(f) => {
                warn!(endpoint = %ep.id, error = %f.message, "5h reset ping failed permanently");
                let _ = set_status(db, &ep.id, &format!("error: {}", f.message));
            }
        }
    }
}

fn load_endpoints(db: &Mutex<rusqlite::Connection>) -> AppResult<(RefreshSettings, Vec<EndpointRow>)> {
    let conn = lock_db(db);
    let settings = load_settings(&conn)?;
    let endpoints = db::list_endpoints(&conn)?;
    Ok((settings, endpoints))
}

/// Lock the worker's DB connection, recovering from a poisoned mutex: a
/// panic elsewhere left the lock held, but the `Connection` itself is fine —
/// `into_inner` recovers it so the keep-alive worker keeps running. Without
/// this, one poison made every subsequent `tick` fail while `LAST_HEARTBEAT_MS`
/// kept updating — the UI showed a live worker that never did anything.
fn lock_db(db: &Mutex<rusqlite::Connection>) -> std::sync::MutexGuard<'_, rusqlite::Connection> {
    db.lock().unwrap_or_else(|e| e.into_inner())
}

/// Spawn the observe-then-react worker on its own OS thread. Returns
/// immediately; the thread runs until `request_exit()` flips the flag.
/// `quota` is the gateway's reactive quota store, shared so a successful
/// reset ping can clear endpoint exhaustion in the router's view.
pub fn spawn_worker(
    db: Arc<Mutex<rusqlite::Connection>>,
    quota: Arc<crate::orchestration::quota_state::QuotaState>,
) {
    // `expect` here would panic on thread-creation failure and take down
    // Tauri startup — keep-alive is auxiliary, so degrade loudly instead.
    if let Err(e) = std::thread::Builder::new()
        .name("nestra-quota-refresh".into())
        .spawn(move || run_loop(db, quota))
    {
        tracing::error!("failed to spawn quota-refresh worker: {e}");
    }
}

fn run_loop(
    db: Arc<Mutex<rusqlite::Connection>>,
    quota: Arc<crate::orchestration::quota_state::QuotaState>,
) {
    loop {
        if SHOULD_EXIT.load(Ordering::SeqCst) {
            return;
        }
        // Supervise each tick: a panic inside `tick` must not silently kill
        // the detached worker thread (nothing observes the JoinHandle).
        // `catch_unwind` logs the panic and lets the next tick continue —
        // the worker self-heals. `AssertUnwindSafe`
        // is sound here: `tick` touches only its own locals + the shared
        // stores (`KEEPALIVE_STATE`, `LAST_*` statics, the DB connection
        // guarded by its `Mutex`), all of which leave their own invariants
        // intact on unwind (locks are released by the unwinding thread).
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            tick(&db, &quota);
        }));
        if let Err(payload) = outcome {
            let now_ms = chrono::Utc::now().timestamp_millis();
            if let Ok(mut p) = LAST_PANIC_MS.lock() {
                *p = now_ms;
            }
            tracing::error!(
                payload = ?payload,
                "quota worker tick panicked — supervisor continuing next cycle"
            );
        }
        // Sleep in 1s slices so SHOULD_EXIT flips within ~1s.
        let total_ms = POLL_INTERVAL.as_millis() as u64;
        let mut remaining = total_ms;
        while remaining > 0 && !SHOULD_EXIT.load(Ordering::SeqCst) {
            let step = remaining.min(1000);
            std::thread::sleep(Duration::from_millis(step));
            remaining = remaining.saturating_sub(step);
        }
    }
}

// ---- Persistence ----

/// Serializes every settings read-modify-write across the worker thread and
/// the UI commands. Both sides do `load → modify → save` of the whole blob,
/// and they use DIFFERENT connections (the worker's own vs `AppState.db`), so
/// a SQLite transaction cannot make the pair atomic — an interleaved
/// read-modify-write drops the other writer's field (e.g. the worker's
/// `last_status` vs the UI's `enabled`). One process-wide mutex over a tiny
/// JSON critical section is the cheapest correct fix.
static SETTINGS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Lock-protected read-modify-write of the settings blob. `f` sees the latest
/// persisted value, and its mutation is written back atomically relative to
/// every other caller of this function / `set_status_public` /
/// `mark_provisioned_public` — lost updates are impossible on that path.
pub fn update_settings<F>(conn: &rusqlite::Connection, f: F) -> AppResult<()>
where
    F: FnOnce(&mut RefreshSettings),
{
    let _guard = SETTINGS_LOCK
        .lock()
        .map_err(|e| AppError::Internal(format!("settings lock poisoned: {e}")))?;
    let mut settings = load_settings(conn)?;
    f(&mut settings);
    save_settings(conn, &settings)
}

pub fn load_settings(conn: &rusqlite::Connection) -> AppResult<RefreshSettings> {
    match db::get_setting(conn, SETTINGS_KEY)? {
        Some(v) => {
            // A parse failure must NOT silently fall back to defaults: the
            // next `save_settings` would permanently write those defaults
            // back over the (corrupt but recoverable) blob.
            serde_json::from_value(v).map_err(|e| {
                AppError::Internal(format!("quota refresh settings blob is corrupt: {e}"))
            })
        }
        None => Ok(RefreshSettings::default()),
    }
}

pub fn save_settings(conn: &rusqlite::Connection, settings: &RefreshSettings) -> AppResult<()> {
    db::set_setting(conn, SETTINGS_KEY, &serde_json::to_value(settings)?)
}

fn set_status(db: &Mutex<rusqlite::Connection>, endpoint_id: &str, status: &str) -> AppResult<()> {
    let conn = lock_db(db);
    set_status_public(&conn, endpoint_id, status)
}

/// Public helper for callers that already hold the DB lock (e.g. the
/// `quota_ping_now` command). Persists the latest ping status string so
/// the UI's `last_status` field reflects the most recent attempt.
pub fn set_status_public(
    conn: &rusqlite::Connection,
    endpoint_id: &str,
    status: &str,
) -> AppResult<()> {
    update_settings(conn, |settings| {
        let entry = settings.endpoints.entry(endpoint_id.to_string()).or_default();
        entry.last_status = Some(status.to_string());
    })
}

/// Stamp `provisioned = true` for an endpoint. Called after any successful
/// quota fetch (worker tick, `endpoint_fetch_quota`, the UI Verify button)
/// — the keep-alive worker refuses to ping until this is set, and the UI
/// gates both the keep-alive switch and the quota bars on it. Public so the
/// `endpoint_fetch_quota` command can provision as a side-effect of a fetch.
pub fn mark_provisioned_public(conn: &rusqlite::Connection, endpoint_id: &str) -> AppResult<()> {
    update_settings(conn, |settings| {
        let entry = settings.endpoints.entry(endpoint_id.to_string()).or_default();
        entry.provisioned = Some(true);
    })
}

/// Lock-internal wrapper around [`mark_provisioned_public`] for the worker
/// (which holds the DB as `Arc<Mutex<Connection>>`). Best-effort: a failure
/// to persist provisioning is logged and swallowed so a settings-blob hiccup
/// never kills the worker's observe/react cycle.
fn mark_provisioned(db: &Mutex<rusqlite::Connection>, endpoint_id: &str) {
    let result = {
        let conn = lock_db(db);
        mark_provisioned_public(&conn, endpoint_id)
    };
    if let Err(e) = result {
        tracing::warn!(endpoint = %endpoint_id, error = %e, "failed to stamp provisioned");
    }
}

#[cfg(test)]
mod tests;