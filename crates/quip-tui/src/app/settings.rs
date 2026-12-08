use crate::{
    editor::Editor,
    settings::{Draft, ModelSummary, Session, Snapshot, Source},
    transcript::safe_text,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use quip_runtime::RuntimePaths;
use quip_types::DisplayProfile;
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::{collections::HashSet, path::PathBuf, sync::Arc};
use tokio::sync::oneshot;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const SELECT_HINT: &[(&str, &str)] = &[
    ("↑↓", "navigate"),
    ("enter", "select"),
    ("escape/ctrl+c", "cancel"),
];
const EDIT_HINT: &[(&str, &str)] = &[
    ("enter", "submit"),
    ("shift+enter", "newline"),
    ("escape/ctrl+c", "cancel"),
];
const MODEL_TITLE: &str = "Model for all Quip agents";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    Stay,
    Close,
    Appearance,
}

pub(super) struct Outcome {
    pub message: String,
    pub close: bool,
    pub profile: Option<DisplayProfile>,
}

pub(super) struct Modal {
    path: PathBuf,
    session: Arc<dyn Session>,
    models: Vec<ModelSummary>,
    original: Draft,
    draft: Draft,
    selected: usize,
    mode: Mode,
    external_alias: Option<String>,
    error: Option<String>,
    result: Option<oneshot::Receiver<Outcome>>,
}

enum Mode {
    Main,
    Model,
    Unavailable(&'static str, &'static str),
    Toggle(BooleanSetting),
    Edit(Box<Edit>),
}

#[derive(Clone, Copy)]
enum BooleanSetting {
    Lightpanda,
    Codex,
    Claude,
}

#[derive(Clone, Copy)]
enum Field {
    Prompt,
    Directories,
    ModelAlias,
}

struct Edit {
    field: Field,
    initial: String,
    editor: Editor,
}

impl Field {
    fn title(self) -> &'static str {
        match self {
            Self::Prompt => {
                "System instructions appended to Quip's default prompt (empty restores default)"
            }
            Self::Directories => "Additional skill directories, one absolute path per line",
            Self::ModelAlias => "Model alias served by the external inference backend",
        }
    }
}

impl Modal {
    pub(super) fn open(
        source: &dyn Source,
        paths: &RuntimePaths,
        profile: Option<&DisplayProfile>,
    ) -> Result<Self, String> {
        let Snapshot {
            draft,
            models,
            session,
        } = source.open(paths)?;
        Ok(Self {
            path: paths.config.join("settings.toml"),
            original: draft.clone(),
            draft,
            models,
            session,
            selected: 0,
            mode: Mode::Main,
            external_alias: profile.map(|profile| profile.model.clone()),
            error: None,
            result: None,
        })
    }

    pub(super) fn pending(&self) -> bool {
        self.result.is_some()
    }

