use super::matchers::*;
use super::{ModelPricing, lookup_pricing_override};

impl ModelPricing {
    /// Per-million-token pricing for a model id.
    ///
    /// Missing/empty model ids preserve the historical Claude Sonnet fallback
    /// for old Claude transcripts that did not record a model. Non-empty model
    /// ids are only priced when we recognize a priced family. Unknown, local,
    /// and open-weight models are treated as free unless the provider supplied
    /// an embedded cost (see `ModelSessionStats::embedded_cost`). This avoids
    /// fabricating Sonnet charges for Ollama/MLX/vLLM/OpenRouter-style models.
    pub fn for_model(model: Option<&str>) -> Self {
        let raw = model.unwrap_or("").trim().to_ascii_lowercase();
        if !raw.is_empty()
            && let Some(overridden) = lookup_pricing_override(&raw)
        {
            return overridden;
        }
        if raw.is_empty() {
            return sonnet_pricing();
        }
        // Explicitly free OpenRouter variants or local/self-hosted model namespaces.
        if raw.ends_with(":free")
            || raw.starts_with("ollama/")
            || raw.starts_with("local/")
            || raw.starts_with("lmstudio/")
            || raw.starts_with("vllm/")
            || raw.starts_with("mlx/")
        {
            return free_pricing();
        }
        // Strip OpenRouter routing suffixes (`:nitro`, `:floor`, `:online`, `:exacto`).
        let m = raw
            .rsplit_once(':')
            .and_then(|(base, tag)| {
                matches!(tag, "nitro" | "floor" | "online" | "exacto" | "thinking").then_some(base)
            })
            .unwrap_or(&raw)
            .to_string();
        let pricing = Self::for_normalized_model(&m);
        if pricing.input_per_mtok > 0.0 || pricing.output_per_mtok > 0.0 {
            return pricing;
        }
        // Fallback: peel trailing reasoning/effort/tier suffixes iteratively
        // (e.g. `gemini-4-hydrogen-tiered-high`, `gemini-4-neon-thinking-high`, `gpt-6-sol-xhigh`).
        let mut cur = m.as_str();
        for _ in 0..3 {
            let Some(stripped) = strip_effort_suffix(cur) else {
                break;
            };
            let p = Self::for_normalized_model(stripped);
            if p.input_per_mtok > 0.0 || p.output_per_mtok > 0.0 {
                return p;
            }
            cur = stripped;
        }
        pricing
    }

