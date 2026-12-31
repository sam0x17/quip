//! Filter the same draft on each tab. Inspect the attached chat separately
//! from unsaved preferences so a draft can never masquerade as a live count.
use super::{
    Effect, KeyEvent, Keymap, Line, MainRow, Modal, Mode, Modifier, Span, Style, grouped, oneshot,
    prompt, safe_text,
};
use crate::keymap::Action::{TuiEditorCursorLeft, TuiEditorCursorRight, TuiInputTab};
use quip_types::{PromptInspection, SessionId};
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Tab {
    #[default]
    All,
    Model,
    Prompt,
    Tools,
    Interface,
}

const TABS: [Tab; 5] = [
    Tab::All,
    Tab::Model,
    Tab::Prompt,
    Tab::Tools,
    Tab::Interface,
];
impl Tab {
    fn title(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Model => "Model",
            Self::Prompt => "Prompt & skills",
            Self::Tools => "Tools",
            Self::Interface => "Interface",
        }
    }

    pub(super) fn includes(self, row: MainRow) -> bool {
        use MainRow::*;
        self == Self::All
            || self
                == match row {
                    Model | Instances | Memory | Probe | Gpus | IdleUnload | OsReserve
                    | Backend | Context | Thinking | ModelThinking => Self::Model,
                    Prompt | InspectPrompt | AdvertisedSkills | RefreshPrompt | SkillDiscovery
                    | CodexSkills | ClaudeSkills | ClaudePluginSkills | UserSkills
                    | ProjectSkills | BuiltinSkills | SkillDirectories | DisabledSkills => {
                        Self::Prompt
                    }
                    Lightpanda | Agents | Gent | McpServers | Extensions | ResumeGoals => {
                        Self::Tools
                    }
                    Appearance | Interface | AutoUpdate | AutoRetry => Self::Interface,
                    Save | Close => return true,
                    Nested(section, _) => return self.includes(section.parent()),
                }
    }

    pub(super) fn pressed(self, keys: &Keymap, key: &KeyEvent) -> Option<Self> {
        let step = match keys.first_match(
            &[TuiEditorCursorLeft, TuiEditorCursorRight, TuiInputTab],
            key,
        )? {
            TuiEditorCursorLeft => TABS.len() - 1,
            _ => 1,
        };
        let index = TABS.iter().position(|tab| *tab == self)?;
        Some(TABS[(index + step) % TABS.len()])
    }

    pub(super) fn render(
        self,
        rows: &mut Vec<Line<'static>>,
        width: u16,
        accent: Style,
        muted: Style,
        keys: &Keymap,
    ) -> Vec<(usize, std::ops::Range<usize>, Self)> {
        let mut spans = vec![Span::raw(" ")];
        let mut hits = Vec::new();
        let mut x = 1;
        let space = usize::from(width).saturating_sub(1);
        let full = TABS.iter().map(|tab| tab.title().len() + 3).sum::<usize>();
        for tab in TABS {
            if space < full && tab != self {
                continue;
            }
            let label = if self == tab {
                format!("[{}]", tab.title())
            } else {
                format!(" {} ", tab.title())
            };
            let end = x + label.len();
            hits.push((rows.len(), x..end, tab));
            spans.push(Span::styled(
                label,
                if self == tab {
                    accent.add_modifier(Modifier::BOLD)
                } else {
                    muted
                },
            ));
            spans.push(Span::raw(" "));
            x = end + 1;
        }
        let hint = format!("{} to switch", keys.text(TuiInputTab));
        if x + hint.len() <= space && !keys.text(TuiInputTab).is_empty() {
            spans.push(Span::styled(hint, muted));
        }
        rows.push(Line::from(spans));
        hits
    }
}

#[derive(Default)]
pub(super) struct Inspection {
    rx: Option<oneshot::Receiver<Result<PromptInspection, String>>>,
    view: Option<PromptInspection>,
    error: Option<String>,
}

