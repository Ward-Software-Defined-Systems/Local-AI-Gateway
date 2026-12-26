//! What tokens cost at the list prices in `pricing.toml`, compiled into the binary. `actual_cost` is what a
//! request to a cloud provider cost, with the prompt tokens its cache took part in at the provider's cache
//! rates. `hypothetical_cost` is what local traffic would have cost at the frontier models' rates, flat:
//! what a provider's cache would have held of it is not known. Neither applies batch or long-context rates.
//! The user may override or add rows under `[pricing.providers.<provider>.models.<key>]` in `config.toml`;
//! an override replaces the whole row wherever it lived, so a model never has two rates (LMS-Monitor's
//! merge). Ported from the two monitors' `pricing.rs`.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::types::CacheTokens;

/// The cost table's columns, in display order: the two top current models of each provider. A record keeps
/// the columns of the day it was written.
pub const FRONTIER_MODELS: &[&str] = &[
    "claude-fable-5-2",
    "claude-opus-5-6",
    "gpt-6-3-astra",
    "gpt-6-2-sol",
    "gemini-4-carbon",
    "gemini-4-neon",
];

const BAKED_PRICING: &str = include_str!("../../../pricing.toml");

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPricing {
    pub input_per_mtok_usd: f64,
    pub output_per_mtok_usd: f64,
    #[serde(default)]
    pub cache_per_mtok_usd: CacheRates,
}

/// What the prompt tokens a provider's cache took part in cost per million, in place of the input rate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheRates {
    /// Tokens read from the cache; the input rate when left out.
    pub read: Option<f64>,
    /// Tokens written to it for the shorter lifetime; the input rate when left out.
    pub write: Option<f64>,
    /// Tokens written for the longer lifetime; the `write` rate when left out.
    pub write_long: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Provider {
    #[serde(default)]
    models: BTreeMap<String, ModelPricing>,
}

