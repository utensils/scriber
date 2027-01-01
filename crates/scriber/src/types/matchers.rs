use super::ModelPricing;

pub(super) fn is_gpt5(m: &str) -> bool {
    m.contains("gpt-5") || m.contains("gpt5")
}

/// GPT-6.1+ card: cache writes at 1.25x uncached input, reads at 0.05x.
pub(super) fn openai_6x_pricing(input_per_mtok: f64, output_per_mtok: f64) -> ModelPricing {
    ModelPricing {
        input_per_mtok,
        output_per_mtok,
        cache_write_per_mtok: input_per_mtok * 1.25,
        cache_read_per_mtok: input_per_mtok * 0.05,
    }
}

pub(super) fn openai_56_pricing(input_per_mtok: f64, output_per_mtok: f64) -> ModelPricing {
    ModelPricing {
        input_per_mtok,
        output_per_mtok,
        cache_write_per_mtok: input_per_mtok * 1.25,
        cache_read_per_mtok: input_per_mtok * 0.10,
    }
}

pub(super) fn is_gpt4(m: &str) -> bool {
    m.contains("gpt-4") || m.contains("gpt4")
}

pub(super) fn is_claude_opus_fast(m: &str) -> bool {
    // Fast mode is supported on Opus 5, Opus 4.8, and Opus 5.5/5.6 (5.5/5.6
    // are matched earlier at $8/$40). Recognize the explicit `-fast` variants
    // used by pricing callers.
    has_any(m, &["opus-5", "opus-4-8", "opus-4.8"]) && m.contains("fast")
}

pub(super) fn is_claude_opus_5_5_or_5_6(m: &str) -> bool {
    has_any(m, &["opus-5-6", "opus-5.6", "opus-5-5", "opus-5.5"])
}

pub(super) fn is_claude_sonnet_5_5_or_5_6(m: &str) -> bool {
    has_any(m, &["sonnet-5-6", "sonnet-5.6", "sonnet-5-5", "sonnet-5.5"])
}

pub(super) fn is_claude_5_5(m: &str, family: &str) -> bool {
    m.contains(&format!("{family}-5-5")) || m.contains(&format!("{family}-5.5"))
}

pub(super) fn is_claude_fable_5_2(m: &str) -> bool {
    has_any(m, &["fable-5-2", "fable-5.2", "mythos-5-2", "mythos-5.2"])
}

pub(super) fn is_claude_fable_5_1(m: &str) -> bool {
    has_any(m, &["fable-5-1", "fable-5.1", "mythos-5-1", "mythos-5.1"])
}

pub(super) fn is_claude_fable_tier(m: &str) -> bool {
    // Claude Fable 5 (`claude-fable-5`) and the limited-availability Claude
    // Mythos 5 / Mythos Preview share the same published $10/$50 rate card.
    has_any(m, &["fable", "mythos"])
}

pub(super) fn is_claude_opus_latest(m: &str) -> bool {
    has_any(
        m,
        &[
            "opus-4-5", "opus-4.5", "opus-4-6", "opus-4.6", "opus-4-7", "opus-4.7", "opus-4-8",
            "opus-4.8", "opus-5",
        ],
    )
}

pub(super) fn is_claude_sonnet_5(m: &str) -> bool {
    has_any(m, &["sonnet-5", "sonnet-5.0"])
}

pub(super) fn is_claude_haiku_latest(m: &str) -> bool {
    has_any(m, &["haiku-4-5", "haiku-4.5"])
}

pub(super) fn is_claude_haiku_3(m: &str) -> bool {
    // Claude 3 Haiku ids look like `claude-3-haiku-20240307` or `claude-3.0-haiku`.
    // Exclude 3.5 Haiku (`claude-3-5-haiku-*`), which keeps the legacy $0.80/$4 rate.
    (m.contains("3-haiku") || m.contains("3.0-haiku")) && !m.contains("3-5-haiku")
}

pub(super) fn is_gpt4_classic(m: &str) -> bool {
    // Original GPT-4 family (gpt-4, gpt-4-0613, gpt-4-8k) — but NOT the far
    // cheaper gpt-4o, the gpt-4.1 family, or the premium gpt-4.5 preview, each
    // of which carries its own tier.
    (m.contains("gpt-4") || m.contains("gpt4"))
        && !m.contains("gpt-4o")
        && !m.contains("gpt4o")
        && !m.contains("gpt-4.1")
        && !m.contains("gpt4.1")
        && !m.contains("gpt-4.5")
        && !m.contains("gpt4.5")
}

