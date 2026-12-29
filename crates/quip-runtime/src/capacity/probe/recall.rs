//! The fill-and-recall prompt, a port of the qualification's
//! `context_probe.py` with four markers, a decode tail and a worst-case
//! image.
//!
//! The filler is words from a fixed list drawn by a seeded generator, so a
//! probe run sends the same words each time and never stores them. Four
//! markers from the OS random source sit at the start, about a third and two
//! thirds of the way through, and at the end of the filler. The image goes
//! after the filler and before the instruction.
//!
//! Sizing uses the backend's own token count. [`Calibration::measure`]
//! counts the request without filler and with a 32,768-token sample to learn
//! the fixed cost and the filler's characters per token. Each prompt then
//! takes one to three counts to land in the 64 tokens below its target.

use super::{OracleError, ProbeImage};
use quip_models::{
    CompletionRequest, ImageSource, OpenAiProvider, ProviderProtocol, RequestMessage, UserContent,
    catalog::Sampling,
};
use quip_types::ToolDefinition;
use std::{fmt, fs::File, io, io::Read};

/// The response's length: the marker line and the numbers after it, so
/// every response gives a decode sample of the same size. llama.cpp also
/// ignores the end-of-sequence token, so its samples always have this
/// length.
pub const RECALL_OUTPUT_TOKENS: u32 = 256;
/// A sized prompt lands at most this many tokens below its target.
pub const SIZING_WINDOW_TOKENS: u64 = 64;
/// The filler [`Calibration::measure`] counts to learn its characters per
/// token.
pub const CALIBRATION_SAMPLE_TOKENS: u64 = 32_768;
/// The token counts one prompt's sizing may take after calibration.
pub const MAX_SIZING_COUNTS: u32 = 3;

/// Characters per filler token assumed before calibration.
const INITIAL_CHARS_PER_TOKEN: f64 = 4.0;
const LABELS: [char; 4] = ['A', 'B', 'C', 'D'];
/// What the model is asked after the filler and image. The request offers
/// production's tool schemas, so the instruction rules out a tool call: on
/// the RTX 4090, without that sentence, the model opened a tool call for 20
/// of 20 prompts of 6,000 tokens, and only 4 of the calls held the codes.
/// With it, 19 of 20 answered with the codes, and 4 of 4 at 179,000 tokens.
const INSTRUCTION: &str = "On the first line, write the codes of markers A, B, C and D in that \
                           order, separated by single spaces. Then write the numbers from 1 \
                           upward, one per line. Answer in text; do not call a tool.";
const FULL_INSTRUCTION: &str = "Write the codes of markers A, B, C and D in that order, \
    separated by single spaces. Stop after the fourth code. Answer in text without calling a tool.";
const OVERLAP_INSTRUCTION: &str = "Count from 1 to 180, one number per line. Only after 180, \
    write the codes of markers A, B, C and D in that order, separated by single spaces. \
    Then continue counting from 181. Answer in text without calling a tool.";

/// The ordinary benchmark counts until the output limit. The full-window
/// trial reserves production's output budget and asks for a natural stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecallMode {
    Benchmark,
    FullContext,
    /// Delay recall until deep in the simultaneous generation.
    Overlap,
}

/// Common words, mixed so the filler exercises attention on varied
/// sequences. None can be mistaken for a marker.
const WORDS: [&str; 64] = [
    "copper", "oak", "breeze", "ivory", "fern", "ember", "creek", "indigo", "marsh", "umber",
    "ash", "cloud", "moss", "pear", "night", "slate", "leaf", "dawn", "hill", "bridge", "river",
    "stone", "lantern", "meadow", "harbor", "willow", "thistle", "granite", "orchard", "canyon",
    "pebble", "summit", "valley", "glacier", "prairie", "cedar", "maple", "birch", "heron",
    "falcon", "otter", "badger", "lichen", "quartz", "amber", "cobalt", "saffron", "violet",
    "garnet", "linen", "velvet", "candle", "window", "ladder", "basket", "kettle", "anchor",
    "compass", "harvest", "thunder", "drizzle", "frost", "tide", "comet",
];

