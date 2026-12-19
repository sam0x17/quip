//! The Codex models a chat lists and their knobs (EP §4.3.3, §5.3.4,
//! §5.6.2): which catalog entries Quip shows, the default model, the
//! effort, summary and verbosity a request sends, and the context choices.
//! Nothing here reads a credential.

use super::catalog::{
    CatalogEntry, CodexWindow, QuipDefault, ReasoningLevel, WindowConfig, default_model,
    is_plain_value, quip_default, window,
};
use super::layers::{CodexConfigView, LayerKind};

/// The fixed output figure for the compaction policy: the catalog has no
/// output limit, and requests omit `max_output_tokens` (EP §5.6.2 item 7).
pub const PROVIDER_MAX_OUTPUT: u64 = 128_000;

/// Context choices below a model's effective window (EP §5.6.2 item 6).
pub const SMALLER_CONTEXT_CHOICES: [u64; 2] = [65_536, 131_072];

/// The efforts a model without catalog metadata offers (EP §5.6.2 item 1).
pub const MINIMAL_EFFORTS: [&str; 3] = ["low", "medium", "high"];

/// `[providers.codex] reasoning_summary`, used when Codex's
/// `model_reasoning_summary` is not set.
pub const SUMMARY_VALUES: [&str; 4] = ["auto", "concise", "detailed", "none"];

/// One model a chat may select.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedModel {
    pub slug: String,
    /// Catalog metadata, when the catalog knows the slug.
    pub entry: Option<CatalogEntry>,
    /// A Responses Lite or code-mode-only model listed because of
    /// `untested_models` (EP §5.3.4).
    pub untested: bool,
}

impl ListedModel {
    /// The efforts it offers: the catalog's, else [`MINIMAL_EFFORTS`].
    pub fn efforts(&self) -> Vec<ReasoningLevel> {
        match &self.entry {
            Some(entry) => entry.efforts().into_iter().cloned().collect(),
            None => MINIMAL_EFFORTS
                .iter()
                .map(|effort| ReasoningLevel {
                    effort: (*effort).to_owned(),
                    description: String::new(),
                })
                .collect(),
        }
    }

    /// The model's window under Codex's formula.
    pub fn window(&self, config: &WindowConfig) -> CodexWindow {
        window(self.entry.as_ref(), config)
    }

    /// Whether it takes images; a model without metadata is text only.
    pub fn accepts_images(&self) -> bool {
        self.entry
            .as_ref()
            .is_some_and(CatalogEntry::accepts_images)
    }

    pub fn display_name(&self) -> String {
        self.entry
            .as_ref()
            .and_then(|entry| entry.display_name.clone())
            .filter(|name| !name.trim().is_empty() && !name.chars().any(char::is_control))
            .unwrap_or_else(|| self.slug.clone())
    }
}

/// What a chat lists, and the default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodexListing {
    pub models: Vec<ListedModel>,
    /// The slug a new chat uses.
    pub default: Option<String>,
    /// Where the default came from, for provenance.
    pub default_source: String,
    /// Codex's default replaced by a drivable model.
    pub default_note: Option<String>,
    /// Catalog models hidden because Quip can't drive them yet, for
    /// `quip provider show` (`codex.model_not_drivable`).
    pub not_drivable: Vec<String>,
    /// Explicit requests a pipe-only listing cannot put in its catalog.
    pub missing: Vec<String>,
}

/// The inputs of a listing.
pub struct ListingInput<'a> {
    pub view: &'a CodexConfigView,
    pub entries: &'a [CatalogEntry],
    /// The provider is OpenAI's (`name = "OpenAI"`), so its catalog applies.
    pub openai: bool,
    /// `[providers.codex] untested_models`.
    pub untested: bool,
    /// `[providers.codex] models`.
    pub extra: &'a [String],
    /// Through the Codex pipe: every catalog model is drivable, since Codex
    /// speaks each model's request shape, Responses Lite and code mode
    /// among them (CP §4.4, EP §5.3.4).
    pub pipe: bool,
    /// A ChatGPT login through the pipe: Codex's picker also shows the
    /// models an API key may not use, and its ChatGPT default applies.
    pub chatgpt: bool,
}

