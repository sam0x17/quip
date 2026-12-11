//! Keeps an inventory within [`MAX_RESOURCE_INVENTORY_BYTES`], serialized.
//!
//! Discovery bounds its lists by count, not bytes. A diagnostic can name
//! three 4 KiB paths, and JSON writes each control character in a file name
//! as six bytes, so the warning lists at discovery's caps can pass the frame
//! limit, and a frame that is too large closes the client's connection.
//! Instruction paths, templates and extensions are bounded well below the
//! budget by discovery and settings, so the cuts here never reach them.

pub(super) use crate::mcp::view::cut;
use quip_types::{
    DiagnosticSeverity, MAX_RESOURCE_INVENTORY_BYTES, ResourceDiagnostic, ResourceInventory,
};

/// Room kept for the notes that report what was left out: at most four
/// pathless warnings under 100 bytes each, and the keys of the lists they
/// bring back.
const NOTE_BYTES: usize = 1024;
/// The longest diagnostic message once messages are cut.
const CUT_MESSAGE_BYTES: usize = 256;

/// Entries left out of an inventory, by the list that reports them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Omitted {
    /// `[Prompt conflicts]` entries.
    pub prompt: usize,
    /// `[Resource diagnostics]` entries.
    pub context: usize,
    /// `[Skill warnings]` entries.
    pub skill_diagnostics: usize,
    /// Skills, reported under `[Skill warnings]`.
    pub skills: usize,
}

/// Cuts `inventory` to the budget, then reports what discovery or the cuts
/// left out. The cuts go in order, each only while the inventory is still
/// too large:
/// 1. each diagnostic message past 256 bytes;
/// 2. the legacy `diagnostics` strings, which repeat the prompt and context
///    lists for clients that predate them;
/// 3. diagnostics, the last of the list holding the most bytes first;
/// 4. skill descriptions, the last skill's first. The listing does not draw
///    them, but the `skill:` commands' menu does, and discovery's skill
///    index bounds them well below the budget, so warnings go first;
/// 5. skills, the last first.
pub(super) fn fit(inventory: &mut ResourceInventory, mut omitted: Omitted) {
    let limit = MAX_RESOURCE_INVENTORY_BYTES - NOTE_BYTES;
    if serialized(inventory) > limit {
        shrink(inventory, &mut omitted, limit);
    }
    note(inventory, omitted);
}

fn shrink(inventory: &mut ResourceInventory, omitted: &mut Omitted, limit: usize) {
    for index in LISTS {
        for diagnostic in list(inventory, index) {
            diagnostic.message = cut(&diagnostic.message, CUT_MESSAGE_BYTES);
        }
    }
    let mut size = serialized(inventory);
    if size <= limit {
        return;
    }
    inventory.diagnostics.clear();
    size = serialized(inventory);

    let mut bytes = LISTS.map(|index| {
        list(inventory, index)
            .iter()
            .map(|diagnostic| serialized(diagnostic) + 1)
            .sum::<usize>()
    });
    while size > limit {
        let Some(index) = LISTS
            .into_iter()
            .filter(|&index| !list(inventory, index).is_empty())
            .max_by_key(|&index| bytes[index])
        else {
            break;
        };
        let dropped = list(inventory, index).pop().expect("a list with entries");
        // The separating comma goes with the entry. An emptied list also
        // loses its key, so the estimate never falls below the real size.
        let dropped = serialized(&dropped) + 1;
        bytes[index] -= dropped;
        match index {
            0 => omitted.skill_diagnostics += 1,
            1 => omitted.prompt += 1,
            _ => omitted.context += 1,
        }
        size = size.saturating_sub(dropped);
        if size <= limit {
            size = serialized(inventory);
        }
    }

    for index in (0..inventory.skills.len()).rev() {
        if size <= limit {
            break;
        }
        let description = std::mem::take(&mut inventory.skills[index].description);
        // An empty description still writes its two quotes.
        size = size.saturating_sub(serialized(&description).saturating_sub(2));
        if size <= limit {
            size = serialized(inventory);
        }
    }

    while size > limit
        && let Some(skill) = inventory.skills.pop()
    {
        omitted.skills += 1;
        size = size.saturating_sub(serialized(&skill) + 1);
        if size <= limit {
            size = serialized(inventory);
        }
    }
}

/// The structured diagnostic lists, by index.
const LISTS: [usize; 3] = [0, 1, 2];

fn list(inventory: &mut ResourceInventory, index: usize) -> &mut Vec<ResourceDiagnostic> {
    match index {
        0 => &mut inventory.skill_diagnostics,
        1 => &mut inventory.prompt_diagnostics,
        _ => &mut inventory.context_diagnostics,
    }
}

