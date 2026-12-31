use super::*;

// --- Zero / default ---

#[test]
fn cost_zero_usage() {
    let u = TokenUsage::default();
    assert_eq!(u.cost_for_model(None), 0.0);
    assert_eq!(u.cost_for_model(Some("claude-opus-4-6")), 0.0);
    assert_eq!(u.cost_for_model(Some("claude-haiku-4-5")), 0.0);
    assert_eq!(u.total_tokens(), 0);
}

// --- Sonnet pricing (default fallback / standard card) ---

#[test]
fn sonnet_input_1m() {
    let u = TokenUsage {
        input_tokens: 1_000_000,
        ..Default::default()
    };
    // $3/MTok
    assert!((u.cost_for_model(None) - 3.0).abs() < 0.0001);
}

#[test]
fn sonnet_output_1m() {
    let u = TokenUsage {
        output_tokens: 1_000_000,
        ..Default::default()
    };
    // $15/MTok
    assert!((u.cost_for_model(None) - 15.0).abs() < 0.0001);
}

#[test]
fn sonnet_cache_write_1m() {
    let u = TokenUsage {
        cache_creation_tokens: 1_000_000,
        ..Default::default()
    };
    // $3.75/MTok
    assert!((u.cost_for_model(None) - 3.75).abs() < 0.0001);
}

#[test]
fn sonnet_cache_read_1m() {
    let u = TokenUsage {
        cache_read_tokens: 1_000_000,
        ..Default::default()
    };
    // $0.30/MTok
    assert!((u.cost_for_model(None) - 0.30).abs() < 0.0001);
}

#[test]
fn sonnet_all_token_types() {
    let u = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        cache_creation_tokens: 1_000_000,
        cache_read_tokens: 1_000_000,
    };
    // $3 + $15 + $3.75 + $0.30 = $22.05
    assert!((u.cost_for_model(Some("claude-sonnet-4-6")) - 22.05).abs() < 0.0001);
}

#[test]
fn sonnet_5_permanent_pricing_all_token_types() {
    let u = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        cache_creation_tokens: 1_000_000,
        cache_read_tokens: 1_000_000,
    };
    // Anthropic made the original launch card permanent:
    // $2 + $10 + $2.50 + $0.20 = $14.70
    assert!((u.cost_for_model(Some("claude-sonnet-5")) - 14.70).abs() < 0.0001);
}

// --- Opus pricing ---

#[test]
fn opus_input_1m() {
    let u = TokenUsage {
        input_tokens: 1_000_000,
        ..Default::default()
    };
    // $5/MTok
    assert!((u.cost_for_model(Some("claude-opus-4-6")) - 5.0).abs() < 0.0001);
}

#[test]
fn opus_output_1m() {
    let u = TokenUsage {
        output_tokens: 1_000_000,
        ..Default::default()
    };
    // $25/MTok
    assert!((u.cost_for_model(Some("claude-opus-4-6")) - 25.0).abs() < 0.0001);
}

#[test]
fn opus_cache_write_1m() {
    let u = TokenUsage {
        cache_creation_tokens: 1_000_000,
        ..Default::default()
    };
    // $6.25/MTok
    assert!((u.cost_for_model(Some("claude-opus-4-6")) - 6.25).abs() < 0.0001);
}

#[test]
fn opus_cache_read_1m() {
    let u = TokenUsage {
        cache_read_tokens: 1_000_000,
        ..Default::default()
    };
    // $0.50/MTok
    assert!((u.cost_for_model(Some("claude-opus-4-6")) - 0.50).abs() < 0.0001);
}

#[test]
fn opus_all_token_types() {
    let u = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        cache_creation_tokens: 1_000_000,
        cache_read_tokens: 1_000_000,
    };
    // $5 + $25 + $6.25 + $0.50 = $36.75
    assert!((u.cost_for_model(Some("claude-opus-4-7")) - 36.75).abs() < 0.0001);
    assert!((u.cost_for_model(Some("claude-opus-5")) - 36.75).abs() < 0.0001);
}

// --- Haiku pricing ---

#[test]
fn haiku_input_1m() {
    let u = TokenUsage {
        input_tokens: 1_000_000,
        ..Default::default()
    };
    // $1/MTok
    assert!((u.cost_for_model(Some("claude-haiku-4-5-20251001")) - 1.0).abs() < 0.0001);
}

#[test]
fn haiku_output_1m() {
    let u = TokenUsage {
        output_tokens: 1_000_000,
        ..Default::default()
    };
    // $5/MTok
    assert!((u.cost_for_model(Some("claude-haiku-4-5-20251001")) - 5.0).abs() < 0.0001);
}

#[test]
fn haiku_cache_write_1m() {
    let u = TokenUsage {
        cache_creation_tokens: 1_000_000,
        ..Default::default()
    };
    // $1.25/MTok
    assert!((u.cost_for_model(Some("claude-haiku-4-5")) - 1.25).abs() < 0.0001);
}

