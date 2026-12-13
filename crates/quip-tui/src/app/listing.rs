//! The loaded-resources listing, drawn between the startup header and the
//! transcript. Collapsed, it is a few rows: one that counts the skills,
//! prompts, extensions and context files that loaded, one per diagnostic
//! section that counts its problems, and one that counts the project
//! resources that do not start until trusted, so a long listing never pushes
//! the header off the screen. Ctrl+O, which expands the header, or in
//! fullscreen a click on a listing row, draws the sections in full as the
//! reference agent 1.8.0 draws them
//! (`interactive-mode.js` `showLoadedResources`, `formatScopeGroups` and
//! `formatDiagnostics`), with the name of a skill or extension that its path
//! does not give. The reference agent lists names when collapsed and always
//! shows its diagnostics in full; Quip departs from it at the owner's
//! request. The upstream MIT notice is the license file in this crate's `src`
//! directory.

use super::{App, collate::locale_compare};
use crate::transcript::safe_text;
use quip_types::{
    DiagnosticSeverity, OmissionNote, PromptTemplateInfo, ResourceCollision, ResourceDiagnostic,
    ResourceInventory, ResourceScope, compat,
};
use ratatui::{
    style::Style,
    text::{Line, Span},
};
use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[cfg(not(test))]
use crate::palette::role;
// The tests give each role a style of its own, since the fallback palette
// draws some alike, such as `mdHeading` and `warning`.
#[cfg(test)]
use tests::role;

#[cfg(test)]
mod tests;

/// The key that expands the header and the listing, as the collapsed rows
/// name it. Key handling binds Ctrl+O itself: the keymap's
/// `app.tools.expand` does not reach it yet, so a keybinding file cannot
/// move it and the rows name it as the header does.
pub(super) const EXPAND_KEY: &str = "ctrl+o";

/// What the collapsed rows name in fullscreen, where the mouse is captured
/// and a click on a listing row expands it as Ctrl+O does.
const EXPAND_KEY_OR_CLICK: &str = "ctrl+o or click";

/// The roles the listing draws with.
const ROLES: [&str; 7] = [
    "accent",
    "dim",
    "error",
    "mdHeading",
    "mdLink",
    "success",
    "warning",
];

/// A listing section that the terminal's own loads fill, after the
/// daemon's sections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClientSection {
    /// The reference agent's `[Theme conflicts]`.
    ThemeConflicts,
    /// Quip's `[Keybinding issues]`, for keybinding problems the reference
    /// agent ignores.
    KeybindingIssues,
}

/// A diagnostic from a client-side load, drawn as the reference agent draws
/// resource diagnostics. themes-keybindings fills these from its loads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClientDiagnostic {
    pub(crate) section: ClientSection,
    pub(crate) diagnostic: ResourceDiagnostic,
}

/// A file the terminal loaded itself, such as a theme. A diagnostic path at or
/// under it shows its source, such as `user ~/.quip/themes/solarized.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClientSource {
    pub(crate) path: String,
    pub(crate) scope: ResourceScope,
    /// The source shown in the scope's place, when the scope alone does not
    /// say it: `auto (user)` for a theme a theme directory's scan found, or
    /// `path (temp)` for a `--theme` file loaded for this run only.
    pub(crate) label: Option<&'static str>,
}

/// What the terminal's own loads add to the listing. themes-keybindings
/// fills it from its theme and keybinding loads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClientResources {
    /// Every loaded theme, as the reference agent adds each loaded theme to
    /// `sourceInfos`.
    pub(crate) sources: Vec<ClientSource>,
    pub(crate) diagnostics: Vec<ClientDiagnostic>,
}

/// The attached chat's project trust, as the listing shows it after the
/// context files' warnings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct TrustListing {
    /// Expanded, under `[Resource diagnostics]`: a line for each project
    /// resource that does not start, how many the trust view left out, then
    /// the folder's own problems and why saved decisions cannot be read.
    pub(super) lines: Vec<String>,
    /// The valid project resources that do not start until a trust decision
    /// admits them, by kind: the kind's name, such as `MCP server`, and how
    /// many, leaving out a kind with none.
    pub(super) ignored: Vec<(&'static str, usize)>,
    /// The project resources that can never start, the folder's own problems
    /// and saved decisions that cannot be read.
    pub(super) problems: usize,
    /// The project resources past the most one trust view holds, which
    /// neither the lines nor the counts include, since the terminal does not
    /// know whether they start.
    pub(super) omitted: usize,
}

/// No project trust to show, as outside a chat.
pub(super) static NO_TRUST: TrustListing = TrustListing {
    lines: Vec::new(),
    ignored: Vec::new(),
    problems: 0,
    omitted: 0,
};

impl App {
    /// The listing for the attached chat, after the header's last blank row.
    pub(super) fn loaded_resources(&mut self, width: u16) -> &[Line<'static>] {
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from);
        // Found as the daemon finds it, from this terminal's environment,
        // which the chat's snapshot captured.
        let agent = crate::presentation::compat_agent_dir(|name| std::env::var_os(name));
        let trust = self.trust_listing();
        let listing = Listing {
            inventory: &self.resources,
            extension_issues: &self.extension_issues,
            trust: &trust,
            client: &self.client_resources,
            cwd: self
                .session
                .as_ref()
                .map(|session| Path::new(session.effective_cwd())),
            home: home.as_deref(),
            agent: agent.as_deref(),
            quiet: self.preferences.quiet_startup != quip_types::QuietStartup::Off,
            fullscreen: self.fullscreen,
        };
        self.listing.rows(listing, width, self.startup_expanded)
    }
}

