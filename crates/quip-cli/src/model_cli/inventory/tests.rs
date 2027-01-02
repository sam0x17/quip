use super::*;
use quip_models::catalog::catalog_entry;
use quip_runtime::settings::{
    ExternalQwenSettings, ManagedLlamaSettings, ManagedOmlxSettings, ModelStorage,
};
use quip_types::ModelJobProgress;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

const PLATFORMS: [Platform; 2] = [Platform::MacMlx, Platform::LinuxGguf];

/// A throwaway home with a private `.quip`, canonical so receipts name the
/// paths the checks see.
fn home() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().canonicalize().unwrap().join(".quip");
    fs::DirBuilder::new().mode(0o700).create(&config).unwrap();
    (root, config)
}

/// `platform`, with no earlier install, where `config` is the default
/// config directory.
fn host(platform: Platform, config: &Path) -> Host {
    Host {
        platform: Some(platform),
        legacy: None,
        defaults: Some(RuntimePaths::new(config.join("state"), config).unwrap()),
    }
}

fn save(config: &Path, settings: Settings) {
    SettingsStore::open(config)
        .unwrap()
        .initialize(settings)
        .unwrap();
}

fn managed(platform: Platform) -> Settings {
    Settings {
        execution: match platform {
            Platform::MacMlx => {
                ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new("/fixture/python".into()))
            }
            Platform::LinuxGguf => {
                ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings::default())
            }
        },
        ..Settings::default()
    }
}

/// Sparse files of the pinned sizes with a receipt that records them, as a
/// finished `quip model download` leaves them.
fn install(platform: Platform, config: &Path, model: &str) {
    let weights = config.join("models").join(model);
    match platform {
        Platform::MacMlx => omlx::sparse_verified_fixture(config, model, &weights),
        Platform::LinuxGguf => llama_weights::sparse_verified_fixture(config, model, &weights),
    }
}

/// The first pinned file of `model` in place at its full size, and no
/// receipt: a download that stopped after one file. Returns its size.
fn start_download(platform: Platform, config: &Path, model: &str) -> u64 {
    let manifest = platform.manifest(catalog_entry(model).unwrap()).unwrap();
    let artifact = &manifest.artifacts()[0];
    let path = config.join("models").join(model).join(artifact.path());
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path.parent().unwrap())
        .unwrap();
    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .unwrap()
        .set_len(artifact.size())
        .unwrap();
    artifact.size()
}

fn text(write: impl FnOnce(&mut Vec<u8>) -> io::Result<()>) -> String {
    let mut output = Vec::new();
    write(&mut output).unwrap();
    String::from_utf8(output).unwrap()
}

/// A table row's cells, which are two or more spaces apart.
fn cells(row: &str) -> Vec<&str> {
    row.split("  ")
        .map(str::trim)
        .filter(|cell| !cell.is_empty())
        .collect()
}

fn json(write: impl FnOnce(&mut Vec<u8>) -> io::Result<()>) -> Value {
    serde_json::from_str(&text(write)).unwrap()
}

fn managed_catalog(inventory: &Inventory) -> CuratedModels {
    let Some(ModelCatalog::Managed(catalog)) = inventory.catalog() else {
        panic!("a managed catalog");
    };
    catalog
}

#[test]
fn overview_separates_installed_models_from_copyable_download_commands() {
    for platform in PLATFORMS {
        let (_root, config) = home();
        install(platform, &config, "qwen4-standard");
        let inventory = inventory(&config, &host(platform, &config));
        let shown = text(|output| inventory.write_overview(false, output));
        let (installed, available) = shown.split_once("Available to download\n").unwrap();
        assert!(installed.starts_with("Installed models\n"));
        assert!(installed.contains("qwen4-standard"));
        assert!(installed.contains("quip models verify"));
        assert!(!installed.contains("qwen4-abliterated"));
        assert!(available.contains("quip model download qwen4-abliterated"));
        assert!(!available.contains("qwen4-standard"));
        let overview = json(|output| inventory.write_overview(true, output));
        assert_eq!(
            overview["installed"],
            json(|output| inventory.write_list(true, output))["models"]
        );
        assert_eq!(
            overview["available"],
            json(|output| inventory.write_available(true, output))["models"]
        );
    }
}

#[test]
fn a_full_length_staging_file_keeps_the_download_command_available() {
    use sha2::{Digest, Sha256};
    for platform in PLATFORMS {
        let entry = &quip_models::catalog::MODEL_CATALOG[0];
        let (_root, config) = home();
        install(platform, &config, entry.id);
        let location = config.join("models").join(entry.id);
        let manifest = platform.manifest(entry).unwrap();
        let name = manifest.artifacts()[0].path();
        let staging = location.join(".quip-download");
        fs::create_dir_all(&staging).unwrap();
        let mut digest = Sha256::new();
        for part in [b"quip-artifact-path-v1".as_slice(), name.as_bytes()] {
            digest.update((part.len() as u64).to_be_bytes());
            digest.update(part);
        }
        let key: String = digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        fs::rename(location.join(name), staging.join(format!("{key}.part"))).unwrap();
        assert_eq!(
            manifest.present_bytes(&location).unwrap(),
            manifest.total_bytes()
        );
        let inventory = inventory(&config, &host(platform, &config));
        let overview = json(|output| inventory.write_overview(true, output));
        assert_eq!(overview["installed"], json!([]));
        assert_eq!(overview["available"][0]["state"], "partial");
        assert_eq!(
            overview["available"][0]["command"],
            format!("quip model download {}", entry.id)
        );
    }
}