    fn for_normalized_model(m: &str) -> Self {
        if is_claude_fable_5_2(m) && m.contains("fast") {
            // Fable/Mythos 5.2 fast mode: $16/$80, with the 1.25x write and
            // 0.025x read multipliers stacking on the fast input rate.
            Self {
                input_per_mtok: 16.0,
                output_per_mtok: 80.0,
                cache_write_per_mtok: 20.0,
                cache_read_per_mtok: 0.40,
            }
        } else if is_claude_fable_5_2(m) {
            // Verified 2026-11-18: Fable/Mythos 5.2 cut the 5.1 card by 20%.
            Self {
                input_per_mtok: 8.0,
                output_per_mtok: 40.0,
                cache_write_per_mtok: 10.0,
                cache_read_per_mtok: 0.20,
            }
        } else if is_claude_fable_5_1(m) {
            // Fable/Mythos 5.1 keep the $10/$50 base rate, but cache reads
            // are $0.25/MTok instead of the older generation's $1/MTok.
            Self {
                input_per_mtok: 10.0,
                output_per_mtok: 50.0,
                cache_write_per_mtok: 12.50,
                cache_read_per_mtok: 0.25,
            }
        } else if is_claude_fable_tier(m) {
            Self {
                input_per_mtok: 10.0,
                output_per_mtok: 50.0,
                cache_write_per_mtok: 12.50,
                cache_read_per_mtok: 1.00,
            }
        } else if is_claude_opus_5_5_or_5_6(m) && m.contains("fast") {
            // Verified 2026-12-21: Opus 5.6 keeps Opus 5.5's fast-mode card
            // ($8/$40, with 1.25x write and 0.05x read multipliers stacking
            // on the fast input rate).
            Self {
                input_per_mtok: 8.0,
                output_per_mtok: 40.0,
                cache_write_per_mtok: 10.0,
                cache_read_per_mtok: 0.40,
            }
        } else if is_claude_opus_5_5_or_5_6(m) {
            // Verified 2026-12-21: Opus 5.6 keeps Opus 5.5's flat $4/$20 card
            // ($5.00 5m cache write, $0.20 cache read).
            Self {
                input_per_mtok: 4.0,
                output_per_mtok: 20.0,
                cache_write_per_mtok: 5.0,
                cache_read_per_mtok: 0.20,
            }
        } else if is_claude_opus_fast(m) {
            // Fast mode (research preview) carries premium rates over standard
            // Opus 5 / 4.8: $10/$50. The cache multipliers (1.25x write /
            // 0.1x read) stack on the fast input rate.
            Self {
                input_per_mtok: 10.0,
                output_per_mtok: 50.0,
                cache_write_per_mtok: 12.50,
                cache_read_per_mtok: 1.00,
            }
        } else if is_claude_opus_latest(m) {
            Self {
                input_per_mtok: 5.0,
                output_per_mtok: 25.0,
                cache_write_per_mtok: 6.25,
                cache_read_per_mtok: 0.50,
            }
        } else if m.contains("opus") {
            Self {
                input_per_mtok: 15.0,
                output_per_mtok: 75.0,
                cache_write_per_mtok: 18.75,
                cache_read_per_mtok: 1.50,
            }
        } else if is_claude_5_5(m, "haiku") {
            // Standard <=100K prompt card. This method also prices aggregated
            // session usage, so a request threshold must not be applied here.
            Self {
                input_per_mtok: 0.10,
                output_per_mtok: 0.50,
                cache_write_per_mtok: 0.125,
                cache_read_per_mtok: 0.01,
            }
        } else if is_claude_haiku_latest(m) {
            Self {
                input_per_mtok: 1.0,
                output_per_mtok: 5.0,
                cache_write_per_mtok: 1.25,
                cache_read_per_mtok: 0.10,
            }
        } else if is_claude_haiku_3(m) {
            // Claude 3 Haiku — the cheapest legacy Haiku tier ($0.25/$1.25).
            Self {
                input_per_mtok: 0.25,
                output_per_mtok: 1.25,
                cache_write_per_mtok: 0.3125,
                cache_read_per_mtok: 0.025,
            }
        } else if m.contains("haiku") {
            // Claude 3.5 Haiku (revised Dec 2024) and any other legacy Haiku.
            Self {
                input_per_mtok: 0.80,
                output_per_mtok: 4.0,
                cache_write_per_mtok: 1.00,
                cache_read_per_mtok: 0.08,
            }
        } else if is_claude_sonnet_5_5_or_5_6(m) {
            // Verified 2026-12-21: Sonnet 5.6 keeps Sonnet 5.5's flat $2/$10
            // card ($2.50 5m cache write, $0.10 cache read).
            Self {
                input_per_mtok: 2.0,
                output_per_mtok: 10.0,
                cache_write_per_mtok: 2.50,
                cache_read_per_mtok: 0.10,
            }
        } else if is_claude_sonnet_5(m) {
            // Anthropic made the launch $2/$10 rate permanent in September 2026.
            Self {
                input_per_mtok: 2.0,
                output_per_mtok: 10.0,
                cache_write_per_mtok: 2.50,
                cache_read_per_mtok: 0.20,
            }
        } else if m.contains("sonnet") {
            sonnet_pricing()
        } else if matches_model_id(m, "gpt-6.3-astra")
            || matches_model_id(m, "gpt-6.3-astra-healthcare")
            || matches_model_id(m, "gpt-6.2-astra")
            || matches_model_id(m, "gpt-6.2-astra-law")
            || matches_model_id(m, "gpt-6.2-astra-healthcare")
        {
            // Verified 2026-12-12 (GPT-6.3 Astra, GPT-6.2/6.3 Astra Healthcare)
            // and 2026-11-18 (GPT-6.2 Astra / Law) against the official pricing
            // table. Like GPT-6.1 Sol, GPT-6.2/6.3 cache reads are 5% of input.
            // The Law and Healthcare variants' rates are promotional at least
            // through 2026-12-31.
            openai_6x_pricing(8.0, 40.0)
        } else if matches_model_id(m, "gpt-6.2-sol") {
            openai_6x_pricing(2.0, 10.0)
        } else if matches_model_id(m, "gpt-6.1-terra") {
            openai_6x_pricing(1.0, 5.0)
        } else if matches_model_id(m, "gpt-6-cyber") {
            openai_56_pricing(20.0, 100.0)
        } else if matches_model_id(m, "gpt-6-rosalind") {
            // Promotional at least through 2026-12-31.
            openai_56_pricing(10.0, 50.0)
        } else if matches_model_id(m, "gpt-6-astra-law") {
            // No separate cache-write fee is published; estimate any recorded
            // cache creation at the ordinary input rate.
            openai_pricing(10.0, 1.0, 50.0)
        } else if matches_model_id(m, "gpt-6-astra") {
            // Standard short-context rates, verified 2026-09-10:
            // https://developers.openai.com/api/docs/models/gpt-6-astra
            openai_56_pricing(10.0, 50.0)
        } else if matches_model_id(m, "gpt-6.1-sol") {
            // Verified 2026-10-21 against the official GPT-6.1 Sol model card:
            // cache reads are 5% of input, versus 10% for GPT-6 Sol.
            openai_6x_pricing(2.0, 10.0)
        } else if matches_model_id(m, "gpt-6-sol") {
            openai_56_pricing(2.0, 10.0)
        } else if matches_model_id(m, "gpt-6-luna") {
            openai_56_pricing(0.10, 0.50)
        } else if matches_model_id(m, "gpt-5.6-cyber") {
            openai_56_pricing(12.50, 75.0)
        } else if matches_model_id(m, "gpt-5.6-sol")
            || matches_model_id(m, "gpt-5.6")
            || matches_model_id(m, "gpt-daybreak-blue-latest")
        {
            // GPT-5.6+ bills cache writes at 1.25x uncached input and cache
            // reads at 0.1x, unlike earlier OpenAI models in this table.
            openai_56_pricing(4.0, 20.0)
        } else if matches_model_id(m, "gpt-5.6-terra") {
            openai_56_pricing(2.0, 12.0)
        } else if matches_model_id(m, "gpt-5.6-luna") {
            openai_56_pricing(0.20, 1.20)
        } else if matches_model_id(m, "gpt-rosalind-research")
            || matches_model_id(m, "gpt-rosalind-discovery")
        {
            // Rosalind has no separate cache-write fee; estimate any recorded
            // cache creation at the ordinary input rate.
            openai_pricing(5.0, 0.50, 25.0)
        } else if m.contains("gpt-5.6") {
            free_pricing()
        } else if matches_model_id(m, "gpt-5.5-cyber") {
            openai_pricing(12.50, 1.25, 75.0)
        } else if has_any(m, &["gpt-5.5-pro"]) {
            openai_pricing(30.0, 30.0, 180.0)
        } else if has_any(m, &["gpt-5.5"]) {
            openai_pricing(5.0, 0.50, 30.0)
        } else if has_any(m, &["gpt-5.4-pro"]) {
            openai_pricing(30.0, 30.0, 180.0)
        } else if has_any(m, &["gpt-5.4-mini"]) {
            openai_pricing(0.75, 0.075, 4.50)
        } else if has_any(m, &["gpt-5.4-nano"]) {
            openai_pricing(0.20, 0.02, 1.25)
        } else if has_any(m, &["gpt-5.4"]) {
            openai_pricing(2.50, 0.25, 15.0)
        } else if has_any(m, &["gpt-5.2-pro"]) {
            openai_pricing(21.0, 21.0, 168.0)
        } else if has_any(m, &["gpt-5.3-codex", "gpt-5.2-codex", "gpt-5.2"]) {
            openai_pricing(1.75, 0.175, 14.0)
        } else if has_any(m, &["gpt-5-pro"]) {
            openai_pricing(15.0, 15.0, 120.0)
        } else if has_any(m, &["gpt-5.1-codex-mini", "gpt-5-codex-mini", "gpt-5-mini"]) {
            openai_pricing(0.25, 0.025, 2.0)
        } else if has_any(m, &["gpt-5-nano"]) {
            openai_pricing(0.05, 0.005, 0.40)
        } else if is_gpt5(m) {
            Self {
                input_per_mtok: 1.25,
                output_per_mtok: 10.0,
                cache_write_per_mtok: 1.25,
                cache_read_per_mtok: 0.125,
            }
        } else if has_any(m, &["gpt-4.1-mini"]) {
            openai_pricing(0.40, 0.10, 1.60)
        } else if has_any(m, &["gpt-4.1-nano"]) {
            openai_pricing(0.10, 0.025, 0.40)
        } else if has_any(m, &["gpt-4.1"]) {
            openai_pricing(2.0, 0.50, 8.0)
        } else if has_any(m, &["gpt-4.5"]) {
            // GPT-4.5 preview ("Orion") — premium research-preview pricing.
            openai_pricing(75.0, 37.50, 150.0)
        } else if has_any(m, &["gpt-4o-mini"]) {
            openai_pricing(0.15, 0.075, 0.60)
        } else if has_any(m, &["gpt-4o-2024-05-13"]) {
            openai_pricing(5.0, 5.0, 15.0)
        } else if has_any(m, &["gpt-4-turbo", "gpt-4-1106", "gpt-4-0125"]) {
            // GPT-4 Turbo — predates prompt caching, so cache rates = input.
            openai_pricing(10.0, 10.0, 30.0)
        } else if has_any(m, &["gpt-4-32k"]) {
            openai_pricing(60.0, 60.0, 120.0)
        } else if is_gpt4_classic(m) {
            // Original GPT-4 (8k) — far pricier than GPT-4o / GPT-4.1.
            openai_pricing(30.0, 30.0, 60.0)
        } else if is_gpt4(m) {
            // GPT-4o (base) and anything else in the gpt-4 family.
            openai_pricing(2.50, 1.25, 10.0)
        } else if matches_model_or_snapshot(m, "o1-pro") {
            openai_pricing(150.0, 150.0, 600.0)
        } else if matches_model_or_snapshot(m, "o1-mini") {
            openai_pricing(1.10, 0.55, 4.40)
        } else if matches_model_or_snapshot(m, "o1-preview") || matches_model_or_snapshot(m, "o1") {
            openai_pricing(15.0, 7.50, 60.0)
        } else if matches_model_or_snapshot(m, "o3-pro") {
            openai_pricing(20.0, 20.0, 80.0)
        } else if matches_model_or_snapshot(m, "o3-mini") {
            openai_pricing(1.10, 0.55, 4.40)
        } else if matches_model_or_snapshot(m, "o3") {
            openai_pricing(2.0, 0.50, 8.0)
        } else if matches_model_or_snapshot(m, "o4-mini") {
            openai_pricing(1.10, 0.275, 4.40)
        } else if matches_model_or_snapshot(m, "codex-mini-latest") {
            openai_pricing(1.50, 0.375, 6.0)
        } else if matches_model_or_snapshot(m, "gpt-3.5-turbo")
            || matches_model_id(m, "gpt-3.5-turbo-0125")
        {
            openai_pricing(0.50, 0.50, 1.50)
        } else if ["gemini-3.8-flash", "gemini-3.7-flash", "gemini-3.6-flash"]
            .iter()
            .any(|id| matches_model_or_snapshot(m, id))
        {
            // Google paid-tier Standard promotional text-token rates through
            // 2026-12-31. Cache creation is estimated at input price because
            // transcript usage lacks Google's cache storage duration.
            openai_pricing(0.75, 0.075, 3.75)
        } else if matches_model_or_snapshot(m, "gemini-4-carbon")
            || matches_model_or_snapshot(m, "gemini-4-argon")
        {
            // Permanent rate card effective 2026-12-01 ($4/$20, $0.20 cache reads).
            openai_pricing(4.0, 0.20, 20.0)
        } else if matches_model_or_snapshot(m, "gemini-4-neon") {
            openai_pricing(3.0, 0.15, 15.0)
        } else if matches_model_or_snapshot(m, "gemini-4-hydrogen") {
            openai_pricing(1.50, 0.075, 7.50)
        } else if matches_model_or_snapshot(m, "gemini-3.5-flash-lite") {
            openai_pricing(0.30, 0.03, 2.50)
        } else if matches_model_or_snapshot(m, "gemini-3.5-flash") {
            // No longer on Google's rate card; kept for retained sessions.
            openai_pricing(1.50, 0.15, 9.0)
        } else if matches_model_or_snapshot(m, "gemini-3.1-pro")
            || matches_model_or_snapshot(m, "gemini-3.1-pro-preview")
            || matches_model_or_snapshot(m, "gemini-3.1-pro-preview-customtools")
            || matches_model_or_snapshot(m, "gemini-3-pro")
            || matches_model_or_snapshot(m, "gemini-3-pro-preview")
        {
            // <=200K prompt card; the >200K band is not inferred.
            openai_pricing(2.0, 0.20, 12.0)
        } else if matches_model_or_snapshot(m, "gemini-3.1-flash-lite") {
            openai_pricing(0.25, 0.025, 1.50)
        } else if matches_model_or_snapshot(m, "gemini-3-flash")
            || matches_model_or_snapshot(m, "gemini-3-flash-preview")
        {
            openai_pricing(0.50, 0.05, 3.0)
        } else if matches_model_or_snapshot(m, "gemini-2.5-pro") {
            // <=200K prompt card. Requests route to Gemini 3.8 Flash from
            // 2026-12-01, but historical 2.5 Pro sessions keep this card.
            openai_pricing(1.25, 0.125, 10.0)
        } else if matches_model_or_snapshot(m, "gemini-2.5-flash-lite") {
            openai_pricing(0.10, 0.01, 0.40)
        } else if matches_model_or_snapshot(m, "gemini-2.5-flash") {
            openai_pricing(0.30, 0.03, 2.50)
        } else if matches_model_or_snapshot(m, "gemini-2.0-flash-lite") {
            openai_pricing(0.075, 0.01875, 0.30)
        } else if matches_model_or_snapshot(m, "gemini-2.0-flash") {
            openai_pricing(0.10, 0.025, 0.40)
        } else if matches_model_or_snapshot(m, "gemini-1.5-pro") {
            openai_pricing(1.25, 0.3125, 5.0)
        } else if matches_model_or_snapshot(m, "gemini-1.5-flash") {
            openai_pricing(0.075, 0.01875, 0.30)
        } else if matches_model_or_snapshot(m, "grok-4.7")
            || matches_model_or_snapshot(m, "grok-4.6")
        {
            // xAI Standard global rates below the 200K prompt threshold.
            openai_pricing(2.0, 0.50, 6.0)
        } else if matches_model_or_snapshot(m, "grok-4.5") {
            openai_pricing(2.0, 0.30, 6.0)
        } else if [
            "grok-4.3",
            "grok-4.20-0309-reasoning",
            "grok-4.20-0309-non-reasoning",
            "grok-4.20-multi-agent-0309",
        ]
        .iter()
        .any(|id| matches_model_or_snapshot(m, id))
        {
            openai_pricing(1.25, 0.20, 2.50)
        } else if matches_model_or_snapshot(m, "grok-4-fast")
            || matches_model_or_snapshot(m, "grok-code-fast-1")
        {
            openai_pricing(0.20, 0.05, 0.50)
        } else if matches_model_or_snapshot(m, "grok-4")
            || matches_model_id(m, "grok-4-0709")
            || matches_model_or_snapshot(m, "grok-3")
        {
            openai_pricing(3.0, 0.75, 15.0)
        } else if matches_model_or_snapshot(m, "grok-3-mini") {
            openai_pricing(0.30, 0.075, 0.50)
        } else if matches_model_or_snapshot(m, "grok-build-0.1") {
            openai_pricing(1.0, 0.20, 2.0)
        } else if matches_model_or_snapshot(m, "deepseek-reasoner")
            || matches_model_or_snapshot(m, "deepseek-r1")
        {
            openai_pricing(0.55, 0.14, 2.19)
        } else if matches_model_or_snapshot(m, "deepseek-chat")
            || matches_model_or_snapshot(m, "deepseek-v3")
        {
            openai_pricing(0.27, 0.07, 1.10)
        } else if matches_model_or_snapshot(m, "codestral")
            || matches_model_or_snapshot(m, "devstral-medium")
        {
            openai_pricing(0.30, 0.30, 0.90)
        } else if matches_model_or_snapshot(m, "mistral-large") {
            openai_pricing(2.0, 2.0, 6.0)
        } else {
            free_pricing()
        }
    }

