//! Second step of /model and the direct /effort shortcut.
//! Only the chosen model supplies levels and context options here.
use super::*;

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
        let name = model.map_or_else(|| display_label(state), ChatModel::label);
        rows.push(Line::from(vec![
            Span::styled("  Model  ", muted),
            Span::styled(safe_text(name), selected_style),
        ]));
        let width = usize::from(width);
        let budget = usize::from(height.saturating_sub(6));
        let spare = budget.saturating_sub(rows.len() + 1);
        let efforts = model.map(effort_ids).unwrap_or_default();
        let chosen = model.and_then(|model| panel.effort_for(state, model));
        let selected = efforts
            .iter()
            .position(|id| Some(id) == chosen.as_ref())
            .unwrap_or_default();
        if spare > efforts.len() {
            rows.push(Line::raw(""));
        }
        // On a short terminal center the list around the pending choice.
        let visible = spare.clamp(1, VISIBLE_ITEMS);
        let start = selected
            .saturating_sub(visible / 2)
            .min(efforts.len().saturating_sub(visible));
        let column = efforts.iter().map(|id| id.width()).max().unwrap_or(0);
        for (index, id) in efforts.iter().enumerate().skip(start).take(visible) {
            let active = index == selected;
            let focus = active && panel.focus == Focus::Effort;
            let description = match model.and_then(|model| model.external.as_ref()) {
                Some(external) => external.efforts[index].description.as_str(),
                None => parse_level(id).map(level_description).unwrap_or_default(),
            };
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
                view.full_requested = *requested == Some(FULL_CONTEXT_TOKENS);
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
                    view.index(panel.context_tokens(view, model)),
                    width.saturating_sub(11 + tag_width),
                ));
                if let Some(tag) = tag {
                    slider.push(Span::styled(format!(" {tag}"), muted));
                }
            }
            rows.push(Line::from(slider));
        }

        let controls = rows.len();
        let detail = match panel.focus {
            Focus::List | Focus::Effort => None,
            Focus::Context if probing && context.as_ref().is_some_and(|view| !view.external) => None,
            Focus::Context => context.as_ref().map(|view| {
                if view.external {
                    format!(
                        "Home selects the default, {}. Lower ceilings compact this chat sooner.",
                        context_window(view.default)
                    )
                } else if view.full_available() {
                    "End pins 1M for this chat. Other requests may queue. Home restores automatic sizing.".into()
                } else if view.full_requested {
                    "This chat needs 1M. The current engine offers less. Home restores automatic sizing.".into()
                } else {
                    "Home selects max, which follows the effective ceiling. Lower ceilings compact this chat sooner."
                        .into()
                }
            }),
        };
        let mut notes: Vec<String> = detail.into_iter().collect();
        match &context {
            Some(view) if view.external => notes.push(view.reason.clone()),
            Some(view) => {
                // The chat-level fields describe the chat's current model.
                let current = model.is_none_or(|model| model.id == state.display.model);
                let (limit, reason) = if current {
                    (state.context_limit, state.context_reason.as_str())
                } else {
                    (view.default, view.reason.as_str())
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
            self.effort_hint(panel, state, context.as_ref(), probing, keymap, width),
            muted,
        ));
        rows
    }

    fn effort_hint(
        &self,
        panel: &Panel,
        state: &ChatModelState,
        context: Option<&ContextView>,
        probing: bool,
        keymap: &Keymap,
        width: usize,
    ) -> String {
        let model = panel.target(state);
        let local = context.is_some_and(|view| !view.external);
        let probe_key = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE);
        let adjust = if panel.focus == Focus::Effort {
            if context.is_some()
                && !keymap.matches(
                    TuiSelectConfirm,
                    &KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
                )
            {
                "End context"
            } else {
                ""
            }
        } else if local && probing {
            "probing…"
        } else if !local
            || self.installs.remote
            || keymap.first_match(order::SELECT, &probe_key).is_some()
        {
            "←/→ ceiling · Home automatic"
        } else if keymap.matches(AppModelsSave, &probe_key) {
            if self.default_target(state).is_some() {
                "←/→ ceiling · Home automatic · p set as default"
            } else {
                "←/→ ceiling · Home automatic"
            }
        } else if self.probe_targets(model) {
            "←/→ ceiling · Home automatic · p re-probe hardware"
        } else if self.probe_model.is_some() && self.is_saved_default(model) {
            "←/→ ceiling · Home automatic · quip restart before measuring"
        } else {
            "←/→ ceiling · Home automatic · /probe to review the engine plan"
        };
        // The context slider consumes unmodified editing keys. Only
        // advertise bindings that still apply from the focused row.
        let (navigation, label, confirm) = if panel.focus == Focus::Context {
            let keys = keymap
                .keys(TuiSelectConfirm)
                .iter()
                .map(|id| id.raw())
                .filter(|key| {
                    !matches!(*key, "left" | "right" | "home") && (*key != "end" || !local)
                })
                .collect::<Vec<_>>()
                .join("/");
            let confirm =
                crate::keymap::key::format_key_text(&keys, keymap.platform().darwin, false);
            (keymap.text(TuiSelectUp).to_owned(), "levels", confirm)
        } else {
            (
                keymap.navigation(),
                "choose",
                keymap.text(TuiSelectConfirm).to_owned(),
            )
        };
        let cancel = if panel.direct_effort {
            "cancel"
        } else {
            "back"
        };
        let binding = |key: &str, label: &str| (!key.is_empty()).then(|| format!("{key} {label}"));
        let up = binding(&navigation, label);
        let apply = binding(&confirm, "apply");
        let back = binding(keymap.compact_cancel("esc"), cancel);
        // Keep whole key bindings. Drop probe guidance first, then shorten
        // the navigation hints before sacrificing confirmation or cancel.
        let context = panel.focus == Focus::Context;
        let (slider, arrows) = if context && !(local && probing) {
            ("←/→ ceiling · Home automatic", "←/→")
        } else {
            ("", "")
        };
        for (detail, navigate) in [
            (adjust, true),
            (slider, true),
            (arrows, true),
            (arrows, false),
            ("", false),
        ] {
            let mut parts = vec![apply.as_deref(), back.as_deref()];
            if navigate {
                parts.insert(0, up.as_deref());
            }
            if !detail.is_empty() {
                parts.insert(if context { 0 } else { parts.len() }, Some(detail));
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