#[test]
fn overview_marks_stale_local_files_and_quotes_the_config_path() {
    let (_root, default_config) = home();
    let config = default_config.join("private config");
    fs::DirBuilder::new().mode(0o700).create(&config).unwrap();
    let platform = Platform::LinuxGguf;
    let weights = config.join("models/qwen4-standard");
    llama_weights::sparse_tier_fixture(&config, "qwen4-standard", &weights, "Q4_K_M");
    let moved = weights.with_extension("old");
    fs::rename(&weights, &moved).unwrap();
    fs::DirBuilder::new().mode(0o700).create(&weights).unwrap();
    for file in fs::read_dir(moved).unwrap() {
        let file = file.unwrap();
        fs::rename(file.path(), weights.join(file.file_name())).unwrap();
    }
    let inventory = inventory(&config, &host(platform, &default_config));
    let shown = text(|output| inventory.write_overview(false, output));
    assert!(shown.contains("needs verification"));
    assert!(shown.contains("Q4_K_M"));
    let flag = format!("--config-dir '{}'", config.display());
    assert!(shown.contains(&format!("quip models verify {flag}")));
    assert!(shown.contains(&format!("quip model download qwen4-abliterated {flag}")));
    let overview = json(|output| inventory.write_overview(true, output));
    assert_eq!(overview["installed"][0]["verification"], "unverified");
    assert_eq!(overview["available"][0]["id"], "qwen4-abliterated");
}

/// A fresh home has nothing installed and offers both curated models, each
/// with its size and the command that downloads it, and writes no file to
/// find that out. With no engine set up, setup is what switches to one.
#[test]
fn a_fresh_home_lists_both_curated_models_as_available() {
    for platform in PLATFORMS {
        let (_root, config) = home();
        let inventory = inventory(&config, &host(platform, &config));
        assert_eq!(inventory.backend, Backend::NotSetUp);
        assert_eq!(
            text(|output| inventory.write_list(false, output)),
            "No curated models are installed. `quip model available` lists the models to \
             download.\n"
        );
        assert_eq!(
            json(|output| inventory.write_list(true, output)),
            json!({ "platform": platform.label(), "service": "not_running", "models": [] })
        );
        let shown = text(|output| inventory.write_available(false, output));
        let lines: Vec<&str> = shown.lines().collect();
        assert_eq!(
            lines[0].split_whitespace().collect::<Vec<_>>(),
            ["id", "name", "size", "state", "install", "with"]
        );
        let standard = catalog_entry("qwen4-standard").unwrap();
        let size = platform.manifest(standard).unwrap().total_bytes();
        assert_eq!(
            cells(lines[2]),
            [
                "qwen4-standard",
                platform.model_name(standard),
                &human_bytes(size),
                "not downloaded",
                "quip model download qwen4-standard",
            ],
            "{shown}"
        );
        assert!(lines[1].starts_with("qwen4-abliterated  "), "{shown}");
        assert!(
            shown.ends_with(&format!(
                "\nA download stages and verifies the files, resumes a partial one, and only \
                 verifies files already in place.\nTo run a model on Quip's managed engine, `{} \
                 --model ID` sets the engine up with it, downloading it if needed.\n",
                platform.setup()
            )),
            "{shown}"
        );
        let listed = json(|output| inventory.write_available(true, output));
        assert_eq!(listed["platform"], platform.label());
        assert_eq!(listed["external_endpoint"], false);
        assert_eq!(
            listed["models"][1],
            json!({
                "id": "qwen4-standard",
                "name": platform.model_name(standard),
                "size_bytes": size,
                "state": "not_downloaded",
                "present_bytes": 0,
                "location": config.join("models/qwen4-standard"),
                "in_use": false,
                "command": "quip model download qwen4-standard",
                "job": null,
            })
        );
        let catalog = managed_catalog(&inventory);
        assert_eq!(catalog.switch, ModelSwitch::Setup);
        assert_eq!(
            catalog.models[1].setup,
            format!("{} --model qwen4-standard", platform.setup())
        );
        assert_eq!(fs::read_dir(&config).unwrap().count(), 0, "nothing written");
    }
}

