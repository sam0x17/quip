//! The context policy page: `[context]`'s automatic compaction and the
//! budgets it keeps, beside the values the daemon uses with the saved ones,
//! and `[images] block_images`, which keeps images out of the context.
//! Automatic compaction and Block images save at once; the budgets save
//! with the draft.

use super::{Field, ListPage, Modal, Mode, Setting, checkbox};
use crate::app::models::grouped;
use quip_types::{
    ContextBudget, ContextClamp, ContextPolicyView, ContextPreferences,
    MAX_CONTEXT_OVERRIDE_TOKENS, ReasoningSettings,
};

/// Two immediate settings, four compaction budgets, three Qwen controls and Back.
pub(super) const ROWS: usize = 10;
const RECONSTRUCTION: usize = 4;
const RECENT_TOOLS: usize = 5;
pub(super) const LOOP_GUARD: usize = 7;

#[derive(Clone, Copy)]
pub(super) enum ReasoningLimit {
    Budget,
    Window,
}

impl ReasoningLimit {
    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Budget => {
                "Local Qwen thinking % of output (1–99, 0 unlimited, empty restores 75)"
            }
            Self::Window => "llama.cpp loop window in bytes (4096–32768, empty restores 8192)",
        }
    }

    pub(super) fn value(self, settings: ReasoningSettings) -> String {
        match self {
            Self::Budget => settings.budget_percent.to_string(),
            Self::Window => settings.loop_window_bytes.to_string(),
        }
    }

    pub(super) fn set(
        self,
        settings: &mut ReasoningSettings,
        input: &str,
    ) -> Result<(), &'static str> {
        let input = input.trim();
        let mut next = *settings;
        let defaults = ReasoningSettings::default();
        let error = "Enter a whole number or leave empty for the default.";
        if !input.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(error);
        }
        match self {
            Self::Budget => {
                next.budget_percent = if input.is_empty() {
                    defaults.budget_percent
                } else {
                    input.parse().map_err(|_| error)?
                }
            }
            Self::Window => {
                next.loop_window_bytes = if input.is_empty() {
                    defaults.loop_window_bytes
                } else {
                    input.parse().map_err(|_| error)?
                }
            }
        }
        next.validate()?;
        *settings = next;
        Ok(())
    }
}

const BUDGET_ERROR: &str = "Enter a whole number from 1 to 16,777,216, or leave empty for auto.";

#[derive(Clone, Copy)]
pub(super) enum Budget {
    Reserve,
    KeepRecent,
    Reconstruction,
    RecentTools,
}

impl Budget {
    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Reserve => "Tokens kept free for the reply and compaction (empty restores auto)",
            Self::KeepRecent => "Recent tokens kept verbatim when compacting (empty restores auto)",
            Self::Reconstruction => "Target tokens after compaction (empty uses 1/8 of the window)",
            Self::RecentTools => "Total tokens for the last three tool calls (empty restores auto)",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Reserve => "Reserve tokens",
            Self::KeepRecent => "Recent tail tokens",
            Self::Reconstruction => "Reconstruction target (tokens)",
            Self::RecentTools => "Recent tool tokens",
        }
    }

    pub(super) fn get(self, context: &ContextPreferences) -> Option<u64> {
        match self {
            Self::Reserve => context.reserve_tokens,
            Self::KeepRecent => context.keep_recent_tokens,
            Self::Reconstruction => context.reconstruction_tokens,
            Self::RecentTools => context.recent_tool_tokens,
        }
    }

    /// Reads a whole number of tokens, or nothing for automatic sizing.
    pub(super) fn set(
        self,
        context: &mut ContextPreferences,
        input: &str,
    ) -> Result<(), &'static str> {
        let input = input.trim();
        let tokens = if input.is_empty() {
            None
        } else {
            let tokens = input
                .parse::<u64>()
                .ok()
                .filter(|tokens| {
                    input.bytes().all(|byte| byte.is_ascii_digit())
                        && (1..=MAX_CONTEXT_OVERRIDE_TOKENS).contains(tokens)
                })
                .ok_or(BUDGET_ERROR)?;
            Some(tokens)
        };
        match self {
            Self::Reserve => context.reserve_tokens = tokens,
            Self::KeepRecent => context.keep_recent_tokens = tokens,
            Self::Reconstruction => context.reconstruction_tokens = tokens,
            Self::RecentTools => context.recent_tool_tokens = tokens,
        }
        Ok(())
    }

    fn view(self, policy: &ContextPolicyView) -> Option<ContextBudget> {
        match self {
            Self::Reserve => Some(policy.reserve),
            Self::KeepRecent => Some(policy.keep_recent),
            Self::Reconstruction => policy.reconstruction,
            Self::RecentTools => policy.recent_tools,
        }
    }

    /// The row: the configured value, or `auto`, and the tokens the daemon
    /// uses when they are known for that value.
    fn row(self, context: &ContextPreferences, policy: Option<&ContextPolicyView>) -> String {
        let view = policy.and_then(|policy| self.view(policy));
        let value = match (self.get(context), view) {
            (None, Some(view)) if view.configured.is_none() => {
                format!("auto ({})", grouped(view.tokens))
            }
            (None, _) => "auto".into(),
            // The daemon's numbers describe the saved value, so they show
            // only while the draft keeps it.
            (Some(tokens), Some(view)) if view.configured == Some(tokens) => {
                let used = grouped(view.tokens);
                match view.clamp {
                    None => grouped(tokens),
                    Some(ContextClamp::Backend) => {
                        format!("{} (clamped to {used} for this backend)", grouped(tokens))
                    }
                    Some(ContextClamp::SystemPrompt) => format!(
                        "{} (clamped to {used} to fit the system prompt)",
                        grouped(tokens)
                    ),
                    Some(ContextClamp::Unknown) => {
                        format!("{} (clamped to {used})", grouped(tokens))
                    }
                }
            }
            (Some(tokens), _) => grouped(tokens),
        };
        format!("{}: {value}", self.label())
    }
}

