use super::{agent_context, one_line};
use crate::app::render::footer_context_window;
use quip_types::ChatModel;

/// Include the canonical ID when the catalog gives distinct destinations
/// identical names. A name alone would hide the difference in the panel.
pub(super) fn headings(groups: &[Vec<&super::ActiveAgent>], catalog: &[ChatModel]) -> Vec<String> {
    let labels: Vec<_> = groups
        .iter()
        .map(|group| {
            let child = group[0];
            let id = child.model.as_deref().unwrap_or_default();
            let name = model_label(id, child.effort.as_deref(), catalog);
            let name = if name.is_empty() {
                "Unknown model".to_owned()
            } else {
                name
            };
            (name, agent_context(child).map(footer_context_window))
        })
        .collect();
    labels
        .iter()
        .zip(groups)
        .map(|((name, window), group)| {
            let child = group[0];
            let mut heading = String::new();
            if groups.len() > 1 && group.len() > 1 {
                heading.push_str(&format!("{}x ", group.len()));
            }
            heading.push_str(name);
            // A different child window alone never needs a repeated route ID.
            // Binary and decimal units or rounding can hide a real distinction.
            let tokens = agent_context(child);
            let mut show_id = false;
            let mut exact = false;
            for ((other_name, other_window), other) in labels.iter().zip(groups) {
                if name != other_name {
                    continue;
                }
                if child.model != other[0].model {
                    show_id = true;
                } else if window == other_window && tokens != agent_context(other[0]) {
                    exact = true;
                }
            }
            if let (Some(tokens), Some(window)) = (tokens, window) {
                heading.push(' ');
                if exact {
                    heading.push_str(&tokens.to_string());
                } else {
                    heading.push_str(window);
                }
            }
            if show_id && let Some(id) = &child.model {
                heading.push_str(&format!(" [{}]", one_line(id)));
            }
            heading
        })
        .collect()
}

/// The catalog can still be loading when an existing chat is attached.
/// Use the child's own selection in both cases, never the parent's defaults.
fn model_label(id: &str, effort: Option<&str>, catalog: &[ChatModel]) -> String {
    let name = catalog
        .iter()
        .find(|model| model.id == id)
        .map(|model| one_line(&model.name))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| one_line(id));
    let mut label = compact(&name);
    if label.is_empty() {
        return label;
    }
    // The catalog's friendly name omits the extended-window suffix.
    if id.ends_with("[1m]") && !label.ends_with("[1m]") {
        label.push_str("[1m]");
    }
    if let Some(level) = effort.map(one_line).filter(|level| !level.is_empty()) {
        label.push(' ');
        label.push_str(&capitalized(&level));
    } else {
        // A reset follows the child's saved settings, which can differ
        // from the parent's level and the provider's advertised default.
        label.push_str(" Default");
    }
    label
}

fn compact(name: &str) -> String {
    let name = name
        .strip_prefix("claude/")
        .or_else(|| name.strip_prefix("codex/"))
        .unwrap_or(name);
    if let Some(title) = name.strip_prefix("Claude ") {
        return title.to_owned();
    }
    if let Some((family, version)) = name.strip_prefix("claude-").and_then(|s| s.split_once('-'))
        && !family.is_empty()
        && version.starts_with(|c: char| c.is_ascii_digit())
    {
        let version = version
            .rsplit_once('-')
            .filter(|(_, date)| date.len() == 8 && date.bytes().all(|c| c.is_ascii_digit()))
            .map_or(version, |(base, _)| base);
        return format!("{} {}", capitalized(family), version.replace('-', "."));
    }
    if let Some(rest) = ["GPT-", "GPT ", "gpt-"]
        .into_iter()
        .find_map(|prefix| name.strip_prefix(prefix))
        && rest.starts_with(|c: char| c.is_ascii_digit())
    {
        return rest
            .split(['-', ' '])
            .map(capitalized)
            .collect::<Vec<_>>()
            .join(" ");
    }
    name.to_owned()
}

fn capitalized(text: &str) -> String {
    let mut label = text.to_owned();
    if let Some(initial) = label.get_mut(..1) {
        initial.make_ascii_uppercase();
    }
    label
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_readable_before_and_after_discovery() {
        for (id, name, effort, expected) in [
            (
                "claude/claude-fable-5-5",
                "Claude Fable 5.5",
                "max",
                "Fable 5.5 Max",
            ),
            (
                "claude/claude-fable-5-5[1m]",
                "Claude Fable 5.5",
                "max",
                "Fable 5.5[1m] Max",
            ),
            (
                "claude/claude-haiku-4-5-20251001",
                "Claude Haiku 4.5",
                "low",
                "Haiku 4.5 Low",
            ),
            (
                "codex/gpt-6.3-astra",
                "GPT-6.3 Astra",
                "high",
                "6.3 Astra High",
            ),
        ] {
            let model = ChatModel {
                id: id.into(),
                name: name.into(),
                ..Default::default()
            };
            assert_eq!(model_label(id, Some(effort), &[]), expected);
            assert_eq!(model_label(id, Some(effort), &[model]), expected);
        }
    }

    #[test]
    fn the_name_comes_from_the_matching_row_and_effort_only_from_the_child() {
        let id = "codex/gpt-6.3";
        let catalog = [
            ChatModel {
                id: "other".into(),
                name: "Unrelated".into(),
                ..Default::default()
            },
            ChatModel {
                id: id.into(),
                name: "GPT-6.3\n\x1b[31mAstra".into(),
                ..Default::default()
            },
        ];
        assert_eq!(model_label(id, None, &catalog), "6.3 Astra Default");
        assert_eq!(
            model_label("local-qwen4", Some("high"), &catalog),
            "local-qwen4 High"
        );
        assert_eq!(
            model_label("org/X-17", Some("custom\nmode"), &catalog),
            "org/X-17 Custom mode"
        );
    }
}