/// A model whose files match their receipt is installed at its verified
/// directory, one whose download stopped is available with the bytes it
/// has, and one with every file in place but no receipt needs only
/// verifying, on each platform's own artifacts; `/model` gets the same
/// states.
#[test]
fn receipts_make_a_model_installed_and_present_files_partial() {
    for platform in PLATFORMS {
        let (_root, config) = home();
        install(platform, &config, "qwen4-abliterated");
        let present = start_download(platform, &config, "qwen4-standard");
        let inventory = inventory(&config, &host(platform, &config));
        let states: Vec<_> = inventory
            .models
            .iter()
            .map(|model| (model.entry.id, model.state.clone()))
            .collect();
        assert_eq!(states.len(), MODEL_CATALOG.len());
        assert_eq!(states[0], ("qwen4-abliterated", ModelState::Installed));
        assert_eq!(states[1], ("qwen4-standard", ModelState::Partial(present)));
        for (state, entry) in states[2..].iter().zip(&MODEL_CATALOG[2..]) {
            assert_eq!(state, &(entry.id, ModelState::NotDownloaded));
        }

        let abliterated = catalog_entry("qwen4-abliterated").unwrap();
        let location = config.join("models/qwen4-abliterated");
        let shown = text(|output| inventory.write_list(false, output));
        let lines: Vec<&str> = shown.lines().collect();
        assert_eq!(lines.len(), 2, "{shown}");
        assert_eq!(
            cells(lines[1]),
            [
                "qwen4-abliterated",
                platform.model_name(abliterated),
                &human_bytes(platform.manifest(abliterated).unwrap().total_bytes()),
                "verified",
                &location.display().to_string(),
            ]
        );
        let listed = json(|output| inventory.write_list(true, output));
        assert_eq!(listed["models"][0]["id"], "qwen4-abliterated");
        assert_eq!(listed["models"][0]["verification"], "verified");
        assert_eq!(listed["models"][0]["in_use"], false);
        assert_eq!(listed["models"][0]["location"], json!(location));
        assert_eq!(listed["models"].as_array().unwrap().len(), 1);

        let shown = text(|output| inventory.write_available(false, output));
        assert!(!shown.contains("qwen4-abliterated"), "{shown}");
        assert!(
            shown.contains(&format!(
                "partial, {} present  quip model download qwen4-standard",
                human_bytes(present)
            )),
            "{shown}"
        );
        let available = json(|output| inventory.write_available(true, output));
        assert_eq!(
            available["models"].as_array().unwrap().len(),
            MODEL_CATALOG.len() - 1
        );
        assert_eq!(available["models"][1]["id"], "nemotron-cascade-3");
        assert_eq!(available["models"][0]["state"], "partial");
        assert_eq!(available["models"][0]["present_bytes"], present);

        let catalog = managed_catalog(&inventory);
        assert_eq!(catalog.models[0].state, CatalogModelState::Installed);
        assert_eq!(
            catalog.models[1].state,
            CatalogModelState::Partial(human_bytes(present))
        );
        assert_eq!(catalog.models[1].id, "qwen4-standard");
        assert_eq!(
            catalog.models[1].download,
            "quip model download qwen4-standard"
        );

        // A file changed after verification, as a restore from a backup or
        // a chmod changes it, no longer matches the receipt: every byte is
        // there, so the model needs verifying, not downloading.
        let manifest = platform.manifest(abliterated).unwrap();
        let file = location.join(manifest.artifacts()[0].path());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let inventory = super::inventory(&config, &host(platform, &config));
        assert_eq!(inventory.models[0].state, ModelState::Unverified);
        assert_eq!(inventory.models[0].location, Some(location.clone()));
        let shown = text(|output| inventory.write_available(false, output));
        assert!(
            shown.contains("  downloaded, not verified  quip model download qwen4-abliterated"),
            "{shown}"
        );
        let available = json(|output| inventory.write_available(true, output));
        assert_eq!(available["models"][0]["state"], "unverified");
        assert_eq!(
            available["models"][0]["present_bytes"],
            manifest.total_bytes()
        );
        assert_eq!(
            managed_catalog(&inventory).models[0].state,
            CatalogModelState::Unverified
        );
    }
}

#[test]
fn mac_dflash_support_keeps_one_row_and_the_target_download_size() {
    let (_root, config) = home();
    let platform = Platform::MacMlx;
    let host = host(platform, &config);
    let qad = "muse-glimmer-1-5-qad-abliterated";
    install(platform, &config, qad);
    let catalog = managed_catalog(&inventory(&config, &host));
    assert_eq!(catalog.models.len(), MODEL_CATALOG.len());
    for (row, entry) in catalog.models.iter().zip(MODEL_CATALOG) {
        assert_eq!(row.id, entry.id);
        let supported = entry.id == qad || entry.id == "muse-glimmer-1-5-standard";
        assert_eq!(row.name.contains("DFlash-2 support"), supported);
        if supported {
            let manifest = mac_download_manifest(entry).unwrap();
            assert_eq!(row.install.total_bytes, manifest.total_bytes());
            let installed = entry.id == qad;
            assert_eq!(row.state == CatalogModelState::Installed, installed);
            assert_eq!(
                row.install.present_bytes,
                Some(if installed { manifest.total_bytes() } else { 0 })
            );
        }
    }
}

#[test]
fn vision_model_installations_keep_their_own_identity_and_weight_format() {
    let (_root, config) = home();
    let host = host(Platform::LinuxGguf, &config);
    let entries = MODEL_CATALOG.iter().filter(|entry| {
        matches!(
            entry.family,
            quip_models::catalog::MUSE_FAMILY | quip_models::catalog::NANO_FAMILY
        )
    });
    for entry in entries.clone() {
        llama_weights::sparse_tier_fixture(
            &config,
            entry.id,
            &config.join("models").join(entry.id),
            linux_setup_tier(entry).id,
        );
    }
    let catalog = managed_catalog(&inventory(&config, &host));
    for entry in entries {
        let row = catalog
            .models
            .iter()
            .find(|row| row.id == entry.id)
            .unwrap();
        assert_eq!(row.state, CatalogModelState::Installed);
        assert_eq!(row.name, entry.name);
        let tier = linux_setup_tier(entry);
        assert_eq!(row.install.quantization.as_deref(), Some(tier.id));
        assert_eq!(row.install.total_bytes, tier.total_bytes());
        assert_eq!(row.install.present_bytes, Some(tier.total_bytes()));
    }
}

