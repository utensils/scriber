use super::matchers::is_gpt4_classic;
use super::*;

#[test]
fn additional_openai_standard_text_tiers() {
    for (model, input, output, read) in [
        ("gpt-5-mini", 0.25, 2.0, 0.025),
        ("gpt-5-nano", 0.05, 0.40, 0.005),
        ("gpt-5.2-pro", 21.0, 168.0, 21.0),
        ("gpt-5.5-cyber", 12.50, 75.0, 1.25),
        ("o1", 15.0, 60.0, 7.50),
        ("o1-pro", 150.0, 600.0, 150.0),
        ("o3", 2.0, 8.0, 0.50),
        ("o3-pro", 20.0, 80.0, 20.0),
        ("o3-mini", 1.10, 4.40, 0.55),
        ("o4-mini", 1.10, 4.40, 0.275),
        ("gpt-3.5-turbo", 0.50, 1.50, 0.50),
    ] {
        let p = ModelPricing::for_model(Some(model));
        assert_eq!(p.input_per_mtok, input, "{model}");
        assert_eq!(p.output_per_mtok, output, "{model}");
        assert_eq!(p.cache_read_per_mtok, read, "{model}");
        assert_eq!(p.cache_write_per_mtok, input, "{model}");
    }
    assert_eq!(
        ModelPricing::for_model(Some("openai/o3-2025-04-16")).input_per_mtok,
        2.0
    );
    assert_eq!(ModelPricing::name(Some("openai/o3-2025-04-16")), "o3");
    assert_eq!(
        ModelPricing::for_model(Some("o3-unverified")).input_per_mtok,
        0.0
    );
}

#[test]
fn aggregate_usage_never_selects_request_context_band() {
    let usage = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        cache_creation_tokens: 1_000_000,
        cache_read_tokens: 1_000_000,
    };
    assert!((usage.cost_for_model(Some("claude-haiku-5-5")) - 0.735).abs() < 1e-9);
    assert!((usage.cost_for_model(Some("gpt-6.1-sol")) - 14.60).abs() < 1e-9);
}

// --- OpenAI GPT pricing (Codex) ---

#[test]
fn gpt5_all_token_types() {
    let u = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        cache_creation_tokens: 1_000_000,
        cache_read_tokens: 1_000_000,
    };
    // $1.25 + $10.00 + $1.25 + $0.125 = $12.625
    assert!((u.cost_for_model(Some("gpt-5")) - 12.625).abs() < 0.0001);
    assert!((u.cost_for_model(Some("gpt-5-codex")) - 12.625).abs() < 0.0001);
    assert!((u.cost_for_model(Some("gpt-5.5")) - 40.5).abs() < 0.0001);
}

#[test]
fn astra_rates_and_labels() {
    for model in ["gpt-6-astra", "openai/gpt-6-astra", "GPT-6-ASTRA"] {
        let rates = ModelPricing::for_model(Some(model));
        assert_eq!(rates.input_per_mtok, 10.0);
        assert_eq!(rates.output_per_mtok, 50.0);
        assert_eq!(rates.cache_write_per_mtok, 12.5);
        assert_eq!(rates.cache_read_per_mtok, 1.0);
        assert_eq!(ModelPricing::name(Some(model)), "Astra");
        let usage = TokenUsage {
            input_tokens: 100_000,
            output_tokens: 10_000,
            cache_creation_tokens: 20_000,
            cache_read_tokens: 50_000,
        };
        assert!((usage.cost_for_model(Some(model)) - 1.8).abs() < 1e-9);
    }
    assert_eq!(ModelPricing::name(Some("gpt-6-unknown")), "Other");
    assert_eq!(
        ModelPricing::for_model(Some("gpt-6-unknown")).input_per_mtok,
        0.0
    );
}

#[test]
fn gpt6_sol_and_luna_rates_and_labels() {
    for (model, input, output, write, read, label) in [
        ("gpt-6-sol", 2.0, 10.0, 2.5, 0.20, "Sol"),
        ("openai/gpt-6-luna", 0.10, 0.50, 0.125, 0.01, "Luna"),
    ] {
        let p = ModelPricing::for_model(Some(model));
        assert_eq!(p.input_per_mtok, input);
        assert_eq!(p.output_per_mtok, output);
        assert_eq!(p.cache_write_per_mtok, write);
        assert!((p.cache_read_per_mtok - read).abs() < 1e-9);
        assert_eq!(ModelPricing::name(Some(model)), label);
    }
}

