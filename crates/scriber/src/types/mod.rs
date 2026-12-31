use std::collections::BTreeMap;
use std::sync::{LazyLock, RwLock};

use chrono::{DateTime, Utc};
use matchers::{has_any, is_claude_fable_5_2, is_claude_opus_5_5_or_5_6};

/// Coverage of the cache creation counter, independent of token volume.
/// Reported and unreported count selected usage samples (including numeric
/// zero). Legacy rows lack sample counts, so unknown counts stored rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct CacheWriteCoverage {
    pub reported: i64,
    pub unreported: i64,
    pub unknown: i64,
}

impl CacheWriteCoverage {
    pub fn add(&mut self, other: Self) {
        self.reported += other.reported;
        self.unreported += other.unreported;
        self.unknown += other.unknown;
    }

    pub(crate) fn observe(&mut self, writes: Option<u64>) {
        if writes.is_some() {
            self.reported += 1;
        } else {
            self.unreported += 1;
        }
    }

    /// Providers without a write field can still supply token totals.
    pub(crate) fn for_usage(mut self, usage: &TokenUsage) -> Self {
        if self == Self::default() && usage.total_tokens() > 0 {
            self.unreported = 1;
        }
        self
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPricing {
    pub input_per_mtok: f64,
    pub output_per_mtok: f64,
    #[serde(default)]
    pub cache_write_per_mtok: f64,
    #[serde(default)]
    pub cache_read_per_mtok: f64,
}

type PricingOverrideRegistry = (Vec<(String, ModelPricing)>, String);

static PRICING_OVERRIDES: LazyLock<RwLock<PricingOverrideRegistry>> =
    LazyLock::new(|| RwLock::new((Vec::new(), String::new())));

fn normalize_pricing_overrides(
    overrides: &BTreeMap<String, ModelPricing>,
) -> Vec<(String, ModelPricing)> {
    let mut deduped: BTreeMap<String, ModelPricing> = BTreeMap::new();
    for (k, v) in overrides {
        let key = k.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        if !v.input_per_mtok.is_finite()
            || v.input_per_mtok < 0.0
            || !v.output_per_mtok.is_finite()
            || v.output_per_mtok < 0.0
            || !v.cache_write_per_mtok.is_finite()
            || v.cache_write_per_mtok < 0.0
            || !v.cache_read_per_mtok.is_finite()
            || v.cache_read_per_mtok < 0.0
        {
            continue;
        }
        deduped.insert(key, v.clone());
    }
    let mut entries: Vec<(String, ModelPricing)> = deduped.into_iter().collect();
    entries.sort_by(|a, b| {
        let a_wild = a.0.contains('*');
        let b_wild = b.0.contains('*');
        a_wild
            .cmp(&b_wild)
            .then_with(|| b.0.len().cmp(&a.0.len()))
            .then_with(|| a.0.cmp(&b.0))
    });
    entries
}

fn fingerprint_normalized_entries(entries: &[(String, ModelPricing)]) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let mut sorted: Vec<&(String, ModelPricing)> = entries.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::new();
    for (k, v) in sorted {
        out.push_str(&format!(
            "{k}={:.6}:{:.6}:{:.6}:{:.6};",
            v.input_per_mtok, v.output_per_mtok, v.cache_write_per_mtok, v.cache_read_per_mtok
        ));
    }
    out
}

/// Validate a custom pricing override map before applying it.
pub fn validate_pricing_overrides(
    overrides: &BTreeMap<String, ModelPricing>,
) -> anyhow::Result<()> {
    for (pattern, pricing) in overrides {
        if pattern.trim().is_empty() {
            anyhow::bail!("pricing_overrides pattern must not be empty");
        }
        for (field, val) in [
            ("input_per_mtok", pricing.input_per_mtok),
            ("output_per_mtok", pricing.output_per_mtok),
            ("cache_write_per_mtok", pricing.cache_write_per_mtok),
            ("cache_read_per_mtok", pricing.cache_read_per_mtok),
        ] {
            if !val.is_finite() || val < 0.0 {
                anyhow::bail!(
                    "pricing_overrides[{pattern:?}].{field} must be a non-negative finite number"
                );
            }
        }
    }
    Ok(())
}

/// Install process-wide custom model rate overrides (loaded from `config.json`
/// `pricing_overrides` or `ScriberConfig::pricing_overrides`). Exact patterns
/// take precedence over wildcard (`*`) patterns, and longer patterns match
/// before shorter ones.
pub fn set_pricing_overrides(overrides: &BTreeMap<String, ModelPricing>) {
    let entries = normalize_pricing_overrides(overrides);
    let fp = fingerprint_normalized_entries(&entries);
    if let Ok(mut guard) = PRICING_OVERRIDES.write() {
        *guard = (entries, fp);
    }
}

/// Deterministic fingerprint of a pricing override map (empty when no overrides
/// are configured), used by `IndexStore` to trigger automatic in-place
/// repricing whenever custom rates change.
pub fn pricing_overrides_fingerprint(overrides: &BTreeMap<String, ModelPricing>) -> String {
    let entries = normalize_pricing_overrides(overrides);
    fingerprint_normalized_entries(&entries)
}

/// Return the fingerprint of currently active pricing overrides.
pub fn active_pricing_overrides_fingerprint() -> String {
    PRICING_OVERRIDES
        .read()
        .map(|g| g.1.clone())
        .unwrap_or_default()
}

fn glob_matches(pattern: &str, text: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == text;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut pos = 0usize;
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if idx == 0 {
            if !text.starts_with(part) {
                return false;
            }
            pos = part.len();
        } else if idx == parts.len() - 1 {
            if !text[pos..].ends_with(part) {
                return false;
            }
            pos = text.len();
        } else if let Some(found) = text[pos..].find(part) {
            pos += found + part.len();
        } else {
            return false;
        }
    }
    true
}

