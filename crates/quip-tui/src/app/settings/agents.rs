use super::{Field, Modal, Mode, checkbox};
use quip_types::{AgentFileAccess, AgentSettings, AgentWorkspaceChoice, PausedRootMail};
use std::num::NonZeroU16;

const FILE_ACCESS: &[(AgentFileAccess, &str)] = &[
    (AgentFileAccess::None, "None"),
    (AgentFileAccess::Read, "Read only"),
    (AgentFileAccess::ReadWrite, "Read and write"),
];
const WORKSPACES: &[(AgentWorkspaceChoice, &str)] = &[
    (AgentWorkspaceChoice::Worktree, "Isolated Git worktree"),
    (AgentWorkspaceChoice::Shared, "Shared working directory"),
    (AgentWorkspaceChoice::Research, "Read-only research"),
];

#[derive(Clone, Copy)]
pub(super) enum Page {
    Permissions,
    Files,
    Workspace,
}

fn root_limits(settings: AgentSettings, sequences: Option<u32>) -> String {
    let children = match (settings.root_fan_out, sequences) {
        (Some(limit), _) => limit.to_string(),
        (None, None) if settings.root_children(1) != settings.root_children(u32::MAX) => {
            "Automatic (based on available slots)".into()
        }
        (None, _) => format!(
            "Automatic ({})",
            settings.root_children(sequences.unwrap_or(1))
        ),
    };
    match sequences {
        Some(slots) => format!(
            "Children per root chat: {children} ({} total descendants)",
            AgentSettings::root_descendants(slots),
        ),
        None => format!("Children per root chat: {children}"),
    }
}

impl Page {
    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Permissions => "Agent permissions and coordination",
            Self::Files => "File access for agents",
            Self::Workspace => "Default workspace for new subagents",
        }
    }

    pub(super) fn len(self) -> usize {
        match self {
            Self::Permissions => 12,
            Self::Files => FILE_ACCESS.len(),
            Self::Workspace => WORKSPACES.len(),
        }
    }

    pub(super) fn options(self, settings: AgentSettings, sequences: Option<u32>) -> Vec<String> {
        let permissions = settings.permissions;
        match self {
            Self::Permissions => vec![
                format!(
                    "File access: {}",
                    FILE_ACCESS[Self::Files.selected(settings, 0)].1
                ),
                checkbox(
                    if permissions.files == AgentFileAccess::ReadWrite {
                        "Allow shell commands"
                    } else {
                        "Allow shell commands (requires read and write)"
                    },
                    permissions.shell,
                ),
                checkbox("Allow browser tools", permissions.browser),
                checkbox("Allow spawning subagents", permissions.spawn),
                format!("Max children per agent: {}", settings.max_fan_out),
                format!("Max subagent depth: {}", settings.max_depth),
                format!(
                    "Default workspace: {}",
                    WORKSPACES[Self::Workspace.selected(settings, 0)].1
                ),
                checkbox(
                    "Paused chats answer agent mail in one turn",
                    settings.mail.paused_root == PausedRootMail::OneTurn,
                ),
                root_limits(settings, sequences),
                checkbox(
                    "Encourage use of side agents by default (override per chat in /model)",
                    settings.encourage_side_agents,
                ),
                match settings.job_reminder_minutes {
                    0 => "Background job reminders: Off".into(),
                    minutes => format!("Background job reminders: Every {minutes} min"),
                },
                "Back to settings".into(),
            ],
            Self::Files => FILE_ACCESS
                .iter()
                .map(|(_, label)| (*label).into())
                .collect(),
            Self::Workspace => WORKSPACES
                .iter()
                .map(|(_, label)| (*label).into())
                .collect(),
        }
    }

    pub(super) fn selected(self, settings: AgentSettings, previous: usize) -> usize {
        match self {
            Self::Permissions => previous,
            Self::Files => FILE_ACCESS
                .iter()
                .position(|(file, _)| *file == settings.permissions.files)
                .unwrap(),
            Self::Workspace => WORKSPACES
                .iter()
                .position(|(kind, _)| *kind == settings.default_workspace)
                .unwrap(),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Limit {
    Root,
    FanOut,
    Depth,
}

impl Limit {
    fn max(self) -> u16 {
        match self {
            Self::Root | Self::FanOut => AgentSettings::MAX_FAN_OUT,
            Self::Depth => AgentSettings::MAX_DEPTH,
        }
    }

    pub(super) fn title(self) -> String {
        let name = match self {
            Self::Root => {
                return format!(
                    "Children per root chat (1–{} or blank for Automatic)",
                    self.max()
                );
            }
            Self::FanOut => "Maximum children per agent",
            Self::Depth => "Maximum subagent depth",
        };
        format!("{name} (1–{})", self.max())
    }

    pub(super) fn set(self, settings: &mut AgentSettings, input: &str) -> Result<(), String> {
        let input = input.trim();
        if matches!(self, Self::Root) && input.is_empty() {
            settings.root_fan_out = None;
            return Ok(());
        }
        let value = input
            .parse::<NonZeroU16>()
            .ok()
            .filter(|n| input.bytes().all(|b| b.is_ascii_digit()) && n.get() <= self.max())
            .ok_or_else(|| format!("Enter a whole number from 1 to {}.", self.max()))?;
        match self {
            Self::Root => settings.root_fan_out = Some(value),
            Self::FanOut => settings.max_fan_out = value,
            Self::Depth => settings.max_depth = value,
        }
        Ok(())
    }
}

impl Modal {
    pub(super) fn agent_toggle(&mut self) -> bool {
        let p = &mut self.draft.agents.permissions;
        match self.selected {
            1 if p.files != AgentFileAccess::ReadWrite => {
                self.error =
                    Some("Choose read and write file access to enable shell commands.".into());
            }
            1 => p.shell = !p.shell,
            2 => p.browser = !p.browser,
            3 => p.spawn = !p.spawn,
            7 => {
                let mail = &mut self.draft.agents.mail;
                mail.paused_root = match mail.paused_root {
                    PausedRootMail::Hold => PausedRootMail::OneTurn,
                    PausedRootMail::OneTurn => PausedRootMail::Hold,
                };
            }
            9 => self.draft.agents.encourage_side_agents = !self.draft.agents.encourage_side_agents,
            _ => return false,
        }
        true
    }

    pub(super) fn select_agent_option(&mut self, page: Page) {
        match page {
            Page::Permissions => match self.selected {
                0 => self.show(Mode::Agents(Page::Files)),
                4 => self.edit(Field::AgentLimit(Limit::FanOut)),
                5 => self.edit(Field::AgentLimit(Limit::Depth)),
                6 => self.show(Mode::Agents(Page::Workspace)),
                8 => self.edit(Field::AgentLimit(Limit::Root)),
                10 => self.edit(Field::JobReminder),
                11 => self.show(Mode::Main),
                _ => unreachable!(),
            },
            Page::Files => {
                let p = &mut self.draft.agents.permissions;
                p.files = FILE_ACCESS[self.selected].0;
                if p.files != AgentFileAccess::ReadWrite {
                    p.shell = false;
                }
                self.back();
            }
            Page::Workspace => {
                self.draft.agents.default_workspace = WORKSPACES[self.selected].0;
                self.back();
            }
        }
    }
}