/// The four codes the model must recall, `XXXX-XXXX` in uppercase
/// hexadecimal.
#[derive(Clone, PartialEq, Eq)]
pub struct Markers([String; 4]);

impl fmt::Debug for Markers {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Markers(..)")
    }
}

impl Markers {
    /// Four distinct codes from the OS random source.
    pub fn random() -> io::Result<Self> {
        loop {
            let mut entropy = [0_u8; 16];
            File::open("/dev/urandom")?.read_exact(&mut entropy)?;
            let codes = std::array::from_fn(|index| {
                let bytes = &entropy[index * 4..index * 4 + 4];
                format!(
                    "{:02X}{:02X}-{:02X}{:02X}",
                    bytes[0], bytes[1], bytes[2], bytes[3]
                )
            });
            if let Some(markers) = Self::from_codes(codes) {
                return Ok(markers);
            }
        }
    }

    /// Four distinct `XXXX-XXXX` codes in uppercase hexadecimal.
    pub fn from_codes(codes: [String; 4]) -> Option<Self> {
        let distinct = (0..4).all(|left| (left + 1..4).all(|right| codes[left] != codes[right]));
        (codes.iter().all(|code| is_code(code)) && distinct).then_some(Self(codes))
    }

    pub fn codes(&self) -> &[String; 4] {
        &self.0
    }

    /// Whether the first four codes in `response` are the markers in order,
    /// whatever surrounds them. The check is whether the model read the
    /// codes back from every depth, not how it laid them out: on the RTX 4090
    /// the model put them on one line, one per line after their labels, or
    /// in a tool call, at 6,000 tokens as at 179,000.
    pub fn recalled(&self, response: &str) -> bool {
        let mut codes = response
            .split(|character: char| !(character.is_ascii_alphanumeric() || character == '-'))
            .filter(|word| is_code(word));
        self.0
            .iter()
            .all(|marker| codes.next() == Some(marker.as_str()))
    }
}

/// Whether `word` is an `XXXX-XXXX` code in uppercase hexadecimal.
fn is_code(word: &str) -> bool {
    word.len() == 9
        && word.bytes().enumerate().all(|(index, byte)| match index {
            4 => byte == b'-',
            _ => byte.is_ascii_digit() || (b'A'..=b'F').contains(&byte),
        })
}

/// What every prompt of a probe run shares: the production request shape
/// and the filler's seed. Its `Debug` output gives the system prompt's
/// length and the tools' count, never their text, which can hold the
/// user's project context.
#[derive(Clone)]
pub struct RecallSpec {
    /// Quip's system prompt, so the request has production shape.
    pub system: String,
    /// Quip's tool schemas, for the same reason.
    pub tools: Vec<ToolDefinition>,
    /// Seeds the filler, from the probe run's ID.
    pub seed: u64,
    /// The image every prompt carries, or `None` to send text only.
    pub image: Option<ProbeImage>,
}

impl fmt::Debug for RecallSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RecallSpec")
            .field("system_bytes", &self.system.len())
            .field("tools", &self.tools.len())
            .field("seed", &self.seed)
            .field("image", &self.image)
            .finish()
    }
}

/// The backend's fixed prompt cost and its filler characters per token for
/// one [`RecallSpec`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Calibration {
    mode: RecallMode,
    overhead_tokens: u64,
    chars_per_token: f64,
    /// The sample's filler characters and the request's tokens with it.
    sample: (usize, u64),
}

impl Calibration {
    /// Count the request with no filler and with a 32,768-token sample.
    pub async fn measure(
        provider: &OpenAiProvider,
        spec: &RecallSpec,
    ) -> Result<Self, OracleError> {
        Self::measure_for(provider, spec, RecallMode::Benchmark).await
    }

    pub async fn measure_for(
        provider: &OpenAiProvider,
        spec: &RecallSpec,
        mode: RecallMode,
    ) -> Result<Self, OracleError> {
        Self::measure_checked(provider, spec, mode, || std::future::ready(Ok(()))).await
    }

