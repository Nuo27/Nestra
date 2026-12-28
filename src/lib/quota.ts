import type {
  BuiltinKind,
  EndpointInfo,
  QuotaExtractorConfig,
  QuotaQueryPlan,
  RefreshEndpointConfig,
} from "../ipc";

/// The first openai/custom protocol's base_url, else the first protocol —
/// mirrors `db::pick_quota_url` (the SSOT for which URL a quota query hits).
export function quotaUrl(endpoint: EndpointInfo): string {
  return (
    endpoint.protocols.find((p) => p.protocol === "openai-comp" || p.protocol === "custom")
      ?.base_url ??
    endpoint.protocols[0]?.base_url ??
    ""
  );
}

/// Resolve a built-in query kind from a base_url host. Mirrors
/// `endpoint_quota::provider_kind_for` — used to backfill the effective plan
/// for legacy endpoints and to flag the recommended option in the picker.
export function builtinKindForUrl(url: string): BuiltinKind | null {
  const host = url.toLowerCase();
  if (host.includes("z.ai")) return "zai";
  if (host.includes("minimax")) return "minimax";
  if (host.includes("openrouter.ai")) return "openrouter";
  if (host.includes("opencode.ai")) return "opencode_go";
  if (host.includes("127.0.0.1") || host.includes("localhost")) return "mock";
  return null;
}

/// Resolve the effective query plan for an endpoint, honouring legacy blobs.
/// Mirrors `quota_refresh::resolve_plan`: explicit `query_plan` wins; else a
/// legacy enabled extractor becomes Custom; else host detection backfills a
/// Preset; else None. The single source of truth for "which plan is in use".
export function resolvePlan(
  cfg: RefreshEndpointConfig,
  endpoint: EndpointInfo,
): QuotaQueryPlan {
  if (cfg.query_plan) return cfg.query_plan;
  if (cfg.extractor?.enabled) {
    return {
      source: "custom",
      enabled: true,
      url: cfg.extractor.url,
      headers: cfg.extractor.headers,
      unit: cfg.extractor.unit,
      fields: cfg.extractor.fields,
    };
  }
  const kind = builtinKindForUrl(quotaUrl(endpoint));
  return kind ? { source: "preset", kind } : { source: "none" };
}

/// True when the plan can fetch quota (i.e. not `None`). The "verified" half
/// of the gate lives in `provisioned`; combine as `isPlanActive(plan) && provisioned`.
export function isPlanActive(plan: QuotaQueryPlan): boolean {
  return plan.source !== "none";
}

export const BUILTIN_LABEL: Record<BuiltinKind, string> = {
  zai: "Z.ai",
  minimax: "MiniMax",
  openrouter: "OpenRouter",
  opencode_go: "OpenCode Go",
  openai_business: "OpenAI Business",
  mock: "Local mock",
};

/// All built-in query kinds, in picker order. Scalable — adding a new
/// built-in fetcher means appending here + `BUILTIN_LABEL`.
export const BUILTIN_OPTIONS: { value: BuiltinKind; label: string }[] = [
  { value: "zai", label: "Z.ai" },
  { value: "minimax", label: "MiniMax" },
  { value: "openrouter", label: "OpenRouter" },
  { value: "opencode_go", label: "OpenCode Go" },
  { value: "openai_business", label: "OpenAI Business" },
  { value: "mock", label: "Local mock" },
];

/// One-line label for the plan-status indicator on the card. Returns a
/// translation KEY ("quota.planLabel*") — callers render with `t(...)` and
/// interpolate the built-in kind themselves (module maps store keys).
export function planLabel(plan: QuotaQueryPlan): "quota.planLabelBuiltin" | "quota.planLabelCustom" | "quota.planLabelNone" {
  switch (plan.source) {
    case "preset":
      return "quota.planLabelBuiltin";
    case "custom":
      return "quota.planLabelCustom";
    case "none":
      return "quota.planLabelNone";
  }
}

/// Flatten a plan to the string value used by the plan `<Select>`: "none",
/// "custom", or the built-in kind. Inverse of [`planFromSelectValue`].
export function planToSelectValue(plan: QuotaQueryPlan): string {
  return plan.source === "preset" ? plan.kind : plan.source;
}

/// Build a plan from a `<Select>` value, preserving an existing custom
/// extractor config when (re-)selecting Custom.
export function planFromSelectValue(
  value: string,
  current: QuotaQueryPlan,
  legacyExtractor: QuotaExtractorConfig | null,
): QuotaQueryPlan {
  if (value === "none") return { source: "none" };
  if (value === "custom") {
    // Preserve an existing extractor config when (re-)selecting Custom;
    // otherwise start a blank one. (if/else, not nested ternary.)
    let existing: QuotaExtractorConfig | null = null;
    if (current.source === "custom") {
      existing = {
        enabled: true,
        url: current.url,
        headers: current.headers,
        unit: current.unit,
        fields: current.fields,
      };
    } else if (legacyExtractor) {
      existing = {
        enabled: true,
        url: legacyExtractor.url,
        headers: legacyExtractor.headers,
        unit: legacyExtractor.unit,
        fields: legacyExtractor.fields,
      };
    }
    if (existing) return { source: "custom", ...existing };
    return { source: "custom", enabled: true, url: "", headers: {}, unit: null, fields: {} };
  }
  // A built-in kind.
  return { source: "preset", kind: value as BuiltinKind };
}

