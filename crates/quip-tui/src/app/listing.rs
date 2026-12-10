//! Pi 1.8.0's loaded-resources listing (`interactive-mode.js`
//! `showLoadedResources`, `formatScopeGroups` and `formatDiagnostics`),
//! drawn between the startup header and the transcript. `[Context]`,
//! `[Skills]`, `[Prompts]` and `[Extensions]` list compactly and expand
//! with Ctrl+O as the header does; the diagnostic sections show either way.
//! See ../PI-LICENSE for the upstream MIT notice.

use super::{App, collate::locale_compare};
use crate::transcript::safe_text;
use quip_types::{
    DiagnosticSeverity, PromptTemplateInfo, ResourceCollision, ResourceDiagnostic,
    ResourceInventory, ResourceScope,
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
    /// Pi's `[Theme conflicts]`.
    ThemeConflicts,
    /// Quip's `[Keybinding issues]`, for keybinding problems Pi ignores.
    KeybindingIssues,
}

/// A diagnostic from a client-side load, drawn as Pi draws resource
/// diagnostics. themes-keybindings fills these from its loads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClientDiagnostic {
    pub(crate) section: ClientSection,
    pub(crate) diagnostic: ResourceDiagnostic,
}

/// A file the terminal loaded itself, such as a theme. As in Pi, a
/// diagnostic path at or under it shows its source, such as
/// `user ~/.quip/themes/solarized.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClientSource {
    pub(crate) path: String,
    pub(crate) scope: ResourceScope,
}

/// What the terminal's own loads add to the listing. themes-keybindings
/// fills it from its theme and keybinding loads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClientResources {
    /// Every loaded theme, as Pi adds each loaded theme to `sourceInfos`.
    pub(crate) sources: Vec<ClientSource>,
    pub(crate) diagnostics: Vec<ClientDiagnostic>,
}

impl App {
    /// The listing for the attached chat, after the header's last blank row.
    pub(super) fn loaded_resources(&mut self, width: u16) -> &[Line<'static>] {
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from);
        let listing = Listing {
            inventory: &self.resources,
            extension_issues: &self.extension_issues,
            client: &self.client_resources,
            cwd: self.session.as_ref().map(|session| Path::new(&session.cwd)),
            home: home.as_deref(),
        };
        self.listing.rows(listing, width, self.tools)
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
    extension_issues: Vec<String>,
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
                && drawn.extension_issues == listing.extension_issues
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
                extension_issues: listing.extension_issues.to_vec(),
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
    client: &'a ClientResources,
    /// The chat's working directory: `[Context]` shows paths relative to it,
    /// and from a daemon that sends no template groups, templates under its
    /// `.quip/prompts` or `.pi/prompts` are `project`.
    cwd: Option<&'a Path>,
    /// Paths under it show as `~/…`, as Pi's `shortenHomePath` shows them.
    home: Option<&'a Path>,
}

/// One logical line of a section: spans whose text may hold newlines, which
/// start new rows as they do in Pi's `Text`.
type Spans = Vec<Span<'static>>;

/// An entry of Pi's `buildScopeGroups`.
struct Entry<'a> {
    path: &'a str,
    scope: ResourceScope,
    package: Option<&'a str>,
    label: String,
}