#[test]
fn verified_gguf_tiers_drive_the_model_list_and_install_facts() {
    let (_root, config) = home();
    let platform = Platform::LinuxGguf;
    let host = host(platform, &config);
    let expected = [
        (
            "qwen4-abliterated",
            "Qwen4 35B A3B Uncensored (Q4_K_M)",
            38_207_467_104_u64,
        ),
        (
            "qwen4-standard",
            "Qwen4 35B A3B Standard (Q4_K_M)",
            38_207_465_984,
        ),
        (
            "nemotron-cascade-3",
            "NVIDIA Nemotron Labs Cascade 3 30B A3B (Q4_K_M)",
            24_515_138_016,
        ),
    ];
    for (id, _, _) in expected {
        llama_weights::sparse_tier_fixture(&config, id, &config.join("models").join(id), "Q4_K_M");
    }
    let installed = inventory(&config, &host);
    let listed = json(|output| installed.write_list(true, output));
    let shown = text(|output| installed.write_list(false, output));
    let catalog = managed_catalog(&installed);
    for (index, (id, name, bytes)) in expected.into_iter().enumerate() {
        let row = &listed["models"][index];
        assert_eq!(row["id"], id);
        assert_eq!(row["name"], name);
        assert_eq!(row["size_bytes"], bytes);
        assert_eq!(row["verification"], "verified");
        assert_eq!(row["location"], json!(config.join("models").join(id)));
        assert!(
            shown.contains(name) && shown.contains(&human_bytes(bytes)),
            "{shown}"
        );
        let model = &catalog.models[index];
        assert_eq!(model.name, name);
        assert_eq!(model.state, CatalogModelState::Installed);
        assert_eq!(model.install.quantization.as_deref(), Some("Q4_K_M"));
        assert_eq!(model.install.total_bytes, bytes);
        assert_eq!(model.install.present_bytes, Some(bytes));
    }
    let available = json(|output| installed.write_available(true, output));
    let available = available["models"].as_array().unwrap();
    assert_eq!(available.len(), MODEL_CATALOG.len() - expected.len());
    for (row, entry) in available.iter().zip(&MODEL_CATALOG[expected.len()..]) {
        assert_eq!(row["id"], entry.id);
    }

    // A second weights file invalidates the receipt. Neither the filename
    // nor the previous inventory may keep the Q4 installation active.
    let entry = catalog_entry("qwen4-standard").unwrap();
    let files = quip_models::catalog::linux_model_files(entry);
    let weights = config.join("models").join(entry.id);
    fs::write(weights.join(files.weights), b"incomplete").unwrap();
    let mixed = inventory(&config, &host);
    let catalog = managed_catalog(&mixed);
    assert_ne!(catalog.models[1].state, CatalogModelState::Installed);
    assert_eq!(
        catalog.models[1].install.quantization.as_deref(),
        Some("Q3_K_M")
    );
    assert_eq!(catalog.models[0].state, CatalogModelState::Installed);
    let available = json(|output| mixed.write_available(true, output));
    assert_eq!(available["models"][0]["name"], platform.model_name(entry));
    assert_eq!(
        available["models"][0]["size_bytes"],
        platform.manifest(entry).unwrap().total_bytes()
    );
}

/// `/model`'s install confirmation gets where each model comes from, what
/// is already here and the free space where it goes, and on Linux the
/// current tier. The model the saved engine runs is marked, as
/// Measure capacity is offered for it only.
#[test]
fn the_catalog_carries_what_an_install_takes() {
    for platform in PLATFORMS {
        let (_root, config) = home();
        save(&config, managed(platform));
        let present = start_download(platform, &config, "qwen4-standard");
        let inventory = inventory(&config, &host(platform, &config));
        let catalog = managed_catalog(&inventory);
        for (model, id) in catalog
            .models
            .iter()
            .zip(["qwen4-abliterated", "qwen4-standard"])
        {
            let entry = catalog_entry(id).unwrap();
            let artifact = match platform {
                Platform::MacMlx => entry.mac_artifact,
                Platform::LinuxGguf => entry.linux_candidate.model_artifact,
            };
            let facts = &model.install;
            assert_eq!(facts.repository, artifact.repository, "{id}");
            assert_eq!(facts.revision, artifact.revision, "{id}");
            assert_eq!(
                facts.total_bytes,
                platform.manifest(entry).unwrap().total_bytes(),
                "{id}"
            );
            assert_eq!(
                facts.destination.as_deref(),
                Some(config.join("models").join(id).as_path()),
                "{id}"
            );
            // The models directory does not exist yet for the model not
            // started, so the space is read where it would be made.
            assert!(facts.free_bytes.is_some_and(|free| free > 0), "{id}");
            assert!(facts.margin_bytes > 0, "{id}");
            assert_eq!(facts.license.as_deref(), Some("Apache-2.0"), "{id}");
            assert_eq!(
                facts.quantization.as_deref(),
                (platform == Platform::LinuxGguf).then_some("Q3_K_M"),
                "{id}"
            );
            assert_eq!(facts.configured, id == "qwen4-abliterated", "{id}");
        }
        assert_eq!(catalog.models[0].install.present_bytes, Some(0));
        assert_eq!(catalog.models[1].install.present_bytes, Some(present));

        // An installed model is all here.
        install(platform, &config, "qwen4-abliterated");
        let inventory = super::inventory(&config, &host(platform, &config));
        let catalog = managed_catalog(&inventory);
        assert_eq!(
            catalog.models[0].install.present_bytes,
            Some(catalog.models[0].install.total_bytes)
        );
    }
}