    pub(crate) async fn measure_checked<F>(
        provider: &OpenAiProvider,
        spec: &RecallSpec,
        mode: RecallMode,
        check: impl Fn() -> F,
    ) -> Result<Self, OracleError>
    where
        F: std::future::Future<Output = Result<(), OracleError>>,
    {
        // The markers only need the right shape to cost what real ones do.
        let markers = Markers::from_codes(
            ["0000-0000", "1111-1111", "2222-2222", "3333-3333"].map(String::from),
        )
        .expect("fixed calibration markers are valid");
        let empty = Composed::new(provider, spec, &markers, 0, mode);
        check().await?;
        let overhead_tokens = count(provider, &empty.request, mode).await?;
        let sample_chars = (CALIBRATION_SAMPLE_TOKENS as f64 * INITIAL_CHARS_PER_TOKEN) as usize;
        let sample = Composed::new(provider, spec, &markers, sample_chars, mode);
        check().await?;
        let counted = count(provider, &sample.request, mode).await?;
        if counted <= overhead_tokens {
            return Err(OracleError::Backend(
                "the backend counted no tokens for the probe's filler".into(),
            ));
        }
        Ok(Self {
            mode,
            overhead_tokens,
            chars_per_token: sample.filler_chars as f64 / (counted - overhead_tokens) as f64,
            sample: (sample.filler_chars, counted),
        })
    }

    /// Tokens of the request without filler: the system prompt, tool
    /// schemas, markers, image and instruction.
    pub fn overhead_tokens(&self) -> u64 {
        self.overhead_tokens
    }

    pub fn chars_per_token(&self) -> f64 {
        self.chars_per_token
    }
}

/// A recall request sized by the backend's token count. Its text is never
/// stored.
pub struct RecallPrompt {
    pub(in crate::capacity) observer: Option<super::PromptObserver>,
    mode: RecallMode,
    request: CompletionRequest,
    markers: Markers,
    counted_tokens: u64,
    counts: u32,
    /// Filler characters before each marker.
    marker_offsets: [usize; 4],
    filler_chars: usize,
    image: bool,
}

impl fmt::Debug for RecallPrompt {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RecallPrompt")
            .field("counted_tokens", &self.counted_tokens)
            .field("counts", &self.counts)
            .field("filler_chars", &self.filler_chars)
            .field("image", &self.image)
            .finish_non_exhaustive()
    }
}

impl RecallPrompt {
    /// Build a prompt of `target_tokens` minus at most 64 by the backend's
    /// count, with `markers`, in at most three counts.
    pub async fn build(
        provider: &OpenAiProvider,
        spec: &RecallSpec,
        calibration: &Calibration,
        markers: Markers,
        target_tokens: u64,
    ) -> Result<Self, OracleError> {
        Self::build_checked(provider, spec, calibration, markers, target_tokens, || {
            std::future::ready(Ok(()))
        })
        .await
    }

    pub(crate) async fn build_checked<F>(
        provider: &OpenAiProvider,
        spec: &RecallSpec,
        calibration: &Calibration,
        markers: Markers,
        target_tokens: u64,
        check: impl Fn() -> F,
    ) -> Result<Self, OracleError>
    where
        F: std::future::Future<Output = Result<(), OracleError>>,
    {
        let lowest = target_tokens.saturating_sub(SIZING_WINDOW_TOKENS);
        let aim = target_tokens.saturating_sub(SIZING_WINDOW_TOKENS / 2);
        let too_small = |counted| OracleError::Sizing {
            target: target_tokens,
            counted,
            counts: 0,
        };
        if aim <= calibration.overhead_tokens {
            return Err(too_small(calibration.overhead_tokens));
        }
        let mut chars_per_token = calibration.chars_per_token;
        let mut chars = ((aim - calibration.overhead_tokens) as f64 * chars_per_token) as usize;
        let mut counted = 0;
        let mut previous = calibration.sample;
        for counts in 1..=MAX_SIZING_COUNTS {
            let composed = Composed::new(provider, spec, &markers, chars, calibration.mode);
            check().await?;
            counted = count(provider, &composed.request, calibration.mode).await?;
            if (lowest..=target_tokens).contains(&counted) {
                return Ok(Self {
                    mode: calibration.mode,
                    observer: None,
                    request: composed.request,
                    markers,
                    counted_tokens: counted,
                    counts,
                    marker_offsets: composed.marker_offsets,
                    filler_chars: composed.filler_chars,
                    image: spec.image.is_some(),
                });
            }
            // The slope from the last count, starting with the calibration
            // sample's, follows a count that grows faster or slower than the
            // filler near the target.
            let (last_chars, last_tokens) = previous;
            if last_tokens != counted && last_chars != composed.filler_chars {
                chars_per_token = (composed.filler_chars as f64 - last_chars as f64)
                    / (counted as f64 - last_tokens as f64);
            }
            if !chars_per_token.is_finite() || chars_per_token <= 0.0 {
                chars_per_token = calibration.chars_per_token;
            }
            previous = (composed.filler_chars, counted);
            let change = (aim as f64 - counted as f64) * chars_per_token;
            chars = (composed.filler_chars as f64 + change).max(0.0) as usize;
        }
        Err(OracleError::Sizing {
            target: target_tokens,
            counted,
            counts: MAX_SIZING_COUNTS,
        })
    }

