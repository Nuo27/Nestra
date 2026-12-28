use crate::endpoint_quota::BuiltinKind;
use serde::Serialize;
use super::endpoints::ProtocolInfo;

#[derive(Serialize)]
pub struct ProviderPreset {
    pub id: String,
    pub display_name: String,
    pub protocols: Vec<ProtocolInfo>,
    pub default_model: Option<String>,
    /// Built-in quota query this preset carries, if any. Endpoints created
    /// from the preset inherit this as their `QuotaQueryPlan::Preset` so the
    /// Quota page + keep-alive work without extra configuration. `None` for
    /// presets with no built-in fetcher (the user can still configure a
    /// custom extractor on the endpoint).
    pub quota_query: Option<crate::endpoint_quota::BuiltinKind>,
    /// Login-based presets authenticate through an in-app OAuth flow instead
    /// of a pasted API key (ChatGPT Business — see `chatgpt_oauth.rs`).
    /// `endpoint_create_with_preset` skips key validation + storage for them
    /// and seeds the model list from `default_model` instead of a `/models`
    /// probe; the UI hides the key field.
    #[serde(default)]
    pub login_based: bool,
}

// ---- Presets ----

/// ChatGPT-subscription (SIWC) model list, mirroring opencode's
/// `fallbackModels` in `plugin/provider/chatgpt.ts` — the allowlist used
/// when no account model list is available (opencode's live `/models` sync
/// is disabled: the account endpoint mixes in non-chat entries like
/// `codex-auto-review`). Seeded into a login-based endpoint's model list at
/// create time — there is no `/models` probe without an API key, so the old
/// single-default seed left the picker with one entry. The preset's
/// `default_model` (`gpt-6.1-sol`) must stay FIRST: `build_models_json`
/// promotes the first entry to the endpoint default.
pub const OPENAI_LOGIN_MODELS: &[&str] = &[
    "gpt-6.1-sol",
    "gpt-6.1-sol-fast",
    "gpt-6.1-terra",
    "gpt-6.1-terra-fast",
    "gpt-6.3-astra",
    "gpt-6.3-astra-fast",
    "gpt-6.2-astra",
    "gpt-6.2-astra-fast",
    "gpt-6.2-sol",
    "gpt-6.2-sol-fast",
    "gpt-6-astra",
    "gpt-6-astra-fast",
    "gpt-6-luna",
    "gpt-6-luna-fast",
    "gpt-6-sol",
    "gpt-6-sol-fast",
    "gpt-5.6-luna",
    "gpt-5.6-luna-fast",
    "gpt-5.6-sol",
    "gpt-5.6-sol-fast",
    "gpt-5.6-terra",
    "gpt-5.6-terra-fast",
];