    pub(super) fn take_outcome(&mut self) -> Option<Outcome> {
        use oneshot::error::TryRecvError;
        let outcome = match self.result.as_mut()?.try_recv() {
            Ok(outcome) => outcome,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Closed) => Outcome {
                message: "Settings operation stopped. Inspect the saved revision before retrying."
                    .into(),
                close: false,
                profile: None,
            },
        };
        self.result = None;
        if !outcome.close {
            self.error = Some(outcome.message.clone());
        }
        Some(outcome)
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Effect {
        if self.pending() {
            return Effect::Stay;
        }
        self.error = None;
        let controls = key.modifiers;
        let cancel = key.code == KeyCode::Esc
            || (controls.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c'));
        if cancel {
            if matches!(self.mode, Mode::Main) {
                return Effect::Close;
            }
            self.show(Mode::Main);
            return Effect::Stay;
        }
        if let Mode::Edit(edit) = &mut self.mode {
            if edit.key(key) {
                self.finish_edit();
            }
            return Effect::Stay;
        }

        let choose = matches!(key.code, KeyCode::Enter | KeyCode::Char('\n'));
        let step = match key.code {
            KeyCode::Up | KeyCode::Char('k') => -1,
            KeyCode::Down | KeyCode::Char('j') => 1,
            _ => 0,
        };
        let size = match self.mode {
            Mode::Main => 11,
            Mode::Model => self.models.len() + usize::from(self.draft.model_alias.is_some()),
            Mode::Toggle(_) => 2,
            Mode::Unavailable(..) => 1,
            Mode::Edit(_) => unreachable!(),
        };
        self.selected = self.selected.saturating_add_signed(step).min(size - 1);
        if !choose {
            return Effect::Stay;
        }

        match self.mode {
            Mode::Main => match self.selected {
                0 if self.models.is_empty() && self.draft.model_alias.is_none() => self.show(
                    Mode::Unavailable(MODEL_TITLE, "No inference model is available."),
                ),
                0 => self.show(Mode::Model),
                1 => self.show(Mode::Unavailable(
                    "Separate model copies in RAM; each copy needs its own memory budget",
                    "Separate model copies are controlled by the external inference backend.",
                )),
                2 => self.show(Mode::Unavailable(
                    "Idle seconds before unloading (0 keeps models loaded)",
                    "Idle unloading is controlled by the external inference backend.",
                )),
                3 if self.draft.lightpanda.is_some() => {
                    self.show(Mode::Toggle(BooleanSetting::Lightpanda))
                }
                3 => self.show(Mode::Unavailable(
                    "Enable Lightpanda web search and browsing",
                    "Configure the Lightpanda executable in settings.toml.",
                )),
                4 => self.edit(Field::Prompt),
                5 => self.show(Mode::Toggle(BooleanSetting::Codex)),
                6 => self.show(Mode::Toggle(BooleanSetting::Claude)),
                7 => self.edit(Field::Directories),
                8 => self.save(),
                9 => return Effect::Appearance,
                10 => return Effect::Close,
                _ => unreachable!(),
            },
            Mode::Model if self.selected == self.models.len() => self.edit(Field::ModelAlias),
            Mode::Model => {
                self.error =
                    Some("Selecting catalog weights requires a managed inference backend.".into());
            }
            Mode::Toggle(setting) => {
                let enabled = self.selected == 0;
                match setting {
                    BooleanSetting::Lightpanda => self.draft.lightpanda = Some(enabled),
                    BooleanSetting::Codex => self.draft.codex_skills = enabled,
                    BooleanSetting::Claude => self.draft.claude_skills = enabled,
                }
                self.show(Mode::Main);
            }
            Mode::Unavailable(..) => self.show(Mode::Main),
            Mode::Edit(_) => unreachable!(),
        }
        Effect::Stay
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Mode::Edit(edit) = &mut self.mode {
            if matches!(edit.field, Field::ModelAlias) && text.contains(['\r', '\n']) {
                self.error = Some("Enter a single model alias.".into());
            } else if let Err(error) = edit.editor.insert(text) {
                self.error = Some(error.to_string());
            } else {
                self.error = None;
            }
        }
    }

    fn show(&mut self, mode: Mode) {
        self.mode = mode;
        self.selected = 0;
    }

    fn edit(&mut self, field: Field) {
        let value = match field {
            Field::Prompt => self.draft.system_prompt.clone(),
            Field::Directories => self
                .draft
                .additional_skill_dirs
                .iter()
                .map(|path| path.to_string_lossy())
                .collect::<Vec<_>>()
                .join("\n"),
            Field::ModelAlias => self.model_alias().unwrap_or_default().to_owned(),
        };
        let mut editor = Editor::new();
        if let Err(error) = editor.set_text(&value) {
            self.error = Some(error.to_string());
            return;
        }
        self.show(Mode::Edit(Box::new(Edit {
            field,
            initial: editor.text().to_owned(),
            editor,
        })));
    }

    fn finish_edit(&mut self) {
        let Mode::Edit(edit) = &self.mode else {
            return;
        };
        let value = edit.editor.text();
        if value == edit.initial {
            self.show(Mode::Main);
            return;
        }
        let mut candidate = self.draft.clone();
        match edit.field {
            Field::Prompt => candidate.system_prompt = value.to_owned(),
            Field::Directories => {
                let mut seen = HashSet::new();
                candidate.additional_skill_dirs = value
                    .lines()
                    .map(str::trim)
                    .filter(|path| !path.is_empty() && seen.insert(*path))
                    .map(PathBuf::from)
                    .collect();
            }
            Field::ModelAlias => {
                candidate.model_alias = Some(value.trim().to_owned());
            }
        }
        if let Err(error) = self.session.validate(&candidate) {
            self.error = Some(error);
            return;
        }
        self.draft = candidate;
        self.show(Mode::Main);
    }

    fn model_alias(&self) -> Option<&str> {
        self.draft
            .model_alias
            .as_deref()
            .or(self.external_alias.as_deref())
    }

    fn model_options(&self) -> Vec<String> {
        let model = self.model_alias();
        let mut options: Vec<_> = self
            .models
            .iter()
            .map(|entry| {
                let current = if model == Some(entry.id) {
                    " (current)"
                } else {
                    ""
                };
                format!("{}{current}", entry.name)
            })
            .collect();
        if self.draft.model_alias.is_some() {
            options.push("Edit external model alias".into());
        }
        options
    }

    fn main_options(&self) -> Vec<String> {
        let dirty = self.original != self.draft;
        let model = self.model_alias().unwrap_or("none");
        let display_model = self
            .models
            .iter()
            .find(|entry| entry.id == model)
            .map_or(model, |entry| entry.name);
        let prompt = &self.draft.system_prompt;
        let prompt = if prompt.is_empty() {
            "none".into()
        } else {
            format!("{} characters", prompt.chars().count())
        };
        let enabled = |source| {
            if self.draft.skills_enabled && source {
                "enabled"
            } else {
                "disabled"
            }
        };
        vec![
            format!("Model: {display_model}"),
            "Separate model instances: external backend".into(),
            "Unload after idle: external backend".into(),
            self.draft.lightpanda.map_or_else(
                || "Lightpanda: not configured".into(),
                |value| format!("Lightpanda: {}", if value { "enabled" } else { "disabled" }),
            ),
            format!("System prompt additions: {prompt}"),
            format!("Codex skills: {}", enabled(self.draft.codex_skills)),
            format!("Claude skills: {}", enabled(self.draft.claude_skills)),
            format!(
                "Additional skill directories: {}",
                self.draft.additional_skill_dirs.len()
            ),
            if dirty {
                "Save and apply changes"
            } else {
                "Apply saved settings / reload resources"
            }
            .into(),
            "Pi appearance and session preferences".into(),
            if dirty {
                "Discard changes and close"
            } else {
                "Close"
            }
            .into(),
        ]
    }

    pub(super) fn rows(
        &self,
        width: u16,
        height: u16,
        accent: Style,
        muted: Style,
    ) -> (Vec<Line<'static>>, Option<(u16, u16)>) {
        let mut rows = vec![Line::raw("")];
        let mut cursor = None;
        if self.pending() {
            push_text(
                &mut rows,
                "Applying shared Quip settings...",
                " ",
                width,
                accent,
            );
        } else {
            match &self.mode {
                Mode::Main | Mode::Model | Mode::Toggle(_) => {
                    let options = match &self.mode {
                        Mode::Main => {
                            let title = if self.original == self.draft {
                                "Quip settings"
                            } else {
                                "Quip settings (unsaved changes)"
                            };
                            push_text(
                                &mut rows,
                                title,
                                " ",
                                width,
                                accent.add_modifier(Modifier::BOLD),
                            );
                            push_text(
                                &mut rows,
                                &self.path.to_string_lossy(),
                                " ",
                                width,
                                accent.add_modifier(Modifier::BOLD),
                            );
                            self.main_options()
                        }
                        Mode::Model => {
                            push_text(
                                &mut rows,
                                MODEL_TITLE,
                                " ",
                                width,
                                accent.add_modifier(Modifier::BOLD),
                            );
                            self.model_options()
                        }
                        Mode::Toggle(setting) => {
                            let title = match setting {
                                BooleanSetting::Lightpanda => {
                                    "Enable Lightpanda web search and browsing"
                                }
                                BooleanSetting::Codex => {
                                    "Discover global Codex skills; full instructions load only when used"
                                }
                                BooleanSetting::Claude => {
                                    "Discover global Claude skills; full instructions load only when used"
                                }
                            };
                            push_text(
                                &mut rows,
                                title,
                                " ",
                                width,
                                accent.add_modifier(Modifier::BOLD),
                            );
                            vec!["Enabled".into(), "Disabled".into()]
                        }
                        _ => unreachable!(),
                    };
                    rows.push(Line::raw(""));
                    let visible = usize::from(height)
                        .saturating_sub(rows.len() + 6)
                        .clamp(1, 10);
                    let start = self
                        .selected
                        .saturating_sub(visible / 2)
                        .min(options.len().saturating_sub(visible));
                    for (index, option) in options.iter().enumerate().skip(start).take(visible) {
                        let (marker, style) = if index == self.selected {
                            (" → ", accent)
                        } else {
                            ("   ", Style::default())
                        };
                        push_text(&mut rows, option, marker, width, style);
                    }
                    if options.len() > visible {
                        rows.push(Line::styled(
                            format!("  ({}/{})", self.selected + 1, options.len()),
                            muted,
                        ));
                    }
                    rows.push(Line::raw(""));
                    rows.push(hint(SELECT_HINT, muted));
                }
                Mode::Unavailable(title, explanation) => {
                    push_text(&mut rows, title, " ", width, accent);
                    rows.push(Line::raw(""));
                    push_text(&mut rows, explanation, " ", width, muted);
                    rows.push(Line::raw(""));
                    rows.push(hint(&[("escape/ctrl+c", "cancel")], muted));
                }
                Mode::Edit(edit) => {
                    push_text(&mut rows, edit.field.title(), " ", width, accent);
                    rows.push(Line::raw(""));
                    let max_rows = height.saturating_sub(rows.len() as u16 + 6).clamp(1, 8);
                    let single = matches!(edit.field, Field::ModelAlias);
                    let width = width.saturating_sub(if single { 3 } else { 1 }).max(1);
                    let edit_view = edit
                        .editor
                        .display(width, if single { 1 } else { max_rows });
                    let start = rows.len() as u16;
                    for line in edit_view.lines {
                        rows.push(Line::raw(if single { format!("> {line}") } else { line }));
                    }
                    cursor = Some((
                        edit_view.cursor.0 + if single { 2 } else { 0 },
                        start + edit_view.cursor.1,
                    ));
                    rows.push(Line::raw(""));
                    rows.push(hint(EDIT_HINT, muted));
                }
            }
        }
        if let Some(error) = &self.error {
            rows.push(Line::raw(""));
            push_text(&mut rows, error, " ", width, muted);
        }
        rows.push(Line::raw(""));
        (rows, cursor)
    }

    fn save(&mut self) {
        let session = Arc::clone(&self.session);
        let draft = (self.draft != self.original).then(|| self.draft.clone());
        let (sender, receiver) = oneshot::channel();
        self.result = Some(receiver);
        tokio::spawn(async move {
            let outcome = match session.save(draft).await {
                Ok(applied) => Outcome {
                    message: applied.message,
                    close: true,
                    profile: applied.profile,
                },
                Err(message) => Outcome {
                    message,
                    close: false,
                    profile: None,
                },
            };
            let _ = sender.send(outcome);
        });
    }
}

impl Edit {
    fn key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let insert_line = !matches!(self.field, Field::ModelAlias)
            && (key.modifiers.contains(KeyModifiers::SHIFT) || alt);
        let width = self.editor.layout_width();
        match key.code {
            KeyCode::Enter if insert_line => {
                let _ = self.editor.insert("\n");
            }
            KeyCode::Enter => return true,
            KeyCode::Up => self.editor.navigate_up(width),
            KeyCode::Down => self.editor.navigate_down(width),
            KeyCode::Left if ctrl || alt => self.editor.word_left(),
            KeyCode::Right if ctrl || alt => self.editor.word_right(),
            KeyCode::Left => self.editor.left(),
            KeyCode::Right => self.editor.right(),
            KeyCode::Char('a') if ctrl => self.editor.home(),
            KeyCode::Char('e') if ctrl => self.editor.end(),
            KeyCode::Char('u') if ctrl => self.editor.kill_to_start(),
            KeyCode::Char('k') if ctrl => self.editor.kill_to_end(),
            KeyCode::Char('w') if ctrl => self.editor.kill_word_left(),
            KeyCode::Char('d') if ctrl => self.editor.delete(),
            KeyCode::Char('y') if ctrl => {
                let _ = self.editor.yank();
            }
            KeyCode::Home => self.editor.home(),
            KeyCode::End => self.editor.end(),
            KeyCode::Backspace => self.editor.backspace(),
            KeyCode::Delete => self.editor.delete(),
            KeyCode::Char(ch) if !ctrl && !alt => {
                let _ = self.editor.type_character(ch);
            }
            _ => {}
        }
        false
    }
}