/// Build the persisted per-endpoint config for a full-blob settings write.
/// `quota_refresh_set_settings` replaces the whole blob server-side, so every
/// persisted field must be carried from the incoming config — a field omitted
/// here is silently erased (serde `#[serde(default)]` fills `null`), including
/// `opencode_workspace_id`. Keep this list in lock-step with the Rust
/// `StoredEndpointConfig` struct.
export function composeEndpointConfig(
  patch: RefreshEndpointConfig,
): RefreshEndpointConfig {
  return {
    enabled: patch.enabled,
    protocol: patch.protocol,
    model: patch.model,
    target_quota_name: patch.target_quota_name,
    last_status: patch.last_status,
    check_rate_secs: patch.check_rate_secs || 180,
    reset_grace_secs: patch.reset_grace_secs || 180,
    extractor: patch.extractor,
    query_plan: patch.query_plan,
    provisioned: patch.provisioned,
    preview_windows: patch.preview_windows,
    opencode_workspace_id: patch.opencode_workspace_id,
    login_based: patch.login_based,
    manual_reset_5h_ms: patch.manual_reset_5h_ms,
    manual_reset_weekly_ms: patch.manual_reset_weekly_ms,
  };
}

/// True when the endpoint authenticates via the Nestra ChatGPT login (SIWC)
/// instead of an API key — the provider card shows the OAuth state instead
/// of the "no key" badge. Reads the persisted blob marker (protocol
/// fingerprints can't distinguish the unified OpenAI preset's two auth
/// paths).
export function isLoginBased(cfg: RefreshEndpointConfig | undefined | null): boolean {
  return cfg?.login_based === true;
}

/// Parse a user-entered reset countdown ("38m", "3:12", "6d 14h", "3h 12m")
/// into milliseconds — the shapes chatgpt.com's usage page shows ("Resets in
/// 38m", "Resets in 6d 14h"). Returns `null` when nothing parseable remains
/// — callers keep the previous value and surface an error. Zero is
/// rejected: a "resets now" countdown is already stale by the time it's
/// saved.
export function parseResetCountdown(input: string): number | null {
  const s = input.trim().toLowerCase();
  if (!s) return null;
  const clock = s.match(/^(\d{1,3}):([0-5]?\d)$/);
  if (clock) {
    const ms = (Number(clock[1]) * 60 + Number(clock[2])) * 60_000;
    return ms > 0 ? ms : null;
  }
  const d = s.match(/(\d+)\s*d/)?.[1];
  const h = s.match(/(\d+)\s*h/)?.[1];
  const m = s.match(/(\d+)\s*m(?!s)/)?.[1];
  if (!d && !h && !m) return null;
  const ms = ((Number(d ?? 0) * 24 + Number(h ?? 0)) * 60 + Number(m ?? 0)) * 60_000;
  return ms > 0 ? ms : null;
}

/// Inputs to the single-refresh-authority decision. Pure so the deadline logic
/// is unit-testable without a React/jsdom harness.
interface CatchUpRefreshArgs {
  auto: boolean;
  isFetching: boolean;
  /** Absolute deadline for the next auto-refresh (epoch ms); 0 = not armed. */
  nextRefreshAt: number;
  /** UI-only wall clock (epoch ms). */
  now: number;
  /** Epoch ms of the last catch-up attempt for this deadline. */
  lastAttemptAt: number;
  intervalSec: number;
}

/// Decide whether a catch-up refetch should fire right now. The ONLY refresh
/// authority for auto-refresh: fires when the absolute deadline has passed,
/// no fetch is in flight, and the last attempt is older than one interval.
/// The `intervalSec` throttle turns a failed fetch (deadline unchanged) into a
/// retry on the same cadence as the countdown instead of a per-render hammer
/// loop; a success advances `nextRefreshAt` past `now`, which silences the
/// decision until the next deadline.
export function shouldCatchUpRefresh({
  auto,
  isFetching,
  nextRefreshAt,
  now,
  lastAttemptAt,
  intervalSec,
}: CatchUpRefreshArgs): boolean {
  if (!auto || isFetching) return false;
  if (nextRefreshAt <= 0 || now < nextRefreshAt) return false;
  return now - lastAttemptAt >= intervalSec * 1000;
}