#[test]
fn haiku_cache_read_1m() {
    let u = TokenUsage {
        cache_read_tokens: 1_000_000,
        ..Default::default()
    };
    // $0.10/MTok
    assert!((u.cost_for_model(Some("claude-haiku-4-5")) - 0.10).abs() < 0.0001);
}

#[test]
fn haiku_all_token_types() {
    let u = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        cache_creation_tokens: 1_000_000,
        cache_read_tokens: 1_000_000,
    };
    // $1.00 + $5.00 + $1.25 + $0.10 = $7.35
    assert!((u.cost_for_model(Some("claude-haiku-4-5")) - 7.35).abs() < 0.0001);
}

// --- Fable pricing (frontier tier) ---

#[test]
fn fable_all_token_types() {
    let u = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        cache_creation_tokens: 1_000_000,
        cache_read_tokens: 1_000_000,
    };
    // $10 + $50 + $12.50 + $1.00 = $73.50
    assert!((u.cost_for_model(Some("claude-fable-5")) - 73.50).abs() < 0.0001);
}

#[test]
fn mythos_priced_as_fable_tier() {
    let u = TokenUsage {
        input_tokens: 1_000_000,
        ..Default::default()
    };
    // Claude Mythos 5 / Mythos Preview share Fable's $10/MTok input rate.
    assert!((u.cost_for_model(Some("claude-mythos-5")) - 10.0).abs() < 0.0001);
    assert!((u.cost_for_model(Some("claude-mythos-preview")) - 10.0).abs() < 0.0001);
}

#[test]
fn fable_and_mythos_5_1_have_lower_cache_reads() {
    for model in [
        "claude-fable-5-1",
        "claude-fable-5.1",
        "anthropic/claude-mythos-5-1",
    ] {
        let p = ModelPricing::for_model(Some(model));
        assert_eq!(p.input_per_mtok, 10.0);
        assert_eq!(p.output_per_mtok, 50.0);
        assert_eq!(p.cache_write_per_mtok, 12.5);
        assert_eq!(p.cache_read_per_mtok, 0.25);
    }
    assert_eq!(
        ModelPricing::for_model(Some("claude-fable-5")).cache_read_per_mtok,
        1.0
    );
}

#[test]
fn fable_is_not_free_or_sonnet() {
    let u = TokenUsage {
        output_tokens: 1_000_000,
        ..Default::default()
    };
    let fable = u.cost_for_model(Some("claude-fable-5"));
    assert!((fable - 50.0).abs() < 0.0001, "fable output is $50/MTok");
    assert!(
        fable > u.cost_for_model(Some("claude-sonnet-4-6")),
        "fable must not fall through to the Sonnet or free tier"
    );
}

// --- Opus fast mode (premium rates) ---

#[test]
fn opus_fast_mode_is_premium() {
    let u = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        ..Default::default()
    };
    // Supported Opus 5 / 4.8 fast: $10 + $50 = $60.
    assert!((u.cost_for_model(Some("claude-opus-5-fast")) - 60.0).abs() < 0.0001);
    assert!((u.cost_for_model(Some("claude-opus-4-8-fast")) - 60.0).abs() < 0.0001);
    // Standard Opus ids must stay on the $5/$25 card.
    assert!((u.cost_for_model(Some("claude-opus-5")) - 30.0).abs() < 0.0001);
    assert!((u.cost_for_model(Some("claude-opus-4-8")) - 30.0).abs() < 0.0001);
    // Fast ids still display as the Opus family.
    assert_eq!(ModelPricing::name(Some("claude-opus-5-fast")), "Opus");
}

#[test]
fn opus_fast_cache_rates_stack_on_fast_input() {
    for model in ["claude-opus-5-fast", "claude-opus-4-8-fast"] {
        let p = ModelPricing::for_model(Some(model));
        assert_eq!(p.cache_write_per_mtok, 12.50);
        assert_eq!(p.cache_read_per_mtok, 1.00);
    }
}

#[test]
fn opus_5_5_standard_and_fast_rates() {
    for model in ["claude-opus-5-5", "claude-opus-5.5"] {
        let p = ModelPricing::for_model(Some(model));
        assert_eq!(p.input_per_mtok, 4.0);
        assert_eq!(p.output_per_mtok, 20.0);
        assert_eq!(p.cache_write_per_mtok, 5.0);
        assert_eq!(p.cache_read_per_mtok, 0.20);
        assert_eq!(ModelPricing::name(Some(model)), "Opus");
    }
    let fast = ModelPricing::for_model(Some("claude-opus-5-5-fast"));
    assert_eq!(fast.input_per_mtok, 8.0);
    assert_eq!(fast.output_per_mtok, 40.0);
    assert_eq!(fast.cache_write_per_mtok, 10.0);
    assert_eq!(fast.cache_read_per_mtok, 0.40);
}