/// The listing's rows from the last frame, and what they were drawn from.
/// A frame is drawn every 33 ms during a turn, and sorting, labelling and
/// wrapping a large inventory each time is slow, so the rows are kept until
/// one of their inputs differs. The inputs are compared, rather than
/// changes counted, so the rows stay right however a field is changed.
#[derive(Default)]
pub(crate) struct ListingCache {
    drawn: Option<Drawn>,
    rows: Vec<Line<'static>>,
    /// How many times the rows were drawn.
    #[cfg(test)]
    draws: usize,
}

/// Everything the listing's rows depend on.
#[derive(PartialEq)]
struct Drawn {
    width: u16,
    expanded: bool,
    /// The palette's styles for [`ROLES`], which change when the terminal
    /// reports its colors.
    styles: [Style; ROLES.len()],
    cwd: Option<PathBuf>,
    home: Option<PathBuf>,
    agent: Option<PathBuf>,
    quiet: bool,
    fullscreen: bool,
    extension_issues: Vec<String>,
    trust: TrustListing,
    client: ClientResources,
    inventory: ResourceInventory,
}

impl ListingCache {
    fn rows(&mut self, listing: Listing<'_>, width: u16, expanded: bool) -> &[Line<'static>] {
        let styles = ROLES.map(role);
        let fresh = self.drawn.as_ref().is_some_and(|drawn| {
            drawn.width == width
                && drawn.expanded == expanded
                && drawn.styles == styles
                && drawn.cwd.as_deref() == listing.cwd
                && drawn.home.as_deref() == listing.home
                && drawn.agent.as_deref() == listing.agent
                && drawn.quiet == listing.quiet
                && drawn.fullscreen == listing.fullscreen
                && drawn.extension_issues == listing.extension_issues
                && drawn.trust == *listing.trust
                && drawn.client == *listing.client
                && drawn.inventory == *listing.inventory
        });
        if !fresh {
            self.rows = listing.rows(width, expanded);
            self.drawn = Some(Drawn {
                width,
                expanded,
                styles,
                cwd: listing.cwd.map(Path::to_path_buf),
                home: listing.home.map(Path::to_path_buf),
                agent: listing.agent.map(Path::to_path_buf),
                quiet: listing.quiet,
                fullscreen: listing.fullscreen,
                extension_issues: listing.extension_issues.to_vec(),
                trust: listing.trust.clone(),
                client: listing.client.clone(),
                inventory: listing.inventory.clone(),
            });
            #[cfg(test)]
            {
                self.draws += 1;
            }
        }
        &self.rows
    }
}

/// What the listing shows, and the paths it shortens against.
struct Listing<'a> {
    inventory: &'a ResourceInventory,
    /// Sanitized extension diagnostics, which carry no path or severity.
    extension_issues: &'a [String],
    /// The project resources that do not start and the folder's trust
    /// problems: a row of counts, collapsed, and expanded, lines that
    /// `[Resource diagnostics]` lists after the context files' warnings.
    trust: &'a TrustListing,
    client: &'a ClientResources,
    /// The chat's working directory, against which a relative compatible
    /// agent directory is resolved. From a daemon that sends no template
    /// groups, templates under its `.quip/prompts` or the legacy project
    /// directory's `prompts` are `project`.
    cwd: Option<&'a Path>,
    /// Paths under it show as `~/…`, as the reference agent's `shortenHomePath`
    /// shows them.
    home: Option<&'a Path>,
    /// The compatible agent directory, which may be relative to the chat's
    /// working directory. A path in it, or in the working directory's legacy
    /// project directory, shows as that directory's label and the rest of
    /// the path, such as `compatible agent directory/AGENTS.md`.
    agent: Option<&'a Path>,
    /// A quiet startup, `[ui].quiet_startup` `header` or `true`, which the
    /// terminal read when it started: only the diagnostics show, as count
    /// rows or, expanded, in full.
    quiet: bool,
    /// Whether the listing is drawn in fullscreen. There the mouse is
    /// captured, so a click on a row expands or collapses the listing and
    /// the collapsed rows name the click beside Ctrl+O, and a scrollbar can
    /// take the last column, which the collapsed rows leave free.
    fullscreen: bool,
}

/// Where the terminal's own theme loads are shown from, for text drawn
/// outside a chat, such as `quip theme check`'s: the working directory, the
/// home directory and the compatible agent directory, as the listing shortens
/// and labels paths against them.
#[derive(Clone, Copy, Default)]
pub(crate) struct ThemeText<'a> {
    pub(crate) cwd: Option<&'a Path>,
    pub(crate) home: Option<&'a Path>,
    pub(crate) agent: Option<&'a Path>,
}

impl ThemeText<'_> {
    /// The `[Theme conflicts]` section of `client`, as the expanded listing
    /// draws it, in plain text without control characters: its title, then
    /// each row, unwrapped. Empty when the section does not show.
    pub(crate) fn conflicts(&self, client: &ClientResources) -> Vec<String> {
        let inventory = ResourceInventory::default();
        let rows = self.listing(&inventory, client).rows(u16::MAX, true);
        let mut lines: Vec<String> = rows
            .iter()
            .map(|row| row.spans.iter().map(|span| span.content.as_ref()).collect())
            .collect();
        while lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        let start = lines.iter().position(|line| !line.is_empty());
        lines.split_off(start.unwrap_or(lines.len()))
    }

    /// `path` after the label of where `client` loaded it from, such as
    /// `auto (user) ~/.quip/themes/ocean.json`, as `[Theme conflicts]` shows
    /// a theme's file, without control characters.
    pub(crate) fn source(&self, client: &ClientResources, path: &str) -> String {
        let inventory = ResourceInventory::default();
        safe(&self.listing(&inventory, client).sources().path(path))
    }

    fn listing<'a>(
        &self,
        inventory: &'a ResourceInventory,
        client: &'a ClientResources,
    ) -> Listing<'a>
    where
        Self: 'a,
    {
        Listing {
            inventory,
            extension_issues: &[],
            trust: &NO_TRUST,
            client,
            cwd: self.cwd,
            home: self.home,
            agent: self.agent,
            // Only the diagnostic sections.
            quiet: true,
            fullscreen: false,
        }
    }
}