#[test]
fn gpt56_tiers_price_all_token_types() {
    let u = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        cache_creation_tokens: 1_000_000,
        cache_read_tokens: 1_000_000,
    };
    // Input + output + 1.25x cache write + 0.1x cache read.
    assert!((u.cost_for_model(Some("gpt-5.6-sol")) - 29.4).abs() < 0.0001);
    assert!((u.cost_for_model(Some("gpt-5.6")) - 29.4).abs() < 0.0001);
    assert_eq!(ModelPricing::name(Some("openai/gpt-5.6")), "Sol");
    assert!((u.cost_for_model(Some("gpt-5.6-terra")) - 16.7).abs() < 0.0001);
    assert!((u.cost_for_model(Some("gpt-5.6-luna")) - 1.67).abs() < 0.0001);
    assert!((u.cost_for_model(Some("gpt-5.6-cyber")) - 104.375).abs() < 0.0001);
    assert_eq!(ModelPricing::name(Some("gpt-5.6-cyber")), "Cyber");
}

#[test]
fn gpt4_all_token_types() {
    let u = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        cache_creation_tokens: 1_000_000,
        cache_read_tokens: 1_000_000,
    };
    // $2.50 + $10.00 + $2.50 + $1.25 = $16.25
    assert!((u.cost_for_model(Some("gpt-4o")) - 16.25).abs() < 0.0001);
}

#[test]
fn gemini_flash_paid_standard_text_rates() {
    for (model, input, output, read) in [
        ("gemini-3.8-flash", 0.75, 3.75, 0.075),
        ("gemini-3.7-flash", 0.75, 3.75, 0.075),
        ("gemini-3.6-flash", 0.75, 3.75, 0.075),
        ("github-copilot/gemini-3.5-flash", 1.50, 9.0, 0.15),
        ("gemini-3.5-flash-lite", 0.30, 2.50, 0.03),
    ] {
        let p = ModelPricing::for_model(Some(model));
        assert_eq!(p.input_per_mtok, input);
        assert_eq!(p.output_per_mtok, output);
        assert_eq!(p.cache_write_per_mtok, input);
        assert_eq!(p.cache_read_per_mtok, read);
        assert_eq!(ModelPricing::name(Some(model)), "Gemini");
    }
}

#[test]
fn grok_4_7_short_context_rates() {
    let p = ModelPricing::for_model(Some("xai/grok-4.7"));
    assert_eq!(p.input_per_mtok, 2.0);
    assert_eq!(p.output_per_mtok, 6.0);
    assert_eq!(p.cache_write_per_mtok, 2.0);
    assert_eq!(p.cache_read_per_mtok, 0.50);
    assert_eq!(ModelPricing::name(Some("xai/grok-4.7")), "Grok");
}

#[test]
fn fable_and_mythos_5_2_standard_and_fast_rates() {
    for model in [
        "claude-fable-5-2",
        "claude-fable-5.2",
        "claude-mythos-5-2",
        "claude-mythos-5.2",
    ] {
        let p = ModelPricing::for_model(Some(model));
        assert_eq!(p.input_per_mtok, 8.0, "{model}");
        assert_eq!(p.output_per_mtok, 40.0, "{model}");
        assert_eq!(p.cache_write_per_mtok, 10.0, "{model}");
        assert_eq!(p.cache_read_per_mtok, 0.20, "{model}");
    }
    assert_eq!(ModelPricing::name(Some("claude-fable-5-2")), "Fable");
    assert_eq!(ModelPricing::name(Some("claude-mythos-5-2")), "Mythos");
    let fast = ModelPricing::for_model(Some("claude-fable-5-2-fast"));
    assert_eq!(fast.input_per_mtok, 16.0);
    assert_eq!(fast.output_per_mtok, 80.0);
    assert_eq!(fast.cache_write_per_mtok, 20.0);
    assert_eq!(fast.cache_read_per_mtok, 0.40);
    // 5.1 keeps its own card.
    assert_eq!(
        ModelPricing::for_model(Some("claude-fable-5-1")).input_per_mtok,
        10.0
    );
}