/// Lists a chat's models (EP §5.6.2 item 4): for OpenAI's provider, the
/// drivable catalog entries Codex's picker shows to an API key (to a
/// ChatGPT login with `chatgpt`), plus the configured model. Custom GPT
/// gateways also list visible API GPTs. Other providers list the configured
/// model. All add `[providers.codex] models`. A pipe-only route requires
/// catalog metadata, even for explicit names.
pub fn listing(input: &ListingInput<'_>) -> CodexListing {
    listing_with_gateway(input, false)
}

/// A custom provider configured with a catalog GPT can also serve the
/// API-visible GPT picker. With a companion pipe, only models requiring
/// Codex's request shape use it. Uncatalogued extras still go direct.
pub fn listing_with_gateway(input: &ListingInput<'_>, companion: bool) -> CodexListing {
    let mut listing = CodexListing::default();
    let find = |slug: &str| input.entries.iter().find(|entry| entry.slug == slug);
    let push = |listing: &mut CodexListing, slug: &str| {
        if listing.models.iter().any(|model| model.slug == slug)
            || listing.not_drivable.iter().any(|hidden| hidden == slug)
            || listing.missing.iter().any(|missing| missing == slug)
            || !is_model_slug(slug)
        {
            return;
        }
        let entry = find(slug).cloned();
        if input.pipe && entry.is_none() {
            listing.missing.push(slug.to_owned());
            return;
        }
        let drivable =
            input.pipe || companion || entry.as_ref().is_none_or(CatalogEntry::is_drivable);
        if !drivable && !input.untested {
            listing.not_drivable.push(slug.to_owned());
            return;
        }
        listing.models.push(ListedModel {
            slug: slug.to_owned(),
            entry,
            untested: !drivable,
        });
    };
    let configured = input.view.model().map(|(model, layer)| {
        let source = match layer.kind {
            LayerKind::Project => format!("model in {} (project)", layer.file),
            _ => format!("model in {}", layer.file),
        };
        (model.to_owned(), source)
    });
    let fallback = if input.pipe && input.chatgpt {
        QuipDefault {
            model: default_model(input.entries, Some(true)).chatgpt,
            replaced: None,
        }
    } else {
        quip_default(input.entries, input.untested || input.pipe || companion)
    };
    let gateway = gpt_gateway(input.view, input.entries);
    if input.openai || gateway {
        let mut sorted: Vec<&CatalogEntry> = input
            .entries
            .iter()
            .filter(|entry| input.openai || entry.slug.starts_with("gpt-"))
            .filter(|entry| entry.is_listed() && (input.chatgpt || entry.in_api()))
            .collect();
        sorted.sort_by_key(|entry| entry.priority.unwrap_or(i64::MAX));
        for entry in sorted {
            push(&mut listing, &entry.slug);
        }
    }
    if let Some((model, _)) = &configured {
        push(&mut listing, model);
    }
    for model in input.extra {
        push(&mut listing, model);
    }
    let listed =
        |slug: &str, listing: &CodexListing| listing.models.iter().any(|model| model.slug == slug);
    match &configured {
        Some((model, source)) if listed(model, &listing) => {
            listing.default = Some(model.clone());
            listing.default_source = source.clone();
        }
        configured => {
            if let Some(entry) = fallback.model
                && (input.openai
                    || (!gateway && !input.pipe)
                    || (configured.is_none() && input.extra.is_empty())
                    || listed(&entry.slug, &listing))
            {
                if !listed(&entry.slug, &listing) {
                    push(&mut listing, &entry.slug);
                }
                if listed(&entry.slug, &listing) {
                    listing.default = Some(entry.slug.clone());
                    listing.default_source = "Codex's default".into();
                    listing.default_note = fallback.note();
                }
            }
            if listing.default.is_none() {
                listing.default = listing.models.first().map(|model| model.slug.clone());
                listing.default_source = "the first listed model".into();
            }
            if let Some((model, _)) = configured
                && listing.not_drivable.contains(model)
                && let Some(default) = &listing.default
            {
                listing.default_note = Some(format!(
                    "{model} uses a tool format Quip doesn't support yet; using {default}"
                ));
            }
        }
    }
    listing
}