    /// Short display label for a model's family.
    pub fn name(model: Option<&str>) -> &'static str {
        let raw = model.unwrap_or("").trim().to_ascii_lowercase();
        let m = raw
            .rsplit_once(':')
            .and_then(|(base, tag)| {
                matches!(tag, "nitro" | "floor" | "online" | "exacto" | "thinking").then_some(base)
            })
            .unwrap_or(&raw);
        let label = Self::name_normalized(m);
        if label != "Other" {
            return label;
        }
        let mut cur = m;
        for _ in 0..3 {
            let Some(stripped) = strip_effort_suffix(cur) else {
                break;
            };
            let next = Self::name_normalized(stripped);
            if next != "Other" {
                return next;
            }
            cur = stripped;
        }
        label
    }

    fn name_normalized(m: &str) -> &'static str {
        if m.trim().is_empty() {
            "Sonnet"
        } else if m.contains("fable") {
            "Fable"
        } else if m.contains("mythos") {
            "Mythos"
        } else if m.contains("opus") {
            "Opus"
        } else if m.contains("haiku") {
            "Haiku"
        } else if m.contains("sonnet") {
            "Sonnet"
        } else if [
            "gpt-6-astra",
            "gpt-6.2-astra",
            "gpt-6.3-astra",
            "gpt-6-astra-law",
            "gpt-6.2-astra-law",
            "gpt-6.2-astra-healthcare",
            "gpt-6.3-astra-healthcare",
        ]
        .iter()
        .any(|id| matches_model_id(m, id))
        {
            "Astra"
        } else if ["gpt-6-sol", "gpt-6.1-sol", "gpt-6.2-sol"]
            .iter()
            .any(|id| matches_model_id(m, id))
        {
            "Sol"
        } else if matches_model_id(m, "gpt-6.1-terra") {
            "Terra"
        } else if matches_model_id(m, "gpt-6-cyber") {
            "Cyber"
        } else if matches_model_id(m, "gpt-6-rosalind") {
            "Rosalind"
        } else if matches_model_id(m, "gpt-6-luna") {
            "Luna"
        } else if matches_model_id(m, "gpt-5.6-cyber") || matches_model_id(m, "gpt-5.5-cyber") {
            "Cyber"
        } else if matches_model_id(m, "gpt-5.6-sol")
            || matches_model_id(m, "gpt-5.6")
            || matches_model_id(m, "gpt-daybreak-blue-latest")
        {
            "Sol"
        } else if matches_model_id(m, "gpt-5.6-terra") {
            "Terra"
        } else if matches_model_id(m, "gpt-5.6-luna") {
            "Luna"
        } else if matches_model_id(m, "gpt-rosalind-research")
            || matches_model_id(m, "gpt-rosalind-discovery")
        {
            "Rosalind"
        } else if has_any(m, &["gpt-oss", "gpt_oss", "gptoss"]) {
            "GPT-OSS"
        } else if is_gpt5(m) {
            "GPT-5"
        } else if is_gpt4(m) {
            "GPT-4"
        } else if matches_model_or_snapshot(m, "o1")
            || matches_model_or_snapshot(m, "o1-pro")
            || matches_model_or_snapshot(m, "o1-mini")
            || matches_model_or_snapshot(m, "o1-preview")
        {
            "o1"
        } else if matches_model_or_snapshot(m, "o3")
            || matches_model_or_snapshot(m, "o3-mini")
            || matches_model_or_snapshot(m, "o3-pro")
        {
            "o3"
        } else if matches_model_or_snapshot(m, "o4-mini") {
            "o4"
        } else if m.contains("gpt-3.5") {
            "GPT-3.5"
        } else if has_any(m, &["qwen", "qwq"]) {
            "Qwen"
        } else if has_any(m, &["deepseek"]) {
            "DeepSeek"
        } else if has_any(m, &["gemma"]) {
            "Gemma"
        } else if has_any(m, &["llama", "codellama"]) {
            "Llama"
        } else if has_any(
            m,
            &[
                "mistral",
                "mixtral",
                "codestral",
                "devstral",
                "ministral",
                "magistral",
            ],
        ) {
            "Mistral"
        } else if has_any(m, &["phi-", "phi_", "phi3", "phi4"]) {
            "Phi"
        } else if has_any(m, &["chatglm", "glm-"]) {
            "GLM"
        } else if has_any(m, &["granite"]) {
            "Granite"
        } else if has_any(m, &["falcon"]) {
            "Falcon"
        } else if has_any(m, &["olmo"]) {
            "OLMo"
        } else if has_any(m, &["bloom"]) {
            "BLOOM"
        } else if has_any(m, &["starcoder"]) {
            "StarCoder"
        } else if has_any(m, &["gemini"]) {
            "Gemini"
        } else if has_any(m, &["grok"]) {
            "Grok"
        } else if has_any(m, &["command-r", "command_r", "command r", "cohere"]) {
            "Command R"
        } else if has_any(m, &["nemotron"]) {
            "Nemotron"
        } else if has_any(m, &["kimi", "moonshot"]) {
            "Kimi"
        } else if has_any(m, &["ernie"]) {
            "ERNIE"
        } else if has_any(m, &["hunyuan"]) {
            "Hunyuan"
        } else if has_any(m, &["internlm"]) {
            "InternLM"
        } else if has_any(m, &["baichuan"]) {
            "Baichuan"
        } else if has_any(m, &["minimax"]) {
            "MiniMax"
        } else if has_any(m, &["doubao", "seed"]) {
            "Seed"
        } else if has_any(m, &["yi-"]) || m == "yi" {
            "Yi"
        } else if has_any(m, &["nova"]) {
            "Nova"
        } else if has_any(m, &["titan"]) {
            "Titan"
        } else if has_any(m, &["sonar", "perplexity"]) {
            "Sonar"
        } else if has_any(m, &["solar"]) {
            "SOLAR"
        } else if has_any(m, &["dbrx"]) {
            "DBRX"
        } else if has_any(m, &["jamba"]) {
            "Jamba"
        } else if has_any(m, &["llava"]) {
            "LLaVA"
        } else {
            "Other"
        }
    }
}