#[test]
fn fable_5_2_fast_usage_is_priced_at_fast_rates() {
    let all = TokenUsage {
        input_tokens: 2_000_000,
        output_tokens: 2_000_000,
        ..Default::default()
    };
    let fast = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        ..Default::default()
    };
    // Standard half: $8 + $40; fast half: $16 + $80.
    let cost = all.cost_with_fast_usage(Some("claude-fable-5-2"), &fast);
    assert!((cost - 144.0).abs() < 1e-9, "{cost}");
    // Fable 5.1 has no fast tier, so tagged tokens stay standard.
    let cost = all.cost_with_fast_usage(Some("claude-fable-5-1"), &fast);
    assert!((cost - 120.0).abs() < 1e-9, "{cost}");
}

#[test]
fn gpt6_x_rates_and_labels() {
    for (model, input, output, write, read, family) in [
        ("gpt-6.3-astra", 8.0, 40.0, 10.0, 0.40, "Astra"),
        ("openai/gpt-6.3-astra", 8.0, 40.0, 10.0, 0.40, "Astra"),
        ("GPT-6.3-ASTRA", 8.0, 40.0, 10.0, 0.40, "Astra"),
        ("gpt-6.3-astra-high", 8.0, 40.0, 10.0, 0.40, "Astra"),
        ("gpt-6.3-astra-healthcare", 8.0, 40.0, 10.0, 0.40, "Astra"),
        (
            "gpt-6.3-astra-healthcare-high",
            8.0,
            40.0,
            10.0,
            0.40,
            "Astra",
        ),
        ("gpt-6.2-astra", 8.0, 40.0, 10.0, 0.40, "Astra"),
        ("openai/gpt-6.2-astra", 8.0, 40.0, 10.0, 0.40, "Astra"),
        ("gpt-6.2-astra-law", 8.0, 40.0, 10.0, 0.40, "Astra"),
        ("gpt-6.2-astra-healthcare", 8.0, 40.0, 10.0, 0.40, "Astra"),
        ("gpt-6-astra-law", 10.0, 50.0, 10.0, 1.0, "Astra"),
        ("gpt-6.2-sol", 2.0, 10.0, 2.50, 0.10, "Sol"),
        ("gpt-6.1-terra", 1.0, 5.0, 1.25, 0.05, "Terra"),
        ("gpt-6-cyber", 20.0, 100.0, 25.0, 2.0, "Cyber"),
        ("gpt-6-rosalind", 10.0, 50.0, 12.50, 1.0, "Rosalind"),
    ] {
        let p = ModelPricing::for_model(Some(model));
        assert!((p.input_per_mtok - input).abs() < 1e-9, "{model}");
        assert!((p.output_per_mtok - output).abs() < 1e-9, "{model}");
        assert!((p.cache_write_per_mtok - write).abs() < 1e-9, "{model}");
        assert!((p.cache_read_per_mtok - read).abs() < 1e-9, "{model}");
        assert_eq!(ModelPricing::name(Some(model)), family, "{model}");
    }
}

#[test]
fn gemini_4_and_legacy_gemini_rates() {
    for (model, input, output, read) in [
        ("gemini-4-carbon", 4.0, 20.0, 0.20),
        ("gemini-4-argon", 4.0, 20.0, 0.20),
        ("gemini-4-neon", 3.0, 15.0, 0.15),
        ("google/gemini-4-hydrogen", 1.50, 7.50, 0.075),
        ("gemini-3.1-pro", 2.0, 12.0, 0.20),
        ("gemini-3.1-pro-preview", 2.0, 12.0, 0.20),
        ("gemini-3.1-pro-preview-customtools", 2.0, 12.0, 0.20),
        ("gemini-3.1-flash-lite", 0.25, 1.50, 0.025),
        ("gemini-3-flash-preview", 0.50, 3.0, 0.05),
        ("gemini-2.5-pro", 1.25, 10.0, 0.125),
        ("gemini-2.5-flash", 0.30, 2.50, 0.03),
        ("gemini-2.5-flash-lite", 0.10, 0.40, 0.01),
    ] {
        let p = ModelPricing::for_model(Some(model));
        assert_eq!(p.input_per_mtok, input, "{model}");
        assert_eq!(p.output_per_mtok, output, "{model}");
        assert_eq!(p.cache_write_per_mtok, input, "{model}");
        assert_eq!(p.cache_read_per_mtok, read, "{model}");
        assert_eq!(ModelPricing::name(Some(model)), "Gemini");
    }
}