/// One logical line of a section: spans whose text may hold newlines, which
/// start new rows as they do in the reference agent's `Text`.
type Spans = Vec<Span<'static>>;

/// An entry of the reference agent's `buildScopeGroups`.
struct Entry<'a> {
    path: &'a str,
    scope: ResourceScope,
    package: Option<&'a str>,
    label: String,
}

impl Listing<'_> {
    fn rows(&self, width: u16, expanded: bool) -> Vec<Line<'static>> {
        let mut out = Rows {
            width: usize::from(width.max(1)),
            rows: Vec::new(),
        };
        if expanded {
            self.sections(&mut out);
        } else {
            self.summary(&mut out);
        }
        out.rows
    }

    /// The collapsed listing: a row that counts what loaded, which a quiet
    /// startup leaves out, then a row for each diagnostic section with its
    /// counts and one for the project trust, the last row ending with the
    /// key that expands them, and in fullscreen the click, and a blank row
    /// after them. In fullscreen they stop a column short of the edge, where
    /// the scrollbar would cut them.
    fn summary(&self, out: &mut Rows) {
        let inventory = self.inventory;
        // Skills the daemon left out of a long inventory still loaded.
        let unlisted: usize = inventory
            .skill_diagnostics
            .iter()
            .filter_map(OmissionNote::parse)
            .map(|note| match note {
                OmissionNote::Skills(count) => count,
                OmissionNote::Warnings(_) => 0,
            })
            .sum();
        let loaded: Vec<String> = [
            (inventory.skills.len() + unlisted, "skill"),
            (inventory.templates.len(), "prompt"),
            (inventory.extensions.len(), "extension"),
            (inventory.instructions.len(), "context file"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, noun)| counted(count, noun))
        .collect();
        let mut rows: Vec<Vec<Unit>> = Vec::new();
        if !self.quiet && !loaded.is_empty() {
            let last = loaded.len() - 1;
            rows.push(
                loaded
                    .into_iter()
                    .enumerate()
                    .map(|(index, count)| {
                        let (joint, text) = match index {
                            0 => ("", format!("Loaded {count}")),
                            _ => (" ", count),
                        };
                        let comma = if index < last { "," } else { "" };
                        (joint, Span::styled(format!("{text}{comma}"), role("dim")))
                    })
                    .collect(),
            );
        }
        let listed = rows.len();
        rows.extend(
            self.diagnostic_sections()
                .iter()
                .filter_map(Section::counts),
        );
        rows.extend(self.trust_counts());
        let what = if rows.len() > listed {
            "for details"
        } else {
            "to list"
        };
        if let Some(last) = rows.last_mut() {
            let key = if self.fullscreen {
                EXPAND_KEY_OR_CLICK
            } else {
                EXPAND_KEY
            };
            let hint = format!("{key} {what}");
            last.push((" · ", Span::styled(hint, role("dim"))));
        }
        for units in rows {
            out.summary(units, usize::from(self.fullscreen));
        }
        if !out.rows.is_empty() {
            out.blank();
        }
    }

    /// The expanded listing, as the reference agent draws it.
    fn sections(&self, out: &mut Rows) {
        let inventory = self.inventory;
        // The reference agent's `showListing`, which a quiet startup turns
        // off.
        let listed = !self.quiet;
        if listed && !inventory.instructions.is_empty() {
            out.blank();
            let body = inventory
                .instructions
                .iter()
                .map(|path| dim(format!("  {}", self.display(path))))
                .collect();
            out.section("[Context]", role("mdHeading"), body);
        }
        if listed && !inventory.skills.is_empty() {
            let body = scope_groups(
                inventory
                    .skills
                    .iter()
                    .map(|skill| Entry {
                        path: &skill.path,
                        scope: skill.scope,
                        package: skill.package.as_deref(),
                        label: named(self.display(&skill.path), &skill.name, |path| {
                            let file = path.file_name()?;
                            if file == "SKILL.md" {
                                path.parent()?.file_name()
                            } else {
                                path.file_stem()
                            }
                        }),
                    })
                    .collect(),
            );
            out.section("[Skills]", role("mdHeading"), body);
        }
        if listed && !inventory.templates.is_empty() {
            let body = scope_groups(
                inventory
                    .templates
                    .iter()
                    .map(|template| Entry {
                        path: &template.path,
                        scope: self.template_scope(template),
                        package: None,
                        label: format!("/{}", template.name),
                    })
                    .collect(),
            );
            out.section("[Prompts]", role("mdHeading"), body);
        }
        if listed && !inventory.extensions.is_empty() {
            let body = scope_groups(
                inventory
                    .extensions
                    .iter()
                    .map(|extension| Entry {
                        path: &extension.path,
                        scope: extension.scope,
                        package: None,
                        label: named(
                            self.extension_display(&extension.path),
                            &extension.name,
                            Path::file_name,
                        ),
                    })
                    .collect(),
            );
            out.section("[Extensions]", role("mdHeading"), body);
        }

        // The reference agent shows its diagnostics even when the listing is
        // quiet.
        let sources = self.sources();
        for section in self.diagnostic_sections() {
            let mut lines = match section.entries {
                Entries::Structured(diagnostics) => sources.diagnostics(diagnostics.into_iter()),
                Entries::Plain(diagnostics) | Entries::Legacy(diagnostics) => {
                    self.plain(diagnostics)
                }
            };
            lines.extend(self.plain(section.after));
            if !lines.is_empty() {
                out.section(section.title, role("warning"), lines);
            }
        }
    }

    /// The project trust's collapsed row, or `None` when it has nothing to
    /// report, in the warning color: how many project resources of each
    /// kind do not start until a trust decision admits them, with the
    /// command that makes one, how many trust problems there are and, since
    /// those counts leave them out, how many resources the trust view did
    /// not list.
    fn trust_counts(&self) -> Option<Vec<Unit>> {
        let trust = self.trust;
        let style = role("warning");
        let mut units: Vec<Unit> = Vec::new();
        let last = trust.ignored.len().saturating_sub(1);
        for (index, (noun, count)) in trust.ignored.iter().enumerate() {
            let count = counted(*count, noun);
            let (joint, text) = match index {
                0 => (
                    "",
                    format!("Project resources ignored until trusted: {count}"),
                ),
                _ => (" ", count),
            };
            let comma = if index < last { "," } else { "" };
            units.push((joint, Span::styled(format!("{text}{comma}"), style)));
        }
        if !units.is_empty() {
            units.push((" ", Span::styled("(/trust)", style)));
        }
        if trust.problems > 0 {
            let joint = if units.is_empty() { "" } else { " · " };
            let text = counted(trust.problems, "project trust problem");
            units.push((joint, Span::styled(text, style)));
        }
        if trust.omitted > 0 && !units.is_empty() {
            let text = format!(
                "{} not listed",
                counted(trust.omitted, "more project resource")
            );
            units.push((" · ", Span::styled(text, style)));
        }
        (!units.is_empty()).then_some(units)
    }

    /// The diagnostic sections, in the order they are drawn: the reference
    /// agent's, then Quip's `[Keybinding issues]` and `[Resource
    /// diagnostics]`.
    fn diagnostic_sections(&self) -> [Section<'_>; 6] {
        let inventory = self.inventory;
        let client = |section| {
            Entries::Structured(
                self.client
                    .diagnostics
                    .iter()
                    .filter(|diagnostic| diagnostic.section == section)
                    .map(|diagnostic| &diagnostic.diagnostic)
                    .collect(),
            )
        };
        let legacy =
            inventory.prompt_diagnostics.is_empty() && inventory.context_diagnostics.is_empty();
        // The daemon reports a later copy of a skill or template only when
        // it differs from the one that loaded, or for a skill, when it is a
        // project's that a skill from outside the project roots keeps out in
        // a folder no trust decision trusts, which the row counts as
        // differing too; the terminal reports every theme or keybinding name
        // it finds again.
        let differing = |one, many| Copies {
            one,
            many,
            verb: ("has a differing copy", "have differing copies"),
        };
        let repeated = |one, many| Copies {
            one,
            many,
            verb: ("is found more than once", "are found more than once"),
        };
        [
            Section {
                title: "[Skill warnings]",
                loading: "skills",
                copies: differing("skill", "skills"),
                entries: Entries::Structured(inventory.skill_diagnostics.iter().collect()),
                after: &[],
            },
            Section {
                title: "[Prompt conflicts]",
                loading: "prompts",
                copies: differing("prompt", "prompts"),
                entries: Entries::Structured(inventory.prompt_diagnostics.iter().collect()),
                after: &[],
            },
            Section {
                title: "[Extension issues]",
                loading: "extensions",
                copies: repeated("extension", "extensions"),
                entries: Entries::Plain(self.extension_issues),
                after: &[],
            },
            Section {
                title: "[Theme conflicts]",
                loading: "themes",
                copies: repeated("theme", "themes"),
                entries: client(ClientSection::ThemeConflicts),
                after: &[],
            },
            Section {
                title: "[Keybinding issues]",
                loading: "keybindings",
                copies: repeated("keybinding", "keybindings"),
                entries: client(ClientSection::KeybindingIssues),
                after: &[],
            },
            // Quip's own section for context file and settings warnings,
            // then the project trust's lines. A daemon that predates the
            // structured lists sends the warnings, with prompt warnings,
            // only as `<path>: <message>` strings, and reports every later
            // template of a loaded name.
            if legacy {
                Section {
                    title: "[Resource diagnostics]",
                    loading: "prompts, context files or settings",
                    copies: repeated("prompt", "prompts"),
                    entries: Entries::Legacy(&inventory.diagnostics),
                    after: &self.trust.lines,
                }
            } else {
                Section {
                    title: "[Resource diagnostics]",
                    loading: "context files or settings",
                    copies: repeated("context file", "context files"),
                    entries: Entries::Structured(inventory.context_diagnostics.iter().collect()),
                    after: &self.trust.lines,
                }
            },
        ]
    }

    /// The reference agent's `formatDisplayPath`: a path under the home
    /// directory as `~/…`.
    /// A path in the compatible agent directory or the legacy project
    /// directory shows by that directory's label instead.
    fn display(&self, path: &str) -> String {
        let candidate = Path::new(path);
        if let Some(shown) = self.labeled(candidate) {
            return shown;
        }
        let Some(home) = self.home.filter(|_| candidate.is_absolute()) else {
            return path.to_owned();
        };
        match normalize(candidate).strip_prefix(normalize(home)) {
            Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => path.to_owned(),
        }
    }

    /// The reference agent's `formatExtensionDisplayPath`: the path as
    /// [`Self::display`] shows it, without a final `/index.ts` or `/index.js`.
    fn extension_display(&self, path: &str) -> String {
        let display = self.display(path);
        let display = display.strip_suffix("/index.ts").unwrap_or(&display);
        display
            .strip_suffix("/index.js")
            .unwrap_or(display)
            .to_owned()
    }

    /// The directories whose paths show by their labels, the compatible
    /// agent directory first, since in the home directory it lies inside the
    /// legacy project directory. Both are normalized, and a relative agent
    /// directory is resolved against the working directory.
    fn label_roots(&self) -> Vec<(PathBuf, &'static str)> {
        let mut roots = Vec::new();
        if let Some(agent) = self.agent {
            let agent = match self.cwd {
                Some(cwd) => cwd.join(agent),
                None if agent.is_absolute() => agent.to_path_buf(),
                None => return roots,
            };
            roots.push((normalize(&agent), compat::AGENT_DIR_LABEL));
        }
        if let Some(cwd) = self.cwd {
            roots.push((
                normalize(&cwd.join(compat::PROJECT_DIR)),
                compat::PROJECT_DIR_LABEL,
            ));
        }
        roots
    }

    /// `path`, resolved against the working directory, by the label of the
    /// directory it is in, or `None` outside those directories.
    fn labeled(&self, path: &Path) -> Option<String> {
        let absolute = match self.cwd {
            Some(cwd) => normalize(&cwd.join(path)),
            None if path.is_absolute() => normalize(path),
            None => return None,
        };
        let roots = self.label_roots();
        let roots: Vec<_> = roots
            .iter()
            .map(|(root, label)| (root.as_path(), *label))
            .collect();
        compat::labeled(&absolute, &roots)
    }

    /// Text that may hold paths, with each path in a labeled directory
    /// shown by the label.
    fn label_text(&self, text: &str) -> String {
        let roots = self.label_roots();
        let roots: Vec<_> = roots
            .iter()
            .map(|(root, label)| (root.as_path(), *label))
            .collect();
        compat::label_text(text, &roots)
    }

    /// Diagnostics that are plain strings, as the reference agent draws a
    /// diagnostic without a path. A path in them that lies in a labeled
    /// directory shows by its label.
    fn plain(&self, diagnostics: &[String]) -> Vec<Spans> {
        diagnostics
            .iter()
            .map(|text| {
                vec![styled(
                    format!("  {}", self.label_text(text)),
                    role("warning"),
                )]
            })
            .collect()
    }

    /// A template's group, as the daemon sends it. A daemon that predates
    /// the field leaves it out, and the group is then guessed from the path.
    fn template_scope(&self, template: &PromptTemplateInfo) -> ResourceScope {
        template
            .scope
            .unwrap_or_else(|| self.guessed_template_scope(&template.path))
    }

    /// Templates from the working directory's `.quip/prompts` and the legacy
    /// project directory's `prompts` are `project`. The others, from the Quip
    /// config and compatible agent directories and from global `prompt_paths`,
    /// are `user`. A `prompt_paths` entry inside the
    /// project's prompt directories counts as `project` here, which is why a
    /// daemon sends each template's group.
    fn guessed_template_scope(&self, path: &str) -> ResourceScope {
        let parent = Path::new(path).parent();
        let project = self.cwd.is_some_and(|cwd| {
            [cwd.join(".quip"), cwd.join(compat::PROJECT_DIR)]
                .iter()
                .any(|directory| parent == Some(directory.join("prompts").as_path()))
        });
        if project {
            ResourceScope::Project
        } else {
            ResourceScope::User
        }
    }

    /// The reference agent's `sourceInfos`: where each loaded resource came
    /// from, by path. A later entry for the same path replaces an earlier one,
    /// in the reference agent's order: extensions, skills, templates, then the
    /// terminal's own themes.
    fn sources(&self) -> Sources<'_> {
        let inventory = self.inventory;
        let mut map = HashMap::new();
        for extension in &inventory.extensions {
            map.insert(extension.path.as_str(), Label::Scope(extension.scope, None));
        }
        for skill in &inventory.skills {
            map.insert(
                skill.path.as_str(),
                Label::Scope(skill.scope, skill.package.as_deref()),
            );
        }
        for template in &inventory.templates {
            map.insert(
                template.path.as_str(),
                Label::Scope(self.template_scope(template), None),
            );
        }
        for source in &self.client.sources {
            let label = match source.label {
                Some(label) => Label::Fixed(label),
                None => Label::Scope(source.scope, None),
            };
            map.insert(source.path.as_str(), label);
        }
        Sources { listing: self, map }
    }
}