#[test]
fn opus_5_6_standard_and_fast_rates() {
    for model in [
        "claude-opus-5-6",
        "claude-opus-5.6",
        "anthropic/claude-opus-5-6",
        "global.anthropic.claude-opus-5-6",
        "claude-opus-5-6-high",
    ] {
        let p = ModelPricing::for_model(Some(model));
        assert_eq!(p.input_per_mtok, 4.0, "{model}");
        assert_eq!(p.output_per_mtok, 20.0, "{model}");
        assert_eq!(p.cache_write_per_mtok, 5.0, "{model}");
        assert_eq!(p.cache_read_per_mtok, 0.20, "{model}");
        assert_eq!(ModelPricing::name(Some(model)), "Opus", "{model}");
    }
    for model in [
        "claude-opus-5-6-fast",
        "claude-opus-5.6-fast",
        "anthropic/claude-opus-5-6-fast",
    ] {
        let fast = ModelPricing::for_model(Some(model));
        assert_eq!(fast.input_per_mtok, 8.0, "{model}");
        assert_eq!(fast.output_per_mtok, 40.0, "{model}");
        assert_eq!(fast.cache_write_per_mtok, 10.0, "{model}");
        assert_eq!(fast.cache_read_per_mtok, 0.40, "{model}");
        assert_eq!(ModelPricing::name(Some(model)), "Opus", "{model}");
    }
    // Mixed standard + fast usage via usage.speed="fast".
    let all = TokenUsage {
        input_tokens: 2_000_000,
        output_tokens: 2_000_000,
        cache_creation_tokens: 2_000_000,
        cache_read_tokens: 2_000_000,
    };
    let fast = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        cache_creation_tokens: 1_000_000,
        cache_read_tokens: 1_000_000,
    };
    // Standard half: $4 + $20 + $5 + $0.20 = $29.20;
    // Fast half: $8 + $40 + $10 + $0.40 = $58.40; total = $87.60.
    let cost = all.cost_with_fast_usage(Some("claude-opus-5-6"), &fast);
    assert!((cost - 87.60).abs() < 1e-9, "{cost}");
}

#[test]
fn sonnet_5_6_rates_and_no_fast_surcharge() {
    for model in [
        "claude-sonnet-5-6",
        "claude-sonnet-5.6",
        "anthropic/claude-sonnet-5-6",
        "claude-sonnet-5-6-high",
    ] {
        let p = ModelPricing::for_model(Some(model));
        assert_eq!(p.input_per_mtok, 2.0, "{model}");
        assert_eq!(p.output_per_mtok, 10.0, "{model}");
        assert_eq!(p.cache_write_per_mtok, 2.50, "{model}");
        assert_eq!(p.cache_read_per_mtok, 0.10, "{model}");
        assert_eq!(ModelPricing::name(Some(model)), "Sonnet", "{model}");
    }
    // Sonnet 5 keeps its $0.20/MTok cache-read tier.
    assert_eq!(
        ModelPricing::for_model(Some("claude-sonnet-5")).cache_read_per_mtok,
        0.20
    );
    // Sonnet 5.6 has no fast-mode surcharge; tagged tokens stay standard.
    let usage = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        cache_creation_tokens: 1_000_000,
        cache_read_tokens: 1_000_000,
    };
    let cost = usage.cost_with_fast_usage(Some("claude-sonnet-5-6"), &usage);
    assert!((cost - 14.60).abs() < 1e-9, "{cost}");
}

#[test]
fn current_claude_55_short_context_rates() {
    for (family, input, output, write, read) in [
        ("sonnet", 2.0, 10.0, 2.50, 0.10),
        ("haiku", 0.10, 0.50, 0.125, 0.01),
    ] {
        for model in [
            format!("claude-{family}-5-5"),
            format!("anthropic/claude-{family}-5.5"),
        ] {
            let p = ModelPricing::for_model(Some(&model));
            assert_eq!(p.input_per_mtok, input);
            assert_eq!(p.output_per_mtok, output);
            assert_eq!(p.cache_write_per_mtok, write);
            assert_eq!(p.cache_read_per_mtok, read);
        }
    }
}

#[test]
fn current_openai_rates_and_namespace_labels() {
    for (model, input, output, write, read, label) in [
        ("gpt-6.1-sol", 2.0, 10.0, 2.50, 0.10, "Sol"),
        ("gpt-daybreak-blue-latest", 4.0, 20.0, 5.0, 0.40, "Sol"),
        ("gpt-rosalind-research", 5.0, 25.0, 5.0, 0.50, "Rosalind"),
        ("gpt-rosalind-discovery", 5.0, 25.0, 5.0, 0.50, "Rosalind"),
    ] {
        for id in [
            model.to_string(),
            format!("openai/{model}"),
            model.to_uppercase(),
        ] {
            let p = ModelPricing::for_model(Some(&id));
            assert_eq!(p.input_per_mtok, input);
            assert_eq!(p.output_per_mtok, output);
            assert_eq!(p.cache_write_per_mtok, write);
            assert_eq!(p.cache_read_per_mtok, read);
            assert_eq!(ModelPricing::name(Some(&id)), label);
        }
    }
}