#[test]
fn grok_4_x_short_context_rates() {
    for (model, input, read, output) in [
        ("grok-4.6", 2.0, 0.50, 6.0),
        ("grok-4.5", 2.0, 0.30, 6.0),
        ("xai/grok-4.3", 1.25, 0.20, 2.50),
        ("grok-4.20-0309-reasoning", 1.25, 0.20, 2.50),
        ("grok-4.20-0309-non-reasoning", 1.25, 0.20, 2.50),
        ("grok-4.20-multi-agent-0309", 1.25, 0.20, 2.50),
        ("grok-build-0.1", 1.0, 0.20, 2.0),
    ] {
        let p = ModelPricing::for_model(Some(model));
        assert_eq!(p.input_per_mtok, input, "{model}");
        assert_eq!(p.output_per_mtok, output, "{model}");
        assert_eq!(p.cache_write_per_mtok, input, "{model}");
        assert_eq!(p.cache_read_per_mtok, read, "{model}");
        assert_eq!(ModelPricing::name(Some(model)), "Grok");
    }
}

#[test]
fn unknown_suffixed_models_do_not_inherit_new_rates() {
    for model in [
        "gemini-3.8-flash-lite",
        "gemini-3.5-flash-image",
        "grok-4.7-fast",
        "grok-4.7-mini",
        "gpt-5.6-codex",
        "gpt-6-sol-mini",
        "gpt-6.1-sol-mini",
        "gpt-6-astra-mini",
        "gpt-6.2-sol-mini",
        "gpt-6.2-astra-mini",
        "gpt-6.3-astra-mini",
        "gpt-6.3-astra-law",
        "gpt-6.2-luna",
        "gemini-4-hydrogen-lite",
        "grok-4.6-fast",
        "gpt-rosalind-research-mini",
    ] {
        assert_eq!(
            ModelPricing::for_model(Some(model)).input_per_mtok,
            0.0,
            "{model} requires a verified rate"
        );
    }
}

#[test]
fn gpt_models_are_not_priced_as_sonnet() {
    let u = TokenUsage {
        output_tokens: 1_000_000,
        ..Default::default()
    };
    // Sonnet output is $15/MTok; GPT-5 is $10/MTok — they must differ.
    let gpt = u.cost_for_model(Some("gpt-5-codex"));
    let sonnet = u.cost_for_model(Some("claude-sonnet-4-6"));
    assert!(
        (gpt - 10.0).abs() < 0.0001,
        "gpt-5 output should be $10/MTok"
    );
    assert!(
        gpt < sonnet,
        "gpt-5 ({gpt}) must not be priced as sonnet ({sonnet})"
    );
}

#[test]
fn gpt_name_labels() {
    assert_eq!(ModelPricing::name(Some("gpt-5.6-sol")), "Sol");
    assert_eq!(ModelPricing::name(Some("gpt-5.6-terra")), "Terra");
    assert_eq!(ModelPricing::name(Some("gpt-5.6-luna")), "Luna");
    assert_eq!(ModelPricing::name(Some("gpt-5.5")), "GPT-5");
    assert_eq!(ModelPricing::name(Some("gpt-5-codex")), "GPT-5");
    assert_eq!(ModelPricing::name(Some("gpt-4o")), "GPT-4");
}

// --- Cross-model ordering ---

#[test]
fn cost_ordering_all_token_types() {
    let u = TokenUsage {
        input_tokens: 500_000,
        output_tokens: 500_000,
        cache_creation_tokens: 500_000,
        cache_read_tokens: 500_000,
    };
    let fable = u.cost_for_model(Some("claude-fable-5"));
    let opus = u.cost_for_model(Some("claude-opus-4-6"));
    let sonnet = u.cost_for_model(Some("claude-sonnet-4-6"));
    let haiku = u.cost_for_model(Some("claude-haiku-4-5"));
    assert!(fable > opus, "fable ({fable}) should > opus ({opus})");
    assert!(opus > sonnet, "opus ({opus}) should > sonnet ({sonnet})");
    assert!(sonnet > haiku, "sonnet ({sonnet}) should > haiku ({haiku})");
}