impl Listing<'_> {
    fn rows(&self, width: u16, expanded: bool) -> Vec<Line<'static>> {
        let inventory = self.inventory;
        let mut out = Rows {
            width: usize::from(width.max(1)),
            rows: Vec::new(),
        };
        // Pi's `showListing`. Quip does not read `[ui].quiet_startup` yet,
        // so the listing always shows, as with Pi's default.
        if !inventory.instructions.is_empty() {
            out.blank();
            let body = if expanded {
                inventory
                    .instructions
                    .iter()
                    .map(|path| dim(format!("  {}", self.display(path))))
                    .collect()
            } else {
                vec![compact(
                    inventory
                        .instructions
                        .iter()
                        .map(|path| self.context_path(path)),
                    false,
                )]
            };
            out.section("[Context]", role("mdHeading"), body);
        }
        if !inventory.skills.is_empty() {
            let body = if expanded {
                scope_groups(
                    inventory
                        .skills
                        .iter()
                        .map(|skill| Entry {
                            path: &skill.path,
                            scope: skill.scope,
                            package: skill.package.as_deref(),
                            label: self.display(&skill.path),
                        })
                        .collect(),
                )
            } else {
                vec![compact(
                    inventory.skills.iter().map(|skill| skill.name.clone()),
                    true,
                )]
            };
            out.section("[Skills]", role("mdHeading"), body);
        }
        if !inventory.templates.is_empty() {
            let body = if expanded {
                scope_groups(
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
                )
            } else {
                vec![compact(
                    inventory
                        .templates
                        .iter()
                        .map(|template| format!("/{}", template.name)),
                    true,
                )]
            };
            out.section("[Prompts]", role("mdHeading"), body);
        }
        if !inventory.extensions.is_empty() {
            let body = if expanded {
                scope_groups(
                    inventory
                        .extensions
                        .iter()
                        .map(|extension| Entry {
                            path: &extension.path,
                            scope: extension.scope,
                            package: None,
                            label: self.extension_display(&extension.path),
                        })
                        .collect(),
                )
            } else {
                vec![compact(self.extension_labels().into_iter(), true)]
            };
            out.section("[Extensions]", role("mdHeading"), body);
        }

        // Pi shows its diagnostics even when the listing is quiet.
        let sources = self.sources();
        let client = |section| {
            self.client
                .diagnostics
                .iter()
                .filter(move |diagnostic| diagnostic.section == section)
                .map(|diagnostic| &diagnostic.diagnostic)
        };
        let legacy =
            inventory.prompt_diagnostics.is_empty() && inventory.context_diagnostics.is_empty();
        for (title, lines) in [
            (
                "[Skill warnings]",
                sources.diagnostics(inventory.skill_diagnostics.iter()),
            ),
            (
                "[Prompt conflicts]",
                sources.diagnostics(inventory.prompt_diagnostics.iter()),
            ),
            ("[Extension issues]", plain(self.extension_issues)),
            (
                "[Theme conflicts]",
                sources.diagnostics(client(ClientSection::ThemeConflicts)),
            ),
            (
                "[Keybinding issues]",
                sources.diagnostics(client(ClientSection::KeybindingIssues)),
            ),
            // Quip's own section for context file warnings. A daemon that
            // predates the structured lists sends them, with prompt
            // warnings, only as `<path>: <message>` strings.
            (
                "[Resource diagnostics]",
                if legacy {
                    plain(&inventory.diagnostics)
                } else {
                    sources.diagnostics(inventory.context_diagnostics.iter())
                },
            ),
        ] {
            if !lines.is_empty() {
                out.section(title, role("warning"), lines);
            }
        }
        out.rows
    }

    /// Pi's `formatDisplayPath`: a path under the home directory as `~/…`.
    fn display(&self, path: &str) -> String {
        let candidate = Path::new(path);
        let Some(home) = self.home.filter(|_| candidate.is_absolute()) else {
            return path.to_owned();
        };
        match normalize(candidate).strip_prefix(normalize(home)) {
            Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => path.to_owned(),
        }
    }

    /// Pi's `formatExtensionDisplayPath`: the path as [`Self::display`]
    /// shows it, without a final `/index.ts` or `/index.js`.
    fn extension_display(&self, path: &str) -> String {
        let display = self.display(path);
        let display = display.strip_suffix("/index.ts").unwrap_or(&display);
        display
            .strip_suffix("/index.js")
            .unwrap_or(display)
            .to_owned()
    }

    /// Pi's `getCompactExtensionLabels` for extensions outside packages,
    /// which are all of Quip's: the shortest end of each path, as
    /// [`Self::display`] shows it, that no other extension's path ends
    /// with. Path parts are split at `/` and `\`, `~` and empty parts are
    /// skipped, and a final `index.ts` or `index.js` is dropped. Two
    /// extensions that run the same executable both show its whole path.
    fn extension_labels(&self) -> Vec<String> {
        let displays: Vec<String> = self
            .inventory
            .extensions
            .iter()
            .map(|extension| self.display(&extension.path).replace('\\', "/"))
            .collect();
        let segments: Vec<Vec<&str>> = displays
            .iter()
            .map(|display| {
                let mut segments: Vec<&str> = display
                    .split('/')
                    .filter(|segment| !segment.is_empty() && *segment != "~")
                    .collect();
                if segments.len() > 1 && matches!(segments.last(), Some(&("index.ts" | "index.js")))
                {
                    segments.pop();
                }
                segments
            })
            .collect();
        let tail = |segments: &[&str], count: usize| {
            segments[segments.len().saturating_sub(count)..].join("/")
        };
        segments
            .iter()
            .enumerate()
            .map(|(index, own)| {
                if own.is_empty() {
                    // Pi's `getCompactPathLabel`: nothing is left of `~`
                    // or `/`, so the path shows whole.
                    return displays[index].clone();
                }
                (1..=own.len())
                    .find_map(|count| {
                        let candidate = tail(own, count);
                        segments
                            .iter()
                            .enumerate()
                            .all(|(other, theirs)| {
                                other == index || tail(theirs, count) != candidate
                            })
                            .then_some(candidate)
                    })
                    .unwrap_or_else(|| own.join("/"))
            })
            .collect()
    }

    /// Pi's `formatContextPath`: relative to the working directory when the
    /// file is inside it, otherwise as [`Self::display`] shows it.
    fn context_path(&self, path: &str) -> String {
        let Some(cwd) = self.cwd else {
            return self.display(path);
        };
        let cwd = normalize(cwd);
        let absolute = normalize(&cwd.join(path));
        match absolute.strip_prefix(&cwd) {
            Ok(rest) if rest.as_os_str().is_empty() => ".".into(),
            Ok(rest) => rest.display().to_string(),
            Err(_) => self.display(&absolute.to_string_lossy()),
        }
    }

    /// A template's group, as the daemon sends it. A daemon that predates
    /// the field leaves it out, and the group is then guessed from the path.
    fn template_scope(&self, template: &PromptTemplateInfo) -> ResourceScope {
        template
            .scope
            .unwrap_or_else(|| self.guessed_template_scope(&template.path))
    }

    /// Templates from the working directory's `.quip/prompts` and
    /// `.pi/prompts` are `project`, as Pi's project prompts are. The others,
    /// from the Quip config and Pi agent directories and from global
    /// `prompt_paths`, are `user`. A `prompt_paths` entry inside the
    /// project's prompt directories counts as `project` here, which is why a
    /// daemon sends each template's group.
    fn guessed_template_scope(&self, path: &str) -> ResourceScope {
        let parent = Path::new(path).parent();
        let project = self.cwd.is_some_and(|cwd| {
            [".quip/prompts", ".pi/prompts"]
                .iter()
                .any(|directory| parent == Some(cwd.join(directory).as_path()))
        });
        if project {
            ResourceScope::Project
        } else {
            ResourceScope::User
        }
    }

    /// Pi's `sourceInfos`: where each loaded resource came from, by path.
    /// A later entry for the same path replaces an earlier one, in Pi's
    /// order: extensions, skills, templates, then the terminal's own
    /// themes.
    fn sources(&self) -> Sources<'_> {
        let inventory = self.inventory;
        let mut map = HashMap::new();
        for extension in &inventory.extensions {
            map.insert(extension.path.as_str(), (extension.scope, None));
        }
        for skill in &inventory.skills {
            map.insert(skill.path.as_str(), (skill.scope, skill.package.as_deref()));
        }
        for template in &inventory.templates {
            map.insert(
                template.path.as_str(),
                (self.template_scope(template), None),
            );
        }
        for source in &self.client.sources {
            map.insert(source.path.as_str(), (source.scope, None));
        }
        Sources { listing: self, map }
    }
}