/// The main page's row.
pub(super) fn row(context: &ContextPreferences) -> String {
    if context.auto_compaction {
        "Context policy: automatic compaction"
    } else {
        "Context policy: compaction off"
    }
    .into()
}

/// What every request carries before history, when the daemon reports it.
pub(super) fn fixed_line(policy: &ContextPolicyView) -> Option<String> {
    let tokens = policy.fixed_tokens?;
    let source = if policy.fixed_counted {
        "counted"
    } else {
        "estimated"
    };
    Some(format!(
        "System prompt and tools: {} tokens ({source})",
        grouped(tokens)
    ))
}

impl Modal {
    pub(super) fn context_page(&self) -> ListPage {
        let profile = self.live.profile.as_ref();
        let policy = profile.and_then(|profile| profile.context_policy.as_ref());
        let mut context = Vec::new();
        if let Some(profile) = profile {
            let limit = format!("Effective limit {} tokens", grouped(profile.context_tokens));
            // The opening profile supplies the threshold even when disabled.
            // Its switch can predate a change or rollback in this panel.
            context.push(match policy {
                Some(policy) if self.shown.flag(Setting::AutoCompact) => format!(
                    "{limit} · compaction starts at {}",
                    grouped(policy.trigger_tokens)
                ),
                Some(_) => format!("{limit} · automatic compaction off"),
                None => limit,
            });
        }
        context.extend(policy.and_then(fixed_line));
        let draft = &self.draft.context;
        let reasoning = self.draft.reasoning;
        let budget = match reasoning.budget_percent {
            0 => "unlimited".into(),
            percent => format!("{percent}% of output"),
        };
        let flag = |setting: Setting| checkbox(setting.label(), self.shown.flag(setting));
        ListPage {
            title: "Context policy".into(),
            context,
            options: vec![
                flag(Setting::AutoCompact),
                flag(Setting::BlockImages),
                Budget::Reserve.row(draft, policy),
                Budget::KeepRecent.row(draft, policy),
                Budget::Reconstruction.row(draft, policy),
                Budget::RecentTools.row(draft, policy),
                format!("Local Qwen thinking budget: {budget}"),
                checkbox("llama.cpp loop guard", reasoning.loop_guard),
                format!(
                    "llama.cpp loop window: {} bytes",
                    grouped(reasoning.loop_window_bytes.into())
                ),
                "Back to settings".into(),
            ],
            note: match self.selected {
                RECONSTRUCTION => Some(
                    "Auto targets 1/8 of the window for history. Required messages can exceed it. The system prompt and tools use additional space.".into(),
                ),
                RECENT_TOOLS => Some(
                    "The last three calls share this limit. Larger results stay available in saved history.".into(),
                ),
                _ => self.preference_note(),
            },
        }
    }

    /// Enter on a row other than the checkboxes, which toggle.
    pub(super) fn select_context_option(&mut self) {
        match self.selected {
            2 => self.edit(Field::Budget(Budget::Reserve)),
            3 => self.edit(Field::Budget(Budget::KeepRecent)),
            RECONSTRUCTION => self.edit(Field::Budget(Budget::Reconstruction)),
            RECENT_TOOLS => self.edit(Field::Budget(Budget::RecentTools)),
            6 => self.edit(Field::Reasoning(ReasoningLimit::Budget)),
            8 => self.edit(Field::Reasoning(ReasoningLimit::Window)),
            _ => self.show(Mode::Main),
        }
    }
}