// --- Realistic scenario: cache-heavy Opus session ---

#[test]
fn realistic_opus_session_cost() {
    let u = TokenUsage {
        input_tokens: 5_000,
        output_tokens: 100_000,
        cache_creation_tokens: 50_000,
        cache_read_tokens: 500_000_000, // 500M cache reads
    };
    let cost = u.cost_for_model(Some("claude-opus-4-6"));
    // input:  5K * 5 / 1M = $0.025
    // output: 100K * 25 / 1M = $2.50
    // cache_w: 50K * 6.25 / 1M = $0.3125
    // cache_r: 500M * 0.50 / 1M = $250.00
    // total: $252.8375
    assert!((cost - 252.8375).abs() < 0.001, "got {cost}");
}

// --- add() ---

#[test]
fn add_all_fields() {
    let mut a = TokenUsage {
        input_tokens: 100,
        output_tokens: 200,
        cache_creation_tokens: 300,
        cache_read_tokens: 400,
    };
    let b = TokenUsage {
        input_tokens: 10,
        output_tokens: 20,
        cache_creation_tokens: 30,
        cache_read_tokens: 40,
    };
    a.add(&b);
    assert_eq!(a.input_tokens, 110);
    assert_eq!(a.output_tokens, 220);
    assert_eq!(a.cache_creation_tokens, 330);
    assert_eq!(a.cache_read_tokens, 440);
}

#[test]
fn add_preserves_cost_linearity() {
    let a = TokenUsage {
        output_tokens: 500_000,
        ..Default::default()
    };
    let b = TokenUsage {
        output_tokens: 500_000,
        ..Default::default()
    };
    let mut combined = a.clone();
    combined.add(&b);
    let separate = a.cost_for_model(None) + b.cost_for_model(None);
    assert!((combined.cost_for_model(None) - separate).abs() < 0.0001);
}

// --- total_tokens() ---

#[test]
fn total_tokens_sums_all() {
    let u = TokenUsage {
        input_tokens: 1,
        output_tokens: 2,
        cache_creation_tokens: 3,
        cache_read_tokens: 4,
    };
    assert_eq!(u.total_tokens(), 10);
}

// --- Model name detection ---

#[test]
fn model_pricing_name() {
    assert_eq!(ModelPricing::name(Some("claude-fable-5")), "Fable");
    assert_eq!(ModelPricing::name(Some("claude-mythos-5")), "Mythos");
    assert_eq!(ModelPricing::name(Some("claude-opus-5")), "Opus");
    assert_eq!(ModelPricing::name(Some("claude-opus-4-7")), "Opus");
    assert_eq!(ModelPricing::name(Some("claude-opus-4-6")), "Opus");
    assert_eq!(ModelPricing::name(Some("claude-haiku-4-5")), "Haiku");
    assert_eq!(
        ModelPricing::name(Some("claude-haiku-4-5-20251001")),
        "Haiku"
    );
    assert_eq!(ModelPricing::name(Some("claude-sonnet-5")), "Sonnet");
    assert_eq!(ModelPricing::name(Some("claude-sonnet-4-6")), "Sonnet");
    assert_eq!(ModelPricing::name(None), "Sonnet");
    assert_eq!(ModelPricing::name(Some("")), "Sonnet");
    assert_eq!(ModelPricing::name(Some("<synthetic>")), "Other");
    assert_eq!(ModelPricing::name(Some("unknown-model")), "Other");
}

