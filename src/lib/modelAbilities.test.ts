import { describe, expect, it } from "vitest";
import {
  resolveThinkingLevel,
  thinkingLevelsFor,
  THINKING_LEVELS,
} from "./modelAbilities";
import type { ModelAbilities, ReasoningOption } from "../ipc";

function effort(values: string[]): ReasoningOption[] {
  return [{ type: "effort", values }];
}

describe("thinkingLevelsFor", () => {
  it("offers the full ladder when the catalog says nothing", () => {
    expect(thinkingLevelsFor(undefined)).toEqual([...THINKING_LEVELS]);
    expect(thinkingLevelsFor({})).toEqual([...THINKING_LEVELS]);
  });

  it("uses advertised effort values in shallow-to-deep order", () => {
    const def: ModelAbilities = {
      reasoning_options: effort(["high", "low", "medium"]),
    };
    expect(thinkingLevelsFor(def)).toEqual(["low", "medium", "high"]);
  });

  it("normalizes vendor vocabularies and drops non-canonical values", () => {
    const def: ModelAbilities = {
      reasoning_options: effort(["none", "LOW", "ultra", "minimal"]),
    };
    expect(thinkingLevelsFor(def)).toEqual(["off", "minimal", "low"]);
  });

  it("budget-only models accept the whole ladder, toggle-only offers off", () => {
    expect(thinkingLevelsFor({ reasoning_options: [{ type: "budget_tokens", min: 1024 }] })).toEqual([
      ...THINKING_LEVELS,
    ]);
    expect(thinkingLevelsFor({ reasoning_options: [{ type: "toggle" }] })).toEqual(["off"]);
  });
});

describe("resolveThinkingLevel", () => {
  it("override wins over the default", () => {
    const def: ModelAbilities = { thinking_level: "low" };
    const ov: ModelAbilities = { thinking_level: "high" };
    expect(resolveThinkingLevel(def, ov)).toEqual({ effective: "high", overridden: true });
  });

  it("falls back to the default and reports provenance", () => {
    expect(resolveThinkingLevel({ thinking_level: "low" }, undefined)).toEqual({
      effective: "low",
      overridden: false,
    });
  });

  it("is undefined when neither layer set a level", () => {
    expect(resolveThinkingLevel({}, {})).toEqual({ effective: undefined, overridden: false });
  });
});