struct Sources<'a> {
    listing: &'a Listing<'a>,
    map: HashMap<&'a str, Label<'a>>,
}

/// How a loaded resource's source is shown.
#[derive(Clone, Copy)]
enum Label<'a> {
    /// Its scope, after its package if it has one.
    Scope(ResourceScope, Option<&'a str>),
    /// A label of its own.
    Fixed(&'a str),
}

/// A diagnostic section of the listing.
struct Section<'a> {
    title: &'static str,
    /// What its problems are about, as its collapsed row says:
    /// `N problems loading <loading>`.
    loading: &'static str,
    /// How its collapsed row counts names found more than once.
    copies: Copies,
    entries: Entries<'a>,
    /// Lines drawn after the entries, expanded, which its collapsed row
    /// leaves to a row of their own: `[Resource diagnostics]`'s project
    /// trust lines.
    after: &'a [String],
}

/// How a collapsed row counts names found more than once: `1 <one> <verb>`
/// or `N <many> <verb>`, such as `2 skills have differing copies`.
struct Copies {
    one: &'static str,
    many: &'static str,
    verb: (&'static str, &'static str),
}

/// A diagnostic section's entries.
enum Entries<'a> {
    Structured(Vec<&'a ResourceDiagnostic>),
    /// Plain strings, which carry no path or severity and draw as warnings.
    Plain(&'a [String]),
    /// The plain strings of a daemon that predates the structured lists,
    /// among them its template collisions,
    /// `<path>: prompt /<name> already loaded from <path>`.
    Legacy(&'a [String]),
}

/// A piece of a collapsed listing row that stays on one row where it fits,
/// after the text that joins it to the piece before on the same row.
type Unit = (&'static str, Span<'static>);

impl Section<'_> {
    /// The section's collapsed row, or `None` when it has nothing to report:
    /// how many problems it has, in the warning color, or the error color
    /// when one is an error; how many names have later copies, which the
    /// first copy settles, dimmed; and how many warnings the daemon left out
    /// of a long list, in the warning color. A note of skills left out
    /// counts nothing here: they loaded, and the count row counts them.
    fn counts(&self) -> Option<Vec<Unit>> {
        let mut problems = 0;
        let mut error = false;
        let mut unlisted = 0;
        // The names found more than once, each counted once.
        let mut names: Vec<&str> = Vec::new();
        match &self.entries {
            Entries::Plain(diagnostics) => problems = diagnostics.len(),
            Entries::Legacy(diagnostics) => {
                for diagnostic in diagnostics.iter() {
                    match legacy_collision(diagnostic) {
                        Some(found) => names.push(found),
                        None => problems += 1,
                    }
                }
            }
            Entries::Structured(diagnostics) => {
                for diagnostic in diagnostics {
                    if let Some(collision) = &diagnostic.collision {
                        names.push(&collision.name);
                        continue;
                    }
                    match OmissionNote::parse(diagnostic) {
                        Some(OmissionNote::Skills(_)) => {}
                        Some(OmissionNote::Warnings(count)) => unlisted += count,
                        None => {
                            problems += 1;
                            error |= diagnostic.severity == DiagnosticSeverity::Error;
                        }
                    }
                }
            }
        }
        names.sort_unstable();
        names.dedup();
        let mut units: Vec<Unit> = Vec::new();
        let joint = |units: &Vec<Unit>| if units.is_empty() { "" } else { " · " };
        if problems > 0 {
            let style = role(if error { "error" } else { "warning" });
            let text = format!("{} loading {}", counted(problems, "problem"), self.loading);
            units.push((joint(&units), Span::styled(text, style)));
        }
        if !names.is_empty() {
            let Copies { one, many, verb } = &self.copies;
            let (text, used) = match names.len() {
                1 => (format!("1 {one} {};", verb.0), "first copy used"),
                count => (format!("{count} {many} {};", verb.1), "first copies used"),
            };
            units.push((joint(&units), Span::styled(text, role("dim"))));
            units.push((" ", Span::styled(used, role("dim"))));
        }
        if unlisted > 0 {
            let text = format!("{} not listed", counted(unlisted, "more warning"));
            units.push((joint(&units), Span::styled(text, role("warning"))));
        }
        (!units.is_empty()).then_some(units)
    }
}

/// The template name of an older daemon's collision string,
/// `<path>: prompt /<name> already loaded from <path>`.
fn legacy_collision(text: &str) -> Option<&str> {
    let (_, rest) = text.split_once(": prompt /")?;
    let (name, _) = rest.split_once(" already loaded from ")?;
    Some(name)
}

/// `count` and `noun`, with an `s` unless `count` is one.
fn counted(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// `label`, a path as the listing shows it, followed by `(name)` when the
/// name that `named_by` takes from the path, such as a skill's directory, is
/// not `name`: a skill whose frontmatter names it otherwise, or an extension
/// whose command, such as an interpreter, others may share.
fn named(
    label: String,
    name: &str,
    named_by: impl Fn(&Path) -> Option<&std::ffi::OsStr>,
) -> String {
    if named_by(Path::new(&label)).is_some_and(|given| given == name) {
        label
    } else {
        format!("{label} ({name})")
    }
}

impl Sources<'_> {
    /// The reference agent's `formatPathWithSource`: the path, after the label
    /// of the loaded resource at it or at its nearest ancestor, such as `user`
    /// or `plugin:docs (user)`.
    fn path(&self, path: &str) -> String {
        let mut current = path;
        let mut source = self.map.get(current);
        while source.is_none()
            && let Some(end) = current.rfind('/')
        {
            current = &current[..end];
            source = self.map.get(current);
        }
        let display = self.listing.display(path);
        let (scope, package) = match source {
            None => return display,
            Some(Label::Fixed(label)) => return format!("{label} {display}"),
            Some(&Label::Scope(scope, package)) => (scope, package),
        };
        let scope = match scope {
            ResourceScope::Project => Some("project"),
            ResourceScope::User => Some("user"),
            ResourceScope::Path => None,
        };
        match (package, scope) {
            (None, scope) => format!("{} {display}", scope.unwrap_or("path")),
            (Some(package), Some(scope)) => format!("{package} ({scope}) {display}"),
            (Some(package), None) => format!("{package} {display}"),
        }
    }

    /// The reference agent's `formatDiagnostics`: collisions grouped by name,
    /// with the winner marked `✓` and each skipped copy `✗`, then the other
    /// diagnostics as a path and an indented message, or the message alone.
    fn diagnostics<'d>(
        &self,
        diagnostics: impl Iterator<Item = &'d ResourceDiagnostic>,
    ) -> Vec<Spans> {
        let mut collisions: Vec<(&str, Vec<&ResourceCollision>)> = Vec::new();
        let mut others = Vec::new();
        for diagnostic in diagnostics {
            let Some(collision) = &diagnostic.collision else {
                others.push(diagnostic);
                continue;
            };
            match collisions
                .iter_mut()
                .find(|(name, _)| *name == collision.name)
            {
                Some((_, group)) => group.push(collision),
                None => collisions.push((&collision.name, vec![collision])),
            }
        }
        let mut lines = Vec::new();
        for (name, group) in collisions {
            lines.push(vec![styled(
                format!("  \"{name}\" collision:"),
                role("warning"),
            )]);
            // The marks reset the foreground, so the paths after them keep
            // the default color.
            lines.push(vec![
                Span::styled("    ", role("dim")),
                Span::styled("✓", role("success")),
                Span::raw(safe(&format!(" {}", self.path(&group[0].winner_path)))),
            ]);
            for collision in group {
                lines.push(vec![
                    Span::styled("    ", role("dim")),
                    Span::styled("✗", role("warning")),
                    Span::raw(safe(&format!(
                        " {} (skipped)",
                        self.path(&collision.loser_path)
                    ))),
                ]);
            }
        }
        for diagnostic in others {
            let style = role(match diagnostic.severity {
                DiagnosticSeverity::Error => "error",
                DiagnosticSeverity::Warning => "warning",
            });
            let message = self.listing.label_text(&diagnostic.message);
            match diagnostic.path.as_deref().filter(|path| !path.is_empty()) {
                Some(path) => {
                    lines.push(vec![styled(format!("  {}", self.path(path)), style)]);
                    lines.push(vec![styled(format!("    {message}"), style)]);
                }
                None => lines.push(vec![styled(format!("  {message}"), style)]),
            }
        }
        lines
    }
}

