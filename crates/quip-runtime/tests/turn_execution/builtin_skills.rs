//! The skills shipped with Quip: written when the daemon starts, or before
//! the first turn that saved settings turn them on for, and offered to the
//! model after every other skill root.

use super::*;
use std::os::unix::fs::MetadataExt;

const NAME: &str = "conversation-transfer";

fn mode(path: &std::path::Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

/// The embedded text of the skill these tests follow.
fn markdown() -> &'static str {
    quip_tools::skills::BuiltinSkill::named(NAME)
        .unwrap()
        .markdown
}

/// The system text of the first request of a turn in a chat whose captured
/// HOME is empty, so only built-in skills can be offered.
async fn first_request_system(fixture: &Fixture, builtin: bool) -> String {
    let (listener, endpoint) = listener().await;
    let mut config = config(&endpoint);
    config.skill_settings.builtin = builtin;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let home = fixture.paths.state.parent().unwrap().join("empty home");
    fs::create_dir_all(&home).unwrap();
    let session = fixture
        .session_with_environment(
            &mut client,
            vec![
                (OsString::from("HOME"), home.into_os_string()),
                (OsString::from("SHELL"), OsString::from("/bin/sh")),
            ],
        )
        .await;
    let receipt = command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    );
    let run = receipt_run(&receipt);
    let (mut stream, body) = request(&listener).await;
    reply(
        &mut stream,
        &(delta(json!({"content": "Done."}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    finished_run(&mut client, run.id).await;
    daemon.stop().await;
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "system")
        .map(|message| message["content"].as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

fn config(endpoint: &str) -> ExecutionConfig {
    ExecutionConfig::qwen(
        endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap()
}

#[tokio::test]
async fn the_daemon_writes_the_built_in_skill_at_start_and_offers_it() {
    let fixture = Fixture::new();
    let system = first_request_system(&fixture, true).await;
    let root = quip_tools::skills::builtin_root(&fixture.paths.state);
    let file = root.join(NAME).join("SKILL.md");
    assert_eq!(fs::read_to_string(&file).unwrap(), markdown());
    assert_eq!(mode(&file), 0o644);
    for directory in [
        fixture.paths.state.join("skills"),
        fixture.paths.state.join("skills/builtin"),
        root.clone(),
        root.join(NAME),
    ] {
        assert_eq!(mode(&directory), 0o700, "{}", directory.display());
    }
    assert!(
        system.contains("\"name\":\"conversation-transfer\""),
        "{system}"
    );
    assert!(system.contains("\"kind\":\"builtin\""), "{system}");
    assert!(
        !system.contains("Quip does the parsing, sizing and writing"),
        "only the metadata is offered until the skill is loaded"
    );

    theme_skill_is_offered_by_its_index_entry_alone(&system, &root);
    let gent = quip_tools::skills::BuiltinSkill::named("gent").unwrap();
    assert!(system.contains(r#""name":"gent""#));
    assert!(!system.contains("Register or rename this chat"));
    assert_eq!(
        fs::read_to_string(root.join("gent/SKILL.md")).unwrap(),
        gent.markdown
    );
    for file in gent.files {
        assert_eq!(
            fs::read_to_string(root.join("gent").join(file.name)).unwrap(),
            file.contents
        );
    }
    assert!(
        gent.file("guide.md")
            .unwrap()
            .contains("gent_relay_respond")
    );
    assert!(gent.file("LICENSE").unwrap().contains("DuroSoft"));

    // A restart with the same bytes leaves the file alone.
    let inode = fs::metadata(&file).unwrap().ino();
    let (daemon, _client) = fixture
        .start_config(Some(config("http://127.0.0.1:1/v1/chat/completions")))
        .await;
    daemon.stop().await;
    assert_eq!(fs::metadata(&file).unwrap().ino(), inode);
}

/// The theme skill's files are written beside its `SKILL.md`, and a chat
/// that never loads it gets only its index entry: its name, its short
/// description and the file's path. Nothing of its text or its files reaches
/// the system prompt.
fn theme_skill_is_offered_by_its_index_entry_alone(system: &str, root: &std::path::Path) {
    let skill = quip_tools::skills::BuiltinSkill::named("theme-authoring").unwrap();
    let folder = root.join(skill.name);
    assert_eq!(
        fs::read_to_string(folder.join("SKILL.md")).unwrap(),
        skill.markdown
    );
    for file in skill.files {
        let path = folder.join(file.name);
        assert_eq!(fs::read_to_string(&path).unwrap(), file.contents);
        assert_eq!(mode(&path), 0o644, "{}", path.display());
    }

    // The index is the JSON array after the skills preamble.
    let start = system
        .find("[{\"name\":")
        .expect("the skill index is offered");
    let index: Vec<serde_json::Value> = serde_json::Deserializer::from_str(&system[start..])
        .into_iter()
        .next()
        .unwrap()
        .unwrap();
    let entry = index
        .iter()
        .find(|entry| entry["name"] == skill.name)
        .expect("the theme skill is offered");
    let description = entry["description"].as_str().unwrap();
    assert!(description.chars().count() <= 160, "{description}");
    let path = entry["path"].as_str().unwrap();
    assert!(path.ends_with("/theme-authoring/SKILL.md"), "{path}");
    let size = serde_json::to_string(entry).unwrap().len() - path.len();
    assert!(
        size <= 300,
        "the index entry without its path is {size} bytes"
    );

    let body = &skill.markdown[skill.markdown.find("\n---\n").unwrap() + 5..];
    for line in body.lines().filter(|line| line.len() > 20) {
        assert!(
            !system.contains(line),
            "the body reached the prompt: {line}"
        );
    }
    for file in skill.files {
        assert!(
            !system.contains(file.name),
            "{} reached the prompt",
            file.name
        );
    }
    assert!(!system.contains("okhsl("), "a theme reached the prompt");
}

#[tokio::test]
async fn turning_the_built_in_skills_off_neither_writes_nor_offers_them() {
    let fixture = Fixture::new();
    let system = first_request_system(&fixture, false).await;
    assert!(!fixture.paths.state.join("skills").exists());
    for skill in quip_tools::skills::BUILTIN_SKILLS {
        // "gent" also occurs inside "agent" in the default prompt.
        assert!(
            !system.contains(&format!(r#""name":"{}""#, skill.name)),
            "{system}"
        );
    }
}

/// `skills` applies at the next turn, so turning the built-in skills on in
/// saved settings writes and offers them without a restart, even when the
/// daemon started with them off; turning them off again stops the offer.
#[tokio::test]
async fn saving_the_built_in_skills_on_offers_them_at_the_next_turn() {
    use super::settings::{stop, system, turn};
    use quip_runtime::{ServeOptions, Settings, SettingsBaseline, SettingsStore};

    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let mut saved = Settings::default();
    saved.skills.builtin = false;
    let startup = store.initialize(saved.clone()).unwrap();
    let mut config = config(&endpoint);
    config.skill_settings = saved.skills.skill_settings();
    let (daemon, mut client) = fixture
        .start_options(ServeOptions {
            execution: Some(config),
            settings: Some(SettingsBaseline::new(
                store.clone(),
                Some(startup.clone()),
                startup.settings.clone(),
            )),
            ..ServeOptions::default()
        })
        .await;
    let home = fixture.paths.state.parent().unwrap().join("empty home");
    fs::create_dir_all(&home).unwrap();
    let session = fixture
        .session_with_environment(
            &mut client,
            vec![
                (OsString::from("HOME"), home.into_os_string()),
                (OsString::from("SHELL"), OsString::from("/bin/sh")),
            ],
        )
        .await;
    let mut offered = async |text: &str| {
        let run = turn(&mut client, &session, text).await;
        let (mut stream, body) = request(&listener).await;
        reply(&mut stream, &stop()).await;
        assert_eq!(
            finished_run(&mut client, run.id).await.state,
            RunState::Completed
        );
        let prompt = system(&body);
        let enabled = prompt.contains(&format!(r#""name":"{NAME}""#));
        assert_eq!(prompt.contains(r#""name":"gent""#), enabled);
        assert_eq!(prompt.contains("load_skill with name gent"), enabled);
        enabled
    };

    assert!(!offered("off at start").await);
    assert!(!fixture.paths.state.join("skills").exists());

    saved.skills.builtin = true;
    let on = store.update(&startup.stamp, saved.clone()).unwrap();
    assert!(offered("turned on").await);
    let file = quip_tools::skills::builtin_root(&fixture.paths.state)
        .join(NAME)
        .join("SKILL.md");
    assert_eq!(fs::read_to_string(&file).unwrap(), markdown());
    assert_eq!(mode(&file), 0o644);

    saved.skills.builtin = false;
    store.update(&on.stamp, saved).unwrap();
    assert!(!offered("off again").await);
    daemon.stop().await;
}

async fn inventory(client: &mut Client, session_id: SessionId) -> ResourceInventory {
    let ServerResult::SessionResources(resources) =
        ask(client, ClientAction::GetSessionResources { session_id }).await
    else {
        panic!("expected resource inventory");
    };
    resources
}

/// The inventory lists the built-in skill, as turns offer it, as a user
/// skill without a package, at the file discovery found. A skill of the same
/// name from any other root replaces it without a collision warning, the
/// project's included.
#[tokio::test]
async fn the_inventory_lists_the_built_in_skill_and_another_one_replaces_it_quietly() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture
        .start_config(Some(config("http://127.0.0.1:1/v1/chat/completions")))
        .await;
    let home = fixture.paths.state.parent().unwrap().join("empty home");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(fixture.cwd.join(".git")).unwrap();
    let session = fixture
        .session_with_environment(
            &mut client,
            vec![
                (OsString::from("HOME"), home.into_os_string()),
                (OsString::from("SHELL"), OsString::from("/bin/sh")),
            ],
        )
        .await;
    let listed = inventory(&mut client, session.id).await;
    let skill = listed
        .skills
        .iter()
        .find(|skill| skill.name == NAME)
        .expect("the built-in skill is listed");
    assert_eq!(skill.scope, ResourceScope::User);
    assert_eq!(skill.package, None);
    assert!(
        skill.path.ends_with(&format!(
            "skills/builtin/{}/{NAME}/SKILL.md",
            env!("CARGO_PKG_VERSION")
        )),
        "{}",
        skill.path
    );

    let project = fixture.cwd.join(".agents/skills").join(NAME);
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join("SKILL.md"),
        format!("---\nname: {NAME}\ndescription: The project's own.\n---\nBody.\n"),
    )
    .unwrap();
    let listed = inventory(&mut client, session.id).await;
    let skills: Vec<_> = listed
        .skills
        .iter()
        .filter(|skill| skill.name == NAME)
        .collect();
    assert_eq!(skills.len(), 1, "{skills:?}");
    assert_eq!(skills[0].scope, ResourceScope::Project);
    assert_eq!(skills[0].description, "The project's own.");
    assert!(
        listed.skill_diagnostics.is_empty(),
        "{:?}",
        listed.skill_diagnostics
    );
    drop(client);
    daemon.stop().await;
}