#[tauri::command]
pub fn provider_presets() -> Vec<ProviderPreset> {

    // Alphabetical by display name (case-insensitive); the "Custom" entry
    // is pinned last — it's the escape hatch, not a browsing item.
    let mut presets = vec![
        ProviderPreset {
            id: "minimax".into(),
            display_name: "MiniMax".into(),
            // Dual rows, anthropic first. MiniMax's documented surface for
            // coding tools (Claude Code, Codex, Cursor, OpenCode) is the
            // Anthropic-compatible `.../anthropic` base; `/v1/models` on the
            // OpenAI surface 401s coding keys (route exists — unknown paths
            // 404, this is auth rejection — probe-verified), which made the
            // openai-only preset fail key validation at create time. Claude
            // Code binds the anthropic row natively (same shape as the
            // zai/deepseek/moonshot presets). CN-platform keys belong to the
            // `minimax-cn` preset — keys do not cross platforms.
            protocols: vec![
                ProtocolInfo {
                    protocol: "anthropic".into(),
                    base_url: "https://api.minimax.io/anthropic".into(),
                },
                ProtocolInfo {
                    protocol: "openai-comp".into(),
                    base_url: "https://api.minimax.io/v1".into(),
                },
            ],
            default_model: None,
            quota_query: Some(BuiltinKind::Minimax),
            login_based: false,
        },
        ProviderPreset {
            // Same surfaces on the CN platform (platform.minimaxi.com) —
            // keys do not cross platforms, so CN keys need CN hosts.
            id: "minimax-cn".into(),
            display_name: "MiniMax (China)".into(),
            protocols: vec![
                ProtocolInfo {
                    protocol: "anthropic".into(),
                    base_url: "https://api.minimaxi.com/anthropic".into(),
                },
                ProtocolInfo {
                    protocol: "openai-comp".into(),
                    base_url: "https://api.minimaxi.com/v1".into(),
                },
            ],
            default_model: None,
            quota_query: Some(BuiltinKind::Minimax),
            login_based: false,
        },
        ProviderPreset {
            id: "openrouter".into(),
            display_name: "OpenRouter".into(),
            protocols: vec![
                // OpenRouter natively exposes an Anthropic Messages-compatible
                // input (https://openrouter.ai/api/v1) — Claude Code binds
                // through this row and speaks its native wire directly, no
                // gateway conversion needed. OpenCode/Pi bind through the
                // `openai` row (or override via the per-binding protocol
                // picker). Same base_url on both rows: in Routed mode the
                // gateway's same-base bridge still dials the openai wire.
                ProtocolInfo {
                    protocol: "anthropic".into(),
                    base_url: "https://openrouter.ai/api/v1".into(),
                },
                ProtocolInfo {
                    protocol: "openai-comp".into(),
                    base_url: "https://openrouter.ai/api/v1".into(),
                },
            ],
            default_model: None,
            quota_query: Some(BuiltinKind::Openrouter),
            login_based: false,
        },
        ProviderPreset {
            id: "zai".into(),
            display_name: "Z.ai".into(),
            protocols: vec![
                ProtocolInfo {
                    protocol: "anthropic".into(),
                    base_url: "https://api.z.ai/api/anthropic".into(),
                },
                ProtocolInfo {
                    protocol: "openai-comp".into(),
                    base_url: "https://api.z.ai/v1".into(),
                },
            ],
            default_model: None,
            // Z.ai exposes a token-window quota monitor (5h + weekly) and is
            // the primary target of the keep-alive worker. Carrying the query
            // on the preset means a Z.ai endpoint is queryable + keep-alive-
            // ready with no extra configuration.
            quota_query: Some(BuiltinKind::Zai),
            login_based: false,
        },
        ProviderPreset {
            // ONE OpenAI entry, two auth paths (the dialog shows an
            // API-key / ChatGPT-login toggle): a pasted API key validates and
            // stores normally; the login path runs SIWC token sharing
            // (`chatgpt_oauth.rs`, no phone gate) and seeds the model list
            // from `default_model`. Both wire rows live on one base — the
            // openai-comp row serves Direct binds and key validation, the
            // response-api row lets the gateway dial Responses-class models.
            // Quota: SIWC logins read the subscription's `x-codex-*` usage
            // windows (OpenaiBusiness); key-based endpoints have no built-in
            // fetcher (the dialog passes quota_query: null for them).
            id: "openai".into(),
            display_name: "OpenAI".into(),
            protocols: vec![
                ProtocolInfo {
                    protocol: "openai-comp".into(),
                    base_url: "https://api.openai.com/v1".into(),
                },
                ProtocolInfo {
                    protocol: "response-api".into(),
                    base_url: "https://api.openai.com/v1".into(),
                },
            ],
            // models.dev's openai-chatgpt subscription list is the login
            // path's seed (same list opencode falls back to); user-editable
            // on the provider page like any endpoint's model list.
            default_model: Some("gpt-6.1-sol".into()),
            quota_query: Some(BuiltinKind::OpenaiBusiness),
            login_based: true,
        },
        ProviderPreset {
            id: "anthropic".into(),
            display_name: "Anthropic".into(),
            protocols: vec![ProtocolInfo {
                protocol: "anthropic".into(),
                base_url: "https://api.anthropic.com".into(),
            }],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "deepseek".into(),
            display_name: "DeepSeek".into(),
            protocols: vec![
                ProtocolInfo {
                    protocol: "anthropic".into(),
                    base_url: "https://api.deepseek.com/anthropic".into(),
                },
                ProtocolInfo {
                    protocol: "openai-comp".into(),
                    base_url: "https://api.deepseek.com/v1".into(),
                },
            ],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "moonshot".into(),
            display_name: "Moonshot / Kimi".into(),
            protocols: vec![
                ProtocolInfo {
                    protocol: "anthropic".into(),
                    base_url: "https://api.moonshot.cn/anthropic".into(),
                },
                ProtocolInfo {
                    protocol: "openai-comp".into(),
                    base_url: "https://api.moonshot.cn/v1".into(),
                },
            ],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "kimi-coding".into(),
            display_name: "Kimi For Coding".into(),
            protocols: vec![
                ProtocolInfo {
                    protocol: "anthropic".into(),
                    base_url: "https://api.kimi.com/coding/".into(),
                },
                ProtocolInfo {
                    protocol: "openai-comp".into(),
                    base_url: "https://api.kimi.com/coding/v1".into(),
                },
            ],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "zhipu".into(),
            display_name: "Zhipu (BigModel)".into(),
            protocols: vec![
                ProtocolInfo {
                    protocol: "anthropic".into(),
                    base_url: "https://open.bigmodel.cn/api/anthropic".into(),
                },
                ProtocolInfo {
                    protocol: "openai-comp".into(),
                    base_url: "https://open.bigmodel.cn/api/coding/paas/v4".into(),
                },
            ],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "volcengine-ark".into(),
            display_name: "Volcengine Ark (Doubao)".into(),
            protocols: vec![
                ProtocolInfo {
                    protocol: "anthropic".into(),
                    base_url: "https://ark.cn-beijing.volces.com/api/coding".into(),
                },
                ProtocolInfo {
                    protocol: "openai-comp".into(),
                    base_url: "https://ark.cn-beijing.volces.com/api/v3".into(),
                },
            ],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "siliconflow".into(),
            display_name: "SiliconFlow".into(),
            protocols: vec![
                ProtocolInfo {
                    protocol: "anthropic".into(),
                    base_url: "https://api.siliconflow.cn".into(),
                },
                ProtocolInfo {
                    protocol: "openai-comp".into(),
                    base_url: "https://api.siliconflow.cn/v1".into(),
                },
            ],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "hunyuan".into(),
            display_name: "Tencent Hunyuan".into(),
            protocols: vec![ProtocolInfo {
                protocol: "openai-comp".into(),
                base_url: "https://tokenhub.tencentmaas.com/v1".into(),
            }],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "stepfun".into(),
            display_name: "StepFun".into(),
            protocols: vec![
                ProtocolInfo {
                    protocol: "anthropic".into(),
                    base_url: "https://api.stepfun.com/step_plan".into(),
                },
                ProtocolInfo {
                    protocol: "openai-comp".into(),
                    base_url: "https://api.stepfun.com/step_plan/v1".into(),
                },
            ],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "xiaomi-mimo".into(),
            display_name: "Xiaomi MiMo".into(),
            protocols: vec![
                ProtocolInfo {
                    protocol: "anthropic".into(),
                    base_url: "https://api.xiaomimimo.com/anthropic".into(),
                },
                ProtocolInfo {
                    protocol: "openai-comp".into(),
                    base_url: "https://api.xiaomimimo.com/v1".into(),
                },
            ],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "baidu-qianfan".into(),
            display_name: "Baidu Qianfan".into(),
            protocols: vec![
                ProtocolInfo {
                    protocol: "anthropic".into(),
                    base_url: "https://qianfan.baidubce.com/anthropic/coding".into(),
                },
                ProtocolInfo {
                    protocol: "openai-comp".into(),
                    base_url: "https://qianfan.baidubce.com/v2/coding".into(),
                },
            ],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "modelscope".into(),
            display_name: "ModelScope".into(),
            protocols: vec![
                ProtocolInfo {
                    protocol: "anthropic".into(),
                    base_url: "https://api-inference.modelscope.cn".into(),
                },
                ProtocolInfo {
                    protocol: "openai-comp".into(),
                    base_url: "https://api-inference.modelscope.cn/v1".into(),
                },
            ],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "baichuan".into(),
            display_name: "Baichuan".into(),
            protocols: vec![ProtocolInfo {
                protocol: "openai-comp".into(),
                base_url: "https://api.baichuan-ai.com/v1".into(),
            }],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "xai-grok".into(),
            display_name: "xAI Grok".into(),
            protocols: vec![ProtocolInfo {
                protocol: "openai-comp".into(),
                base_url: "https://api.x.ai/v1".into(),
            }],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "mistral".into(),
            display_name: "Mistral".into(),
            protocols: vec![ProtocolInfo {
                protocol: "openai-comp".into(),
                base_url: "https://api.mistral.ai/v1".into(),
            }],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "groq".into(),
            display_name: "Groq".into(),
            protocols: vec![ProtocolInfo {
                protocol: "openai-comp".into(),
                base_url: "https://api.groq.com/openai/v1".into(),
            }],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "fireworks".into(),
            display_name: "Fireworks AI".into(),
            protocols: vec![ProtocolInfo {
                protocol: "openai-comp".into(),
                base_url: "https://api.fireworks.ai/inference/v1".into(),
            }],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "together".into(),
            display_name: "Together AI".into(),
            protocols: vec![ProtocolInfo {
                protocol: "openai-comp".into(),
                base_url: "https://api.together.xyz/v1".into(),
            }],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "cerebras".into(),
            display_name: "Cerebras".into(),
            protocols: vec![ProtocolInfo {
                protocol: "openai-comp".into(),
                base_url: "https://api.cerebras.ai/v1".into(),
            }],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "cohere".into(),
            display_name: "Cohere".into(),
            protocols: vec![ProtocolInfo {
                protocol: "openai-comp".into(),
                base_url: "https://api.cohere.com/v1".into(),
            }],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "perplexity".into(),
            display_name: "Perplexity".into(),
            protocols: vec![ProtocolInfo {
                protocol: "openai-comp".into(),
                base_url: "https://api.perplexity.ai".into(),
            }],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "nvidia-nim".into(),
            display_name: "NVIDIA NIM".into(),
            protocols: vec![
                ProtocolInfo {
                    protocol: "anthropic".into(),
                    base_url: "https://integrate.api.nvidia.com".into(),
                },
                ProtocolInfo {
                    protocol: "openai-comp".into(),
                    base_url: "https://integrate.api.nvidia.com/v1".into(),
                },
            ],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "github-models".into(),
            display_name: "GitHub Models".into(),
            protocols: vec![ProtocolInfo {
                protocol: "openai-comp".into(),
                base_url: "https://models.github.ai/inference/v1".into(),
            }],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
        ProviderPreset {
            id: "opencode-go".into(),
            display_name: "OpenCode Go".into(),
            // Chat Completions ONLY, per https://opencode.ai/docs/go
            // (@ai-sdk/openai-compatible). The anthropic wire on this base
            // returns 500 (probe-verified) — an earlier "dual rows" preset
            // made Direct binds default to the dead anthropic protocol and
            // every Direct attempt failed; keep the single official wire.
            // Anthropic-only agents (Claude Code) reach this provider via
            // the GATEWAY's anthropic->chat bridge, not Direct.
            protocols: vec![ProtocolInfo {
                protocol: "openai-comp".into(),
                base_url: "https://opencode.ai/zen/go/v1".into(),
            }],
            // The Go plan's flagship model (1M context).
            default_model: Some("deepseek-v4-flash".into()),
            // Usage is scraped from the authenticated dashboard (cookie +
            // workspace ID, configured per-endpoint in quota settings) — there
            // is no API-key usage endpoint. Stamped here so a Go endpoint is
            // queryable once those credentials are added.
            quota_query: Some(BuiltinKind::OpencodeGo),
            login_based: false,
        },
        ProviderPreset {
            id: "custom".into(),
            display_name: "Custom".into(),
            protocols: vec![],
            default_model: None,
            quota_query: None,
            login_based: false,
        },
    ];
    presets.sort_by(|a, b| {
        let a_custom = a.id == "custom";
        let b_custom = b.id == "custom";
        match (a_custom, b_custom) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            (false, false) => a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()),
        }
    });
    presets
}

#[cfg(test)]
mod tests;