fn styled(text: String, style: Style) -> Span<'static> {
    Span::styled(safe(&text), style)
}

/// Terminal-safe text with each tab as three spaces, as the reference agent's
/// `Text` draws a tab.
fn safe(text: &str) -> String {
    safe_text(&text.replace('\t', "   "))
}

fn dim(text: String) -> Spans {
    vec![styled(text, role("dim"))]
}

/// The reference agent's `formatScopeGroups`: `project`, `user` and `path` in
/// turn, each with its entries sorted by path, then its packages by name with
/// their entries.
fn scope_groups(entries: Vec<Entry<'_>>) -> Vec<Spans> {
    let mut lines = Vec::new();
    for (scope, name) in [
        (ResourceScope::Project, "project"),
        (ResourceScope::User, "user"),
        (ResourceScope::Path, "path"),
    ] {
        let mut paths: Vec<&Entry> = entries
            .iter()
            .filter(|entry| entry.scope == scope && entry.package.is_none())
            .collect();
        let mut packages: Vec<&str> = entries
            .iter()
            .filter(|entry| entry.scope == scope)
            .filter_map(|entry| entry.package)
            .collect();
        if paths.is_empty() && packages.is_empty() {
            continue;
        }
        lines.push(vec![Span::raw("  "), Span::styled(name, role("accent"))]);
        paths.sort_by(|left, right| locale_compare(left.path, right.path));
        lines.extend(
            paths
                .iter()
                .map(|entry| dim(format!("    {}", entry.label))),
        );
        packages.sort_by(|left, right| locale_compare(left, right));
        packages.dedup();
        for package in packages {
            lines.push(vec![
                Span::raw("    "),
                styled(package.to_owned(), role("mdLink")),
            ]);
            let mut items: Vec<&Entry> = entries
                .iter()
                .filter(|entry| entry.scope == scope && entry.package == Some(package))
                .collect();
            items.sort_by(|left, right| locale_compare(left.path, right.path));
            lines.extend(
                items
                    .iter()
                    .map(|entry| dim(format!("      {}", entry.label))),
            );
        }
    }
    lines
}