pub(super) fn strip_effort_suffix(m: &str) -> Option<&str> {
    for suffix in [
        "-xhigh",
        "-high",
        "-medium",
        "-low",
        "-minimal",
        "-thinking",
        "-tiered",
    ] {
        if let Some(base) = m.strip_suffix(suffix)
            && !base.is_empty()
        {
            return Some(base);
        }
    }
    None
}

/// Commercial cloud-API provider prefixes required before pricing open-weight
/// model families (DeepSeek V4, Kimi K2/K2.5, GLM 4.5–5.3, MiniMax M2/M2.5,
/// Devstral, Qwen3) so bare self-hosted or quantized weights stay `$0`.
pub(super) fn is_cloud_api_namespace(m: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "openrouter/",
        "openrouter-",
        "moonshot/",
        "moonshotai/",
        "moonshotai-cn/",
        "z-ai/",
        "zai/",
        "zai-coding-plan/",
        "zhipu/",
        "zhipuai/",
        "bigmodel/",
        "minimax/",
        "deepseek/",
        "mistral/",
        "mistralai/",
        "dashscope/",
        "alibaba/",
        "qwen/",
        "together/",
        "togetherai/",
        "fireworks/",
        "fireworks-ai/",
        "novita/",
        "groq/",
        "cerebras/",
        "bedrock/",
        "vertex/",
        "azure/",
    ];
    PREFIXES
        .iter()
        .any(|p| m.starts_with(p) || m.contains(&format!("/{p}")))
}

pub(super) fn is_cloud_qwen_namespace(m: &str) -> bool {
    [
        "dashscope/",
        "alibaba/",
        "qwen/",
        "openrouter/qwen/",
        "together/qwen/",
        "togetherai/qwen/",
        "fireworks/qwen/",
        "fireworks-ai/qwen/",
    ]
    .iter()
    .any(|p| m.starts_with(p) || m.contains(&format!("/{p}")))
}

pub(super) fn has_any(m: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| m.contains(needle))
}

pub(super) fn matches_model_id(model: &str, id: &str) -> bool {
    model.rsplit('/').next() == Some(id)
}

pub(super) fn matches_model_or_snapshot(model: &str, id: &str) -> bool {
    let model = model.rsplit('/').next().unwrap_or(model);
    if model == id {
        return true;
    }
    let Some(suffix) = model.strip_prefix(id) else {
        return false;
    };
    if suffix == "-latest" || suffix == "-preview" {
        return true;
    }
    // `-YYYY-MM-DD`, `-001`, `-1106`, `-preview-05-06`, etc.
    if let Some(rest) = suffix.strip_prefix('-') {
        if rest.len() == 10 && chrono::NaiveDate::parse_from_str(rest, "%Y-%m-%d").is_ok() {
            return true;
        }
        if (rest.len() == 3 || rest.len() == 4) && rest.bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
        if let Some(prev) = rest.strip_prefix("preview-")
            && prev.len() == 5
            && prev.as_bytes()[2] == b'-'
            && prev.as_bytes()[..2].iter().all(|b| b.is_ascii_digit())
            && prev.as_bytes()[3..].iter().all(|b| b.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

pub(super) fn sonnet_pricing() -> ModelPricing {
    ModelPricing {
        input_per_mtok: 3.0,
        output_per_mtok: 15.0,
        cache_write_per_mtok: 3.75,
        cache_read_per_mtok: 0.30,
    }
}

pub(super) fn free_pricing() -> ModelPricing {
    ModelPricing {
        input_per_mtok: 0.0,
        output_per_mtok: 0.0,
        cache_write_per_mtok: 0.0,
        cache_read_per_mtok: 0.0,
    }
}

pub(super) fn openai_pricing(input: f64, cached_input: f64, output: f64) -> ModelPricing {
    ModelPricing {
        input_per_mtok: input,
        output_per_mtok: output,
        cache_write_per_mtok: input,
        cache_read_per_mtok: cached_input,
    }
}
