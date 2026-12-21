//! Second step of /model and the direct /effort shortcut.
//! Only the chosen model supplies levels and context options here.
use super::*;

// The GPU tab and Cancel run before the panel. On the context row,
// bare editing keys then take precedence over navigation and Apply.
struct Shortcuts<'a> {
    keymap: &'a Keymap,
    allocation: bool,
    context: Option<&'a ContextView>,
    focused: bool,
}

impl Shortcuts<'_> {
    fn action(&self, code: KeyCode) -> Option<KeyAction> {
        let key = KeyEvent::new(code, KeyModifiers::NONE);
        if self.keymap.matches(KeyAction::AppSuspend, &key) {
            return Some(KeyAction::AppSuspend);
        }
        self.keymap.first_match(order::SELECT, &key).or_else(|| {
            (self.allocation && self.keymap.matches(KeyAction::TuiInputTab, &key))
                .then_some(KeyAction::TuiInputTab)
        })
    }

    fn edits(&self, code: KeyCode) -> bool {
        !matches!(
            self.action(code),
            Some(TuiSelectCancel | KeyAction::TuiInputTab | KeyAction::AppSuspend)
        )
    }

    fn detail(&self, view: &ContextView) -> String {
        let home = self.edits(KeyCode::Home);
        if view.external {
            let default = if home {
                "Home selects the default,"
            } else {
                "Default:"
            };
            return format!(
                "{default} {}. Lower ceilings compact this chat sooner.",
                context_window(view.default)
            );
        }
        let mut detail = if view.full_available() {
            if self.edits(KeyCode::End) {
                "End pins 1M for this chat. Other requests may queue."
            } else {
                "A 1M context may queue other requests."
            }
        } else if view.full_requested {
            "The saved 1M pin exceeds this model's limit."
        } else if view.maximum() > view.default && self.edits(KeyCode::End) {
            "End selects the largest available context."
        } else {
            "Lower ceilings compact this chat sooner."
        }
        .to_owned();
        if home {
            detail.push_str(" Home restores automatic sizing.");
        }
        detail
    }

    fn binding(&self, action: KeyAction) -> String {
        selection_hint(self.keymap, action, |key| {
            if action == TuiSelectCancel {
                true
            } else if self.focused {
                !matches!(key, "left" | "right" | "home")
                    && (key != "end" || self.context.is_some_and(|view| view.external))
            } else {
                action == TuiSelectConfirm
                    || (!matches!(key, "left" | "right")
                        && (key != "end" || self.context.is_none()))
            }
        })
    }

    fn navigation(&self) -> String {
        let up = self.binding(TuiSelectUp);
        let down = self.binding(TuiSelectDown);
        navigation(&up, &down)
    }
}

pub(super) fn navigation(up: &str, down: &str) -> String {
    match (up, down) {
        ("up", "down") => "↑↓".into(),
        ("", key) | (key, "") => key.into(),
        _ => format!("{up}/{down}"),
    }
}

// Global keys run before the picker. The GPU tab runs after SELECT,
// and a selector action yields to earlier actions in SELECT.
pub(super) fn selection_hint(
    keymap: &Keymap,
    action: KeyAction,
    active: impl Fn(&str) -> bool,
) -> String {
    binding_hint(keymap, action, active, "esc", false)
}

// The first step spells out Escape and offers saving a default after
// the selector and the optional GPU tab have taken their bindings.
pub(super) fn list_binding(keymap: &Keymap, action: KeyAction, allocation: bool) -> String {
    binding_hint(keymap, action, |_| true, "escape", allocation)
}

fn binding_hint(
    keymap: &Keymap,
    action: KeyAction,
    active: impl Fn(&str) -> bool,
    escape: &str,
    allocation: bool,
) -> String {
    let platform = keymap.platform();
    let tab = allocation.then_some(KeyAction::TuiInputTab);
    let claimed = order::SELECT
        .iter()
        .chain(tab.iter())
        .take_while(|&&item| item != action)
        .flat_map(|&prior| keymap.keys(prior))
        .chain(keymap.keys(KeyAction::AppSuspend))
        .chain(std::iter::once(&*crate::keymap::DEBUG_KEY))
        .flat_map(|key| key.presses(&platform))
        .collect::<crate::keymap::key::PressSet>();
    // Only the advertised press must be free. For example, an earlier
    // Ctrl+J claims one alias of Enter but leaves Enter itself usable.
    let keys = keymap
        .keys(action)
        .iter()
        .filter(|key| active(key.raw()))
        .filter(|key| {
            key.presses(&platform)
                .next()
                .is_some_and(|press| !claimed.contains(press))
        })
        .map(|key| key.raw())
        .collect::<Vec<_>>();
    if action == TuiSelectCancel && !keymap.configured(action) && keys.contains(&"escape") {
        return escape.into();
    }
    crate::keymap::key::format_key_text(&keys.join("/"), platform.darwin, false)
}