/// `list` reports the directory the receipt verified, with links resolved,
/// not the saved path.
#[test]
fn an_installed_model_is_listed_at_its_verified_directory() {
    let (root, config) = home();
    let shared = root.path().canonicalize().unwrap().join("shared");
    fs::DirBuilder::new().mode(0o700).create(&shared).unwrap();
    let alias = root.path().canonicalize().unwrap().join("alias");
    std::os::unix::fs::symlink(&shared, &alias).unwrap();
    save(
        &config,
        Settings {
            model_storage: ModelStorage {
                directory: Some(alias.clone()),
                ..ModelStorage::default()
            },
            ..Settings::default()
        },
    );
    // The picker must be able to match a job's canonical destination both
    // before creation and after the service has left partial files.
    let platform = Platform::LinuxGguf;
    let catalog = || managed_catalog(&inventory(&config, &host(platform, &config)));
    let expected = shared.join("qwen4-standard");
    assert_eq!(
        catalog().models[1].install.destination.as_ref(),
        Some(&expected)
    );
    fs::DirBuilder::new().mode(0o700).create(&expected).unwrap();
    assert_eq!(
        catalog().models[1].install.destination.as_ref(),
        Some(&expected)
    );
    llama_weights::sparse_verified_fixture(
        &config,
        "qwen4-standard",
        &shared.join("qwen4-standard"),
    );
    let inventory = inventory(&config, &host(Platform::LinuxGguf, &config));
    assert_eq!(inventory.models[1].state, ModelState::Installed);
    assert_eq!(
        json(|output| inventory.write_list(true, output))["models"][0]["location"],
        json!(shared.join("qwen4-standard"))
    );
}

/// The engine the settings choose decides "in use", whether `/model`
/// offers downloads and how a downloaded model becomes the default.
#[test]
fn the_saved_engine_marks_the_model_in_use_and_says_how_to_switch() {
    for platform in PLATFORMS {
        let (_root, config) = home();
        save(&config, managed(platform));
        install(platform, &config, "qwen4-abliterated");
        let inventory = inventory(&config, &host(platform, &config));
        assert_eq!(
            inventory.backend,
            Backend::Managed("qwen4-abliterated".into())
        );
        let shown = text(|output| inventory.write_list(false, output));
        assert!(shown.contains("  verified, in use  "), "{shown}");
        assert_eq!(
            json(|output| inventory.write_list(true, output))["models"][0]["in_use"],
            true
        );
        let shown = text(|output| inventory.write_available(false, output));
        assert!(
            shown.ends_with(
                "Choose a downloaded model in /settings on the Model row. Once the engine lists \
                 it, chats without their own model use it on the next turn.\n"
            ),
            "{shown}"
        );
        assert_eq!(
            managed_catalog(&inventory).switch,
            ModelSwitch::SettingsNextTurn
        );
    }
}

/// An external endpoint serves its own models, so `/model` lists none of
/// these, and `available` says the downloads are for the managed engine,
/// which setup switches to.
#[test]
fn an_external_endpoint_hands_models_to_the_server() {
    let (_root, config) = home();
    save(
        &config,
        Settings {
            execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings::default()),
            ..Settings::default()
        },
    );
    let inventory = inventory(&config, &host(Platform::LinuxGguf, &config));
    assert_eq!(inventory.catalog(), Some(ModelCatalog::ExternalEndpoint));
    let shown = text(|output| inventory.write_available(false, output));
    assert!(
        shown.starts_with(
            "Models are managed by your inference server. These downloads are for Quip's \
             managed engine.\n"
        ),
        "{shown}"
    );
    assert!(
        shown.contains("`quip setup --linux-candidate --model ID` sets the engine up"),
        "{shown}"
    );
    assert_eq!(
        json(|output| inventory.write_available(true, output))["external_endpoint"],
        true
    );
}