/// `pricing.toml`, and the `[pricing]` table of `config.toml`, share this shape.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PricingFile {
    #[serde(default)]
    providers: BTreeMap<String, Provider>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PriceEntry {
    pub provider: String,
    pub price: ModelPricing,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PricingTable {
    by_model: BTreeMap<String, PriceEntry>,
}

impl PricingTable {
    /// The compiled-in table alone.
    pub fn baked() -> PricingTable {
        let file: PricingFile = toml::from_str(BAKED_PRICING).expect("pricing.toml is valid");
        let mut table = PricingTable {
            by_model: BTreeMap::new(),
        };
        table.absorb(file);
        table
    }

    /// The compiled-in table with the user's `[pricing]` overrides applied. A malformed override is an
    /// error, like any other configuration mistake.
    pub fn load(overrides: Option<&toml::Table>) -> Result<PricingTable> {
        let mut table = Self::baked();
        if let Some(overrides) = overrides {
            let file: PricingFile = overrides
                .clone()
                .try_into()
                .context("[pricing] in config.toml: expected [pricing.providers.<provider>.models.<key>] tables with input_per_mtok_usd and output_per_mtok_usd")?;
            table.absorb(file);
        }
        Ok(table)
    }

    fn absorb(&mut self, file: PricingFile) {
        for (provider, entries) in file.providers {
            for (key, price) in entries.models {
                self.by_model.insert(
                    key,
                    PriceEntry {
                        provider: provider.clone(),
                        price,
                    },
                );
            }
        }
    }

    pub fn get(&self, model_key: &str) -> Option<ModelPricing> {
        self.by_model.get(model_key).map(|e| e.price)
    }

    /// The rate for a model id as a provider spells it (`claude-opus-5-5-20260101`, `gemini-3.1-pro-preview`,
    /// `openai/gpt-5.5`): the id is normalised to the table's key style and the longest key that prefixes
    /// it at a `-`, `:`, `@` or end boundary wins, so a dated snapshot or a `-preview` suffix still prices.
    pub fn price_for_model(&self, model: &str) -> Option<(&str, ModelPricing)> {
        let id = normalise_model_id(model);
        self.by_model
            .iter()
            .filter(|(key, _)| {
                id.strip_prefix(key.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', ':', '@']))
            })
            .max_by_key(|(key, _)| key.len())
            .map(|(key, entry)| (key.as_str(), entry.price))
    }

    pub fn entries(&self) -> impl Iterator<Item = (&str, &PriceEntry)> {
        self.by_model.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Frontier columns without a rate; each shows `(no rate)` and is worth a startup warning.
    pub fn missing_frontier(&self) -> Vec<&'static str> {
        FRONTIER_MODELS
            .iter()
            .copied()
            .filter(|key| !self.by_model.contains_key(*key))
            .collect()
    }

    /// The cost table: one entry per frontier column that has a rate.
    pub fn costs(&self, prompt_tokens: u64, gen_tokens: u64) -> BTreeMap<String, HypotheticalCost> {
        FRONTIER_MODELS
            .iter()
            .filter_map(|key| {
                self.get(key).map(|price| {
                    (
                        (*key).to_string(),
                        hypothetical_cost(prompt_tokens, gen_tokens, &price),
                    )
                })
            })
            .collect()
    }

    /// Total USD per frontier column, the shape frozen into each request record.
    pub fn totals(&self, prompt_tokens: u64, gen_tokens: u64) -> BTreeMap<String, f64> {
        self.costs(prompt_tokens, gen_tokens)
            .into_iter()
            .map(|(k, c)| (k, c.total_usd))
            .collect()
    }
}

/// Lower-case, `provider/` and Gemini's `models/` prefixes dropped, dots to hyphens: the table's key style.
fn normalise_model_id(model: &str) -> String {
    let lower = model.trim().to_ascii_lowercase();
    let stripped = crate::types::Backend::ALL
        .iter()
        .find_map(|b| lower.strip_prefix(&format!("{}/", b.as_str())))
        .unwrap_or(&lower);
    let stripped = stripped.strip_prefix("models/").unwrap_or(stripped);
    stripped.replace('.', "-")
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct HypotheticalCost {
    pub input_usd: f64,
    pub output_usd: f64,
    pub total_usd: f64,
}

pub fn hypothetical_cost(
    prompt_tokens: u64,
    gen_tokens: u64,
    price: &ModelPricing,
) -> HypotheticalCost {
    let input_usd = prompt_tokens as f64 / 1_000_000.0 * price.input_per_mtok_usd;
    let output_usd = gen_tokens as f64 / 1_000_000.0 * price.output_per_mtok_usd;
    HypotheticalCost {
        input_usd,
        output_usd,
        total_usd: input_usd + output_usd,
    }
}

/// What one request cost at a provider's list price. Each prompt token is charged once: at the cache's
/// read or write rate if the cache took part in it, at the input rate otherwise. Counts that do not fit in
/// the prompt are cut to it, so a cache can never make a prompt larger than it was.
pub fn actual_cost(
    prompt_tokens: u64,
    gen_tokens: u64,
    cache: CacheTokens,
    price: &ModelPricing,
) -> f64 {
    let read = cache.read.unwrap_or(0).min(prompt_tokens);
    let written = cache.write.unwrap_or(0).min(prompt_tokens - read);
    let written_long = cache.write_long.unwrap_or(0).min(written);
    let input_rate = price.input_per_mtok_usd;
    let rates = price.cache_per_mtok_usd;
    let write_rate = rates.write.unwrap_or(input_rate);
    [
        (prompt_tokens - read - written, input_rate),
        (read, rates.read.unwrap_or(input_rate)),
        (written - written_long, write_rate),
        (written_long, rates.write_long.unwrap_or(write_rate)),
        (gen_tokens, price.output_per_mtok_usd),
    ]
    .into_iter()
    .map(|(tokens, per_mtok)| tokens as f64 / 1_000_000.0 * per_mtok)
    .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_have_all_frontier_models() {
        let table = PricingTable::baked();
        assert!(
            table.missing_frontier().is_empty(),
            "{:?}",
            table.missing_frontier()
        );
    }

    #[test]
    fn defaults_match_pricing_toml() {
        let table = PricingTable::baked();
        for (key, input, output) in [
            ("claude-fable-5-2", 8.00, 40.00),
            ("claude-opus-5-6", 4.00, 20.00),
            ("gpt-6-3-astra", 8.00, 40.00),
            ("gpt-6-2-sol", 2.00, 10.00),
            ("gemini-4-carbon", 4.00, 20.00),
            ("gemini-4-neon", 3.00, 15.00),
            // Older models still in use.
            ("claude-fable-5-1", 10.00, 50.00),
            ("claude-opus-5", 5.00, 25.00),
            ("claude-opus-4-8", 5.00, 25.00),
            ("gemini-3-1-pro", 2.00, 12.00),
        ] {
            let p = table.get(key).unwrap();
            assert_eq!(
                (p.input_per_mtok_usd, p.output_per_mtok_usd),
                (input, output),
                "{key}"
            );
        }
        assert_eq!(table.by_model["gemini-3-1-pro"].provider, "google");
    }

    #[test]
    fn default_cache_rates_match_pricing_toml() {
        let table = PricingTable::baked();
        for (key, read, write, write_long) in [
            ("claude-fable-5-2", Some(0.20), Some(10.00), Some(16.00)),
            ("claude-opus-5-6", Some(0.20), Some(5.00), Some(8.00)),
            ("claude-opus-4-8", Some(0.50), Some(6.25), Some(10.00)),
            ("gpt-6-3-astra", Some(0.40), Some(10.00), Some(20.00)),
            ("gpt-6-2-sol", Some(0.10), Some(2.50), Some(5.00)),
            // Neither charges for a write, so there is no rate for one.
            ("gpt-5-5", Some(0.50), None, None),
            ("gemini-4-carbon", Some(0.20), None, None),
            ("gemini-4-neon", Some(0.15), None, None),
            // OpenAI's page lists no cached rate for the pro models: a cached token costs what input does.
            ("gpt-5-5-pro", None, None, None),
        ] {
            assert_eq!(
                table.get(key).unwrap().cache_per_mtok_usd,
                CacheRates {
                    read,
                    write,
                    write_long
                },
                "{key}"
            );
        }
    }

    /// Slips a table of this size invites: a read dearer than input, a write cheaper than it, the two
    /// write rates swapped, or a new model of a provider that charges for writes with a rate missing.
    #[test]
    fn cache_rates_are_ordered_and_complete() {
        let table = PricingTable::baked();
        for (key, entry) in table.entries() {
            let input = entry.price.input_per_mtok_usd;
            let rates = entry.price.cache_per_mtok_usd;
            assert!(rates.read.is_none_or(|r| r > 0.0 && r < input), "{key}");
            assert!(rates.write.is_none_or(|w| w > input), "{key}");
            assert_eq!(rates.write.is_some(), rates.write_long.is_some(), "{key}");
            if let (Some(write), Some(long)) = (rates.write, rates.write_long) {
                assert!(long > write, "{key}");
                assert!(rates.read.is_some(), "{key}");
            }
            let retired = key == "claude-haiku-3-5";
            assert!(
                entry.provider != "anthropic" || retired || rates.write.is_some(),
                "{key}: every current Claude model charges for cache writes"
            );
        }
    }

    #[test]
    fn one_million_in_one_million_out_matches_rates() {
        let table = PricingTable::baked();
        let opus = table.get("claude-opus-4-8").unwrap();
        let cost = hypothetical_cost(1_000_000, 1_000_000, &opus);
        assert_eq!(cost.input_usd, 5.00);
        assert_eq!(cost.output_usd, 25.00);
        assert_eq!(cost.total_usd, 30.00);
        let costs = table.costs(1_000_000, 1_000_000);
        assert_eq!(costs.len(), FRONTIER_MODELS.len());
        assert_eq!(costs["gemini-4-carbon"].total_usd, 24.00);
        assert_eq!(
            table.totals(1_000_000, 1_000_000)["claude-fable-5-2"],
            48.00
        );
    }

    /// OpenAI's worked example (its prompt caching guide): 12,000 input tokens, 4,000 of them read from the
    /// cache, 3,000 written for 30 minutes and 4,000 for 12 hours, at $1 for input and $0.10 for cached input.
    #[test]
    fn a_prompt_token_is_charged_once_at_the_rate_of_what_the_cache_did_with_it() {
        let price = ModelPricing {
            input_per_mtok_usd: 1.0,
            output_per_mtok_usd: 5.0,
            cache_per_mtok_usd: CacheRates {
                read: Some(0.10),
                write: Some(1.25),
                write_long: Some(2.50),
            },
        };
        let cache = CacheTokens {
            read: Some(4_000),
            write: Some(7_000),
            write_long: Some(4_000),
        };
        let close = |usd: f64, expected: f64| {
            assert!((usd - expected).abs() < 1e-12, "{usd} is not {expected}");
        };
        close(actual_cost(12_000, 0, cache, &price), 0.01515);
        close(actual_cost(12_000, 1_000, cache, &price), 0.02015);
        // Rates left out: a read or a write costs what input does, a long write what a short one does.
        let flat = ModelPricing {
            cache_per_mtok_usd: CacheRates::default(),
            ..price
        };
        close(actual_cost(12_000, 0, cache, &flat), 0.012);
        let one_write_rate = ModelPricing {
            cache_per_mtok_usd: CacheRates {
                write_long: None,
                ..price.cache_per_mtok_usd
            },
            ..price
        };
        close(actual_cost(12_000, 0, cache, &one_write_rate), 0.01015);
    }

    #[test]
    fn without_cache_counts_the_cost_is_the_flat_one() {
        let table = PricingTable::baked();
        for key in FRONTIER_MODELS {
            let price = table.get(key).unwrap();
            let flat = hypothetical_cost(123_456, 7_890, &price).total_usd;
            for cache in [
                CacheTokens::default(),
                CacheTokens {
                    read: Some(0),
                    write: Some(0),
                    write_long: Some(0),
                },
            ] {
                assert_eq!(actual_cost(123_456, 7_890, cache, &price), flat, "{key}");
            }
        }
    }

    #[test]
    fn cache_counts_larger_than_the_prompt_are_cut_to_it() {
        let opus = PricingTable::baked().get("claude-opus-5-6").unwrap();
        let cost = |read, write, write_long| {
            let cache = CacheTokens {
                read: Some(read),
                write: Some(write),
                write_long: Some(write_long),
            };
            actual_cost(1_000_000, 0, cache, &opus)
        };
        assert_eq!(cost(1_000_000, 0, 0), 0.20);
        assert_eq!(cost(0, 1_000_000, 0), 5.00);
        assert_eq!(cost(0, 1_000_000, 1_000_000), 8.00);
        assert_eq!(
            cost(3_000_000, 5, 5),
            0.20,
            "the read alone fills the prompt"
        );
        assert_eq!(cost(0, 3_000_000, 0), 5.00);
        assert_eq!(cost(0, 1_000_000, 3_000_000), 8.00);
    }

    #[test]
    fn an_override_replaces_the_key_whatever_provider_held_it() {
        let cfg = crate::config::Config::parse(
            "[pricing.providers.google.models.gemini-3-1-pro]\ninput_per_mtok_usd = 4.0\noutput_per_mtok_usd = 18.0\n\
             [pricing.providers.mine.models.claude-opus-5]\ninput_per_mtok_usd = 1.0\noutput_per_mtok_usd = 2.0\n\
             [pricing.providers.mine.models.local-model]\ninput_per_mtok_usd = 0.0\noutput_per_mtok_usd = 0.0\n",
        )
        .unwrap();
        let table = PricingTable::load(cfg.pricing.as_ref()).unwrap();
        assert_eq!(table.get("gemini-3-1-pro").unwrap().input_per_mtok_usd, 4.0);
        let opus = &table.by_model["claude-opus-5"];
        assert_eq!(
            opus.provider, "mine",
            "the key moved to the override's provider"
        );
        assert_eq!(opus.price.output_per_mtok_usd, 2.0);
        assert_eq!(
            opus.price.cache_per_mtok_usd,
            CacheRates::default(),
            "the whole row is replaced, its cache rates included"
        );
        assert_eq!(table.get("local-model").unwrap().input_per_mtok_usd, 0.0);
        assert_eq!(
            table.entries().count(),
            PricingTable::baked().entries().count() + 1
        );
        assert!(table.missing_frontier().is_empty());
        let cfg = crate::config::Config::parse(
            "[pricing.providers.google.models.gemini-3-1-pro]\ninput_per_mtok_usd = 4.0\noutput_per_mtok_usd = 18.0\n\
             cache_per_mtok_usd = { read = 0.4 }\n",
        )
        .unwrap();
        let table = PricingTable::load(cfg.pricing.as_ref()).unwrap();
        assert_eq!(
            table.get("gemini-3-1-pro").unwrap().cache_per_mtok_usd,
            CacheRates {
                read: Some(0.4),
                ..Default::default()
            }
        );
    }

    #[test]
    fn provider_model_ids_price_by_their_longest_table_key() {
        let table = PricingTable::baked();
        for (model, key) in [
            ("claude-opus-5-5", "claude-opus-5-5"),
            ("claude-opus-5-5-20260101", "claude-opus-5-5"),
            ("Claude-Opus-5@2026", "claude-opus-5"),
            ("anthropic/claude-fable-5-1", "claude-fable-5-1"),
            ("gemini-3.1-pro-preview", "gemini-3-1-pro"),
            ("models/gemini-3.1-pro", "gemini-3-1-pro"),
            // The image models have rows of their own, so they do not inherit the text model's price.
            ("gemini-3.1-flash-image", "gemini-3-1-flash-image"),
            ("models/gemini-2.5-flash-image", "gemini-2-5-flash-image"),
            ("gemini-3-pro-image-preview", "gemini-3-pro-image"),
            ("gpt-5.5", "gpt-5-5"),
            ("openai/gpt-5.5-pro", "gpt-5-5-pro"),
            ("gpt-5-mini-2026-01-01", "gpt-5-mini"),
            ("o3-mini", "o3-mini"),
            ("text-embedding-3-small", "text-embedding-3-small"),
            // A version is a model of its own. Each has a row, or it would take an older one's rate.
            ("claude-fable-5-2", "claude-fable-5-2"),
            ("claude-opus-5-6-20261201", "claude-opus-5-6"),
            ("gpt-6.3-astra", "gpt-6-3-astra"),
            ("gpt-5.6-cyber", "gpt-5-6-cyber"),
            ("gemini-4-carbon", "gemini-4-carbon"),
            // So have the speech models, whose output is audio at a rate of its own.
            ("gemini-3.8-flash-tts", "gemini-3-8-flash-tts"),
            ("gemini-2.5-pro-preview-tts", "gemini-2-5-pro-preview-tts"),
            // And the variants that list no rate for a cache write, which the base model's row has.
            ("gpt-6-astra-law", "gpt-6-astra-law"),
            ("gpt-6.1-sol-healthcare", "gpt-6-1-sol-healthcare"),
        ] {
            let (found, price) = table
                .price_for_model(model)
                .unwrap_or_else(|| panic!("{model} has no price"));
            assert_eq!(found, key, "{model}");
            assert!(price.input_per_mtok_usd >= 0.0);
        }
        assert_eq!(
            table
                .price_for_model("claude-opus-5-5-pro-max")
                .map(|(k, _)| k),
            Some("claude-opus-5-5"),
            "an unknown suffix still prices at the known prefix"
        );
        assert_eq!(
            table.price_for_model("claude-opus-55"),
            None,
            "a key must end at a `-`, `:`, `@` or end boundary of the id"
        );
        assert_eq!(table.price_for_model("qwen/qwen3.6-27b"), None);
        assert_eq!(table.price_for_model(""), None);
    }

    #[test]
    fn a_malformed_override_is_an_error() {
        let cfg = crate::config::Config::parse(
            "[pricing.providers.google.models.gemini-3-1-pro]\ninput_per_mtok_usd = 4.0\n",
        )
        .unwrap();
        let err = PricingTable::load(cfg.pricing.as_ref()).unwrap_err();
        assert!(
            format!("{err:#}").contains("output_per_mtok_usd"),
            "{err:#}"
        );
        let cfg = crate::config::Config::parse(
            "[pricing.providers.google.models.gemini-3-1-pro]\ninput_per_mtok_usd = 4.0\noutput_per_mtok_usd = 18.0\n\
             cache_per_mtok_usd = { reads = 0.4 }\n",
        )
        .unwrap();
        let err = PricingTable::load(cfg.pricing.as_ref()).unwrap_err();
        assert!(format!("{err:#}").contains("reads"), "{err:#}");
        let cfg = crate::config::Config::parse("[pricing]\nshow = [\"x\"]\n").unwrap();
        assert!(
            PricingTable::load(cfg.pricing.as_ref()).is_err(),
            "unknown pricing keys are errors"
        );
        assert!(PricingTable::load(None).is_ok());
    }
}