#[test]
fn local_and_open_weight_models_are_not_sonnet() {
    let u = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        ..Default::default()
    };

    for (model, family) in [
        ("qwen3.6-35b-a3b-ud-mlx", "Qwen"),
        ("ollama/qwen3.6:35b", "Qwen"),
        ("ollama/gemma4:31b", "Gemma"),
        ("llama3.3:70b", "Llama"),
        ("deepseek-r1:70b", "DeepSeek"),
        ("mistral-small:24b", "Mistral"),
        ("mixtral:8x22b", "Mistral"),
        ("phi4:14b", "Phi"),
        ("glm-5.1", "GLM"),
        ("granite-code:34b", "Granite"),
        ("falcon3:10b", "Falcon"),
        ("olmo-2:13b", "OLMo"),
        ("bloom:176b", "BLOOM"),
        ("starcoder2:15b", "StarCoder"),
        ("ollama/opus-7b", "Opus"),
        ("anthropic/claude-sonnet-4-6:free", "Sonnet"),
        ("grok-4.1", "Grok"),
        ("command-r-plus", "Command R"),
        ("nemotron-3-super", "Nemotron"),
        ("kimi-k2.5-thinking", "Kimi"),
        ("ollama/kimi-k2.5-thinking", "Kimi"),
        ("ollama_chat/deepseek-r1", "DeepSeek"),
        ("mlx-community/glm-5", "GLM"),
        ("devstral-small", "Mistral"),
        ("glm-4.7", "GLM"),
        ("ernie-4.5", "ERNIE"),
        ("hunyuan-large", "Hunyuan"),
        ("internlm2.5:20b", "InternLM"),
        ("baichuan2:13b", "Baichuan"),
        ("minimax-m2.5", "MiniMax"),
        ("local/minimax-m2.5", "MiniMax"),
        ("plato/qwen3-coder", "Qwen"),
        ("hal9000/deepseek-v4-pro", "DeepSeek"),
        ("bonsai2-qwen3", "Qwen"),
        ("doubao-seed-2.0", "Seed"),
        ("yi-34b", "Yi"),
        ("nova-pro", "Nova"),
        ("titan-text", "Titan"),
        ("sonar-pro", "Sonar"),
        ("solar-10.7b", "SOLAR"),
        ("dbrx-instruct", "DBRX"),
        ("jamba-large", "Jamba"),
        ("llava-1.6", "LLaVA"),
        ("gpt-oss-120b", "GPT-OSS"),
        ("unknown-local-model", "Other"),
    ] {
        assert_eq!(ModelPricing::name(Some(model)), family, "{model}");
        assert_eq!(
            u.cost_for_model(Some(model)),
            0.0,
            "{model} should not be charged at Sonnet fallback rates"
        );
    }
}

// --- Pricing constants verification ---

#[test]
fn pricing_constants_fable() {
    let p = ModelPricing::for_model(Some("claude-fable-5"));
    assert_eq!(p.input_per_mtok, 10.0);
    assert_eq!(p.output_per_mtok, 50.0);
    assert_eq!(p.cache_write_per_mtok, 12.50);
    assert_eq!(p.cache_read_per_mtok, 1.00);
}

#[test]
fn pricing_constants_opus() {
    let p = ModelPricing::for_model(Some("claude-opus-5"));
    assert_eq!(p.input_per_mtok, 5.0);
    assert_eq!(p.output_per_mtok, 25.0);
    assert_eq!(p.cache_write_per_mtok, 6.25);
    assert_eq!(p.cache_read_per_mtok, 0.50);
}

#[test]
fn pricing_constants_sonnet() {
    let p = ModelPricing::for_model(Some("claude-sonnet-4-6"));
    assert_eq!(p.input_per_mtok, 3.0);
    assert_eq!(p.output_per_mtok, 15.0);
    assert_eq!(p.cache_write_per_mtok, 3.75);
    assert_eq!(p.cache_read_per_mtok, 0.30);
}

#[test]
fn pricing_constants_sonnet_5_permanent() {
    let p = ModelPricing::for_model(Some("claude-sonnet-5"));
    assert_eq!(p.input_per_mtok, 2.0);
    assert_eq!(p.output_per_mtok, 10.0);
    assert_eq!(p.cache_write_per_mtok, 2.50);
    assert_eq!(p.cache_read_per_mtok, 0.20);
}

#[test]
fn pricing_constants_haiku() {
    let p = ModelPricing::for_model(Some("claude-haiku-4-5"));
    assert_eq!(p.input_per_mtok, 1.0);
    assert_eq!(p.output_per_mtok, 5.0);
    assert_eq!(p.cache_write_per_mtok, 1.25);
    assert_eq!(p.cache_read_per_mtok, 0.10);
}