/// Node's `path.resolve` for an absolute path: `.` and `..` resolved
/// without touching the filesystem.
fn normalize(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normal.pop();
            }
            other => normal.push(other),
        }
    }
    normal
}

/// The listing's rows, each section a `Text` with no padding followed by one
/// blank row.
struct Rows {
    width: usize,
    rows: Vec<Line<'static>>,
}

impl Rows {
    fn blank(&mut self) {
        self.rows.push(Line::raw(""));
    }

    fn section(&mut self, title: &'static str, style: Style, body: Vec<Spans>) {
        self.line(vec![Span::styled(title, style)]);
        for line in body {
            self.line(line);
        }
        self.blank();
    }

    /// A collapsed listing row, a column in from the edge as the header's
    /// intro is, unless the screen is one column wide, and `reserve` columns
    /// short of the other edge while a column is left. A unit that does not
    /// fit after the others starts a new row without the text that would
    /// have joined it, and one wider than a row wraps at its spaces, its last
    /// row taking what follows.
    fn summary(&mut self, units: Vec<Unit>, reserve: usize) {
        let indent = usize::from(self.width > 1);
        let width = (self.width - indent).saturating_sub(reserve).max(1);
        let mut row: Spans = Vec::new();
        let mut used = 0;
        for (joint, unit) in units {
            let unit_width = unit.content.width();
            if !row.is_empty() {
                if used + joint.width() + unit_width <= width {
                    // A space joins text of one style; a dot is dimmed.
                    let style = if joint == " " {
                        unit.style
                    } else {
                        role("dim")
                    };
                    row.push(Span::styled(joint, style));
                    used += joint.width();
                } else {
                    self.indented(std::mem::take(&mut row), indent);
                    used = 0;
                }
            }
            if used + unit_width <= width {
                used += unit_width;
                row.push(unit);
                continue;
            }
            let mut pieces = wrap(&[unit], width, Style::default());
            let last = pieces.pop().unwrap_or_default();
            for piece in pieces {
                self.indented(piece.spans, indent);
            }
            used = last.width();
            row = last.spans;
        }
        if !row.is_empty() {
            self.indented(row, indent);
        }
    }

