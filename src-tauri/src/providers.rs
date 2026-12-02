//! Curated LLM provider preset registry and OpenAI-compatible endpoint normalizer.
//!
//! Inspired by Cherry Studio's `provider-registry`, adapted for Asumi Desktop's
//! lightweight Rust Quick Chat & crawler synthesizer.

use serde_json::{json, Value};

#[derive(Debug, Clone, Copy)]
pub struct ProviderPreset {
    pub id: &'static str,
    pub name: &'static str,
    /// `"auto"` | `"openai"` | `"gemini"`
    pub protocol: &'static str,
    pub default_base_url: &'static str,
    pub default_model: &'static str,
    pub models: &'static [&'static str],
    pub env_keys: &'static [&'static str],
    pub supports_vision: bool,
    pub allow_empty_key: bool,
    pub hint: &'static str,
}

pub const PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: "auto",
        name: "自动探测（优先本机凭据）",
        protocol: "auto",
        default_base_url: "",
        default_model: "",
        models: &[],
        env_keys: &[],
        supports_vision: true,
        allow_empty_key: false,
        hint: "自动复用环境变量或本机 DSH / DSHU 的 DeepSeek / Gemini / OpenAI 等凭据",
    },
    ProviderPreset {
        id: "deepseek",
        name: "DeepSeek",
        protocol: "openai",
        default_base_url: "https://api.deepseek.com",
        default_model: "deepseek-chat",
        models: &["deepseek-chat", "deepseek-reasoner"],
        env_keys: &["DEEPSEEK_API_KEY"],
        supports_vision: false,
        allow_empty_key: false,
        hint: "官方 DeepSeek API（文本对话与代码能力强，截图将自动走本地 OCR）",
    },
    ProviderPreset {
        id: "gemini",
        name: "Google Gemini",
        protocol: "gemini",
        default_base_url: "https://generativelanguage.googleapis.com",
        default_model: "gemini-2.5-flash",
        models: &["gemini-2.5-flash", "gemini-2.5-pro", "gemini-2.0-flash"],
        env_keys: &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        supports_vision: true,
        allow_empty_key: false,
        hint: "原生支持截图视觉理解与听歌多模态音频赏析",
    },
    ProviderPreset {
        id: "openai",
        name: "OpenAI",
        protocol: "openai",
        default_base_url: "https://api.openai.com/v1",
        default_model: "gpt-4o-mini",
        models: &["gpt-4o-mini", "gpt-4o", "o3-mini"],
        env_keys: &["OPENAI_API_KEY"],
        supports_vision: true,
        allow_empty_key: false,
        hint: "OpenAI 官方接口，支持视觉多模态",
    },
    ProviderPreset {
        id: "siliconflow",
        name: "硅基流动 SiliconFlow",
        protocol: "openai",
        default_base_url: "https://api.siliconflow.cn/v1",
        default_model: "deepseek-ai/DeepSeek-V3",
        models: &[
            "deepseek-ai/DeepSeek-V3",
            "deepseek-ai/DeepSeek-R1",
            "Qwen/Qwen2.5-VL-72B-Instruct",
        ],
        env_keys: &["SILICONFLOW_API_KEY"],
        supports_vision: true,
        allow_empty_key: false,
        hint: "国内直连聚合 DeepSeek / Qwen 等开源大模型",
    },
    ProviderPreset {
        id: "openrouter",
        name: "OpenRouter",
        protocol: "openai",
        default_base_url: "https://openrouter.ai/api/v1",
        default_model: "openai/gpt-4o-mini",
        models: &[
            "openai/gpt-4o-mini",
            "anthropic/claude-3.7-sonnet",
            "google/gemini-2.5-flash",
            "deepseek/deepseek-chat",
        ],
        env_keys: &["OPENROUTER_API_KEY"],
        supports_vision: true,
        allow_empty_key: false,
        hint: "统一路由全球主流模型（OpenAI / Claude / Gemini / DeepSeek）",
    },
    ProviderPreset {
        id: "dashscope",
        name: "阿里云百炼 / 通义千问",
        protocol: "openai",
        default_base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        default_model: "qwen-plus",
        models: &["qwen-plus", "qwen-max", "qwen-vl-max", "qwq-32b"],
        env_keys: &["DASHSCOPE_API_KEY"],
        supports_vision: true,
        allow_empty_key: false,
        hint: "DashScope OpenAI 兼容模式，支持通义千问文本与视觉模型",
    },
    ProviderPreset {
        id: "moonshot",
        name: "Moonshot / Kimi",
        protocol: "openai",
        default_base_url: "https://api.moonshot.cn/v1",
        default_model: "kimi-k2-0711-preview",
        models: &[
            "kimi-k2-0711-preview",
            "moonshot-v1-auto",
            "moonshot-v1-vision-preview",
        ],
        env_keys: &["MOONSHOT_API_KEY"],
        supports_vision: true,
        allow_empty_key: false,
        hint: "月之暗面 Kimi API，擅长长上下文中文对话",
    },
    ProviderPreset {
        id: "zhipu",
        name: "智谱 GLM",
        protocol: "openai",
        default_base_url: "https://open.bigmodel.cn/api/paas/v4",
        default_model: "glm-4-flash",
        models: &["glm-4-flash", "glm-4-plus", "glm-4v-plus"],
        env_keys: &["ZHIPU_API_KEY", "GLM_API_KEY"],
        supports_vision: true,
        allow_empty_key: false,
        hint: "智谱开放平台 v4 接口，glm-4-flash 轻量高速",
    },
    ProviderPreset {
        id: "volcengine",
        name: "火山方舟 Ark",
        protocol: "openai",
        default_base_url: "https://ark.cn-beijing.volces.com/api/v3",
        default_model: "deepseek-v3-250324",
        models: &[
            "deepseek-v3-250324",
            "doubao-1-5-pro-32k-250115",
            "doubao-1-5-vision-pro-32k-250115",
        ],
        env_keys: &["ARK_API_KEY", "VOLCENGINE_API_KEY"],
        supports_vision: true,
        allow_empty_key: false,
        hint: "火山方舟 v3 接口（也可直接填写自定义接入点 ep-...）",
    },
    ProviderPreset {
        id: "groq",
        name: "Groq",
        protocol: "openai",
        default_base_url: "https://api.groq.com/openai/v1",
        default_model: "llama-3.3-70b-versatile",
        models: &[
            "llama-3.3-70b-versatile",
            "deepseek-r1-distill-llama-70b",
        ],
        env_keys: &["GROQ_API_KEY"],
        supports_vision: false,
        allow_empty_key: false,
        hint: "极低延迟推理加速接口",
    },
    ProviderPreset {
        id: "ollama",
        name: "Ollama（本地模型）",
        protocol: "openai",
        default_base_url: "http://127.0.0.1:11434/v1",
        default_model: "qwen2.5:7b",
        models: &["qwen2.5:7b", "llama3.2", "gemma3:12b", "deepseek-r1:8b"],
        env_keys: &["OLLAMA_API_KEY"],
        supports_vision: true,
        allow_empty_key: true,
        hint: "本地 Ollama 服务，无需填写 API Key",
    },
    ProviderPreset {
        id: "lmstudio",
        name: "LM Studio（本地模型）",
        protocol: "openai",
        default_base_url: "http://127.0.0.1:1234/v1",
        default_model: "local-model",
        models: &["local-model"],
        env_keys: &["LMSTUDIO_API_KEY"],
        supports_vision: true,
        allow_empty_key: true,
        hint: "本地 LM Studio OpenAI 兼容服务，无需填写 API Key",
    },
    ProviderPreset {
        id: "custom",
        name: "自定义 OpenAI 兼容接口",
        protocol: "openai",
        default_base_url: "",
        default_model: "",
        models: &[],
        env_keys: &["OPENAI_API_KEY"],
        supports_vision: true,
        allow_empty_key: false,
        hint: "支持任意 OpenAI 兼容中转站或自建网关；地址末尾加 # 可原样请求不自动补路径",
    },
];