/// One pathless warning at the end of each list that lost entries.
fn note(inventory: &mut ResourceInventory, omitted: Omitted) {
    let warning = |message: String| ResourceDiagnostic {
        severity: DiagnosticSeverity::Warning,
        path: None,
        message,
        collision: None,
    };
    let more = |count: usize, one: &str, many: &str| match count {
        1 => format!("1 more {one}"),
        count => format!("{count} more {many}"),
    };
    if omitted.skills > 0 {
        inventory.skill_diagnostics.push(warning(more(
            omitted.skills,
            "skill was left out of the listing.",
            "skills were left out of the listing.",
        )));
    }
    for (count, index) in [
        (omitted.skill_diagnostics, 0),
        (omitted.prompt, 1),
        (omitted.context, 2),
    ] {
        if count > 0 {
            list(inventory, index).push(warning(more(
                count,
                "warning was left out.",
                "warnings were left out.",
            )));
        }
    }
}

fn serialized(value: &impl serde::Serialize) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{
        ExtensionInfo, PromptTemplateInfo, ResourceCollision, ResourceScope, SkillInfo,
    };

    /// A path of control characters, which JSON writes as six bytes each.
    fn escaped(bytes: usize) -> String {
        "\u{1}".repeat(bytes)
    }

    fn collision() -> ResourceDiagnostic {
        ResourceDiagnostic {
            severity: DiagnosticSeverity::Warning,
            path: Some(escaped(4096)),
            message: format!("name \"{}\" collision", escaped(255)),
            collision: Some(ResourceCollision {
                name: escaped(255),
                winner_path: escaped(4096),
                loser_path: escaped(4096),
            }),
        }
    }

    fn skill(index: usize) -> SkillInfo {
        SkillInfo {
            name: format!("skill-{index}"),
            description: "d".repeat(1024),
            path: format!("/skills/{index}/SKILL.md"),
            scope: ResourceScope::User,
            package: None,
            model_invocable: true,
        }
    }

    fn notes(list: &[ResourceDiagnostic]) -> Vec<&str> {
        list.iter()
            .filter(|diagnostic| diagnostic.path.is_none())
            .map(|diagnostic| diagnostic.message.as_str())
            .collect()
    }

    #[test]
    fn an_inventory_within_the_budget_keeps_everything_and_reports_discoverys_cuts() {
        let mut inventory = ResourceInventory {
            skills: vec![skill(0)],
            skill_diagnostics: vec![collision()],
            prompt_diagnostics: vec![collision()],
            diagnostics: vec!["legacy".into()],
            ..ResourceInventory::default()
        };
        let before = inventory.clone();
        fit(&mut inventory, Omitted::default());
        assert_eq!(inventory, before);

        fit(
            &mut inventory,
            Omitted {
                prompt: 1,
                context: 3,
                skill_diagnostics: 2,
                skills: 0,
            },
        );
        assert_eq!(inventory.skills, before.skills);
        assert_eq!(
            notes(&inventory.skill_diagnostics),
            ["2 more warnings were left out."]
        );
        assert_eq!(
            notes(&inventory.prompt_diagnostics),
            ["1 more warning was left out."]
        );
        assert_eq!(
            notes(&inventory.context_diagnostics),
            ["3 more warnings were left out."]
        );
        assert_eq!(inventory.diagnostics, ["legacy"]);
    }

    #[test]
    fn long_messages_are_cut_first() {
        let mut inventory = ResourceInventory {
            skills: vec![skill(0)],
            skill_diagnostics: vec![
                ResourceDiagnostic {
                    severity: DiagnosticSeverity::Warning,
                    path: Some("/skills/x/SKILL.md".into()),
                    message: "m".repeat(8192),
                    collision: None,
                };
                1000
            ],
            diagnostics: vec!["legacy".into()],
            ..ResourceInventory::default()
        };
        assert!(serialized(&inventory) > MAX_RESOURCE_INVENTORY_BYTES);
        fit(&mut inventory, Omitted::default());
        // Cutting the messages was enough.
        assert_eq!(inventory.skill_diagnostics.len(), 1000);
        assert!(
            inventory
                .skill_diagnostics
                .iter()
                .all(|diagnostic| diagnostic.message == "m".repeat(256))
        );
        assert_eq!(inventory.skills, [skill(0)]);
        assert_eq!(inventory.diagnostics, ["legacy"]);
        assert!(serialized(&inventory) <= MAX_RESOURCE_INVENTORY_BYTES);
    }

    #[test]
    fn skill_descriptions_go_after_every_warning_the_last_skills_first() {
        // Long skill descriptions alone pass the budget.
        let description = escaped(MAX_RESOURCE_INVENTORY_BYTES / 6 / 2048 + 1);
        let mut inventory = ResourceInventory {
            skills: (0..2048)
                .map(|index| SkillInfo {
                    description: description.clone(),
                    ..skill(index)
                })
                .collect(),
            skill_diagnostics: vec![collision()],
            prompt_diagnostics: vec![collision()],
            diagnostics: vec!["legacy".into()],
            ..ResourceInventory::default()
        };
        assert!(serialized(&inventory) > MAX_RESOURCE_INVENTORY_BYTES);
        fit(&mut inventory, Omitted::default());
        assert!(serialized(&inventory) <= MAX_RESOURCE_INVENTORY_BYTES);
        assert!(inventory.diagnostics.is_empty());
        assert_eq!(
            notes(&inventory.skill_diagnostics),
            ["1 more warning was left out."]
        );
        assert_eq!(
            notes(&inventory.prompt_diagnostics),
            ["1 more warning was left out."]
        );
        // Every skill stays, and only the last ones lost their descriptions.
        assert_eq!(inventory.skills.len(), 2048);
        let kept = inventory
            .skills
            .iter()
            .take_while(|skill| skill.description == description)
            .count();
        assert!(kept > 1024 && kept < 2048, "{kept}");
        assert!(
            inventory.skills[kept..]
                .iter()
                .all(|skill| skill.description.is_empty())
        );
    }

    #[test]
    fn diagnostics_at_discoverys_caps_are_cut_to_the_budget_and_counted() {
        // Discovery's caps: 64 prompt and context warnings together, each
        // also a legacy string, and 128 skill warnings.
        let legacy = format!(
            "{}: prompt /{} already loaded from {}",
            escaped(4096),
            escaped(255),
            escaped(4096)
        );
        let mut inventory = ResourceInventory {
            instructions: vec![escaped(4096); 4],
            templates: vec![
                PromptTemplateInfo {
                    name: "t".into(),
                    description: escaped(1024),
                    argument_hint: None,
                    path: escaped(4096),
                    scope: Some(ResourceScope::Project),
                };
                32
            ],
            diagnostics: vec![legacy; 64],
            prompt_diagnostics: vec![collision(); 32],
            context_diagnostics: vec![collision(); 32],
            skill_diagnostics: vec![collision(); 128],
            skills: (0..512).map(skill).collect(),
            extensions: vec![
                ExtensionInfo {
                    name: "e".repeat(32),
                    path: escaped(4096),
                    scope: ResourceScope::User,
                };
                16
            ],
        };
        assert!(serialized(&inventory) > 2 * MAX_RESOURCE_INVENTORY_BYTES);
        let templates = inventory.templates.clone();
        let extensions = inventory.extensions.clone();
        let skills = inventory.skills.clone();
        fit(&mut inventory, Omitted::default());
        let size = serialized(&inventory);
        assert!(size <= MAX_RESOURCE_INVENTORY_BYTES, "{size}");
        assert!(size > MAX_RESOURCE_INVENTORY_BYTES - 128 * 1024, "{size}");
        // Only legacy strings and diagnostics went: the skills keep their
        // descriptions for the `skill:` commands' menu.
        assert_eq!(inventory.templates, templates);
        assert_eq!(inventory.extensions, extensions);
        assert_eq!(inventory.skills, skills);
        assert!(inventory.diagnostics.is_empty());
        // The longest list lost the most, and each list says how many.
        let kept = |list: &[ResourceDiagnostic]| {
            list.iter()
                .filter(|diagnostic| diagnostic.path.is_some())
                .count()
        };
        let skill_kept = kept(&inventory.skill_diagnostics);
        let prompt_kept = kept(&inventory.prompt_diagnostics);
        let context_kept = kept(&inventory.context_diagnostics);
        assert!(skill_kept > 0 && skill_kept < 128);
        assert!(prompt_kept.abs_diff(context_kept) <= 1);
        assert!(
            skill_kept.abs_diff(prompt_kept) <= 1,
            "{skill_kept} {prompt_kept}"
        );
        for (list, total) in [
            (&inventory.skill_diagnostics, 128),
            (&inventory.prompt_diagnostics, 32),
            (&inventory.context_diagnostics, 32),
        ] {
            let left_out = total - kept(list);
            assert_eq!(
                notes(list),
                [format!("{left_out} more warnings were left out.")]
            );
        }
    }

    #[test]
    fn skills_go_last_when_their_entries_alone_pass_the_budget() {
        let name = escaped(8192);
        let mut inventory = ResourceInventory {
            skills: (0..256)
                .map(|index| SkillInfo {
                    name: name.clone(),
                    ..skill(index)
                })
                .collect(),
            skill_diagnostics: vec![collision(); 4],
            prompt_diagnostics: vec![collision()],
            ..ResourceInventory::default()
        };
        assert!(serialized(&inventory) > MAX_RESOURCE_INVENTORY_BYTES);
        fit(&mut inventory, Omitted::default());
        assert!(serialized(&inventory) <= MAX_RESOURCE_INVENTORY_BYTES);
        let left_out = 256 - inventory.skills.len();
        assert!(left_out > 0);
        assert_eq!(inventory.skills[0].name, name);
        assert!(inventory.skills[0].description.is_empty());
        assert_eq!(
            notes(&inventory.skill_diagnostics),
            [
                format!("{left_out} more skills were left out of the listing."),
                "4 more warnings were left out.".into(),
            ]
        );
        assert_eq!(
            notes(&inventory.prompt_diagnostics),
            ["1 more warning was left out."]
        );
    }
}
