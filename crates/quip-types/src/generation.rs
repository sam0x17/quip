//! Per-reply measurements, separate from the chat's prompt accounting.

use crate::TokenUsage;
use serde::{Deserialize, Serialize};

/// A product class observed on the assigned worker. Only known labels
/// can enter a journal, including when history comes from another host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct GenerationHardware(&'static str);

impl GenerationHardware {
    pub fn rtx_4090(cards: usize) -> Option<Self> {
        match cards {
            1 => Some(Self("RTX 4090")),
            2 => Some(Self("2× RTX 4090")),
            _ => None,
        }
    }

    pub fn apple(chip: &str) -> Option<Self> {
        const CHIPS: &[&str] = &[
            "Apple M1",
            "Apple M1 Pro",
            "Apple M1 Max",
            "Apple M1 Ultra",
            "Apple M2",
            "Apple M2 Pro",
            "Apple M2 Max",
            "Apple M2 Ultra",
            "Apple M3",
            "Apple M3 Pro",
            "Apple M3 Max",
            "Apple M3 Ultra",
            "Apple M4",
            "Apple M4 Pro",
            "Apple M4 Max",
            "Apple M5",
            "Apple M5 Pro",
            "Apple M5 Max",
        ];
        CHIPS.iter().copied().find(|&name| name == chip).map(Self)
    }

    pub fn label(self) -> &'static str {
        self.0
    }

    fn read<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<Option<Self>, D::Error> {
        let label = Option::<String>::deserialize(decoder)?;
        Ok(match label.as_deref() {
            Some("RTX 4090") => Self::rtx_4090(1),
            Some("2× RTX 4090") => Self::rtx_4090(2),
            Some(chip) => Self::apple(chip),
            None => None,
        })
    }
}

/// Effective settings and timings observed by the daemon for one reply.
/// The model is already recorded on the message. Backend is a product name,
/// never an endpoint, user, machine name or filesystem location.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationSample {
    pub backend: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "GenerationHardware::read"
    )]
    pub hardware: Option<GenerationHardware>,
    pub effort: Option<String>,
    pub context_tokens: u64,
    /// Dispatch to the first observable output, including prompt processing.
    pub first_output_ms: Option<u64>,
    /// First output to completion. Missing for replies without a measurable stream.
    pub decode_us: Option<u64>,
    /// When the single thinking run ended, in milliseconds since the Unix
    /// epoch. Producing the rest of the reply can take several more minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_finished_at: Option<u64>,
}

/// Throughput across streamed replies. Combining exact totals before division
/// weights by time spent decoding, even across very different reply lengths.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecodeSpeed {
    pub samples: u64,
    pub first_samples: u64,
    pub first_total_ms: u64,
    tokens: u64,
    micros: u64,
    slowest: Option<Rate>,
    fastest: Option<Rate>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Rate {
    tokens: u64,
    micros: u64,
}

impl Rate {
    fn per_second(self) -> Option<f64> {
        if self.micros == 0 {
            return None;
        }
        Some(self.tokens as f64 * 1_000_000.0 / self.micros as f64)
    }

    fn slower(self, other: Self) -> bool {
        u128::from(self.tokens) * u128::from(other.micros)
            < u128::from(other.tokens) * u128::from(self.micros)
    }
}

impl DecodeSpeed {
    pub fn record(&mut self, usage: &TokenUsage) {
        let Some(sample) = &usage.generation else {
            return;
        };
        if let Some(ms) = sample.first_output_ms {
            self.first_samples = self.first_samples.saturating_add(1);
            self.first_total_ms = self.first_total_ms.saturating_add(ms);
        }
        // The first token had already arrived when decoding time began.
        let Some(micros) = sample.decode_us.filter(|&us| us != 0) else {
            return;
        };
        let tokens = usage.output.saturating_sub(1);
        if tokens > 0 {
            let rate = Rate { tokens, micros };
            self.merge(&Self {
                samples: 1,
                tokens,
                micros,
                slowest: Some(rate),
                fastest: Some(rate),
                ..Self::default()
            });
        }
    }

    pub fn merge(&mut self, other: &Self) {
        self.samples = self.samples.saturating_add(other.samples);
        self.tokens = self.tokens.saturating_add(other.tokens);
        self.micros = self.micros.saturating_add(other.micros);
        self.first_samples = self.first_samples.saturating_add(other.first_samples);
        self.first_total_ms = self.first_total_ms.saturating_add(other.first_total_ms);
        if let Some(low) = other.slowest
            && self.slowest.is_none_or(|old| low.slower(old))
        {
            self.slowest = Some(low);
        }
        if let Some(high) = other.fastest
            && self.fastest.is_none_or(|old| old.slower(high))
        {
            self.fastest = Some(high);
        }
    }

