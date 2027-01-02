//! Search only setting names. Values can contain model names, paths,
//! current counts and other data unrelated to the setting being sought.
use super::{CHECKED, ListPage, MAIN_ROWS, MainRow, Modal, Mode, Tab, UNCHECKED, agents};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Section {
    Interface,
    Appearance,
    Context,
    Agents,
}

impl Section {
    pub(super) fn mode(self) -> Mode {
        match self {
            Self::Interface => Mode::Interface,
            Self::Appearance => Mode::Appearance,
            Self::Context => Mode::Context,
            Self::Agents => Mode::Agents(agents::Page::Permissions),
        }
    }
    pub(super) fn parent(self) -> MainRow {
        match self {
            Self::Interface => MainRow::Interface,
            Self::Appearance => MainRow::Appearance,
            Self::Context => MainRow::Context,
            Self::Agents => MainRow::Agents,
        }
    }
}

fn title(label: &str) -> &str {
    let name = label
        .strip_prefix(CHECKED)
        .or_else(|| label.strip_prefix(UNCHECKED))
        .unwrap_or(label);
    let name = [": ", " · ", " (requires ", " (override "]
        .into_iter()
        .fold(name, |text, delimiter| {
            text.split_once(delimiter).map_or(text, |(title, _)| title)
        })
        .trim();
    // Omit a live count such as "Advertised skills (12)" but keep
    // units that belong to the name, as in "Reconstruction target (tokens)".
    match name.rsplit_once(" (") {
        Some((title, count))
            if count
                .strip_suffix(')')
                .is_some_and(|n| n.parse::<usize>().is_ok()) =>
        {
            title
        }
        _ => name,
    }
}

impl Modal {
    /// The main page's rows in order: every row, but the model memory and
    /// hardware probe rows only with a managed engine that reports them.
    fn primary_rows(&self) -> impl Iterator<Item = MainRow> {
        let managed = self.draft.managed_omlx.is_some();
        let inspect = [
            MainRow::InspectPrompt,
            MainRow::AdvertisedSkills,
            MainRow::RefreshPrompt,
        ];
        inspect
            .into_iter()
            .filter(|_| self.tab == Tab::Prompt)
            .chain(MAIN_ROWS.into_iter().filter(|row| self.tab.includes(*row)))
            .filter(move |row| match row {
                MainRow::Memory => managed && self.memory.is_some(),
                MainRow::Probe => managed && self.hardware_probe.is_some(),
                MainRow::Gpus => managed && self.gpus.is_some(),
                MainRow::OsReserve => managed,
                _ => true,
            })
    }

    // The options of these four pages are named settings. Reuse their
    // visible order and capability checks, excluding the final Back action.
    fn matches(&self) -> Vec<(MainRow, String)> {
        let query = self.search.text();
        let mut choices: Vec<_> = self
            .primary_rows()
            .map(|row| (row, self.main_label(row)))
            .collect();
        if !self.filtering() {
            return choices;
        }
        for section in [
            Section::Interface,
            Section::Appearance,
            Section::Context,
            Section::Agents,
        ] {
            if !self.tab.includes(section.parent()) {
                continue;
            }
            let mut page = self.list_for(&section.mode()).expect("settings list");
            page.options.pop();
            for (index, label) in page.options.into_iter().enumerate() {
                choices.push((
                    MainRow::Nested(section, index),
                    format!("{} · {}", title(&label), page.title),
                ));
            }
        }
        quip_types::fuzzy::fuzzy_filter(choices, query, |(_, label)| title(label).to_owned())
    }

    fn filtering(&self) -> bool {
        self.search
            .text()
            .contains(|ch: char| ch != '/' && !ch.is_whitespace())
    }

    pub(super) fn main_rows(&self) -> Vec<MainRow> {
        if !self.filtering() {
            return self.primary_rows().collect();
        }
        self.matches().into_iter().map(|(row, _)| row).collect()
    }

    pub(super) fn main_page(&self) -> ListPage {
        let entries = self.matches();
        let update_selected = entries
            .get(self.selected)
            .is_some_and(|(key, _)| *key == MainRow::AutoUpdate);
        ListPage {
            title: if self.original == self.draft {
                "Quip settings"
            } else {
                "Quip settings (unsaved changes)"
            }
            .into(),
            context: match self.tab {
                Tab::All if self.remote_host.is_none() => {
                    vec![self.path.to_string_lossy().into_owned()]
                }
                Tab::Prompt => self.inspection.context(),
                _ => Vec::new(),
            },
            options: entries.into_iter().map(|(_, label)| label).collect(),
            note: update_selected.then(|| {
                if self.draft.auto_update {
                    "Git installs following main check every five minutes and switch between turns."
                        .into()
                } else {
                    "Run quip update to check and install manually.".into()
                }
            }),
        }
    }

    #[cfg(test)]
    pub(super) fn main_options(&self) -> Vec<String> {
        self.main_page().options
    }

    pub(super) fn changed_search(&mut self) {
        self.selected = 0;
        self.main_selection = None;
        self.hit_rows.clear();
        self.tab_hits.clear();
    }

    // A profile arriving or a draft becoming dirty can rename choices.
    // A fuzzy match can then move even though the user hasn't navigated.
    pub(super) fn refresh_labels(&mut self, update: impl FnOnce(&mut Self)) {
        if !matches!(self.mode, Mode::Main) {
            update(self);
            return;
        }
        let selected = self.main_rows().get(self.selected).copied();
        update(self);
        self.selected = selected.map_or(0, |row| self.main_index(row));
        self.hit_rows.clear();
        self.tab_hits.clear();
    }

    /// Where `row` is on the main page.
    pub(super) fn main_index(&self, row: MainRow) -> usize {
        self.main_rows()
            .iter()
            .position(|candidate| *candidate == row)
            .unwrap_or(0)
    }
}
