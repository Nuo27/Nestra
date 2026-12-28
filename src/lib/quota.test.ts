import { describe, expect, it } from "vitest";
import {
  composeEndpointConfig,
  parseResetCountdown,
  planFromSelectValue,
  planToSelectValue,
  shouldCatchUpRefresh,
} from "./quota";
import type { RefreshEndpointConfig } from "../ipc";

/// A fully-populated config as the server would return it — including the
/// OpenCode Go workspace ID, which lives in the settings blob.
const FULL: RefreshEndpointConfig = {
  enabled: true,
  protocol: "openai-comp",
  model: "deepseek-v4-flash",
  target_quota_name: "5h-token",
  last_status: "ok",
  check_rate_secs: 180,
  reset_grace_secs: 180,
  extractor: null,
  query_plan: { source: "preset", kind: "opencode_go" },
  provisioned: true,
  preview_windows: ["5h-token"],
  opencode_workspace_id: "ws_abc-123",
  login_based: false,
};

describe("composeEndpointConfig", () => {
  it("carries opencode_workspace_id through a full-blob write", () => {
    // `quota_refresh_set_settings` replaces the WHOLE blob, so a field
    // omitted here is silently erased server-side (serde default) —
    // including the opencode workspace id.
    const next = composeEndpointConfig({ ...FULL, enabled: false });
    expect(next.opencode_workspace_id).toBe("ws_abc-123");
    expect(next.enabled).toBe(false);
  });

  it("carries null workspace id (explicit clear)", () => {
    const next = composeEndpointConfig({ ...FULL, opencode_workspace_id: null });
    expect(next.opencode_workspace_id).toBeNull();
  });

  it("defaults check/reset grace to 180 when absent", () => {
    const next = composeEndpointConfig({ ...FULL, check_rate_secs: 0, reset_grace_secs: 0 });
    expect(next.check_rate_secs).toBe(180);
    expect(next.reset_grace_secs).toBe(180);
  });

  it("round-trips every persisted field unchanged", () => {
    const next = composeEndpointConfig(FULL);
    expect(next).toEqual(FULL);
  });

  it("carries login_based through a full-blob write", () => {
    // Same serde-default erasure rule as opencode_workspace_id — a full-blob
    // write that drops the marker would flip the card back to "no key".
    const next = composeEndpointConfig({ ...FULL, login_based: true });
    expect(next.login_based).toBe(true);
  });
});

describe("planToSelectValue / planFromSelectValue", () => {
  it("round-trips the opencode_go built-in through the select value", () => {
    const plan = planFromSelectValue("opencode_go", { source: "none" }, null);
    expect(plan).toEqual({ source: "preset", kind: "opencode_go" });
    expect(planToSelectValue(plan)).toBe("opencode_go");
  });

  it("round-trips the openai_business built-in through the select value", () => {
    const plan = planFromSelectValue("openai_business", { source: "none" }, null);
    expect(plan).toEqual({ source: "preset", kind: "openai_business" });
    expect(planToSelectValue(plan)).toBe("openai_business");
  });
});

describe("shouldCatchUpRefresh", () => {
  // The single refresh authority for the Quota card. Fires when the absolute
  // deadline has passed, no fetch is in flight, and the last attempt is older
  // than one interval. These tests pin the no-hammer / no-stuck /
  // catch-up-on-resume semantics.
  const base = {
    auto: true,
    isFetching: false,
    now: 100_000,
    lastAttemptAt: 0,
    intervalSec: 10,
  };

  it("fires when the deadline has passed and nothing is in flight", () => {
    expect(shouldCatchUpRefresh({ ...base, nextRefreshAt: 95_000 })).toBe(true);
  });

  it("does not fire before the deadline", () => {
    expect(shouldCatchUpRefresh({ ...base, nextRefreshAt: 110_000 })).toBe(false);
  });

  it("does not fire with no deadline armed", () => {
    expect(shouldCatchUpRefresh({ ...base, nextRefreshAt: 0 })).toBe(false);
  });

  it("does not fire while a fetch is in flight", () => {
    expect(
      shouldCatchUpRefresh({ ...base, nextRefreshAt: 95_000, isFetching: true }),
    ).toBe(false);
  });

  it("does not fire when auto-refresh is off", () => {
    expect(
      shouldCatchUpRefresh({ ...base, nextRefreshAt: 95_000, auto: false }),
    ).toBe(false);
  });

  it("throttles re-attempts to once per interval (failed fetch)", () => {
    // A failed fetch leaves the deadline unchanged, so without the throttle
    // the effect would re-fire on every render — a hammer loop. After an
    // attempt at 96_000, 4s later is still within the 10s interval → no fire.
    expect(
      shouldCatchUpRefresh({ ...base, nextRefreshAt: 95_000, lastAttemptAt: 96_000, now: 100_000 }),
    ).toBe(false);
    // One full interval after the attempt → allowed to retry.
    expect(
      shouldCatchUpRefresh({ ...base, nextRefreshAt: 95_000, lastAttemptAt: 96_000, now: 106_000 }),
    ).toBe(true);
  });

  it("catches up immediately after a long hidden period", () => {
    // Window hidden for hours: `now` jumps far past the deadline (the UI
    // clock re-syncs on focus/visibility regain), and no attempt has happened
    // this session → exactly one catch-up fetch fires on resume.
    expect(
      shouldCatchUpRefresh({ ...base, nextRefreshAt: 50_000, now: 3_600_000 }),
    ).toBe(true);
  });
});

describe("parseResetCountdown", () => {
  const MIN = 60_000;
  it("parses clock form", () => {
    expect(parseResetCountdown("3:12")).toBe((3 * 60 + 12) * MIN);
  });
  it("parses h/m combinations", () => {
    expect(parseResetCountdown("3h 12m")).toBe((3 * 60 + 12) * MIN);
    expect(parseResetCountdown("3h12m")).toBe((3 * 60 + 12) * MIN);
    expect(parseResetCountdown("2H")).toBe(120 * MIN);
    expect(parseResetCountdown("45m")).toBe(45 * MIN);
    expect(parseResetCountdown(" 3h 12M ")).toBe((3 * 60 + 12) * MIN);
  });
  it("parses chatgpt.com usage-page shapes (days, bare minutes)", () => {
    expect(parseResetCountdown("6d 14h")).toBe((6 * 24 + 14) * 60 * MIN);
    expect(parseResetCountdown("6d14h")).toBe((6 * 24 + 14) * 60 * MIN);
    expect(parseResetCountdown("1d")).toBe(24 * 60 * MIN);
    expect(parseResetCountdown("38m")).toBe(38 * MIN);
    expect(parseResetCountdown("6d 14h 30m")).toBe(((6 * 24 + 14) * 60 + 30) * MIN);
  });
  it("rejects garbage and zero", () => {
    expect(parseResetCountdown("abc")).toBeNull();
    expect(parseResetCountdown("")).toBeNull();
    expect(parseResetCountdown("0:00")).toBeNull();
    expect(parseResetCountdown("0m")).toBeNull();
    expect(parseResetCountdown("3:75")).toBeNull(); // minutes must be < 60
  });
});