impl Modal {
    pub(super) fn effort_rows(
        &self,
        panel: &Panel,
        state: &ChatModelState,
        width: u16,
        height: u16,
        options: PanelOptions,
        keymap: &Keymap,
    ) -> Vec<Line<'static>> {
        let muted = role("muted");
        let accent = role("accent");
        let selected_style = accent.add_modifier(Modifier::BOLD);
        let mut rows = vec![Line::raw("")];
        if options.allocation {
            rows.push(allocation::header(width, false, keymap).0);
        }
        rows.push(Line::styled(" Reasoning effort", accent));
        let model = panel.target(state);
        let name = model.map_or_else(
            || display_label(state),
            |model| {
                let full = picker_name(model);
                if full.width() + 9 <= usize::from(width) {
                    full
                } else {
                    model.label()
                }
            },
        );
        rows.push(Line::from(vec![
            Span::styled("  Model  ", muted),
            Span::styled(safe_text(name), selected_style),
        ]));
        let width = usize::from(width);
        let budget = usize::from(height.saturating_sub(6));
        let spare = budget.saturating_sub(rows.len() + 1);
        let efforts = model
            .map(|model| effort_choices(state, model))
            .unwrap_or_default();
        let chosen = model.and_then(|model| panel.effort_for(state, model));
        let selected = efforts
            .iter()
            .position(|effort| effort.id == chosen.as_deref())
            .unwrap_or_default();
        if spare > efforts.len() {
            rows.push(Line::raw(""));
        }
        // On a short terminal center the list around the pending choice.
        let visible = spare.clamp(1, VISIBLE_ITEMS);
        let start = selected
            .saturating_sub(visible / 2)
            .min(efforts.len().saturating_sub(visible));
        let column = efforts
            .iter()
            .filter_map(|effort| effort.id)
            .map(|id| id.width())
            .max()
            .unwrap_or(0);
        for (index, effort) in efforts.iter().enumerate().skip(start).take(visible) {
            let active = index == selected;
            let focus = active && panel.focus == Focus::Effort;
            let id = effort.id.unwrap_or("Provider default");
            let description = effort.description;
            let marker = if focus {
                "→ ●"
            } else if active {
                "  ●"
            } else {
                "   "
            };
            let mut row = Line::from(vec![
                Span::styled(marker, accent),
                Span::styled(
                    safe_text(id),
                    if active { selected_style } else { role("text") },
                ),
            ]);
            if !description.is_empty() && width >= column + 10 {
                row.push_span(Span::styled(
                    format!(
                        "{}{}",
                        " ".repeat(column - id.width() + 2),
                        safe_text(description)
                    ),
                    muted,
                ));
            }
            rows.push(row);
        }
        if efforts.is_empty() {
            rows.push(Line::styled("  This model has no effort levels.", muted));
        }
        if rows.len() + 2 <= budget {
            rows.push(Line::raw(""));
        }
        let PanelOptions {
            probing, memory, ..
        } = options;
        let focused = panel.focus == Focus::Context;
        let mut context = context_view(state, model);
        if let Some(view) = &mut context {
            if !view.external
                && let Some((id, requested)) = &panel.context
                && model.is_some_and(|model| model.id == *id)
            {
                view.full_requested = view.resolve_draft(*requested) == Some(FULL_CONTEXT_TOKENS);
            }
            let mut slider = vec![
                Span::styled(if focused { "→ " } else { "  " }, accent),
                Span::styled("Context  ", if focused { accent } else { role("text") }),
            ];
            // While a probe measures, a local ceiling is unknown. An
            // external model's context has no measurement.
            if probing && !view.external {
                slider.push(Span::styled("probing…", muted));
            } else {
                let tag = (!view.external)
                    .then(|| {
                        measurement_tag(
                            if model.is_some_and(|model| model.id != state.display.model) {
                                &view.reason
                            } else {
                                &state.context_reason
                            },
                        )
                    })
                    .flatten();
                let tag_width = tag.as_ref().map_or(0, |tag| tag.width() + 1);
                slider.extend(context_slider(
                    view,
                    panel.context_tokens(view, model),
                    width.saturating_sub(11 + tag_width),
                ));
                if let Some(tag) = tag {
                    slider.push(Span::styled(format!(" {tag}"), muted));
                }
            }
            rows.push(Line::from(slider));
        }

