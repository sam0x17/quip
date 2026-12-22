//! `/model` with the host's curated catalog, on a fullscreen chat: the
//! daemon's model under Installed, a Claude model under its provider, and
//! the standard model, half downloaded, under Available. Highlighting it
//! shows how to install it. A served model opens its own level list. With an
//! external endpoint its model is under Inference server, and a note
//! replaces the Available section.

use super::{super::*, Goldens};
use crate::{
    app::{
        models::tests::{curated, installed_state, managed_state},
        render::Clock,
        tests::chat_model_update,
    },
    palette::TestPalette,
    settings::{CatalogModelState, ModelCatalog},
};

const SIZES: [(u16, u16); 2] = [(120, 40), (80, 24)];
const PROJECT: &str = "/work/fixture/project";

/// A fullscreen app attached to an empty chat on the managed model, or with
/// `external` on an inference server's, with the host's catalog `catalog`.
pub(super) fn attached(catalog: ModelCatalog, external: bool) -> App {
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
    let mut state = managed_state(&app);
    if external {
        let local = &mut state.models[0];
        local.id = "qwen3.6-35b".into();
        local.name = "qwen3.6-35b".into();
        local.provider = "OpenAI-compatible".into();
        state.display.model = "qwen3.6-35b".into();
    }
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
        let mut app = attached(curated(CatalogModelState::Partial("12.3 GB".into())), false);
        let mut state = managed_state(&app);
        state.models[0].local = Some(quip_types::LocalModelInfo {
            resident: true,
            receipt: quip_types::LocalReceipt::Measured,
            pool: None,
            load: None,
        });
        chat_model_update(&mut app, &state, None);
        models::install::tests::report_target(&mut app, Some(&state.display.model));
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

        let mut app = attached(ModelCatalog::ExternalEndpoint, true);
        app.command("/model", &actions);
        goldens.check("model-panel-03-external-endpoint", &mut app, width, height);

        let mut app = attached(curated(CatalogModelState::Installed), false);
        let state = installed_state(&app);
        chat_model_update(&mut app, &state, None);
        app.command("/model standard", &actions);
        goldens.check("model-panel-04-installed", &mut app, width, height);
        app.key(
            crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &actions,
        );
        goldens.check("model-panel-05-effort", &mut app, width, height);
    }
    goldens.finish("model-panel");
}