/// Settings Quip cannot read leave every model's state unknown, with a
/// reason that names what to fix: `list` shows that instead of saying
/// nothing is installed, and both commands point at `quip doctor`.
#[test]
fn unreadable_settings_are_a_state_with_a_reason_in_both_commands() {
    let unparsable = |config: &Path| {
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(config.join("settings.toml"))
            .unwrap()
            .write_all(b"schema_version = [")
            .unwrap();
    };
    let shared = |config: &Path| {
        save(config, Settings::default());
        fs::set_permissions(
            config.join("settings.toml"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
    };
    let open_directory = |config: &Path| {
        fs::set_permissions(config, fs::Permissions::from_mode(0o755)).unwrap();
    };
    type Breaks<'a> = &'a dyn Fn(&Path);
    let cases: [(Breaks, &str); 3] = [
        (&unparsable, "settings.toml is invalid"),
        (&shared, "settings.toml is not private"),
        (&open_directory, "the config directory is not private"),
    ];
    for (break_settings, reason) in cases {
        let (_root, config) = home();
        break_settings(&config);
        let inventory = inventory(&config, &host(Platform::MacMlx, &config));
        assert_eq!(inventory.backend, Backend::Unreadable(reason.into()));
        assert!(
            inventory
                .models
                .iter()
                .all(|model| model.state == ModelState::Unknown(reason.into())
                    && model.location.is_none())
        );

        let shown = text(|output| inventory.write_list(false, output));
        assert!(!shown.contains("No curated models"), "{shown}");
        let lines: Vec<&str> = shown.lines().collect();
        assert_eq!(
            cells(lines[1])[3],
            format!("could not check: {reason}"),
            "{shown}"
        );
        assert!(
            shown.ends_with(&format!(
                "\nQuip could not read its settings: {reason}. `quip doctor` shows what to fix.\n"
            )),
            "{shown}"
        );
        let listed = json(|output| inventory.write_list(true, output));
        assert_eq!(
            listed["models"].as_array().unwrap().len(),
            MODEL_CATALOG.len()
        );
        assert_eq!(
            listed["models"][0],
            json!({
                "id": "qwen4-abliterated",
                "name": Platform::MacMlx.model_name(catalog_entry("qwen4-abliterated").unwrap()),
                "size_bytes": inventory.models[0].size_bytes,
                "location": null,
                "verification": "unknown",
                "reason": reason,
                "in_use": false,
                "job": null,
            })
        );

        let shown = text(|output| inventory.write_available(false, output));
        assert!(
            shown.starts_with(&format!(
                "Quip could not read its settings: {reason}. `quip doctor` shows what to fix.\n"
            )),
            "{shown}"
        );
        assert!(
            shown.contains(&format!("could not check: {reason}")),
            "{shown}"
        );
        assert!(!shown.contains("A download stages"), "{shown}");
        let available = json(|output| inventory.write_available(true, output));
        assert_eq!(available["models"][1]["state"], "unknown");
        assert_eq!(available["models"][1]["present_bytes"], Value::Null);
        assert_eq!(available["models"][1]["reason"], reason);
        assert_eq!(
            managed_catalog(&inventory).switch,
            ModelSwitch::UnreadableSettings {
                reason: reason.into(),
                doctor: "quip doctor".into(),
            }
        );
        fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

/// A storage directory Quip cannot read is a short state, which `list`
/// shows too, since the model may be installed.
#[test]
fn an_unreadable_model_directory_is_a_state_not_an_error() {
    let (_root, config) = home();
    let models = config.join("models");
    fs::DirBuilder::new().mode(0o700).create(&models).unwrap();
    start_download(Platform::MacMlx, &config, "qwen4-standard");
    fs::set_permissions(&models, fs::Permissions::from_mode(0o000)).unwrap();
    let inventory = inventory(&config, &host(Platform::MacMlx, &config));
    fs::set_permissions(&models, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        inventory.models[1].state,
        ModelState::Unknown("permission denied".into())
    );
    assert_eq!(
        managed_catalog(&inventory).models[1].state,
        CatalogModelState::Unknown("permission denied".into())
    );
    let shown = text(|output| inventory.write_list(false, output));
    assert!(!shown.contains("No curated models"), "{shown}");
    assert!(
        shown.contains("could not check: permission denied"),
        "{shown}"
    );
    assert!(!shown.contains("quip doctor"), "{shown}");
    let listed = json(|output| inventory.write_list(true, output));
    assert_eq!(listed["models"][0]["id"], "qwen4-abliterated");
    assert_eq!(listed["models"][0]["verification"], "unknown");
    assert_eq!(listed["models"][0]["reason"], "permission denied");
    assert_eq!(
        listed["models"][0]["location"],
        json!(models.join("qwen4-abliterated"))
    );
}

/// `quip model download` refuses a destination that is a link or not
/// private, so a model there is not reported as downloadable as it is.
#[test]
fn a_linked_or_shared_model_directory_is_a_state() {
    let (root, config) = home();
    let elsewhere = root.path().canonicalize().unwrap().join("elsewhere");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&elsewhere)
        .unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(config.join("models"))
        .unwrap();
    std::os::unix::fs::symlink(&elsewhere, config.join("models/qwen4-standard")).unwrap();
    fs::DirBuilder::new()
        .mode(0o755)
        .create(config.join("models/qwen4-abliterated"))
        .unwrap();
    fs::set_permissions(
        config.join("models/qwen4-abliterated"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let inventory = inventory(&config, &host(Platform::LinuxGguf, &config));
    for model in &inventory.models {
        if model.entry.family != quip_models::catalog::QWEN4_FAMILY {
            assert_eq!(model.state, ModelState::NotDownloaded);
            continue;
        }
        assert_eq!(
            model.state,
            ModelState::Unknown("not a private directory".into()),
            "{}",
            model.entry.id
        );
    }
}

/// On a Mac, a model the earlier install has, with no saved location and
/// nothing at the default one, is reused by `/settings` and setup after
/// verifying, so it is not a download. A saved location, or Linux, which
/// never reuses it, keeps the model a download.
#[test]
fn a_model_in_the_earlier_install_is_reused_rather_than_downloaded() {
    let (root, config) = home();
    let runtime = root.path().canonicalize().unwrap().join("earlier-runtime");
    let directory = catalog_entry("qwen4-standard")
        .unwrap()
        .mac_artifact
        .directory
        .unwrap();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(runtime.join("models").join(directory))
        .unwrap();
    let mac = Host {
        legacy: Some(LegacySource {
            runtime: runtime.clone(),
            config: root.path().join("earlier-config"),
        }),
        ..host(Platform::MacMlx, &config)
    };
    let inventory = inventory(&config, &mac);
    assert_eq!(inventory.models[0].state, ModelState::NotDownloaded);
    assert_eq!(inventory.models[1].state, ModelState::EarlierInstall);
    assert_eq!(
        managed_catalog(&inventory).models[1].state,
        CatalogModelState::EarlierInstall
    );
    let shown = text(|output| inventory.write_available(false, output));
    assert!(shown.contains("  in the earlier install  "), "{shown}");
    assert!(
        shown.ends_with(
            "A model in the earlier install needs no download: `quip setup --model ID` verifies \
             and reuses its files.\n"
        ),
        "{shown}"
    );
    assert_eq!(
        json(|output| inventory.write_available(true, output))["models"][1]["state"],
        "earlier_install"
    );

    // With the managed engine too, setup does the reusing: /settings
    // offers only installed models.
    save(&config, managed(Platform::MacMlx));
    let shown = text(|output| super::inventory(&config, &mac).write_available(false, output));
    assert!(
        shown.ends_with(
            "A model in the earlier install needs no download: `quip setup --model ID` verifies \
             and reuses its files.\n"
        ),
        "{shown}"
    );

    let linux = Host {
        platform: Some(Platform::LinuxGguf),
        ..mac.clone()
    };
    assert_eq!(
        super::inventory(&config, &linux).models[1].state,
        ModelState::NotDownloaded
    );
    // Something at the default location, even an empty directory, is
    // where setup and /settings download to.
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(config.join("models/qwen4-standard"))
        .unwrap();
    assert_eq!(
        super::inventory(&config, &mac).models[1].state,
        ModelState::NotDownloaded
    );
}

#[test]
fn setup_commands_use_the_selected_service_and_settings() {
    let (_root, config) = home();
    let state = config.join("my state");
    let custom = config.join("my config");
    fs::DirBuilder::new().mode(0o700).create(&custom).unwrap();
    for (platform, prefix) in [
        (Platform::MacMlx, "quip setup"),
        (Platform::LinuxGguf, "quip setup --linux-candidate"),
    ] {
        let host = host(platform, &config);
        let defaults = host.defaults.as_ref().unwrap();
        let config_flag = format!(" --config-dir '{}'", custom.display());
        let state_flag = format!(" --state-dir '{}'", state.display());
        for (service, settings, flags) in [
            (&defaults.state, &config, String::new()),
            (&defaults.state, &custom, config_flag.clone()),
            (&state, &config, state_flag.clone()),
            (&state, &custom, format!("{config_flag}{state_flag}")),
        ] {
            let paths = RuntimePaths::new(service, settings).unwrap();
            let expected = format!("{prefix} --model qwen4-standard{flags}");
            let hint = host.setup_command(&paths, "qwen4-standard").unwrap();
            assert_eq!(hint, expected);
            assert_eq!(host.setup_command(&paths, "unknown"), None);
            let inventory = host.inventory_for(&paths);
            assert_eq!(managed_catalog(&inventory).models[1].setup, expected);
            let shown = text(|output| inventory.write_available(false, output));
            let template = format!("`{prefix} --model ID{flags}`");
            assert!(shown.contains(&template), "{shown}");
        }
    }
}

/// A listing for a config directory a bare `quip` does not use prints
/// commands that name it, quoted for the shell, so they act on the same
/// settings and receipts.
#[test]
fn commands_name_a_config_directory_that_is_not_the_default() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().canonicalize().unwrap().join("my config");
    fs::DirBuilder::new().mode(0o700).create(&config).unwrap();
    let elsewhere = host(Platform::MacMlx, &root.path().join(".quip"));
    let quoted = format!("'{}'", config.display());
    let inventory = inventory(&config, &elsewhere);
    let catalog = managed_catalog(&inventory);
    assert_eq!(
        catalog.models[1].download,
        format!("quip model download qwen4-standard --config-dir {quoted}")
    );
    assert_eq!(
        catalog.models[1].setup,
        format!("quip setup --model qwen4-standard --config-dir {quoted}")
    );
    let shown = text(|output| inventory.write_available(false, output));
    assert!(
        shown.contains(&format!(
            "quip model download qwen4-standard --config-dir {quoted}\n"
        )),
        "{shown}"
    );
    assert!(
        shown.contains(&format!("`quip setup --model ID --config-dir {quoted}`")),
        "{shown}"
    );
    assert_eq!(
        json(|output| inventory.write_available(true, output))["models"][0]["command"],
        format!("quip model download qwen4-abliterated --config-dir {quoted}")
    );
    // Without a default to compare with, the commands name it too.
    let unknown = Host {
        defaults: None,
        ..elsewhere
    };
    assert!(
        super::inventory(&config, &unknown).models.len() == MODEL_CATALOG.len()
            && managed_catalog(&super::inventory(&config, &unknown)).models[0]
                .download
                .ends_with(&format!("--config-dir {quoted}"))
    );
}

/// Where Quip manages no engine there are no curated models to list, and
/// a download says so before it starts.
#[test]
fn an_unsupported_platform_lists_nothing() {
    let (_root, config) = home();
    let inventory = inventory(
        &config,
        &Host {
            platform: None,
            ..host(Platform::MacMlx, &config)
        },
    );
    assert!(inventory.models.is_empty());
    assert_eq!(inventory.catalog(), None);
    assert_eq!(
        text(|output| inventory.write_available(false, output)),
        format!("{UNSUPPORTED}\n")
    );
    assert_eq!(
        json(|output| inventory.write_list(true, output)),
        json!({ "platform": null, "service": "not_running", "models": [] })
    );
    assert!(download_notice(None).unwrap().starts_with("Notice: "));
    assert_eq!(download_notice(Some(Platform::MacMlx)), None);
    assert_eq!(download_notice(Some(Platform::LinuxGguf)), None);
}

/// An unfinished install job of `model` in `phase`, with `present` of
/// 62.1 GB downloaded.
fn job(model: &str, phase: ModelJobPhase, present: u64) -> ModelJob {
    ModelJob {
        id: "01938a3e-9a4b-7cc0-8000-0000000000aa".parse().unwrap(),
        model: model.into(),
        name: "Fixture".into(),
        phase,
        message: "Fixture.".into(),
        next_step: None,
        failure: None,
        progress: ModelJobProgress {
            total_bytes: 62_100_000_000,
            present_bytes: present,
            bytes_per_second: 85_200_000,
            eta_seconds: Some(590),
            ..ModelJobProgress::default()
        },
        destination: None,
        created_at: 1,
        updated_at: 1,
    }
}

/// `list` and `available` show each model's unfinished install job, in the
/// same shape whether the running service or its records gave it: a
/// download's progress, or the phase before the files' state while the job
/// waits or is paused. A job whose files go elsewhere is another config
/// directory's and is left out.
#[test]
fn install_jobs_show_beside_their_models_in_both_commands() {
    let platform = Platform::MacMlx;
    let (_root, config) = home();
    install(platform, &config, "qwen4-abliterated");
    let present = start_download(platform, &config, "qwen4-standard");
    let downloading = job("qwen4-standard", ModelJobPhase::Downloading, 12_300_000_000);
    let running = inventory(&config, &host(platform, &config)).with_jobs(ServiceJobs {
        source: JobSource::Running,
        jobs: vec![downloading.clone()],
    });
    let shown = text(|output| running.write_available(false, output));
    assert!(
        shown.contains(
            "  downloading 19%, 12.3 GB of 62.1 GB · 85.2 MB/s · ETA 9m 50s  quip model \
             download qwen4-standard\n"
        ),
        "{shown}"
    );
    assert!(
        shown.contains("\n\n`quip model jobs` shows each install job with its next step.\n\n"),
        "{shown}"
    );
    assert!(!shown.contains("not running"), "{shown}");
    let available = json(|output| running.write_available(true, output));
    assert_eq!(available["service"], "running");
    assert_eq!(available["models"][0]["state"], "partial");
    assert_eq!(available["models"][0]["present_bytes"], present);
    assert_eq!(
        available["models"][0]["job"],
        serde_json::to_value(&downloading).unwrap()
    );
    // No job is a null, and `list` shows none for an installed model.
    let listed = json(|output| running.write_list(true, output));
    assert_eq!(listed["service"], "running");
    assert_eq!(listed["models"][0]["job"], Value::Null);
    let shown = text(|output| running.write_list(false, output));
    assert!(!shown.contains("install job"), "{shown}");

    // From the records of a service that is not running: the same shape,
    // and the table says where the jobs come from.
    let paused = job("qwen4-standard", ModelJobPhase::Paused, present);
    let recorded = inventory(&config, &host(platform, &config)).with_jobs(ServiceJobs {
        source: JobSource::NotRunning,
        jobs: vec![paused.clone()],
    });
    let shown = text(|output| recorded.write_available(false, output));
    assert!(
        shown.contains(&format!(
            "  paused, partial, {} present  quip model download qwen4-standard\n",
            human_bytes(present)
        )),
        "{shown}"
    );
    assert!(
        shown.contains(
            "\n\nThe Quip service is not running: these install jobs are from its records, and \
             continue when it starts, a paused one once it is resumed.\n`quip model jobs` shows \
             each install job with its next step.\n"
        ),
        "{shown}"
    );
    let available = json(|output| recorded.write_available(true, output));
    assert_eq!(available["service"], "not_running");
    assert_eq!(available["models"][0]["job"]["phase"], "paused");
    let keys = |value: &Value| {
        let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    };
    let running = json(|output| running.write_available(true, output));
    assert_eq!(keys(&available), keys(&running));
    assert_eq!(keys(&available["models"][0]), keys(&running["models"][0]));

    // A job for an installed model shows in `list`, and one that did not
    // answer says why its jobs are the recorded ones.
    let queued = job("qwen4-abliterated", ModelJobPhase::Queued, 0);
    let unanswered = inventory(&config, &host(platform, &config)).with_jobs(ServiceJobs {
        source: JobSource::Unanswered("permission denied".into()),
        jobs: vec![queued],
    });
    let shown = text(|output| unanswered.write_list(false, output));
    assert!(
        shown.contains("  verified, install job queued  "),
        "{shown}"
    );
    assert!(
        shown.contains(
            "\n\nThe Quip service did not answer (permission denied): these install jobs are \
             from its records.\n"
        ),
        "{shown}"
    );
    assert_eq!(
        json(|output| unanswered.write_list(true, output))["service"],
        "unanswered"
    );

    // Files that go to another directory belong to another config.
    let elsewhere = inventory(&config, &host(platform, &config)).with_jobs(ServiceJobs {
        source: JobSource::Running,
        jobs: vec![ModelJob {
            destination: Some(config.with_file_name("other").join("qwen4-standard")),
            ..downloading.clone()
        }],
    });
    let shown = text(|output| elsewhere.write_available(false, output));
    assert!(!shown.contains("downloading 19%"), "{shown}");
    assert!(!shown.contains("install job"), "{shown}");
    let here = inventory(&config, &host(platform, &config)).with_jobs(ServiceJobs {
        source: JobSource::Running,
        jobs: vec![ModelJob {
            destination: Some(config.join("models/qwen4-standard")),
            ..downloading
        }],
    });
    let shown = text(|output| here.write_available(false, output));
    assert!(shown.contains("downloading 19%"), "{shown}");
}