pub(super) fn lookup_pricing_override(raw_lower: &str) -> Option<ModelPricing> {
    let guard = PRICING_OVERRIDES.read().ok()?;
    for (pattern, pricing) in &guard.0 {
        if glob_matches(pattern, raw_lower) {
            return Some(pricing.clone());
        }
    }
    None
}

mod matchers;
mod pricing;
#[cfg(test)]
mod tests_claude;
#[cfg(test)]
mod tests_other;

impl TokenUsage {
    pub fn add(&mut self, other: &TokenUsage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_creation_tokens += other.cache_creation_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
    }

    /// Model-aware Standard short-context estimate in USD.
    ///
    /// Usage may be aggregated across requests. Request-level context bands,
    /// service tiers, cache TTLs, and regional surcharges are not inferred.
    pub fn cost_for_model(&self, model: Option<&str>) -> f64 {
        self.cost_for_model_at(model, None)
    }

    /// Date-aware variant of [`Self::cost_for_model`] that respects scheduled
    /// promotional-to-standard rate transitions (e.g. Gemini 3.6–3.8 Flash
    /// moving from $0.75/$3.75 to $1.50/$7.50 on 2027-01-01T00:00:00Z).
    pub fn cost_for_model_at(&self, model: Option<&str>, timestamp_ms: Option<i64>) -> f64 {
        let p = ModelPricing::for_model_at(model, timestamp_ms);
        (self.input_tokens as f64 * p.input_per_mtok
            + self.cache_creation_tokens as f64 * p.cache_write_per_mtok
            + self.output_tokens as f64 * p.output_per_mtok
            + self.cache_read_tokens as f64 * p.cache_read_per_mtok)
            / 1_000_000.0
    }

    /// Apply verified Claude fast rates only to the explicitly tagged subset.
    /// Unknown/unsupported fast models keep their standard estimate.
    pub fn cost_with_fast_usage(&self, model: Option<&str>, fast: &TokenUsage) -> f64 {
        self.cost_with_details(model, fast, 0, None)
    }

