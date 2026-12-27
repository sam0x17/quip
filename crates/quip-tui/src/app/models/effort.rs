//! Second step of /model and the direct /effort shortcut.
//! Only the chosen model supplies levels and context options here.
use super::*;

// The GPU tab and Cancel run before the panel. On the context row,
// bare editing keys then take precedence over navigation and Apply.
struct Shortcuts<'a> {
    keymap: &'a Keymap,
    allocation: bool,
    context: Option<&'a ContextView>,
    focus: Focus,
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
        if self.focus == Focus::SideAgents && self.action(code) == Some(TuiSelectConfirm) {
            return false;
        }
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
            } else if self.focus == Focus::SideAgents {
                action == TuiSelectConfirm || !matches!(key, "left" | "right" | "home")
            } else if self.focus == Focus::Context {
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

/// Show all choices when they fit. On narrow terminals retain the selected
/// value, including the actual global value when the chat follows it.
fn side_agent_row(
    choice: Option<bool>,
    default: bool,
    focused: bool,
    width: usize,
) -> Line<'static> {
    let accent = role("accent");
    let selected = accent.add_modifier(Modifier::BOLD);
    let marker = if focused { "→ " } else { "  " };
    let value = side_agent_label(choice, Some(default));
    let label = match width {
        50.. => "Encourage use of side agents  ",
        33.. => "Side agents  ",
        24.. => "Agents  ",
        _ => "",
    };
    let mut line = Line::from(vec![
        Span::styled(marker, accent),
        Span::styled(label, if focused { accent } else { role("text") }),
    ]);
    let options = [side_agent_label(None, Some(default)), "On", "Off"];
    let needed = options.iter().map(|label| label.width()).sum::<usize>() + 7;
    if line.width() + needed <= width {
        for (index, option) in options.into_iter().enumerate() {
            if index != 0 {
                line.push_span(Span::styled(" ─ ", role("muted")));
            }
            line.push_span(if option == value {
                Span::styled(format!("●{option}"), selected)
            } else {
                Span::styled(option, role("muted"))
            });
        }
    } else {
        let value = if line.width() + value.width() + 1 > width {
            value.trim_start_matches("Use ")
        } else {
            value
        };
        line.push_span(Span::styled(format!("●{value}"), selected));
    }
    line
}

