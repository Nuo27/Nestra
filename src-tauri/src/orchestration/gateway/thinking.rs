//! Per-model thinking translation.
//!
//! The agent speaks one wire; the resolved upstream may speak another. Each
//! wire names "how deep should the model think" differently:
//!
//! * Anthropic Messages — `thinking: {type: "enabled", budget_tokens: N}`
//!   (or `{type: "adaptive"}` + `output_config: {effort}` on newer models).
//! * Chat Completions — `reasoning_effort: "low" | "medium" | "high" …`.
//! * Responses — `reasoning: {effort: …}`.
//!
//! [`apply`] normalizes whatever the inbound body said onto the canonical level
//! ladder (`model_abilities::THINKING_LEVELS`), lets a per-model user override
//! win, clamps to the levels the target model actually advertises, and emits
//! the shape the target wire accepts.
//!
//! It runs AFTER the request has been bridged, so the converters' own lossy
//! handling (`convert.rs` drops `thinking` when building a chat body,
//! `chat_to_responses` drops `reasoning_effort`) cannot lose it. Only
//! bridged requests and requests carrying an override are rewritten — native
//! traffic keeps the agent's own parameters byte for byte.

use bytes::Bytes;
use serde_json::{Map, Value};

use crate::config_writer::ProviderKind;
use crate::model_abilities::{
    budget_bounds, clamp_level, level_budget, level_for_budget, normalize_level, ReasoningOption,
    ModelAbilities,
};

/// Anthropic's documented floor for `budget_tokens`.
const MIN_ANTHROPIC_BUDGET: u64 = 1_024;

/// What the inbound body asked for, normalized onto the canonical ladder.
#[derive(Debug, Default, PartialEq)]
struct Requested {
    level: Option<String>,
    budget: Option<u64>,
}

/// Translate the inbound thinking request onto the target wire.
///
/// `inbound` is the agent's original body (pre-bridge), `upstream` the body
/// about to be dialed. Returns `upstream` untouched when there is nothing to
/// say — no override and no wire change.
pub fn apply(
    inbound: &[u8],
    upstream: Bytes,
    target: ProviderKind,
    abilities: Option<&ModelAbilities>,
    bridged: bool,
) -> Bytes {
    if matches!(target, ProviderKind::Custom) {
        return upstream;
    }
    let override_level = abilities.and_then(|a| a.thinking_level.as_deref());
    // A model the catalog marks as non-reasoning 400s on any thinking
    // parameter — strip rather than forward (matters on bridges, where the
    // agent's own shape would otherwise reach the upstream).
    if abilities.and_then(|a| a.reasoning) == Some(false) {
        return rewrite(&upstream, |obj| {
            strip(obj, target);
            true
        });
    }
    if override_level.is_none() && !bridged {
        return upstream;
    }
    let requested = match serde_json::from_slice::<Value>(inbound) {
        Ok(v) => read_request(&v),
        Err(_) => Requested::default(),
    };
    let Some(level) = override_level
        .map(normalize_level)
        .or_else(|| requested.level.clone())
    else {
        return upstream;
    };
    let options = abilities
        .and_then(|a| a.reasoning_options.as_deref())
        .unwrap_or(&[]);
    let clamped = clamp_level(&level, options);
    // An override is authoritative: the agent's own budget no longer decides
    // the depth, only the level does.
    let budget = if override_level.is_some() {
        None
    } else {
        requested.budget
    };
    let max_tokens = serde_json::from_slice::<Value>(inbound)
        .ok()
        .and_then(|v| {
            v.get("max_tokens")
                .or_else(|| v.get("max_output_tokens"))
                .and_then(Value::as_u64)
        });
    rewrite(&upstream, |obj| {
        emit(obj, target, &clamped, options, budget, max_tokens);
        true
    })
}

/// Parse one serialized JSON body and rewrite it. `f` returns `true` when it
/// changed something; an unchanged/undecodable body is returned verbatim.
fn rewrite(body: &Bytes, f: impl FnOnce(&mut Map<String, Value>) -> bool) -> Bytes {
    let mut v: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return body.clone(),
    };
    let Some(obj) = v.as_object_mut() else {
        return body.clone();
    };
    if !f(obj) {
        return body.clone();
    }
    match serde_json::to_vec(&v) {
        Ok(bytes) => Bytes::from(bytes),
        Err(_) => body.clone(),
    }
}

/// Read the level/budget the agent asked for, from whichever wire shape the
/// body uses. A `budget_tokens` value is converted onto the ladder; an effort
/// string is taken as-is (normalized).
fn read_request(v: &Value) -> Requested {
    if let Some(effort) = v.pointer("/output_config/effort").and_then(Value::as_str) {
        return Requested {
            level: Some(effort.to_string()),
            budget: None,
        };
    }
    if let Some(thinking) = v.get("thinking") {
        let kind = thinking.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "disabled" => {
                return Requested {
                    level: Some("off".into()),
                    budget: None,
                }
            }
            "enabled" => {
                let budget = thinking.get("budget_tokens").and_then(Value::as_u64);
                return Requested {
                    level: budget.map(level_for_budget),
                    budget,
                };
            }
            _ => {}
        }
    }
    if let Some(effort) = v
        .get("reasoning_effort")
        .or_else(|| v.pointer("/reasoning/effort"))
        .and_then(Value::as_str)
    {
        return Requested {
            level: Some(effort.to_string()),
            budget: None,
        };
    }
    if let Some(budget) = v.pointer("/reasoning/max_tokens").and_then(Value::as_u64) {
        return Requested {
            level: Some(level_for_budget(budget)),
            budget: Some(budget),
        };
    }
    Requested::default()
}