    pub(crate) fn full_context(&self) -> bool {
        self.mode == RecallMode::FullContext
    }

    pub(super) fn overlap(&self) -> bool {
        self.mode == RecallMode::Overlap
    }

    /// A copy of the request, to send.
    pub fn request(&self) -> CompletionRequest {
        self.request.clone()
    }

    pub fn markers(&self) -> &Markers {
        &self.markers
    }

    /// The prompt's size by the backend's token count.
    pub fn counted_tokens(&self) -> u64 {
        self.counted_tokens
    }

    /// The token counts sizing took after calibration.
    pub fn counts(&self) -> u32 {
        self.counts
    }

    /// Where each marker sits in the filler, from 0 at its start to 1 at its
    /// end.
    pub fn marker_positions(&self) -> [f64; 4] {
        self.marker_offsets.map(|offset| {
            if self.filler_chars == 0 {
                0.0
            } else {
                offset as f64 / self.filler_chars as f64
            }
        })
    }

    /// Whether the prompt carries the probe image.
    pub fn has_image(&self) -> bool {
        self.image
    }

    /// Whether the first four codes in `response` are this prompt's markers
    /// in order.
    pub fn recalled(&self, response: &str) -> bool {
        if self.overlap() {
            // Do not credit a marker dump at the start of the answer.
            // Allow labels and punctuation, as in the ordinary recall test.
            let Some(index) = response.find(&self.markers.0[0]) else {
                return false;
            };
            if response[..index].split_whitespace().count() < 180 {
                return false;
            }
        }
        self.markers.recalled(response)
    }
}

async fn count(
    provider: &OpenAiProvider,
    request: &CompletionRequest,
    mode: RecallMode,
) -> Result<u64, OracleError> {
    let count = provider.count_tokens(request).await?;
    if mode == RecallMode::FullContext {
        if count.exactness != quip_models::TokenCountExactness::BackendTextAndTools {
            return Err(OracleError::Backend(
                "The 1M trial requires exact token counts for text and tools.".into(),
            ));
        }
        if count
            .backend_max_model_len
            .is_some_and(|limit| limit < quip_types::FULL_CONTEXT_TOKENS)
        {
            return Err(OracleError::Backend(
                "The tokenizer reports a window below 1,048,576 tokens.".into(),
            ));
        }
    }
    Ok(count.input_tokens)
}

/// One composed request with about `chars` characters of filler.
struct Composed {
    request: CompletionRequest,
    filler_chars: usize,
    marker_offsets: [usize; 4],
}