pub fn find(id: &str) -> Option<&'static ProviderPreset> {
    PRESETS.iter().find(|p| p.id == id)
}

pub fn is_valid_id(id: &str) -> bool {
    find(id).is_some()
}

pub fn catalog_json() -> Value {
    let items: Vec<Value> = PRESETS
        .iter()
        .map(|p| {
            json!({
                "id": p.id,
                "name": p.name,
                "protocol": p.protocol,
                "defaultBaseUrl": p.default_base_url,
                "defaultModel": p.default_model,
                "models": p.models,
                "supportsVision": p.supports_vision,
                "allowEmptyKey": p.allow_empty_key,
                "hint": p.hint,
            })
        })
        .collect();
    Value::Array(items)
}

/// Normalize an OpenAI-compatible base URL into its `chat/completions` endpoint.
///
/// * Trailing `#` forces exact URL usage without path suffixing (Cherry Studio convention).
/// * Existing `/chat/completions` is kept as-is.
/// * Versioned paths ending in `/v1`, `/v2`, `/v3`, or `/v4` (e.g. Zhipu `/api/paas/v4`,
///   Volcengine `/api/v3`, OpenRouter `/api/v1`) append `/chat/completions`.
/// * Bare hosts (e.g. `https://api.deepseek.com`) append `/v1/chat/completions`.
pub fn openai_chat_completions_endpoint(base_url: &str) -> String {
    let trimmed = base_url.trim();
    if let Some(exact) = trimmed.strip_suffix('#') {
        return exact.trim().to_string();
    }
    let clean = trimmed.trim_end_matches('/');
    if clean.ends_with("/chat/completions") {
        return clean.to_string();
    }
    if clean.ends_with("/v1")
        || clean.ends_with("/v2")
        || clean.ends_with("/v3")
        || clean.ends_with("/v4")
    {
        return format!("{clean}/chat/completions");
    }
    format!("{clean}/v1/chat/completions")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_openai_compatible_endpoints() {
        assert_eq!(
            openai_chat_completions_endpoint("https://api.deepseek.com"),
            "https://api.deepseek.com/v1/chat/completions"
        );
        assert_eq!(
            openai_chat_completions_endpoint("https://api.openai.com/v1/"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            openai_chat_completions_endpoint("https://open.bigmodel.cn/api/paas/v4"),
            "https://open.bigmodel.cn/api/paas/v4/chat/completions"
        );
        assert_eq!(
            openai_chat_completions_endpoint("https://ark.cn-beijing.volces.com/api/v3"),
            "https://ark.cn-beijing.volces.com/api/v3/chat/completions"
        );
        assert_eq!(
            openai_chat_completions_endpoint("https://openrouter.ai/api/v1"),
            "https://openrouter.ai/api/v1/chat/completions"
        );
        assert_eq!(
            openai_chat_completions_endpoint("https://gateway.example.com/custom/chat#"),
            "https://gateway.example.com/custom/chat"
        );
    }
}