#[test]
fn pricing_fallback_is_sonnet() {
    let default = ModelPricing::for_model(None);
    let sonnet = ModelPricing::for_model(Some("claude-sonnet-4-6"));
    assert_eq!(default.input_per_mtok, sonnet.input_per_mtok);
    assert_eq!(default.output_per_mtok, sonnet.output_per_mtok);
    assert_eq!(default.cache_write_per_mtok, sonnet.cache_write_per_mtok);
    assert_eq!(default.cache_read_per_mtok, sonnet.cache_read_per_mtok);
}

// --- Opus:Sonnet ratio verification ---

#[test]
fn opus_is_5x_sonnet_input() {
    let p_opus = ModelPricing::for_model(Some("opus"));
    let p_sonnet = ModelPricing::for_model(Some("sonnet"));
    assert!((p_opus.input_per_mtok / p_sonnet.input_per_mtok - 5.0).abs() < 0.001);
}

#[test]
fn opus_is_5x_sonnet_output() {
    let p_opus = ModelPricing::for_model(Some("opus"));
    let p_sonnet = ModelPricing::for_model(Some("sonnet"));
    assert!((p_opus.output_per_mtok / p_sonnet.output_per_mtok - 5.0).abs() < 0.001);
}

#[test]
fn opus_is_5x_sonnet_cache_read() {
    let p_opus = ModelPricing::for_model(Some("opus"));
    let p_sonnet = ModelPricing::for_model(Some("sonnet"));
    assert!((p_opus.cache_read_per_mtok / p_sonnet.cache_read_per_mtok - 5.0).abs() < 0.001);
}

// --- Historical / legacy tiers ---

fn input_1m(model: &str) -> f64 {
    TokenUsage {
        input_tokens: 1_000_000,
        ..Default::default()
    }
    .cost_for_model(Some(model))
}

fn output_1m(model: &str) -> f64 {
    TokenUsage {
        output_tokens: 1_000_000,
        ..Default::default()
    }
    .cost_for_model(Some(model))
}

#[test]
fn legacy_opus_3_is_full_price() {
    // Claude 3 / Opus 4 / 4.1 predate the 4.5+ price cut.
    let p = ModelPricing::for_model(Some("claude-3-opus-20240229"));
    assert_eq!(p.input_per_mtok, 15.0);
    assert_eq!(p.output_per_mtok, 75.0);
    assert_eq!(p.cache_write_per_mtok, 18.75);
    assert_eq!(p.cache_read_per_mtok, 1.50);
    assert_eq!(
        ModelPricing::for_model(Some("claude-opus-4-1")).input_per_mtok,
        15.0
    );
}

#[test]
fn claude_3_haiku_is_cheapest_tier() {
    let p = ModelPricing::for_model(Some("claude-3-haiku-20240307"));
    assert_eq!(p.input_per_mtok, 0.25);
    assert_eq!(p.output_per_mtok, 1.25);
    assert_eq!(p.cache_write_per_mtok, 0.3125);
    assert_eq!(p.cache_read_per_mtok, 0.025);
    assert!((input_1m("claude-3-haiku-20240307") - 0.25).abs() < 0.0001);
}

#[test]
fn claude_3_5_haiku_stays_legacy_not_claude_3() {
    // `claude-3-5-haiku-*` must NOT match the Claude 3 Haiku tier.
    let p = ModelPricing::for_model(Some("claude-3-5-haiku-20241022"));
    assert_eq!(
        p.input_per_mtok, 0.80,
        "3.5 Haiku keeps the $0.80 legacy rate"
    );
    assert_eq!(p.output_per_mtok, 4.0);
}

#[test]
fn gpt4_turbo_pricing() {
    for id in [
        "gpt-4-turbo",
        "gpt-4-turbo-2024-04-09",
        "gpt-4-1106-preview",
    ] {
        assert!((input_1m(id) - 10.0).abs() < 0.0001, "{id} input");
        assert!((output_1m(id) - 30.0).abs() < 0.0001, "{id} output");
    }
}

#[test]
fn gpt4_32k_pricing() {
    assert!((input_1m("gpt-4-32k") - 60.0).abs() < 0.0001);
    assert!((output_1m("gpt-4-32k") - 120.0).abs() < 0.0001);
}