fn window_row(title: &'static str, value: String) -> Line<'static> {
    Line::from(vec![
        Span::styled(title, role("accent")),
        Span::styled(value, role("muted")),
    ])
}

/// The slider belongs to the chat. Child grants use a separate prompt
/// and can be smaller, especially while the chat uses a dedicated 1M pin.
fn window_rows(
    state: &ChatModelState,
    model: &ChatModel,
    width: usize,
) -> Option<[Line<'static>; 2]> {
    let chat = model.context.as_ref()?;
    let limit = *chat.choices.last()?;
    let child = model.local?.child_windows?;
    if model.external.is_some()
        || limit != model.context_tokens
        || (model.id == state.display.model && state.context_limit != limit)
        || chat.default == 0
        || !chat.choices.contains(&chat.default)
        || chat.default > limit
        || child.minimum == 0
        || child.minimum > child.maximum
        || child
            .automatic
            .is_some_and(|n| !(child.minimum..=child.maximum).contains(&n))
    {
        return None;
    }

    let sizes = |default: u64, maximum: u64| {
        let auto = context_window(default);
        if default == maximum {
            format!("Auto {auto}")
        } else {
            format!("Auto {auto} · up to {}", context_window(maximum))
        }
    };
    let agents = match child.automatic {
        Some(default) => sizes(default, child.maximum),
        None if child.minimum == child.maximum => {
            format!("{} only · Auto too small", context_window(child.maximum))
        }
        None => format!(
            "{} to {} · Auto too small",
            context_window(child.minimum),
            context_window(child.maximum),
        ),
    };
    let chat = window_row("  Chat window   ", sizes(chat.default, limit));
    let mut agents = window_row("  Agent window  ", agents);
    if chat.width() > width || agents.width() > width {
        return None;
    }
    let hint = " · /agents for capacity";
    if agents.width() + hint.width() <= width {
        agents.push_span(Span::styled(hint, role("muted")));
    }
    Some([chat, agents])
}

/// The ordinary engine's limit includes busy requests. A dedicated
/// window can replace that engine, so omit the plan for a pin.
fn engine_plan_row(model: &ChatModel, selected: u64) -> Option<Line<'static>> {
    use quip_types::RequestPlan;

    let local = model.local?;
    let (requests, capacity) = match local.request_plan? {
        RequestPlan::Shared { requests, tokens } => (requests, Some((tokens, "shared"))),
        RequestPlan::Fixed { requests, tokens } => (requests, Some((tokens, "fixed per request"))),
        RequestPlan::Copies { requests, tokens } => (requests, Some((tokens, "per copy"))),
        RequestPlan::Limit { requests } => (requests, None),
    };
    if requests == 0
        || selected == 0
        || selected == FULL_CONTEXT_TOKENS
        || local.pool.is_some_and(|pool| {
            pool.waiting_for_idle || pool.max_requests.is_some_and(|n| requests as usize > n)
        })
    {
        return None;
    }
    let mut value = if requests == 1 {
        "1 request at a time".to_owned()
    } else {
        format!("Up to {requests} requests at once")
    };
    if let Some((tokens, kind)) = capacity {
        if tokens == 0 {
            return None;
        }
        value.push_str(&format!(" · {} {kind}", context_window(tokens)));
    }
    Some(window_row("  Engine plan   ", value))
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
        let model = panel.target(state);
        let hints = model.and_then(|_| side_agent_default(state));
        let budget = usize::from(height.saturating_sub(6));
        if hints.is_none() || budget >= rows.len() + 5 {
            rows.push(Line::styled(" Reasoning effort", accent));
        }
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
        let spare = budget.saturating_sub(rows.len() + 1 + usize::from(hints.is_some()));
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
        if rows.len() + 2 + usize::from(hints.is_some()) <= budget {
            rows.push(Line::raw(""));
        }
        let PanelOptions {
            probing, memory, ..
        } = options;
        let focused = panel.focus == Focus::Context;
        let note_width = width.saturating_sub(4).max(16);
        let mut notes = Vec::new();
        let mut context = context_view(state, model);
        if let Some(view) = &mut context {
            if !view.external
                && let Some((id, requested)) = &panel.context
                && model.is_some_and(|model| model.id == *id)
            {
                view.full_requested = view.resolve_draft(*requested) == Some(FULL_CONTEXT_TOKENS);
            }
            // Keep a pin replacement visible even when the terminal cuts
            // off the notes below the controls. The first note follows the
            // slider, the optional side-agent row and a blank row.
            let mut inline_pin = false;
            if panel.replaces_full_pin(state) {
                let warning = if probing {
                    "Wait for the hardware probe to finish before replacing the 1M pin."
                } else {
                    "Switching replaces the 1M pin with the size shown above."
                };
                let first_note = rows.len() + 2 + usize::from(hints.is_some());
                if width >= 24 && first_note + wrap(warning, note_width).len() <= budget {
                    notes.push(warning.to_owned());
                } else {
                    inline_pin = true;
                }
            }
            let mut slider = vec![Span::styled(if focused { "→ " } else { "  " }, accent)];
            if !inline_pin || width >= 24 {
                slider.push(Span::styled(
                    "Context  ",
                    if focused { accent } else { role("text") },
                ));
            }
            if inline_pin {
                slider.push(Span::styled("1M → ", role("warning")));
            }
            // While a probe measures, a local ceiling is unknown. An
            // external model's context has no measurement.
            if probing && !view.external {
                slider.push(Span::styled("probing…", muted));
            } else if inline_pin {
                let size = context_window(panel.context_tokens(view, model));
                slider.push(Span::styled(format!("●{size}"), selected_style));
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
        if let Some(default) = hints {
            rows.push(side_agent_row(
                panel.side_agent_choice(state),
                default,
                panel.focus == Focus::SideAgents,
                width,
            ));
        }

        let controls = rows.len();
        let keys = Shortcuts {
            keymap,
            focus: panel.focus,
            context: context.as_ref(),
            allocation: options.allocation,
        };
        let detail = context
            .as_ref()
            .filter(|view| focused && (!probing || view.external))
            .map(|view| keys.detail(view));
        notes.extend(detail);
        match &context {
            Some(view) if view.external => notes.push(view.reason.clone()),
            Some(view) => {
                // The chat-level fields describe the chat's current model.
                let current = model.is_none_or(|model| model.id == state.display.model);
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
            for line in wrap(&safe_text(&note), note_width) {
                rows.push(Line::styled(format!("  {line}"), muted));
            }
        }

        // Keep warnings and keys ahead of optional sizing information.
        // Show both rows together so the two limits cannot be confused.
        if !probing
            && rows.len() + 2 <= budget
            && let Some(model) = model
            && let Some(windows) = window_rows(state, model, width.saturating_sub(2))
        {
            rows.extend(windows);
            if rows.len() < budget
                && let Some(view) = &context
                && let Some(plan) = engine_plan_row(model, panel.context_tokens(view, Some(model)))
                && plan.width() <= width.saturating_sub(2)
            {
                rows.push(plan);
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
        let hints = panel.focus == Focus::SideAgents;
        let focused = hints || panel.focus == Focus::Context;
        let controls = panel_controls(state, model);
        let (navigation, label) = match panel.focus {
            Focus::SideAgents if controls.len() == 1 => (String::new(), ""),
            Focus::SideAgents if context.is_some() => (keys.binding(TuiSelectUp), "context"),
            Focus::SideAgents => (keys.binding(TuiSelectUp), "levels"),
            Focus::Context if controls[0] == Focus::Context => {
                (keys.binding(TuiSelectDown), "side agents")
            }
            Focus::Context if !controls.contains(&Focus::SideAgents) => {
                (keys.binding(TuiSelectUp), "levels")
            }
            _ => (keys.navigation(), "choose"),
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
        let editing = hints || (focused && !(local && probing));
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
            let action = if hints { "choose" } else { "ceiling" };
            slider.push(format!("{arrows} {action}"));
        }
        if editing && keys.edits(KeyCode::Home) {
            slider.push(
                if hints {
                    "Home default"
                } else {
                    "Home automatic"
                }
                .into(),
            );
        }
        let slider = slider.join(" · ");
        let probe_key = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE);
        let extra = if hints {
            ""
        } else if !focused {
            if controls.len() > 1
                && keys.edits(KeyCode::End)
                && keys.action(KeyCode::End) != Some(TuiSelectConfirm)
            {
                if context.is_some() {
                    "End context"
                } else {
                    "End side agents"
                }
            } else {
                ""
            }
        } else if local && probing {
            "probing…"
        } else if !local || self.installs.remote || keys.action(probe_key.code).is_some() {
            ""
        } else if keys.keymap.matches(AppModelsSave, &probe_key) {
            if self.default_target(state).is_some() {
                "p apply + edit default"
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