        let controls = rows.len();
        let keys = Shortcuts {
            keymap,
            focused,
            context: context.as_ref(),
            allocation: options.allocation,
        };
        let detail = context
            .as_ref()
            .filter(|view| focused && (!probing || view.external))
            .map(|view| keys.detail(view));
        let mut notes: Vec<String> = detail.into_iter().collect();
        match &context {
            Some(view) if view.external => notes.push(view.reason.clone()),
            Some(view) => {
                // The chat-level fields describe the chat's current model.
                let current = model.is_none_or(|model| model.id == state.display.model);
                if panel.replaces_full_pin(state) {
                    notes.push(if probing {
                        "Wait for the hardware probe to finish before replacing the 1M pin.".into()
                    } else {
                        "Switching replaces the 1M pin with the size shown above.".into()
                    });
                }
                let (limit, reason) = if current {
                    (state.context_limit, state.context_reason.as_str())
                } else {
                    (view.maximum(), view.reason.as_str())
                };
                let mut note = format!("Effective ceiling {} tokens ({reason}).", grouped(limit));
                if current
                    && (model.is_none_or(|m| m.local.is_none()) || self.probe_targets(model))
                    && !state.context_hint.is_empty()
                {
                    note.push(' ');
                    note.push_str(&state.context_hint);
                }
                notes.push(note);
                if let Some(memory) = memory {
                    let mut note = format!("Model memory: {}.", memory.label());
                    if !self.installs.remote {
                        note.push_str(" Change it in /settings.");
                    }
                    notes.push(note);
                }
            }
            None => {}
        }
        rows.push(Line::raw(""));
        for note in notes {
            for line in wrap(&safe_text(&note), width.saturating_sub(4).max(16)) {
                rows.push(Line::styled(format!("  {line}"), muted));
            }
        }

        rows.truncate(controls.max(budget));
        if rows.len() < budget {
            rows.push(Line::raw(""));
        }
        rows.push(Line::styled(
            self.effort_hint(panel, state, probing, &keys, width),
            muted,
        ));
        rows
    }

    fn effort_hint(
        &self,
        panel: &Panel,
        state: &ChatModelState,
        probing: bool,
        keys: &Shortcuts<'_>,
        width: usize,
    ) -> String {
        let model = panel.target(state);
        let context = keys.context;
        let local = context.is_some_and(|view| !view.external);
        let focused = keys.focused;
        let (navigation, label) = if focused {
            (keys.binding(TuiSelectUp), "levels")
        } else {
            (keys.navigation(), "choose")
        };
        let confirm = keys.binding(TuiSelectConfirm);
        let cancel = if panel.direct_effort {
            "cancel"
        } else {
            "back"
        };
        let binding = |key: &str, label: &str| (!key.is_empty()).then(|| format!("{key} {label}"));
        let up = binding(&navigation, label);
        let apply = if probing && panel.replaces_full_pin(state) {
            None
        } else {
            binding(&confirm, "apply")
        };
        let back = binding(&keys.binding(TuiSelectCancel), cancel);
        // Keep whole key bindings. Drop probe guidance first, then shorten
        // the navigation hints before sacrificing confirmation or cancel.
        let editing = focused && !(local && probing);
        let arrows = match (
            editing && keys.edits(KeyCode::Left),
            editing && keys.edits(KeyCode::Right),
        ) {
            (true, true) => "←/→",
            (true, false) => "←",
            (false, true) => "→",
            (false, false) => "",
        };
        let mut slider = Vec::new();
        if !arrows.is_empty() {
            slider.push(format!("{arrows} ceiling"));
        }
        if editing && keys.edits(KeyCode::Home) {
            slider.push("Home automatic".into());
        }
        let slider = slider.join(" · ");
        let probe_key = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE);
        let extra = if !focused {
            if context.is_some()
                && keys.edits(KeyCode::End)
                && keys.action(KeyCode::End) != Some(TuiSelectConfirm)
            {
                "End context"
            } else {
                ""
            }
        } else if local && probing {
            "probing…"
        } else if !local || self.installs.remote || keys.action(probe_key.code).is_some() {
            ""
        } else if keys.keymap.matches(AppModelsSave, &probe_key) {
            if self.default_target(state).is_some() {
                "p set as default"
            } else {
                ""
            }
        } else if self.probe_targets(model) {
            "p re-probe hardware"
        } else if self.probe_model.is_some() && self.is_saved_default(model) {
            "quip restart before measuring"
        } else {
            "/probe to review the engine plan"
        };
        let adjust = [slider.as_str(), extra]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        for (detail, navigate) in [
            (adjust.as_str(), true),
            (slider.as_str(), true),
            (arrows, true),
            (arrows, false),
            ("", false),
        ] {
            let mut parts = vec![apply.as_deref(), back.as_deref()];
            if navigate {
                parts.insert(0, up.as_deref());
            }
            if !detail.is_empty() {
                parts.insert(if focused { 0 } else { parts.len() }, Some(detail));
            }
            let line = parts.into_iter().flatten().collect::<Vec<_>>().join(" · ");
            if line.width() < width {
                return format!(" {line}");
            }
        }
        for binding in [apply, back].into_iter().flatten() {
            if binding.width() < width {
                return format!(" {binding}");
            }
        }
        String::new()
    }
}