struct Sources<'a> {
    listing: &'a Listing<'a>,
    map: HashMap<&'a str, (ResourceScope, Option<&'a str>)>,
}

impl Sources<'_> {
    /// Pi's `formatPathWithSource`: the path, after the label of the loaded
    /// resource at it or at its nearest ancestor, such as `user` or
    /// `plugin:docs (user)`.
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
        let Some(&(scope, package)) = source else {
            return display;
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

    /// Pi's `formatDiagnostics`: collisions grouped by name, with the winner
    /// marked `✓` and each skipped copy `✗`, then the other diagnostics as a
    /// path and an indented message, or the message alone.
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
            match diagnostic.path.as_deref().filter(|path| !path.is_empty()) {
                Some(path) => {
                    lines.push(vec![styled(format!("  {}", self.path(path)), style)]);
                    lines.push(vec![styled(format!("    {}", diagnostic.message), style)]);
                }
                None => lines.push(vec![styled(format!("  {}", diagnostic.message), style)]),
            }
        }
        lines
    }
}

/// Diagnostics that are plain strings, as Pi draws a diagnostic without a
/// path.
fn plain(diagnostics: &[String]) -> Vec<Spans> {
    diagnostics
        .iter()
        .map(|text| vec![styled(format!("  {text}"), role("warning"))])
        .collect()
}

