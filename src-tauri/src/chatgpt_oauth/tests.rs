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


// ---- Sign-out: revoke at OpenAI, then drop the local credential ----

/// One-shot local HTTP server: records the next request (head + body) and
/// answers it with `status`. Returns the URL to call and the request channel.
fn one_shot_server(status: u16) -> (String, std::sync::mpsc::Receiver<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}/revoke", listener.local_addr().expect("addr"));
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        // Bounded reads: a stalled client must fail the test, never hang it.
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
        let mut raw = vec![0u8; 8 * 1024];
        let mut buf = Vec::new();
        loop {
            let n = std::io::Read::read(&mut stream, &mut raw).expect("read");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&raw[..n]);
            // Done once the head and the Content-Length body are both in.
            let complete = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|pos| {
                let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                let len = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().expect("content-length"))
                    })
                    .unwrap_or(0);
                buf.len() >= pos + 4 + len
            });
            if complete == Some(true) {
                break;
            }
        }
        let _ = tx.send(String::from_utf8_lossy(&buf).to_string());
        let resp = format!(
            "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = std::io::Write::write_all(&mut stream, resp.as_bytes());
    });
    (url, rx)
}

// The sign-out tests touch no keychain at all: `NESTRA_KEYCHAIN_DIR` is a
// process-global switch that other tests flip while these run in parallel,
// so a credential stored here could land in — or vanish from — someone
// else's directory between two calls. They exercise `forget_login` with the
// tokens handed in directly; the blob round-trip itself is covered by the
// `secrets` tests.

#[test]
fn logout_posts_the_revoke_request_then_clears_the_login() {
    let (url, got) = one_shot_server(200);
    let id = format!("logout-ok-{}", std::process::id());
    let mut tokens = prev_tokens();
    tokens.refresh_token = "refresh-1".into();
    tokens.client_id = "client-1".into();
    cache_put(&id, &tokens);

    let started = std::time::Instant::now();
    forget_login(&id, Some(&tokens), &url).expect("logout");
    // A revoke that merely timed out would also get here — pin the fast
    // path so this test cannot pass on the timeout fallback.
    assert!(started.elapsed() < std::time::Duration::from_secs(2));

    // RFC 7009 shape: the refresh token, its type hint, and the client it
    // was issued to.
    let req = got
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the revoke request must reach the server");
    assert!(req.starts_with("POST /revoke "));
    assert!(req.contains("token=refresh-1"));
    assert!(req.contains("token_type_hint=refresh_token"));
    assert!(req.contains("client_id=client-1"));
    // The hot-path cache no longer carries the login.
    assert!(cache_get(&id).is_none());
}

#[test]
fn logout_clears_the_login_even_when_revoke_fails() {
    // Offline / already-invalid token: the provider call may fail, but the
    // sign-out must still complete.
    let (url, _got) = one_shot_server(500);
    let id = format!("logout-failing-{}", std::process::id());
    let tokens = prev_tokens();
    cache_put(&id, &tokens);
    forget_login(&id, Some(&tokens), &url).expect("local logout still succeeds");
    assert!(cache_get(&id).is_none());
}

#[test]
fn logout_without_a_login_sends_nothing() {
    let (url, got) = one_shot_server(200);
    forget_login("never-logged-in", None, &url).expect("no-op");
    assert!(
        got.recv_timeout(std::time::Duration::from_millis(300)).is_err(),
        "no request must be sent"
    );
}