/// Remove every thinking knob the target wire knows about. `output_config` may
/// carry unrelated settings, so only its `effort` member goes.
fn strip(obj: &mut Map<String, Value>, target: ProviderKind) {
    obj.remove("thinking");
    strip_output_effort(obj);
    match target {
        ProviderKind::Anthropic => {}
        ProviderKind::Openai => {
            obj.remove("reasoning_effort");
            obj.remove("reasoning");
        }
        ProviderKind::Responses => {
            obj.remove("reasoning_effort");
            obj.remove("reasoning");
        }
        ProviderKind::Custom => {}
    }
}

fn strip_output_effort(obj: &mut Map<String, Value>) {
    let mut empty = false;
    if let Some(oc) = obj.get_mut("output_config").and_then(Value::as_object_mut) {
        oc.remove("effort");
        empty = oc.is_empty();
    }
    if empty {
        obj.remove("output_config");
    }
}

/// Write the resolved level in the shape `target` accepts.
fn emit(
    obj: &mut Map<String, Value>,
    target: ProviderKind,
    level: &str,
    options: &[ReasoningOption],
    requested_budget: Option<u64>,
    max_tokens: Option<u64>,
) {
    if level == "off" {
        strip(obj, target);
        return;
    }
    match target {
        ProviderKind::Anthropic => {
            // Effort-only models (newer Anthropic APIs) take
            // `output_config.effort`; everything else gets the classic token
            // budget, which is what third-party Messages-compatible wires
            // (z.ai, MiniMax, GLM) implement.
            let effort_only = options
                .iter()
                .any(|o| matches!(o, ReasoningOption::Effort { .. }))
                && !options
                    .iter()
                    .any(|o| matches!(o, ReasoningOption::BudgetTokens { .. }));
            if let Some(effort) = effort_for(level, options) {
                if effort_only {
                    obj.remove("thinking");
                    strip_output_effort(obj);
                    let entry = obj
                        .entry("output_config")
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(m) = entry.as_object_mut() {
                        m.insert("effort".into(), Value::String(effort.to_string()));
                    }
                    return;
                }
            }
            let mut budget = requested_budget
                .filter(|b| *b > 0)
                .or_else(|| level_budget(level))
                .unwrap_or(level_budget("medium").unwrap_or(8_192));
            if let Some((min, max)) = budget_bounds(options) {
                let min = min.unwrap_or(MIN_ANTHROPIC_BUDGET).max(MIN_ANTHROPIC_BUDGET);
                budget = budget.max(min);
                if let Some(max) = max {
                    budget = budget.min(max);
                }
            } else {
                budget = budget.max(MIN_ANTHROPIC_BUDGET);
            }
            if let Some(mt) = max_tokens {
                budget = budget.min(mt.saturating_sub(1)).max(MIN_ANTHROPIC_BUDGET);
            }
            strip_output_effort(obj);
            obj.insert(
                "thinking".into(),
                serde_json::json!({ "type": "enabled", "budget_tokens": budget }),
            );
        }
        ProviderKind::Openai => {
            strip(obj, target);
            if let Some(effort) = chat_effort(level, options) {
                obj.insert("reasoning_effort".into(), Value::String(effort.into()));
            }
        }
        ProviderKind::Responses => {
            strip(obj, target);
            if let Some(effort) = chat_effort(level, options) {
                obj.insert(
                    "reasoning".into(),
                    serde_json::json!({ "effort": effort }),
                );
            }
        }
        ProviderKind::Custom => {}
    }
}

/// Only steer models whose catalog entry exposes depth controls (effort or a
/// budget). `None` (unknown) is passed through — the agent asked for thinking
/// and the upstream is the only judge; toggle-only models have no depth knob.
fn steers_depth(options: &[ReasoningOption]) -> bool {
    options.is_empty()
        || options.iter().any(|o| {
            matches!(
                o,
                ReasoningOption::Effort { .. } | ReasoningOption::BudgetTokens { .. }
            )
        })
}

/// The effort value to send for a canonical level, constrained to the values
/// the model advertises (falls back to the nearest canonical wire value).
fn effort_for<'a>(level: &str, options: &'a [ReasoningOption]) -> Option<&'a str> {
    if !steers_depth(options) {
        return None;
    }
    let advertised: Vec<&str> = options
        .iter()
        .find_map(|o| match o {
            ReasoningOption::Effort { values } => {
                Some(values.iter().map(String::as_str).collect())
            }
            _ => None,
        })
        .unwrap_or_default();
    if advertised.is_empty() {
        return Some(wire_effort(level));
    }
    let want = wire_effort(level);
    if advertised.contains(&want) {
        return Some(want);
    }
    // Nearest advertised value by ladder rank; the vendor's own vocabulary
    // wins over our canonical names.
    let rank = |l: &str| {
        let n = normalize_level(l);
        crate::model_abilities::THINKING_LEVELS
            .iter()
            .position(|x| *x == n)
            .unwrap_or(usize::MAX)
    };
    let want_rank = rank(want);
    let mut best: Option<&str> = None;
    for v in &advertised {
        if rank(v) <= want_rank {
            best = Some(v);
        }
    }
    Some(best.unwrap_or(advertised[0]))
}

/// Collapse the canonical ladder onto the values the OpenAI effort parameter
/// accepts.
fn wire_effort(level: &str) -> &'static str {
    match normalize_level(level).as_str() {
        "minimal" => "minimal",
        "low" => "low",
        "high" | "xhigh" | "max" => "high",
        "off" => "none",
        _ => "medium",
    }
}

/// Chat/Responses effort, `None` when the model exposes no depth control.
fn chat_effort(level: &str, options: &[ReasoningOption]) -> Option<&'static str> {
    if !steers_depth(options) {
        return None;
    }
    Some(wire_effort(level))
}

#[cfg(test)]
mod tests;