fn styled(text: String, style: Style) -> Span<'static> {
    Span::styled(safe(&text), style)
}

/// Terminal-safe text with each tab as three spaces, as Pi's `Text` draws a
/// tab.
fn safe(text: &str) -> String {
    safe_text(&text.replace('\t', "   "))
}

fn dim(text: String) -> Spans {
    vec![styled(text, role("dim"))]
}

/// Pi's `formatCompactList`: trimmed, non-empty labels, sorted unless
/// `sort` is false, joined with commas on one dim, indented line.
fn compact(labels: impl Iterator<Item = String>, sort: bool) -> Spans {
    let mut labels: Vec<String> = labels
        .map(|label| label.trim().to_owned())
        .filter(|label| !label.is_empty())
        .collect();
    if sort {
        labels.sort_by(|left, right| locale_compare(left, right));
    }
    // Each label is made safe on its own, so a long list is never cut.
    let labels: Vec<String> = labels.iter().map(|label| safe(label)).collect();
    vec![Span::styled(
        format!("  {}", labels.join(", ")),
        role("dim"),
    )]
}

/// Pi's `formatScopeGroups`: `project`, `user` and `path` in turn, each with
/// its entries sorted by path, then its packages by name with their entries.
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

/// The listing's rows, each section a Pi `Text` with no padding followed by
/// one blank row.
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
                // Pi's color for this span closes after its last part, so
                // the part before a newline ends with it still open.
                self.rows.extend(wrap(&line, self.width, span.style));
                if !part.is_empty() {
                    logical.push(Span::styled(part.to_owned(), span.style));
                }
            }
        }
        // Pi closes every color at the end of a line.
        self.rows
            .extend(wrap(&logical, self.width, Style::default()));
    }
}

/// pi-tui's `wrapTextWithAnsi` for one line of terminal-safe spans. Runs of
/// spaces and runs of other text are tokens, and so is each CJK grapheme. A
/// token that does not fit starts the next row, a space run where a row
/// breaks is dropped, and a word wider than a row is broken by grapheme.
/// Leading spaces are a token too, so indented text whose first word does
/// not fit beside them leaves an empty row, as in Pi. Where colored text
/// breaks at spaces, Pi's next row starts with the color's escape codes, so
/// a word wider than a row that follows leaves an empty row as well, unless
/// the color closed with those spaces at the end of the line. `end` is the
/// style still open where the line ends: the default when every color
/// closes there, or a span's style when the line ends at a newline inside
/// it. Rows lose their trailing spaces.
fn wrap(spans: &[Span<'static>], width: usize, end: Style) -> Vec<Line<'static>> {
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

    // Pi's `splitIntoTokensWithAnsi`.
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
    // Whether Pi's text has escape codes where a grapheme starts: its style
    // differs from the one before.
    let codes_at = |index: usize| {
        let before = index
            .checked_sub(1)
            .map_or(Style::default(), |before| graphemes[before].2);
        graphemes[index].2 != before
    };
    // Pi attaches the codes after the last grapheme, such as the reset that
    // closes its color, to the last token.
    let last = graphemes.len();
    let codes_in = |token: &std::ops::Range<usize>| {
        token.clone().any(codes_at) || (token.end == last && graphemes[last - 1].2 != end)
    };
    // The style Pi's text leaves open after a token.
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

/// Pi breaks text before and after each Han, Hiragana, Katakana, Hangul or
/// Bopomofo character. These are the main blocks of those scripts.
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
