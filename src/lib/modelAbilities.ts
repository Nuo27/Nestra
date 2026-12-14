import type { ModelAbilities, Modalities } from "../ipc";

/** Resolved value + provenance for one capability field on one model row.
 *  Used by the disclosure to label each toggle with its source. */
type AbilityRow = {
  /** What the writer will actually emit (override if set, else default). */
  effective?: boolean | undefined;
  /** Whether the value is from the user's override map. */
  overridden: boolean;
};

export function resolveField(
  def: ModelAbilities | undefined,
  ov: ModelAbilities | undefined,
  key: keyof Pick<ModelAbilities, "reasoning" | "tool_call" | "attachment" | "temperature">,
): AbilityRow {
  const dv = def?.[key];
  const ovv = ov?.[key];
  if (ovv !== undefined) return { effective: ovv, overridden: true };
  if (dv !== undefined) return { effective: dv, overridden: false };
  return { effective: undefined, overridden: false };
}

export function resolveLimit(
  def: ModelAbilities | undefined,
  ov: ModelAbilities | undefined,
): { effective?: { context: number; output: number }; overridden: boolean } {
  if (ov?.limit) return { effective: ov.limit, overridden: true };
  if (def?.limit) return { effective: def.limit, overridden: false };
  return { effective: undefined, overridden: false };
}

/**
 * Resolve the modalities matrix the writer will emit. Override wins when
 * set (even partially — the override struct replaces the default wholesale,
 * matching `merge_field_overrides` semantics); otherwise the merged default
 * surfaces through. The disclosure renders this read-only — there is no
 * per-modality editor is not included; only the JSON-override escape hatch.
 */
export function resolveModalities(
  def: ModelAbilities | undefined,
  ov: ModelAbilities | undefined,
): { effective?: Modalities; overridden: boolean } {
  if (ov?.modalities) return { effective: ov.modalities, overridden: true };
  if (def?.modalities) return { effective: def.modalities, overridden: false };
  return { effective: undefined, overridden: false };
}

/** Canonical thinking levels, shallowest first (mirrors the Rust ladder). */
export const THINKING_LEVELS = [
  "off",
  "minimal",
  "low",
  "medium",
  "high",
  "xhigh",
  "max",
] as const;
export type ThinkingLevel = (typeof THINKING_LEVELS)[number];

/** Agent-vocabulary tolerant normalization (`none` → `off`, `true` → `medium`). */
function normalizeLevel(level: string): string {
  const s = level.trim().toLowerCase();
  if (s === "none" || s === "disabled" || s === "false") return "off";
  if (s === "true") return "medium";
  return s;
}

function levelRank(level: string): number {
  const i = (THINKING_LEVELS as readonly string[]).indexOf(level);
  return i < 0 ? THINKING_LEVELS.length + 1 : i;
}

/**
 * The levels a model exposes, shallow-to-deep — exactly what the gateway's
 * `advertised_levels` computes. Effort values are used (normalized onto the
 * canonical ladder); a budget-only or unknown options set gets the full
 * ladder (the gateway maps the level onto a token budget / passes it through).
 */
export function thinkingLevelsFor(
  def: ModelAbilities | undefined,
): ThinkingLevel[] {
  const options = def?.reasoning_options;
  if (!options) return [...THINKING_LEVELS];
  const out: ThinkingLevel[] = [];
  let budgetOnly = false;
  for (const o of options) {
    if (o.type === "effort") {
      for (const v of o.values) {
        const n = normalizeLevel(v);
        if (
          (THINKING_LEVELS as readonly string[]).includes(n) &&
          !out.includes(n as ThinkingLevel)
        ) {
          out.push(n as ThinkingLevel);
        }
      }
    } else if (o.type === "toggle") {
      if (!out.includes("off")) out.push("off");
    } else {
      budgetOnly = true;
    }
  }
  if (out.length === 0 && budgetOnly) return [...THINKING_LEVELS];
  out.sort((a, b) => levelRank(a) - levelRank(b));
  return out;
}

/**
 * The level Nestra will apply for this model: the override wins (it is
 * authoritative over whatever the agent sends), else the default's chosen
 * level. `undefined` = no level anywhere.
 */
export function resolveThinkingLevel(
  def: ModelAbilities | undefined,
  ov: ModelAbilities | undefined,
): { effective?: string; overridden: boolean } {
  if (ov?.thinking_level !== undefined)
    return { effective: ov.thinking_level, overridden: true };
  if (def?.thinking_level !== undefined)
    return { effective: def.thinking_level, overridden: false };
  return { effective: undefined, overridden: false };
}