/// Require an actual catalog match in a non-project configuration.
/// Local providers and arbitrary model aliases keep their own model list.
pub fn gpt_gateway(view: &CodexConfigView, entries: &[CatalogEntry]) -> bool {
    let Some((slug, layer)) = view.model() else {
        return false;
    };
    if layer.kind == LayerKind::Project || !slug.starts_with("gpt-") {
        return false;
    }
    let provider = super::provider::effective_provider(view);
    provider.configured
        && !super::provider::BUILTIN_PROVIDERS.contains(&provider.id.as_str())
        && entries
            .iter()
            .any(|entry| entry.slug == slug && entry.in_api() && entry.is_listed())
}

/// A model id Quip lists: printable, without spaces or control
/// characters, at most 128 bytes.
pub fn is_model_slug(slug: &str) -> bool {
    (1..=128).contains(&slug.len())
        && slug
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'"' | b'\\'))
}

/// What a request on one model sends besides the chat's effort.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodexKnobs {
    /// The effort when the chat chose none: Codex's
    /// `model_reasoning_effort` when the model offers it, else the
    /// catalog's `default_reasoning_level`.
    pub default_effort: Option<String>,
    /// `reasoning.summary`, only for a model whose catalog entry supports
    /// summaries, and never `none`.
    pub summary: Option<String>,
    /// `text.verbosity`, only when the catalog marks `support_verbosity`.
    pub verbosity: Option<String>,
}

/// The knobs for `model` (EP §4.3.3). `quip_summary` is
/// `[providers.codex] reasoning_summary`.
pub fn knobs(view: &CodexConfigView, model: &ListedModel, quip_summary: &str) -> CodexKnobs {
    let reasoning = view.reasoning();
    let efforts = model.efforts();
    let offered = |effort: &str| efforts.iter().any(|level| level.effort == effort);
    let default_effort = reasoning
        .effort
        .filter(|effort| offered(effort))
        .or_else(|| {
            model
                .entry
                .as_ref()
                .and_then(|entry| entry.default_reasoning_level.as_deref())
                .filter(|effort| offered(effort))
        })
        .map(str::to_owned);
    let summary = model
        .entry
        .as_ref()
        .filter(|entry| entry.supports_summaries() && !entry.efforts().is_empty())
        .and_then(|_| {
            reasoning
                .summary
                .filter(|summary| SUMMARY_VALUES.contains(summary))
                .or(Some(quip_summary).filter(|summary| SUMMARY_VALUES.contains(summary)))
        })
        .filter(|summary| *summary != "none")
        .map(str::to_owned);
    let verbosity = model
        .entry
        .as_ref()
        .filter(|entry| entry.support_verbosity == Some(true))
        .and_then(|entry| {
            reasoning
                .verbosity
                .or(entry.default_verbosity.as_deref())
                .filter(|verbosity| matches!(*verbosity, "low" | "medium" | "high"))
        })
        .map(str::to_owned);
    CodexKnobs {
        default_effort,
        summary,
        verbosity,
    }
}

/// A model's context choices (EP §5.6.2 item 6): [`SMALLER_CONTEXT_CHOICES`]
/// below the effective window, then the effective window, which is the
/// default.
pub fn context_choices(window: &CodexWindow) -> Vec<u64> {
    let mut choices: Vec<u64> = SMALLER_CONTEXT_CHOICES
        .into_iter()
        .filter(|choice| *choice < window.effective)
        .collect();
    choices.push(window.effective);
    choices
}

/// Codex's compaction threshold at a ceiling: its `auto` at the effective
/// window, scaled to 90% of a smaller ceiling as Codex caps `auto` at 90% of
/// the window.
pub fn cli_trigger(window: &CodexWindow, ceiling: u64) -> u64 {
    if ceiling >= window.effective {
        window.auto_compact
    } else {
        window
            .auto_compact
            .min(u64::try_from(u128::from(ceiling) * 9 / 10).unwrap_or(u64::MAX))
    }
}

/// Whether a configuration keyword may be echoed in a label.
pub fn printable_value(value: &str) -> &str {
    if is_plain_value(value) {
        value
    } else {
        "<value>"
    }
}
