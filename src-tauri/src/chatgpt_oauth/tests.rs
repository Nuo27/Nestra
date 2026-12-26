use super::*;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

/// Build a fake id_token: only the middle segment matters to the parser.
fn fake_id_token(payload: serde_json::Value) -> String {
    let encode = |v: &serde_json::Value| URL_SAFE_NO_PAD.encode(v.to_string().as_bytes());
    format!(
        "{}.{}.{}",
        encode(&serde_json::json!({"alg": "RS256"})),
        encode(&payload),
        encode(&serde_json::json!({"sig": true})),
    )
}

fn claims_payload(account: &str, plan: &str) -> serde_json::Value {
    serde_json::json!({
        "iss": "https://auth.openai.com",
        "https://api.openai.com/auth": {
            "chatgpt_account_id": account,
            "chatgpt_plan_type": plan,
        },
    })
}

#[test]
fn pkce_challenge_is_sha256_of_verifier() {
    let (verifier, challenge) = pkce_pair();
    assert!(
        (43..=128).contains(&verifier.len()),
        "verifier must be a legal RFC 7636 length, got {verifier}"
    );
    let digest = sha2::Sha256::digest(verifier.as_bytes());
    assert_eq!(challenge, URL_SAFE_NO_PAD.encode(digest));
}

#[test]
fn pkce_pair_and_state_are_fresh_each_call() {
    let (v1, c1) = pkce_pair();
    let (v2, c2) = pkce_pair();
    assert_ne!(v1, v2);
    assert_ne!(c1, c2);
    assert_ne!(random_state(), random_state());
}

#[test]
fn parse_id_token_claims_reads_namespaced_object() {
    let token = fake_id_token(claims_payload("acc-123", "business"));
    let (account, plan) = parse_id_token_claims(&token).expect("claims must parse");
    assert_eq!(account.as_deref(), Some("acc-123"));
    assert_eq!(plan.as_deref(), Some("business"));
}

#[test]
fn parse_id_token_claims_are_all_optional() {
    // SIWC clients decide which org/account claims land in the id_token —
    // an auth object with neither claim parses to (None, None); no auth
    // object at all parses to None (caller falls back to previous claims).
    let no_claims = fake_id_token(serde_json::json!({
        "https://api.openai.com/auth": {},
    }));
    let (account, plan) = parse_id_token_claims(&no_claims).expect("object present");
    assert!(account.is_none());
    assert!(plan.is_none());
    assert!(parse_id_token_claims("not-a-jwt").is_none());
}

fn prev_tokens() -> StoredTokens {
    StoredTokens {
        access_token: "old-access".into(),
        refresh_token: "old-refresh".into(),
        client_id: "client-issued-1".into(),
        account_id: Some("acc-old".into()),
        plan_type: Some("business".into()),
        expires_at_ms: 1000,
    }
}

#[test]
fn merge_token_response_keeps_refresh_client_and_claims_when_absent() {
    let resp = TokenResponse {
        access_token: "new-access".into(),
        refresh_token: None,
        id_token: None,
        scope: None,
        expires_in: Some(3600),
    };
    let merged = merge_token_response(&prev_tokens(), &resp);
    assert_eq!(merged.access_token, "new-access");
    // Rotation is optional — keep the previous refresh token.
    assert_eq!(merged.refresh_token, "old-refresh");
    // The issued client comes from the callback, never the token response.
    assert_eq!(merged.client_id, "client-issued-1");
    assert_eq!(merged.account_id.as_deref(), Some("acc-old"));
    assert_eq!(merged.plan_type.as_deref(), Some("business"));
    assert!(merged.expires_at_ms > 1000);
}

#[test]
fn merge_token_response_rotates_refresh_and_rereads_claims() {
    let resp = TokenResponse {
        access_token: "new-access".into(),
        refresh_token: Some("new-refresh".into()),
        id_token: Some(fake_id_token(claims_payload("acc-new", "team"))),
        scope: Some("openid chatgpt.tokens.use.direct".into()),
        expires_in: Some(600),
    };
    let merged = merge_token_response(&prev_tokens(), &resp);
    assert_eq!(merged.refresh_token, "new-refresh");
    assert_eq!(merged.account_id.as_deref(), Some("acc-new"));
    assert_eq!(merged.plan_type.as_deref(), Some("team"));
    assert_eq!(merged.client_id, "client-issued-1");
}

#[test]
fn merge_token_response_with_empty_claims_keeps_previous() {
    let resp = TokenResponse {
        access_token: "a".into(),
        refresh_token: None,
        id_token: Some(fake_id_token(serde_json::json!({}))),
        scope: None,
        expires_in: Some(600),
    };
    let merged = merge_token_response(&prev_tokens(), &resp);
    // No org claims in the fresh id_token — the previous identity stands.
    assert_eq!(merged.account_id.as_deref(), Some("acc-old"));
    assert_eq!(merged.plan_type.as_deref(), Some("business"));
}

#[test]
fn is_expired_honours_the_refresh_skew_window() {
    let mut t = prev_tokens();
    t.expires_at_ms = 600_000;
    // 2 minutes before expiry counts as expired (refresh skew), one tick
    // earlier does not.
    assert!(is_expired(&t, 600_000 - EXPIRY_SKEW_MS));
    assert!(!is_expired(&t, 600_000 - EXPIRY_SKEW_MS - 1));
    assert!(is_expired(&t, 600_000));
}

#[test]
fn authorize_url_matches_the_siwc_token_sharing_shape() {
    // Byte-shape opencode sends: /api/accounts/authorize + registration
    // client + token-sharing scope + resource binding + nonce/host id.
    // (The legacy Codex client flow is NOT used — it gates on phone
    // verification for unverified accounts.)
    let url = authorize_url(
        "http://127.0.0.1:53111/auth/callback",
        "challenge-x",
        "state-x",
        "nonce-x",
        "urn:uuid:abcd",
    );
    assert!(url.starts_with("https://auth.openai.com/api/accounts/authorize?"));
    assert!(url.contains("client_id=dynamic_agent_client"));
    assert!(url.contains("agent_name_hint=Nestra"));
    assert!(url.contains("ext_agent_host_id=urn%3Auuid%3Aabcd"));
    assert!(url.contains(
        "redirect_uri=http%3A%2F%2F127.0.0.1%3A53111%2Fauth%2Fcallback"
    ));
    assert!(url.contains("code_challenge_method=S256"));
    assert!(url.contains("code_challenge=challenge-x"));
    assert!(url.contains("state=state-x"));
    assert!(url.contains("nonce=nonce-x"));
    assert!(url.contains("resource=https%3A%2F%2Fapi.openai.com%2Fv1"));
    let scope = percent_decoded_scope(&url);
    assert!(scope.contains("chatgpt.tokens.use.direct"));
    assert!(scope.contains("resource.invoke"));
    assert!(scope.contains("offline_access"));
}

fn percent_decoded_scope(url: &str) -> String {
    url.split("scope=")
        .nth(1)
        .map(|rest| rest.split('&').next().unwrap_or(""))
        .map(|s| url::form_urlencoded::parse(s.as_bytes()).map(|(k, _)| k.to_string()).collect::<String>())
        .unwrap_or_default()
}

#[test]
fn secret_id_is_filesystem_safe() {
    // Endpoint ids are `[a-z0-9-]` slugs (validate_id), and the prefix is
    // lowercase-with-dashes — the composite must stay within the secrets
    // store's `[a-z0-9-_]` id charset for ANY legal endpoint id.
    let id = "openai-business-2";
    assert!(secret_id(id)
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_'));
}