    pub fn average(&self) -> Option<f64> {
        Rate {
            tokens: self.tokens,
            micros: self.micros,
        }
        .per_second()
    }

    pub fn minimum(&self) -> Option<f64> {
        self.slowest?.per_second()
    }

    pub fn maximum(&self) -> Option<f64> {
        self.fastest?.per_second()
    }

    pub fn first_ms(&self) -> Option<f64> {
        if self.first_samples == 0 {
            return None;
        }
        Some(self.first_total_ms as f64 / self.first_samples as f64)
    }
}

/// A bounded breakdown of a chat's recorded usage. As in SessionStats,
/// the input count includes the cache. Older rows may lack route details.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsage {
    pub model: Option<String>,
    pub backend: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "GenerationHardware::read"
    )]
    pub hardware: Option<GenerationHardware>,
    pub effort: Option<String>,
    pub context_tokens: Option<u64>,
    pub requests: u64,
    pub usage: TokenUsage,
    pub speed: DecodeSpeed,
    /// Combined overflow beyond the distinct configuration limit.
    pub other: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(output: u64, decode_us: Option<u64>) -> TokenUsage {
        TokenUsage {
            output,
            generation: Some(Box::new(GenerationSample {
                first_output_ms: Some(20_000),
                decode_us,
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    #[test]
    fn hardware_history_keeps_known_class_names_and_discards_unknown_labels() {
        for class in [
            GenerationHardware::rtx_4090(1),
            GenerationHardware::rtx_4090(2),
            GenerationHardware::apple("Apple M4 Max"),
        ] {
            let sample = GenerationSample {
                hardware: class,
                ..Default::default()
            };
            let mut json = serde_json::to_value(&sample).unwrap();
            assert_eq!(json["hardware"], class.unwrap().label());
            assert_eq!(
                serde_json::from_value::<GenerationSample>(json.clone()).unwrap(),
                sample
            );
            json["hardware"] = "Apple M4 Max on device 1".into();
            let unknown: GenerationSample = serde_json::from_value(json).unwrap();
            assert!(unknown.hardware.is_none());
            assert!(
                serde_json::to_value(unknown)
                    .unwrap()
                    .get("hardware")
                    .is_none()
            );
        }
        assert!(GenerationHardware::rtx_4090(0).is_none());
        assert!(GenerationHardware::rtx_4090(3).is_none());
        assert!(GenerationHardware::apple("Apple M4 Max-extra").is_none());
    }

    #[test]
    fn decode_speed_weights_streamed_output_by_decode_time_and_excludes_prefill() {
        let mut a = DecodeSpeed::default();
        let mut b = DecodeSpeed::default();
        a.record(&reply(101, Some(1_000_000)));
        b.record(&reply(121, Some(3_000_000)));
        a.merge(&b);
        assert_eq!(a.samples, 2);
        assert_eq!(a.minimum(), Some(40.0));
        assert_eq!(a.maximum(), Some(100.0));
        assert_eq!(a.average(), Some(55.0));
        assert_eq!(a.first_ms(), Some(20_000.0));
    }

    #[test]
    fn session_breakdown_is_optional_on_the_wire_and_rates_round_trip() {
        let mut stats = crate::SessionStats::default();
        let old = serde_json::to_value(&stats).unwrap();
        assert!(old.get("by_model").is_none());
        assert_eq!(
            serde_json::from_value::<crate::SessionStats>(old).unwrap(),
            stats
        );
        let mut row = ModelUsage::default();
        row.speed.record(&reply(21, Some(250_000)));
        stats.by_model.push(row);
        let text = serde_json::to_string(&stats).unwrap();
        let read = serde_json::from_str::<crate::SessionStats>(&text).unwrap();
        assert_eq!(read, stats);
        assert_eq!(read.by_model[0].speed.average(), Some(80.0));
    }

    #[test]
    fn unmeasured_replies_keep_their_counts_without_inventing_speed() {
        let legacy = serde_json::json!({"input": 3,"output": 2,"cache_read": 1,"cache_write": 0});
        let usage: TokenUsage = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(serde_json::json!(usage), legacy);
        let mut speed = DecodeSpeed::default();
        speed.record(&usage);
        assert_eq!(speed.first_ms(), None);
        for item in [
            reply(0, Some(10)),
            reply(1, Some(1_200)),
            reply(20, Some(0)),
            reply(20, None),
        ] {
            speed.record(&item);
        }
        assert_eq!(speed.samples, 0);
        assert_eq!(speed.average(), None);
        assert_eq!(speed.minimum(), None);
        assert_eq!(speed.maximum(), None);
        assert_eq!(speed.first_samples, 4);
    }
}