fn hint(entries: &[(&'static str, &'static str)], muted: Style) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for (index, &(key, action)) in entries.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(key, muted));
        spans.push(Span::raw(format!(" {action}")));
    }
    Line::from(spans)
}

fn push_text(rows: &mut Vec<Line<'static>>, text: &str, prefix: &str, width: u16, style: Style) {
    let body_width = usize::from(width).saturating_sub(prefix.width() + 1).max(1);
    let text = safe_text(text);
    for line in text.lines() {
        let mut rendered = prefix.to_owned();
        let mut used = 0;
        for grapheme in line.graphemes(true) {
            let columns = grapheme.width();
            if used + columns > body_width && used > 0 {
                rows.push(padded_text(rendered, style));
                rendered = " ".repeat(prefix.width());
                used = 0;
            }
            rendered.push_str(grapheme);
            used += columns;
        }
        rows.push(padded_text(rendered, style));
    }
}

fn padded_text(text: String, style: Style) -> Line<'static> {
    match text.strip_prefix(' ') {
        Some(content) => Line::from(vec![
            Span::raw(" "),
            Span::styled(content.to_owned(), style),
        ]),
        None => Line::styled(text, style),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Applied, SaveFuture};
    use std::sync::Mutex;

    struct Host {
        initial: Draft,
        session: Arc<HostSession>,
    }

    struct HostSession {
        saved: Mutex<Vec<Option<Draft>>>,
        fail: bool,
    }

    impl Source for Host {
        fn open(&self, _paths: &RuntimePaths) -> Result<Snapshot, String> {
            Ok(Snapshot {
                draft: self.initial.clone(),
                models: vec![
                    ModelSummary {
                        id: "qwen4-abliterated",
                        name: "Qwen4 35B A3B Uncensored (8-bit)",
                    },
                    ModelSummary {
                        id: "qwen4-standard",
                        name: "Qwen4 35B A3B Standard (8-bit)",
                    },
                ],
                session: self.session.clone(),
            })
        }
    }

    impl Session for HostSession {
        fn validate(&self, draft: &Draft) -> Result<(), String> {
            if draft
                .additional_skill_dirs
                .iter()
                .any(|path| path.is_relative())
            {
                return Err("Skill directories must be absolute.".into());
            }
            Ok(())
        }

        fn save(self: Arc<Self>, draft: Option<Draft>) -> SaveFuture {
            Box::pin(async move {
                self.saved.lock().unwrap().push(draft);
                if self.fail {
                    return Err("Settings changed elsewhere.".into());
                }
                Ok(Applied {
                    message: "Settings saved. Application pending.".into(),
                    profile: None,
                })
            })
        }
    }

    fn fixture(fail: bool) -> (Host, Modal) {
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let host = Host {
            initial: Draft {
                model_alias: Some("local-qwen4".into()),
                system_prompt: "one\tline".into(),
                skills_enabled: true,
                codex_skills: true,
                claude_skills: true,
                ..Draft::default()
            },
            session: Arc::new(HostSession {
                saved: Mutex::new(Vec::new()),
                fail,
            }),
        };
        let modal = Modal::open(&host, &paths, None).unwrap();
        (host, modal)
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn select(modal: &mut Modal, index: usize) {
        for _ in 0..index {
            assert_eq!(modal.key(key(KeyCode::Down)), Effect::Stay);
        }
        assert_eq!(modal.key(key(KeyCode::Enter)), Effect::Stay);
    }

    #[test]
    fn picker_has_pi_geometry_and_catalog_does_not_override_external_alias() {
        let (host, mut modal) = fixture(false);
        let (rows, cursor) = modal.rows(100, 32, Style::default(), Style::default());
        assert!(cursor.is_none());
        let text = rows
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>();
        assert_eq!(text.len(), 18);
        assert_eq!(text[0], "");
        assert_eq!(text[1], " Quip settings");
        assert_eq!(text[2], " /quip-test-config/settings.toml");
        assert_eq!(text[4], " → Model: local-qwen4");
        assert_eq!(text[14], "  (1/11)");
        assert_eq!(text[16], " ↑↓ navigate  enter select  escape/ctrl+c cancel");
        select(&mut modal, 0);
        assert_eq!(modal.model_options().len(), 3);
        modal.key(key(KeyCode::Enter));
        assert!(modal.draft == host.initial);
        assert!(modal.error.is_some());
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Stay);
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Close);
    }

    #[test]
    fn only_valid_edits_change_the_draft() {
        let (host, mut modal) = fixture(false);
        select(&mut modal, 4);
        modal.key(key(KeyCode::Enter));
        assert_eq!(modal.draft.system_prompt, host.initial.system_prompt);
        select(&mut modal, 7);
        modal.paste("relative/prompt");
        modal.key(key(KeyCode::Enter));
        assert!(modal.error.is_some());
        assert!(modal.draft.additional_skill_dirs.is_empty());
        modal.key(key(KeyCode::Esc));
        select(&mut modal, 5);
        modal.key(key(KeyCode::Down));
        modal.key(key(KeyCode::Enter));
        assert!(!modal.draft.codex_skills);
        assert!(host.session.saved.lock().unwrap().is_empty());
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Close);
    }

    #[test]
    fn configured_lightpanda_can_be_disabled_in_the_draft() {
        let (_, mut modal) = fixture(false);
        modal.original.lightpanda = Some(true);
        modal.draft.lightpanda = Some(true);
        select(&mut modal, 3);
        assert!(matches!(
            modal.mode,
            Mode::Toggle(BooleanSetting::Lightpanda)
        ));
        modal.key(key(KeyCode::Down));
        modal.key(key(KeyCode::Enter));
        assert_eq!(modal.draft.lightpanda, Some(false));
        assert_eq!(modal.main_options()[3], "Lightpanda: disabled");
        assert_eq!(modal.original.lightpanda, Some(true));
    }

    #[tokio::test]
    async fn outcome_distinguishes_a_saved_draft_from_a_conflict() {
        for fail in [false, true] {
            let (host, mut modal) = fixture(fail);
            modal.draft.codex_skills = false;
            select(&mut modal, 8);
            assert!(modal.pending());
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                loop {
                    if let Some(outcome) = modal.take_outcome() {
                        break outcome;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();

            assert!(!modal.pending());
            assert_eq!(outcome.close, !fail);
            assert!(outcome.profile.is_none());
            assert!(outcome.message.starts_with(if fail {
                "Settings changed"
            } else {
                "Settings saved"
            }));
            assert_eq!(
                modal.error.as_deref(),
                fail.then_some(outcome.message.as_str())
            );
            let saved = host.session.saved.lock().unwrap();
            assert_eq!(saved.len(), 1);
            assert!(saved[0].as_ref() == Some(&modal.draft));
        }
    }
}
