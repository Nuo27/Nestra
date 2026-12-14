use super::*;
use crate::config_writer::ProviderKind;
use crate::model_abilities::{ModelAbilities, ReasoningOption};
use bytes::Bytes;
use serde_json::json;

fn ab(opts: Option<Vec<ReasoningOption>>, level: Option<&str>) -> ModelAbilities {
    ModelAbilities {
        reasoning: Some(true),
        reasoning_options: opts,
        thinking_level: level.map(String::from),
        ..Default::default()
    }
}

fn body(v: serde_json::Value) -> Bytes {
    Bytes::from(serde_json::to_vec(&v).unwrap())
}

fn parse(b: &Bytes) -> serde_json::Value {
    serde_json::from_slice(b).unwrap()
}

fn effort(values: &[&str]) -> Option<Vec<ReasoningOption>> {
    Some(vec![ReasoningOption::Effort {
        values: values.iter().map(|s| s.to_string()).collect(),
    }])
}

#[test]
fn native_anthropic_without_override_is_untouched() {
    let inbound = json!({
        "model": "m",
        "max_tokens": 4096,
        "thinking": { "type": "enabled", "budget_tokens": 3000 },
        "messages": []
    });
    let upstream = body(inbound.clone());
    let out = apply(
        &upstream,
        upstream.clone(),
        ProviderKind::Anthropic,
        Some(&ab(None, None)),
        false,
    );
    assert_eq!(out, upstream, "native traffic keeps the agent's parameters");
    assert_eq!(parse(&out)["thinking"]["budget_tokens"], 3000);
}

#[test]
fn override_wins_on_native_anthropic() {
    let inbound = body(json!({
        "model": "m",
        "max_tokens": 32000,
        "thinking": { "type": "enabled", "budget_tokens": 2048 },
        "messages": []
    }));
    let out = apply(
        &inbound,
        inbound.clone(),
        ProviderKind::Anthropic,
        Some(&ab(None, Some("high"))),
        false,
    );
    let v = parse(&out);
    assert_eq!(v["thinking"]["type"], "enabled");
    assert_eq!(v["thinking"]["budget_tokens"], 16_384);
}

#[test]
fn anthropic_budget_never_reaches_max_tokens() {
    let inbound = body(json!({ "model": "m", "max_tokens": 4096, "messages": [] }));
    let out = apply(
        &inbound,
        inbound.clone(),
        ProviderKind::Anthropic,
        Some(&ab(None, Some("max"))),
        false,
    );
    assert_eq!(parse(&out)["thinking"]["budget_tokens"], 4095);
}

#[test]
fn bridged_anthropic_budget_becomes_chat_effort() {
    // The chat bridge strips `thinking`; the level must survive as
    // `reasoning_effort`.
    let inbound = body(json!({
        "model": "m",
        "thinking": { "type": "enabled", "budget_tokens": 10_000 },
        "messages": []
    }));
    let converted = Bytes::from(
        serde_json::to_vec(&json!({ "model": "m", "messages": [] })).unwrap(),
    );
    let out = apply(
        &inbound,
        converted,
        ProviderKind::Openai,
        Some(&ab(effort(&["minimal", "low", "medium", "high"]), None)),
        true,
    );
    let v = parse(&out);
    assert!(v.get("thinking").is_none());
    assert_eq!(v["reasoning_effort"], "medium");
}

#[test]
fn chat_effort_becomes_anthropic_budget() {
    let inbound = body(json!({ "model": "m", "reasoning_effort": "high", "messages": [] }));
    let out = apply(
        &inbound,
        inbound.clone(),
        ProviderKind::Anthropic,
        Some(&ab(None, None)),
        true,
    );
    assert_eq!(parse(&out)["thinking"]["budget_tokens"], 16_384);
}

#[test]
fn chat_inbound_to_anthropic_effort_only_advertised_gets_effort() {
    let inbound = body(json!({ "model": "m", "reasoning_effort": "low", "messages": [] }));
    let out = apply(
        &inbound,
        inbound.clone(),
        ProviderKind::Anthropic,
        Some(&ab(effort(&["low", "medium", "high"]), None)),
        true,
    );
    let v = parse(&out);
    assert_eq!(v["output_config"]["effort"], "low");
    assert!(v.get("thinking").is_none());
}

#[test]
fn responses_target_gets_reasoning_effort_wrapper() {
    let inbound = body(json!({
        "model": "m",
        "thinking": { "type": "enabled", "budget_tokens": 20_000 },
        "messages": []
    }));
    let out = apply(
        &inbound,
        Bytes::from_static(b"{\"model\":\"m\"}"),
        ProviderKind::Responses,
        Some(&ab(None, None)),
        true,
    );
    let v = parse(&out);
    assert_eq!(v["reasoning"]["effort"], "high");
    assert!(v.get("thinking").is_none());
}

#[test]
fn level_is_clamped_to_advertised_values() {
    let inbound = body(json!({ "model": "m", "messages": [] }));
    let out = apply(
        &inbound,
        inbound.clone(),
        ProviderKind::Openai,
        Some(&ab(effort(&["low", "medium", "high"]), Some("xhigh"))),
        true,
    );
    assert_eq!(parse(&out)["reasoning_effort"], "high");
}

#[test]
fn off_removes_every_thinking_knob() {
    let inbound = body(json!({ "model": "m", "messages": [] }));
    let start = body(json!({
        "model": "m",
        "thinking": { "type": "enabled", "budget_tokens": 4096 },
        "output_config": { "effort": "high", "format": { "type": "json" } },
        "reasoning_effort": "high",
        "messages": []
    }));
    let out = apply(
        &inbound,
        start,
        ProviderKind::Openai,
        Some(&ab(None, Some("off"))),
        true,
    );
    let v = parse(&out);
    assert!(v.get("thinking").is_none());
    assert!(v.get("reasoning_effort").is_none());
    // Unrelated `output_config` content survives; only `effort` is dropped.
    assert_eq!(v["output_config"]["format"]["type"], "json");
    assert!(v["output_config"].get("effort").is_none());
}

#[test]
fn non_reasoning_model_strips_thinking_parameters() {
    let inbound = body(json!({ "model": "m", "messages": [] }));
    let start = body(json!({
        "model": "m",
        "thinking": { "type": "enabled", "budget_tokens": 4096 },
        "messages": []
    }));
    let abilities = ModelAbilities {
        reasoning: Some(false),
        ..Default::default()
    };
    let out = apply(
        &inbound,
        start,
        ProviderKind::Anthropic,
        Some(&abilities),
        false,
    );
    assert!(parse(&out).get("thinking").is_none());
}

#[test]
fn nothing_requested_nothing_added() {
    let inbound = body(json!({ "model": "m", "messages": [] }));
    let out = apply(
        &inbound,
        inbound.clone(),
        ProviderKind::Openai,
        Some(&ab(None, None)),
        true,
    );
    assert_eq!(out, inbound);
}
