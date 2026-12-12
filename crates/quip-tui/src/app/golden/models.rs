//! `/model` with the host's curated catalog, on a fullscreen chat: the
//! daemon's model under Installed, a Claude model under its provider, and
//! the standard model, half downloaded, under Available. Highlighting it
//! dims the effort and context rows and names the command that installs it.
//! With an external endpoint a note replaces the Available section.

use super::{super::*, Goldens};
use crate::{
    app::{
        models::tests::{curated, managed_state},
        render::Clock,
        tests::chat_model_update,
    },
    palette::TestPalette,
    settings::{CatalogModelState, ModelCatalog},
};

const SIZES: [(u16, u16); 2] = [(120, 40), (80, 24)];
const PROJECT: &str = "/work/fixture/project";

/// A fullscreen app attached to an empty chat on the managed model, with
/// the host's catalog `catalog`.
fn attached(catalog: ModelCatalog) -> App {
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    let mut app = App {
        fullscreen: true,
        launch_cwd: PROJECT.into(),
        clock: Clock::Fixed {
            since_start: Duration::ZERO,
            now_ms: 1_000,
        },
        ..App::default()
    };
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(Session {
            id: session_id,
            root_id: session_id,
            parent_id: None,
            copied_from: None,
            cwd: PROJECT.into(),
            name: String::new(),
            environment: None,
            active_branch: branch_id,
            metadata_revision: 1,
            created_at: 1,
            updated_at: 1,
            archived: false,
            binding: None,
        }),
        branch: Branch {
            id: branch_id,
            session_id,
            head: None,
            context_revision: 0,
        },
        nodes: Vec::new(),
        run: None,
        summaries: Vec::new(),
        names: Default::default(),
    });
    app.git_branch = Some("main".into());
    let state = managed_state(&app);
    chat_model_update(&mut app, &state, None);
    app.set_model_catalog(Some(catalog));
    app.status.clear();
    app
}

#[test]
fn model_panel_screens_match_their_goldens() {
    let _palette = TestPalette::Dark.install();
    let mut goldens = Goldens::new();
    for (width, height) in SIZES {
        let (actions, _messages) = mpsc::channel(4);
        let mut app = attached(curated(CatalogModelState::Partial("12.3 GB".into())));
        app.command("/model", &actions);
        goldens.check("model-panel-01-sections", &mut app, width, height);
        app.key(
            crossterm::event::KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &actions,
        );
        app.key(
            crossterm::event::KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &actions,
        );
        goldens.check("model-panel-02-available", &mut app, width, height);

        let mut app = attached(ModelCatalog::ExternalEndpoint);
        app.command("/model", &actions);
        goldens.check("model-panel-03-external-endpoint", &mut app, width, height);
    }
    goldens.finish("model-panel");
}