    fn indented(&mut self, mut spans: Spans, indent: usize) {
        if indent > 0 {
            spans.insert(0, Span::raw(" "));
        }
        self.rows.push(Line::from(spans));
    }

    /// One line of spans, split at its newlines, each part wrapped.
    fn line(&mut self, spans: Spans) {
        let mut logical = Vec::new();
        for span in spans {
            let mut parts = span.content.split('\n');
            if let Some(first) = parts.next().filter(|part| !part.is_empty()) {
                logical.push(Span::styled(first.to_owned(), span.style));
            }
            for part in parts {
                let line = std::mem::take(&mut logical);
                // The reference agent's color for this span closes after its
                // last part, so the part before a newline ends with it still
                // open.
                self.rows.extend(wrap(&line, self.width, span.style));
                if !part.is_empty() {
                    logical.push(Span::styled(part.to_owned(), span.style));
                }
            }
        }
        // The reference agent closes every color at the end of a line.
        self.rows
            .extend(wrap(&logical, self.width, Style::default()));
    }
}

/// The reference TUI's `wrapTextWithAnsi` for one line of terminal-safe spans.
/// Runs of spaces and runs of other text are tokens, and so is each CJK
/// grapheme. A token that does not fit starts the next row, a space run where a
/// row breaks is dropped, and a word wider than a row is broken by grapheme.
/// Leading spaces are a token too, so indented text whose first word does not
/// fit beside them leaves an empty row. Where colored text breaks at spaces,
/// the reference agent's next row starts with the color's escape codes, so a
/// word wider than a row that follows leaves an empty row as well, unless the
/// color closed with those spaces at the end of the line. `end` is the style
/// still open where the line ends: the default when every color closes there,
/// or a span's style when the line ends at a newline inside it. Rows lose their
/// trailing spaces.
pub(super) fn wrap(spans: &[Span<'static>], width: usize, end: Style) -> Vec<Line<'static>> {
    let graphemes: Vec<(&str, usize, Style)> = spans
        .iter()
        .flat_map(|span| {
            span.content
                .graphemes(true)
                .map(move |grapheme| (grapheme, grapheme.width(), span.style))
        })
        .collect();
    let row = |indices: &[usize]| {
        let mut end = indices.len();
        while end > 0
            && graphemes[indices[end - 1]]
                .0
                .chars()
                .all(char::is_whitespace)
        {
            end -= 1;
        }
        let mut line: Vec<Span<'static>> = Vec::new();
        for &index in &indices[..end] {
            let (text, _, style) = graphemes[index];
            match line.last_mut().filter(|last| last.style == style) {
                Some(last) => last.content.to_mut().push_str(text),
                None => line.push(Span::styled(text.to_owned(), style)),
            }
        }
        Line::from(line)
    };
    if graphemes.iter().map(|grapheme| grapheme.1).sum::<usize>() <= width {
        return vec![row(&(0..graphemes.len()).collect::<Vec<_>>())];
    }

    // The reference agent's `splitIntoTokensWithAnsi`.
    let mut tokens: Vec<std::ops::Range<usize>> = Vec::new();
    let mut start = 0;
    for index in 0..graphemes.len() {
        let text = graphemes[index].0;
        let space = text == " ";
        if !space && cjk(text) {
            if start < index {
                tokens.push(start..index);
            }
            tokens.push(index..index + 1);
            start = index + 1;
        } else if start < index && (graphemes[index - 1].0 == " ") != space {
            tokens.push(start..index);
            start = index;
        }
    }
    if start < graphemes.len() {
        tokens.push(start..graphemes.len());
    }
    // Whether the reference agent's text has escape codes where a grapheme
    // starts: its style differs from the one before.
    let codes_at = |index: usize| {
        let before = index
            .checked_sub(1)
            .map_or(Style::default(), |before| graphemes[before].2);
        graphemes[index].2 != before
    };
    // The reference agent attaches the codes after the last grapheme, such as
    // the reset that closes its color, to the last token.
    let last = graphemes.len();
    let codes_in = |token: &std::ops::Range<usize>| {
        token.clone().any(codes_at) || (token.end == last && graphemes[last - 1].2 != end)
    };
    // The style the reference agent's text leaves open after a token.
    let open_after = |token: &std::ops::Range<usize>| {
        if token.end == last {
            end
        } else {
            graphemes[token.end - 1].2
        }
    };

    let mut rows: Vec<Vec<usize>> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    let mut current_width = 0;
    // The row so far holds escape codes but nothing visible.
    let mut codes_only = false;
    for token in tokens {
        let token_width: usize = graphemes[token.clone()].iter().map(|g| g.1).sum();
        let whitespace = graphemes[token.clone()]
            .iter()
            .all(|grapheme| grapheme.0.chars().all(char::is_whitespace));
        if token_width > width && !whitespace {
            if !current.is_empty() || codes_only {
                rows.push(std::mem::take(&mut current));
            }
            let mut piece_width = 0;
            for index in token {
                let grapheme_width = graphemes[index].1;
                if piece_width + grapheme_width > width {
                    rows.push(std::mem::take(&mut current));
                    piece_width = 0;
                }
                current.push(index);
                piece_width += grapheme_width;
            }
            current_width = piece_width;
            codes_only = false;
            continue;
        }
        if current_width + token_width > width && current_width > 0 {
            rows.push(std::mem::take(&mut current));
            if whitespace {
                // The next row starts with the codes of a color still open.
                current_width = 0;
                codes_only = open_after(&token) != Style::default();
                continue;
            }
            current.extend(token);
            current_width = token_width;
            codes_only = false;
        } else if whitespace && current_width + token_width > width && codes_in(&token) {
            codes_only = true;
        } else {
            current.extend(token);
            current_width += token_width;
        }
    }
    if !current.is_empty() || codes_only {
        rows.push(current);
    }
    rows.iter().map(|indices| row(indices)).collect()
}

/// The reference agent breaks text before and after each Han, Hiragana,
/// Katakana, Hangul or Bopomofo character. These are the main blocks of those
/// scripts.
fn cjk(grapheme: &str) -> bool {
    grapheme.chars().any(|character| {
        matches!(
            u32::from(character),
            0x1100..=0x11FF
                | 0x2E80..=0x2FFF
                | 0x3001..=0x303F
                | 0x3041..=0x33FF
                | 0x3400..=0x4DBF
                | 0x4E00..=0x9FFF
                | 0xA960..=0xA97F
                | 0xAC00..=0xD7FF
                | 0xF900..=0xFAFF
                | 0xFF61..=0xFFDC
                | 0x1AFF0..=0x1B16F
                | 0x20000..=0x3347F
        )
    })
}