#[test]
fn recall_uses_an_effort_the_model_can_count_and_generate() {
    use quip_models::{EndpointConfig, ProviderProfile, StreamLimits, catalog::ReasoningLevel};
    let spec = RecallSpec {
        system: String::new(),
        tools: Vec::new(),
        seed: 42,
        image: None,
    };
    let codes =
        Markers::from_codes(["CAFE-0001", "CAFE-0002", "CAFE-0003", "CAFE-0004"].map(String::from))
            .unwrap();
    for (model, expected) in [
        ("mistral-5-nano-standard", ReasoningLevel::Low),
        ("muse-glimmer-1-5-standard", ReasoningLevel::Low),
        ("qwen4-abliterated", ReasoningLevel::Off),
        (quip_models::catalog::CASCADE_ID, ReasoningLevel::Off),
    ] {
        for profile in [
            ProviderProfile::managed_omlx(model),
            ProviderProfile::managed_llama_cpp(model),
        ] {
            let provider = OpenAiProvider::new(
                EndpointConfig::new("http://127.0.0.1:1/v1/chat/completions").unwrap(),
                profile,
                StreamLimits::default(),
            )
            .unwrap();
            for mode in [
                RecallMode::Benchmark,
                RecallMode::FullContext,
                RecallMode::Overlap,
            ] {
                let prompt = Composed::new(&provider, &spec, &codes, 32, mode);
                assert_eq!(prompt.request.reasoning, Some(expected), "{model}");
            }
        }
    }
}

impl Composed {
    fn new(
        provider: &OpenAiProvider,
        spec: &RecallSpec,
        markers: &Markers,
        chars: usize,
        mode: RecallMode,
    ) -> Self {
        let filler = filler(spec.seed, chars);
        // Split at the word boundaries nearest a third and two thirds.
        let third = |share: usize| {
            let at = filler.len() * share / 3;
            filler[at..]
                .find(' ')
                .map_or(filler.len(), |space| at + space)
        };
        let cuts = [0, third(1), third(2), filler.len()];
        let mut text = String::with_capacity(filler.len() + 128);
        for (index, label) in LABELS.iter().enumerate() {
            text.push_str(&format!("Marker {label}: {}.\n", markers.0[index]));
            if let Some(&end) = cuts.get(index + 1) {
                let part = filler[cuts[index]..end].trim();
                if !part.is_empty() {
                    text.push_str(part);
                    text.push('\n');
                }
            }
        }
        let mut content = vec![UserContent::Text(text)];
        if let Some(image) = &spec.image {
            content.push(UserContent::Image(ImageSource::Inline {
                media_type: "image/png".into(),
                bytes: image.png().to_vec(),
            }));
        }
        let (instruction, output) = match mode {
            RecallMode::Benchmark => (INSTRUCTION, RECALL_OUTPUT_TOKENS),
            RecallMode::FullContext => (FULL_INSTRUCTION, quip_types::FULL_CONTEXT_OUTPUT),
            RecallMode::Overlap => (OVERLAP_INSTRUCTION, super::overlap::OUTPUT as u32),
        };
        content.push(UserContent::Text(instruction.into()));
        let mut messages = Vec::with_capacity(2);
        if !spec.system.is_empty() {
            messages.push(RequestMessage::System {
                content: spec.system.clone(),
            });
        }
        messages.push(RequestMessage::User { content });
        Self {
            request: CompletionRequest {
                messages,
                tools: spec.tools.clone(),
                reasoning: provider.profile().minimum_reasoning(),
                sampling: Some(Sampling {
                    temperature: 0.0,
                    top_p: 1.0,
                    top_k: None,
                }),
                max_output_tokens: Some(output),
                id_slot: None,
                ignore_eos: mode != RecallMode::FullContext
                    && provider.profile().protocol == ProviderProtocol::LlamaCpp,
            },
            filler_chars: filler.len(),
            marker_offsets: cuts,
        }
    }
}

/// The first whole words of the seeded word stream that fit in `chars`
/// characters, separated by single spaces.
fn filler(seed: u64, chars: usize) -> String {
    let mut random = SplitMix64(seed);
    let mut text = String::with_capacity(chars);
    loop {
        let word = WORDS[(random.next() % WORDS.len() as u64) as usize];
        let separator = usize::from(!text.is_empty());
        if text.len() + separator + word.len() > chars {
            return text;
        }
        if separator == 1 {
            text.push(' ');
        }
        text.push_str(word);
    }
}

/// A small deterministic generator for the filler's word choices.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }
}

#[cfg(test)]
pub(super) fn filler_for_tests(seed: u64, chars: usize) -> String {
    filler(seed, chars)
}