    /// Full cost estimate combining effective-date rates, Claude fast-mode
    /// token subsets, and Claude 1-hour ephemeral cache-write tokens
    /// (`ephemeral_1h_input_tokens`, billed at 2.0× input instead of 1.25× 5m
    /// cache write — a +0.75× input surcharge on the 1h subset).
    pub fn cost_with_details(
        &self,
        model: Option<&str>,
        fast: &TokenUsage,
        cache_creation_1h_tokens: u64,
        timestamp_ms: Option<i64>,
    ) -> f64 {
        self.cost_with_usage_details(model, fast, cache_creation_1h_tokens, 0, timestamp_ms)
    }

    /// Full cost estimate including the exact fast-mode 1-hour cache-write
    /// subset (`fast_cache_creation_1h_tokens`). User-configured
    /// `pricing_overrides` bypass built-in Claude surcharges so explicit
    /// custom rate cards are honored verbatim.
    pub fn cost_with_usage_details(
        &self,
        model: Option<&str>,
        fast: &TokenUsage,
        cache_creation_1h_tokens: u64,
        fast_cache_creation_1h_tokens: u64,
        timestamp_ms: Option<i64>,
    ) -> f64 {
        let standard = self.cost_for_model_at(model, timestamp_ms);
        if standard == 0.0 {
            return 0.0;
        }
        let mut total = standard;
        if let Some(model_str) = model {
            let lower = model_str.trim().to_ascii_lowercase();
            // Explicit user pricing overrides are honored verbatim without
            // stacking built-in Claude fast/1h multipliers on top.
            if lookup_pricing_override(&lower).is_some() || lower.ends_with(":free") {
                return total;
            }
            let supports_fast = !lower.contains("fast")
                && (is_claude_fable_5_2(&lower)
                    || is_claude_opus_5_5_or_5_6(&lower)
                    || has_any(&lower, &["opus-5", "opus-4-8", "opus-4.8"]));
            let is_claude_model = has_any(
                &lower,
                &["claude", "opus", "sonnet", "haiku", "fable", "mythos"],
            );

            // Add Claude 1h cache-write surcharge (+0.75x applicable input rate over 1.25x 5m base).
            if cache_creation_1h_tokens > 0 && is_claude_model {
                let p = ModelPricing::for_model_at(Some(model_str), timestamp_ms);
                let billed_1h = cache_creation_1h_tokens.min(self.cache_creation_tokens);
                let fast_1h = if supports_fast {
                    fast_cache_creation_1h_tokens
                        .min(billed_1h)
                        .min(fast.cache_creation_tokens)
                } else {
                    0
                };
                let std_1h = billed_1h.saturating_sub(fast_1h);
                total += (std_1h as f64 * (p.input_per_mtok * 0.75)) / 1_000_000.0;
                if fast_1h > 0 {
                    let fast_p = ModelPricing::for_model_at(
                        Some(&format!("{model_str}-fast")),
                        timestamp_ms,
                    );
                    total += (fast_1h as f64 * (fast_p.input_per_mtok * 0.75)) / 1_000_000.0;
                }
            }
            // Add Claude fast-mode differential on explicitly tagged fast tokens.
            if fast.total_tokens() > 0 && supports_fast {
                total += fast.cost_for_model_at(Some(&format!("{model_str}-fast")), timestamp_ms)
                    - fast.cost_for_model_at(Some(model_str), timestamp_ms);
            }
        }
        total
    }

    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens + self.cache_creation_tokens + self.cache_read_tokens
    }
}

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub project: String,
    pub session_id: String,
    pub file_path: Option<String>,
    pub date: Option<DateTime<Utc>>,
    pub message_count: usize,
    pub duration_ms: u64,
    pub model: Option<String>,
}