#[test]
fn gpt4_classic_8k_pricing() {
    for id in ["gpt-4", "gpt-4-0613", "gpt-4-0314"] {
        assert!((input_1m(id) - 30.0).abs() < 0.0001, "{id} input");
        assert!((output_1m(id) - 60.0).abs() < 0.0001, "{id} output");
    }
}

#[test]
fn gpt4_family_disambiguation_unaffected() {
    // The new classic-GPT-4 tier must not steal gpt-4o / gpt-4.1 ids.
    assert!((input_1m("gpt-4o") - 2.50).abs() < 0.0001, "gpt-4o base");
    assert!(
        (input_1m("gpt-4o-mini") - 0.15).abs() < 0.0001,
        "gpt-4o-mini"
    );
    assert!((input_1m("gpt-4.1") - 2.0).abs() < 0.0001, "gpt-4.1");
    assert!(
        (input_1m("gpt-4.1-mini") - 0.40).abs() < 0.0001,
        "gpt-4.1-mini"
    );
}

#[test]
fn gpt4_5_preview_is_premium_not_classic() {
    // `gpt-4.5-preview` must NOT fall into the classic GPT-4 8k tier ($30/$60);
    // it has its own premium rate ($75/$150).
    assert!(
        (input_1m("gpt-4.5-preview") - 75.0).abs() < 0.0001,
        "gpt-4.5 input"
    );
    assert!(
        (output_1m("gpt-4.5-preview") - 150.0).abs() < 0.0001,
        "gpt-4.5 output"
    );
    assert!(
        !is_gpt4_classic("gpt-4.5-preview"),
        "4.5 excluded from classic"
    );
}

#[test]
fn effort_suffix_fallback_prices_antigravity_and_codex_models() {
    assert!((input_1m("gemini-4-neon-high") - 3.0).abs() < 0.0001);
    assert!((output_1m("gemini-4-neon-high") - 15.0).abs() < 0.0001);
    assert!((input_1m("gemini-4-hydrogen-tiered-high") - 1.50).abs() < 0.0001);
    assert!((input_1m("gemini-4-neon-thinking-high") - 3.0).abs() < 0.0001);
    assert!((input_1m("gemini-4-carbon-low") - 4.0).abs() < 0.0001);
    assert!((input_1m("claude-sonnet-5-5-high") - 2.0).abs() < 0.0001);
    assert!((input_1m("gpt-6-sol-xhigh") - 2.0).abs() < 0.0001);
    assert_eq!(ModelPricing::name(Some(" gpt-6-sol-xhigh ")), "Sol");
    assert_eq!(ModelPricing::name(Some("gpt-6-sol:thinking")), "Sol");
    // Must not break legitimate model names ending in `-medium`.
    assert!((input_1m("devstral-medium") - 0.30).abs() < 0.0001);
    // Free / local namespaces must still price at $0.
    assert_eq!(input_1m("ollama/gemini-4-neon-high"), 0.0);
    assert_eq!(input_1m("gemini-4-neon-high:free"), 0.0);
}

#[test]
fn opencode_cloud_namespaces_price_open_weight_models() {
    assert!(input_1m("zai/glm-5") > 0.0, "zai/glm-5 must be priced");
    assert!(
        input_1m("zai-coding-plan/glm-5") > 0.0,
        "zai-coding-plan/glm-5 must be priced"
    );
    assert!(
        input_1m("zhipuai/glm-5") > 0.0,
        "zhipuai/glm-5 must be priced"
    );
    assert!(
        input_1m("moonshotai-cn/kimi-k2.5") > 0.0,
        "moonshotai-cn/kimi-k2.5 must be priced"
    );
    assert!(
        input_1m("togetherai/qwen/qwen3-coder") > 0.0,
        "togetherai/qwen/qwen3-coder must be priced"
    );
    assert!(
        input_1m("fireworks-ai/qwen/qwen3-coder") > 0.0,
        "fireworks-ai/qwen/qwen3-coder must be priced"
    );
    // Bare self-hosted weights still stay $0.
    assert_eq!(input_1m("glm-5"), 0.0);
    assert_eq!(input_1m("kimi-k2.5"), 0.0);
}