impl Inspection {
    pub(super) fn pending(&self) -> bool {
        self.rx.is_some()
    }
    pub(super) fn read(
        &mut self,
        id: Option<SessionId>,
        actions: &mpsc::Sender<crate::network::Action>,
    ) {
        if self.pending() {
            return;
        }
        *self = Self::default();
        let Some(session_id) = id else {
            self.error = Some("Send a message first to inspect this chat’s prompt.".into());
            return;
        };
        let (reply, rx) = oneshot::channel();
        if actions
            .try_send(crate::network::Action::InspectPrompt { session_id, reply })
            .is_ok()
        {
            self.rx = Some(rx);
        } else {
            self.error = Some("Chat busy. Refresh to try again.".into());
        }
    }
    pub(super) fn poll(&mut self) -> bool {
        let Some(rx) = self.rx.as_mut() else {
            return false;
        };
        match rx.try_recv() {
            Ok(Ok(view)) => self.view = Some(view),
            Ok(Err(error)) => self.error = Some(safe_text(&error)),
            Err(oneshot::error::TryRecvError::Empty) => return false,
            Err(_) => self.error = Some("Connection closed. Refresh to try again.".into()),
        }
        self.rx = None;
        true
    }
    pub(super) fn label(&self, skills: bool) -> String {
        let title = if skills {
            "Advertised skills"
        } else {
            "System prompt including skills"
        };
        let Some(view) = &self.view else {
            return title.to_owned();
        };
        let (label, count) = if skills {
            (
                format!("{title} ({})", view.skills.len()),
                view.skill_tokens,
            )
        } else {
            (title.to_owned(), view.tokens)
        };
        match count {
            Some(tokens) => format!("{label} · {} tokens", grouped(tokens)),
            None => format!("{label} · count unavailable"),
        }
    }
    pub(super) fn context(&self) -> Vec<String> {
        let status = if let Some(view) = &self.view {
            format!(
                "{} · {} · {}",
                safe_text(&view.source),
                safe_text(&view.model),
                safe_text(&view.token_note)
            )
        } else if self.pending() {
            "Reading the chat’s system prompt…".into()
        } else {
            self.error
                .clone()
                .unwrap_or_else(|| "Refresh to inspect this chat.".into())
        };
        vec![
            status,
            "Quip lists skill names and descriptions. It loads instructions when a skill is used."
                .into(),
        ]
    }
}

impl Modal {
    pub(super) fn switch_tab(&mut self, tab: Tab) -> Effect {
        if tab == self.tab {
            return Effect::Stay;
        }
        self.tab = tab;
        self.search = super::Editor::new();
        self.changed_search();
        self.error = None;
        if tab == Tab::Prompt {
            Effect::InspectPrompt
        } else {
            Effect::Stay
        }
    }
    fn tab_at(&self, column: u16, row: u16) -> Option<Tab> {
        if self.result.is_some() || !matches!(self.mode, Mode::Main) {
            return None;
        }
        let y = usize::try_from(i64::from(row) - self.body_origin).ok()?;
        self.tab_hits
            .iter()
            .find(|(line, range, _)| *line == y && range.contains(&usize::from(column)))
            .map(|&(_, _, tab)| tab)
    }

    pub(in crate::app) fn clickable_at(&self, column: u16, row: u16) -> bool {
        // Each GPU slider lies inside a clickable choice row.
        self.tab_at(column, row).is_some_and(|tab| tab != self.tab) || self.choice_at(row).is_some()
    }

    pub(in crate::app) fn click_at(&mut self, column: u16, row: u16) -> Effect {
        if let Some(tab) = self.tab_at(column, row) {
            return self.switch_tab(tab);
        }
        if self.click_gpu(column, row) {
            return Effect::Stay;
        }
        self.click(row)
    }
    pub(super) fn open_inspection(&mut self, skills: bool) -> Effect {
        let Some(view) = self.inspection.view.as_ref() else {
            return Effect::InspectPrompt;
        };
        let mut note = self.inspection.label(skills);
        let page = if skills {
            let mut text = String::new();
            for (i, skill) in view.skills.iter().enumerate() {
                text.push_str(&format!("{}. {}\n", i + 1, safe_text(skill)));
            }
            if text.is_empty() {
                text.push_str("No skills were advertised to this model.");
            }
            prompt::View::inspection(&text, "Skills in prompt order", note)
        } else {
            if (view.prompt.len() as u64) < view.prompt_bytes {
                note.push_str(&format!(
                    " · Showing {} of {} bytes",
                    grouped(view.prompt.len() as u64),
                    grouped(view.prompt_bytes)
                ));
            }
            prompt::View::inspection(&view.prompt, "System prompt", note)
        };
        self.show(Mode::Prompt(Box::new(page)));
        Effect::Stay
    }
}
