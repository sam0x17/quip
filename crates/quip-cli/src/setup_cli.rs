use crate::{
    asset_download::{self, ModelFetch, ProgressDisplay},
    migration_cli::SourceArgs,
    model_cli::{
        check_model_destination, model_name, platform_manifest, platform_weights, verify_model,
    },
    probe_cli,
};
use clap::{
    Args,
    builder::{OsStringValueParser, PossibleValuesParser, TypedValueParser},
};
use quip_models::{
    catalog::{
        CatalogEntry, DEFAULT_MODEL_ID, MODEL_CATALOG, QuantTier, catalog_entry, linux_ladder,
        linux_setup_tier, linux_tier_manifest,
    },
    download::{ArtifactManifest, DownloadCancellation, DownloadError},
};
use quip_runtime::{
    RuntimeError, RuntimePaths,
    capacity::{
        grouped,
        host::{
            Eligibility, EligibilityOptions, GpuChoice, GpuInventory, GpuSelection, HostFacts,
            NvidiaSmi,
        },
        plan::{
            DeviceFree, GpuHolding, MINIMUM_CONTEXT, NoTier, OverheadEstimate, PIPELINE_MODE,
            ProjectorPlacement, QuantizationInputs, quantization::plan_for_tier,
        },
    },
    engine::{EngineIntent, read_engine_intent, runs_managed_llama},
    migration::{
        AGENT_DIR, ChatImportSelection, InventoryLimits, LegacyPreferences, LegacySource,
        ReviewedChatBatch, SettingsImportReview,
    },
    service::{ChatImportReport, Linger, ServiceManager, ServiceSpec, SystemCommandRunner},
    settings::{ExecutionSettings, Settings, SettingsError, SettingsStore},
};
use quip_types::Revision;
use serde::Serialize;
use std::{
    ffi::OsString,
    fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use provision::{ProvisionError, ProvisionProgress};
#[cfg(target_os = "linux")]
use quip_runtime::engine::linux_provision::{
    self as provision, LinuxEnvironment as PlatformEnvironment,
};
#[cfg(not(target_os = "linux"))]
use quip_runtime::engine::omlx::provision::{self, OmlxEnvironment as PlatformEnvironment};
#[cfg(target_os = "linux")]
const ENVIRONMENT_DIRECTORY: &str = provision::ENVIRONMENTS;
#[cfg(not(target_os = "linux"))]
const ENVIRONMENT_DIRECTORY: &str = "omlx-environments";

mod lightpanda;
mod providers;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Args)]
pub(crate) struct SetupArgs {
    /// Install the experimental NVIDIA RTX 4090 candidate on x86_64 Linux.
    #[arg(long)]
    linux_candidate: bool,
    /// Use an NVIDIA GPU that meets every requirement but is not a qualified
    /// model. Settings keep the choice, and capacity measurements say the GPU
    /// is unqualified.
    #[arg(long, requires = "linux_candidate")]
    allow_unqualified_gpu: bool,
    /// Use saved measurements or hardware defaults without probing (the default).
    #[arg(long, conflicts_with = "reprobe")]
    skip_probe: bool,
    /// Measure capacity after activation even when a measurement of this
    /// hardware and profile already applies.
    #[arg(long)]
    reprobe: bool,
    /// Prepare and activate this model. Defaults to the saved model.
    #[arg(long, value_parser = PossibleValuesParser::new(MODEL_CATALOG.iter().map(|entry| entry.id)))]
    model: Option<String>,
    /// Review the settings of your previous setup and apply compatible preferences during setup.
    #[arg(long)]
    import_legacy: bool,
    /// Hand control of the legacy oMLX port to Quip after verifying the old service is idle.
    #[arg(long, requires = "import_legacy")]
    cutover: bool,
    /// Select a reviewed legacy chat. Repeat to import multiple chats after setup.
    #[arg(
        long = "import-chat",
        value_name = "PATH=SHA256[:EXPECTED_REVISION]",
        requires = "import_legacy",
        value_parser = OsStringValueParser::new().try_map(parse_chat_argument)
    )]
    import_chats: Vec<ChatImportArgument>,
    /// Print the import review and exit without installing or saving anything.
    #[arg(long, requires = "import_legacy")]
    review_import: bool,
    #[command(flatten)]
    source: SourceArgs,
}

#[derive(Clone, Serialize)]
struct ChatImportArgument {
    path: PathBuf,
    sha256: String,
    expected_revision: Option<Revision>,
}

fn parse_chat_argument(value: OsString) -> std::result::Result<ChatImportArgument, &'static str> {
    let value = value
        .into_string()
        .map_err(|_| "the chat selection must be UTF-8")?;
    let (path, digest) = value
        .rsplit_once('=')
        .filter(|(path, _)| !path.is_empty())
        .ok_or("use PATH=SHA256[:EXPECTED_REVISION] from the import review")?;
    let (sha256, expected_revision) = match digest.split_once(':') {
        Some((sha256, revision)) => {
            if revision.is_empty() || !revision.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err("expected revision must be a nonnegative integer");
            }
            let revision = revision
                .parse()
                .map_err(|_| "expected revision is out of range")?;
            (sha256, Some(revision))
        }
        None => (digest, None),
    };
    if sha256.len() != 64
        || !sha256
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err("use a lowercase SHA-256 digest from the import review");
    }
    Ok(ChatImportArgument {
        path: path.into(),
        sha256: sha256.into(),
        expected_revision,
    })
}

impl From<&ChatImportArgument> for ChatImportSelection {
    fn from(argument: &ChatImportArgument) -> Self {
        Self {
            path: argument.path.clone(),
            sha256: argument.sha256.clone(),
            expected_revision: argument.expected_revision,
        }
    }
}

#[derive(Serialize)]
struct SetupReview<'a> {
    #[serde(flatten)]
    settings: &'a SettingsImportReview,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    selected_chats: &'a [ChatImportArgument],
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    cutover: bool,
}

struct ReviewedImport {
    preferences: LegacyPreferences,
    chats: Option<ReviewedChatBatch>,
    cutover: bool,
}

/// Check the host before anything is downloaded or installed. On Linux this
/// lists every unmet requirement at once, the disk space of the weights the
/// quantization plan chose among them, and otherwise prints the plan and that
/// disk line.
pub(crate) async fn preflight(paths: &RuntimePaths, args: &SetupArgs) -> Result<()> {
    if args.review_import {
        return Ok(());
    }
    if cfg!(target_os = "linux") {
        if args.cutover {
            return Err(
                "the service cutover from your previous setup requires the macOS oMLX controller"
                    .into(),
            );
        }
        if !args.linux_candidate {
            return Err("managed Linux inference is in hardware qualification; use quip setup --linux-candidate to install the RTX 4090 candidate".into());
        }
        let settings = saved_settings(&paths.config)?.unwrap_or_default();
        let model = selected_model(&settings, args.model.as_deref())?;
        let options = EligibilityOptions {
            allow_unqualified_gpu: args.allow_unqualified_gpu
                || settings.execution.gpu_options().allow_unqualified_gpu,
        };
        let destination = settings
            .model_storage
            .destination(&paths.config, model.id)?;
        let (config, state) = (paths.config.clone(), paths.state.clone());
        let choice = settings.effective_gpus();
        let plan = tokio::task::spawn_blocking(move || {
            let tier = quip_runtime::engine::llama_weights::verified_weights(
                &config,
                model.id,
                &destination,
            )
            .ok()
            .and_then(|verified| {
                quip_models::catalog::find_tier(linux_ladder(model), verified.tier.id)
            })
            .unwrap_or_else(|| linux_setup_tier(model));
            plan_linux_setup(
                &LinuxSetupHost {
                    facts: &HostFacts::detect(),
                    gpus: &NvidiaSmi::system(),
                    options,
                    choice: &choice,
                    quip_process: &|pid| runs_managed_llama(&state, pid),
                },
                model,
                tier,
                &destination,
                &|tier| linux_disk_space(&config, model, tier, &destination),
            )
        })
        .await?
        .map_err(|error| -> Box<dyn std::error::Error> { error })?;
        for notice in &plan.notices {
            eprintln!("Notice: {notice}");
        }
        for line in &plan.lines {
            eprintln!("{line}");
        }
    } else {
        if args.linux_candidate {
            return Err("--linux-candidate requires x86_64 Linux with an NVIDIA RTX 4090".into());
        }
        quip_runtime::engine::omlx::provision::probe_host()?;
    }
    Ok(())
}

type SendResult<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// The saved settings, or `None` before the first setup.
fn saved_settings(config: &Path) -> Result<Option<Settings>> {
    match SettingsStore::open(config)?.load() {
        Ok(snapshot) => Ok(Some(snapshot.settings)),
        Err(SettingsError::Missing) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// What the Linux preflight reads about the host.
struct LinuxSetupHost<'a> {
    facts: &'a HostFacts,
    gpus: &'a dyn GpuInventory,
    options: EligibilityOptions,
    /// `[capacity] gpus` from an existing settings file; a first setup uses
    /// every GPU.
    choice: &'a GpuChoice,
    /// Whether a GPU compute process is Quip's own llama.cpp worker, whose
    /// memory a probe frees first, as `quip probe --plan` counts it.
    quip_process: &'a dyn Fn(u32) -> bool,
}

/// The weights' space on disk: the bytes setup still downloads, and the
/// free space where it puts them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DiskSpace {
    missing: u64,
    free: u64,
}

/// What the Linux preflight prints before any download.
#[derive(Debug, PartialEq, Eq)]
struct LinuxSetupPlan {
    notices: Vec<String>,
    lines: Vec<String>,
}

/// Check the Linux host for `model`, whose weights go to `directory`. The
/// plan uses the verified tier or the default for a new install. A GPU
/// that is eligible but too busy to hold one now is a notice, since the
/// probe waits for it. `disk` then reads the space of that tier's weights,
/// so the refusal lists every unmet requirement, including disk space, and
/// otherwise the plan and its disk line name the tier.
fn plan_linux_setup(
    host: &LinuxSetupHost<'_>,
    model: &'static CatalogEntry,
    tier: &'static QuantTier,
    directory: &Path,
    disk: &dyn Fn(&'static QuantTier) -> SendResult<DiskSpace>,
) -> SendResult<LinuxSetupPlan> {
    let mut eligibility = Eligibility::llama(host.facts, host.gpus, host.options, host.choice);
    let mut notices = Vec::new();
    let mut lines = Vec::new();
    let ladder = linux_ladder(model);
    let candidate = model.linux_candidate;
    let overhead = OverheadEstimate::find(
        candidate.gguf_architecture,
        candidate.backend_source_revision,
    );
    let used = eligibility
        .gpus
        .as_ref()
        .map(|selection| selection.launched().to_vec())
        .unwrap_or_default();
    let split = used.len() > 1;
    // What each used GPU holds of the chosen tier, in CUDA order.
    let mut holdings = if used.len() == 1 {
        vec![GpuHolding {
            projector: model.mac_profile.capabilities.supports_images,
            ..GpuHolding::whole()
        }]
    } else {
        Vec::new()
    };
    if !used.is_empty() {
        let devices = used
            .iter()
            .map(|gpu| {
                Some(DeviceFree {
                    uuid: gpu.device.uuid.clone(),
                    label: gpu.label(),
                    memory_total_mib: gpu.device.memory_total_mib,
                    free_bytes: gpu_free_bytes(host, &gpu.device.uuid)?,
                })
            })
            .collect::<Option<Vec<_>>>();
        match (devices, overhead) {
            (Some(devices), Some(overhead)) => {
                let plan = plan_for_tier(
                    ladder,
                    &QuantizationInputs {
                        devices,
                        model_limit: u64::from(model.mac_profile.context_tokens),
                        projector: ProjectorPlacement::Pinned,
                        overhead,
                        pipeline: PIPELINE_MODE,
                    },
                    &used
                        .iter()
                        .map(|gpu| {
                            host.choice
                                .limit_mib(&gpu.device.uuid, gpu.device.memory_total_mib)
                        })
                        .collect::<Vec<_>>(),
                    tier.id,
                );
                match &plan.chosen {
                    Ok(choice) => {
                        if let Some(split) = &choice.split {
                            holdings = split.plan.devices.iter().map(GpuHolding::of).collect();
                        }
                        let mut line = format!(
                            "Plan: {}, predicted ceiling {} tokens{}",
                            choice.tier,
                            grouped(choice.context_tokens),
                            if split {
                                format!(" across {} GPUs", used.len())
                            } else {
                                String::new()
                            }
                        );
                        for other in &plan.candidates {
                            let Some(reason) = &other.reason else {
                                continue;
                            };
                            line.push_str("; ");
                            if !reason.starts_with(&other.tier) {
                                line.push_str(&other.tier);
                                line.push(' ');
                            }
                            line.push_str(reason);
                        }
                        lines.push(line);
                    }
                    Err(no_tier) => notices.push(no_tier_notice(no_tier, tier.id)),
                }
            }
            (None, _) => notices.push(format!(
                "Could not read {} free memory, so setup installs {} without a capacity \
                 prediction.",
                if split { "the GPUs'" } else { "the GPU's" },
                tier.id
            )),
            (_, None) => notices.push(format!(
                "Quip has no GPU memory estimate for this model, so setup installs {} without \
                 a capacity prediction.",
                tier.id
            )),
        }
    }
    if let Some(selection) = eligibility
        .gpus
        .as_ref()
        .filter(|selection| selection.listed > 1 && !selection.used.is_empty())
    {
        lines.splice(0..0, gpu_lines(host, selection, &holdings));
    }
    let space = disk(tier)?;
    let purpose = format!("{} weights", tier.id);
    eligibility.require_disk(purpose.as_str(), directory, space.missing, space.free);
    let eligibility = eligibility.into_result().map_err(
        |refusal| -> Box<dyn std::error::Error + Send + Sync> {
            // Name the flag that accepts a GPU refused only as unqualified.
            match refusal.unqualified_gpu() {
                Some(gpu) if !host.options.allow_unqualified_gpu => format!(
                    "{refusal}\nTo use the {} anyway, pass --allow-unqualified-gpu; its \
                     measurements will say the GPU is unqualified.",
                    gpu.name
                )
                .into(),
                _ => refusal.into(),
            }
        },
    )?;
    notices.splice(0..0, eligibility.notices);
    lines.push(if space.missing == 0 {
        format!(
            "Disk: verified {purpose} in {}; nothing to download",
            directory.display()
        )
    } else {
        format!(
            "Disk: {purpose} need {} bytes in {}; {} free",
            grouped(space.missing),
            directory.display(),
            grouped(space.free)
        )
    });
    Ok(LinuxSetupPlan { notices, lines })
}

/// On a host that lists several GPUs, which the model uses and what each
/// holds of it (`holdings`, in CUDA order, empty when no tier is chosen):
///
/// ```text
/// GPUs: 2 of 2 used for one copy of the model, split by layers
///   GPU 0 (GPU-e97ced9a…): NVIDIA GeForce RTX 4090, 24,564 MiB, 24,066 MiB free; layers 0–19 and the vision projector
/// ```
fn gpu_lines(
    host: &LinuxSetupHost<'_>,
    selection: &GpuSelection,
    holdings: &[GpuHolding],
) -> Vec<String> {
    let used = selection.used.len();
    let mut lines = vec![if used > 1 {
        format!(
            "GPUs: {used} of {} used for one copy of the model, split by layers",
            selection.listed
        )
    } else {
        format!("GPUs: {used} of {} used for the model", selection.listed)
    }];
    let free = host.gpus.free_memory().unwrap_or_default();
    let mut rows: Vec<(Option<u32>, String)> = Vec::new();
    let describe = |label: String, name: &str, total: Option<u64>, uuid: &str, role: String| {
        let free = free
            .iter()
            .find(|row| row.uuid == uuid)
            .and_then(|row| row.free_mib)
            .map_or_else(
                || "free memory unknown".to_owned(),
                |mib| format!("{} MiB free", grouped(mib)),
            );
        let total = total.map_or_else(
            || "memory unknown".to_owned(),
            |mib| format!("{} MiB", grouped(mib)),
        );
        format!("  {label}: {name}, {total}, {free}{role}")
    };
    for (cuda, gpu) in selection.used.iter().enumerate() {
        let holding = holdings.get(cuda).cloned();
        rows.push((
            gpu.details.as_ref().and_then(|details| details.index),
            describe(
                gpu.label(),
                &gpu.device.name,
                gpu.device.memory_total_mib,
                &gpu.device.uuid,
                holding.map_or_else(String::new, |holding| format!("; {}", holding.text())),
            ),
        ));
    }
    for gpu in &selection.excluded {
        rows.push((
            gpu.details.as_ref().and_then(|details| details.index),
            describe(
                gpu.label(),
                &gpu.device.name,
                gpu.device.memory_total_mib,
                &gpu.device.uuid,
                format!("; not used, {}", gpu.reason_for(host.choice)),
            ),
        ));
    }
    // The driver's order.
    rows.sort_by_key(|(index, _)| index.unwrap_or(u32::MAX));
    lines.extend(rows.into_iter().map(|(_, row)| row));
    lines
}

/// The notice when the plan chooses no tier and setup installs `tier`
/// without a capacity prediction. Only memory that is busy now is worth
/// waiting for.
fn no_tier_notice(no_tier: &NoTier, tier: &str) -> String {
    match no_tier {
        NoTier::Busy {
            tier: needing,
            requirement,
        } => format!(
            "The GPU cannot hold the model now: {needing} {requirement}. Setup continues, and \
             the model can load once that memory is free."
        ),
        NoTier::BusyShare {
            tier: needing,
            gpu,
            need_mib,
            ..
        } => format!(
            "{gpu} cannot hold its share of the model now: {needing} needs {} MiB of free \
             memory on it for a {}-token context. Setup continues, and the model can load \
             once that memory is free.",
            grouped(*need_mib),
            grouped(MINIMUM_CONTEXT)
        ),
        NoTier::Unfit {
            tier: needing,
            requirement,
        } => format!(
            "The GPUs cannot hold the model: {needing} {requirement}. Setup installs {tier} \
             without a capacity prediction."
        ),
        NoTier::Unpinned => format!(
            "No quantization tier of this model has download pins for llama.cpp, so setup \
             installs {tier} without a capacity prediction."
        ),
    }
}

/// The selected GPU's free memory, with Quip's own worker counted as free.
fn gpu_free_bytes(host: &LinuxSetupHost<'_>, uuid: &str) -> Option<u64> {
    let free_mib = host
        .gpus
        .free_memory()
        .ok()?
        .into_iter()
        .find(|row| row.uuid == uuid)?
        .free_mib?;
    let quip_mib: u64 = host
        .gpus
        .compute_apps()
        .unwrap_or_default()
        .iter()
        .filter(|app| app.gpu_uuid == uuid && (host.quip_process)(app.pid))
        .filter_map(|app| app.used_mib)
        .sum();
    Some(
        free_mib
            .saturating_add(quip_mib)
            .saturating_mul(1024 * 1024),
    )
}

/// The bytes of `tier`'s weights still missing in `destination` and the free
/// space there. Verified weights need nothing.
fn linux_disk_space(
    config: &Path,
    model: &CatalogEntry,
    tier: &QuantTier,
    destination: &Path,
) -> SendResult<DiskSpace> {
    let missing = if platform_weights::verified_model_path(config, model.id, destination).is_ok() {
        0
    } else {
        quip_runtime::models::storage::check_default_download(config, model, destination)?;
        missing_model_bytes(&linux_tier_manifest(model, tier)?, destination)?
    };
    Ok(DiskSpace {
        missing,
        free: free_bytes_near(destination)?,
    })
}

/// The free space of the file system that holds `path`, or the nearest
/// directory above it that exists, since setup creates the rest.
fn free_bytes_near(path: &Path) -> io::Result<u64> {
    let existing = path
        .ancestors()
        .find(|ancestor| ancestor.is_dir())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no existing parent directory"))?;
    let stats = rustix::fs::statvfs(existing)?;
    Ok(stats.f_frsize.saturating_mul(stats.f_bavail))
}

pub(crate) async fn run(paths: RuntimePaths, args: SetupArgs) -> Result<()> {
    if !args.review_import
        && let Some(report) = user_service(paths.clone(), std::env::current_exe()?)?
            .recover_chat_import()
            .await?
    {
        crate::companion::refresh(&paths);
        return finish_chat_import(&report);
    }
    let source = args.source.resolve()?;
    let (paths, imported) = if args.import_legacy {
        let imported = {
            let source = source.clone();
            let chats = args.import_chats.clone();
            let cutover = args.cutover;
            tokio::task::spawn_blocking(move || review_import(&source, &chats, cutover))
                .await?
                .map_err(|error| -> Box<dyn std::error::Error> { error })?
        };
        let preferences = &imported.preferences;
        let paths = preferences.destination(&paths)?;
        let review = SetupReview {
            settings: &preferences.review,
            selected_chats: &args.import_chats,
            cutover: imported.cutover,
        };
        if args.review_import {
            return write_json(io::stdout().lock(), &review);
        }
        write_json(io::stderr().lock(), &review)?;
        if preferences.review.inventory.settings.is_empty()
            && preferences.review.inventory.sessions.is_empty()
            && preferences.review.inventory.models.is_empty()
        {
            return Err(
                "no settings, chats, or model directories of a previous setup were found".into(),
            );
        }
        preferences.verify_sources(&source)?;
        (paths, Some(imported))
    } else {
        (paths, None)
    };
    let token = DownloadCancellation::new();
    let signal = tokio::spawn({
        let token = token.clone();
        async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                token.cancel();
            }
        }
    });
    let choices = SetupChoices {
        model: args.model,
        allow_unqualified_gpu: args.allow_unqualified_gpu,
    };
    let result = run_setup(paths.clone(), choices, &source, imported, &token).await;
    // Listen before the download listener stops. A cancelled offer must
    // never leave another prompt competing for the same standard input.
    let mut interrupts = probe_cli::CtrlC::listening();
    signal.abort();
    let end = result?;
    crate::companion::refresh(&paths);
    if let SetupEnd::Imported(report) = &end {
        finish_chat_import(report)?;
    }
    if matches!(end, SetupEnd::Activated) && !offer_completions(&mut interrupts).await {
        println!("{}", finish_line(read_engine_intent(&paths.state)));
        return Ok(());
    }
    if args.reprobe {
        probe_cli::after_setup(
            &paths,
            probe_cli::SetupProbe {
                skip: args.skip_probe,
                reprobe: args.reprobe,
            },
            interrupts,
        )
        .await;
    }
    if let SetupEnd::Activated = end {
        println!("{}", finish_line(read_engine_intent(&paths.state)));
    }
    Ok(())
}

/// Only offer a standard profile on a terminal. A false return means
/// Ctrl-C ended the remaining interactive steps.
async fn offer_completions(interrupts: &mut probe_cli::CtrlC) -> bool {
    use crate::completions::Shell;
    use std::env::var_os;
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() || !io::stdout().is_terminal() {
        return true;
    }
    let (Some(home), Some(shell)) = (
        var_os("HOME").map(PathBuf::from),
        var_os("SHELL").and_then(|path| Shell::detect(Path::new(&path))),
    ) else {
        return true;
    };
    if !home.is_absolute()
        || (shell == Shell::Zsh && var_os("ZDOTDIR").is_some_and(|p| Path::new(&p) != home))
        || (shell == Shell::Fish
            && var_os("XDG_CONFIG_HOME").is_some_and(|p| Path::new(&p) != home.join(".config")))
    {
        return true;
    }
    let path = crate::terminal_safe(&shell.profile(&home).display().to_string());
    let question = format!("Enable tab completion for `quip model download` in {path}?");
    let response = probe_cli::ask_unless_interrupted(
        |question| probe_cli::confirm_background(question, true),
        &question,
        interrupts,
    )
    .await;
    match response {
        Ok(None) => {
            eprintln!();
            return false;
        }
        Ok(Some(false)) => return true,
        Ok(Some(true)) => match shell.install(&home) {
            Ok(true) if shell == Shell::Bash => eprintln!(
                "Tab completion installed. Run `source ~/.bashrc` to load it. Bash login shells must source ~/.bashrc from their login profile."
            ),
            Ok(true) => eprintln!("Tab completion will be available in new shells."),
            Ok(false) => eprintln!("Tab completion is already installed."),
            Err(error) => eprintln!(
                "Could not install tab completion. {error}. Print the script with `quip completions {}`.",
                shell.name()
            ),
        },
        Err(error) => eprintln!("Skipping tab completion. {error}"),
    }
    true
}

/// How setup ended once the new daemon runs.
enum SetupEnd {
    Activated,
    /// The reviewed chats were imported, as the report says.
    Imported(ChatImportReport),
}

fn review_import(
    source: &LegacySource,
    selected_chats: &[ChatImportArgument],
    cutover: bool,
) -> std::result::Result<ReviewedImport, Box<dyn std::error::Error + Send + Sync>> {
    let inventory = source.inventory(InventoryLimits::default())?;
    let chats = if selected_chats.is_empty() {
        None
    } else {
        let selections = selected_chats
            .iter()
            .map(ChatImportSelection::from)
            .collect();
        Some(source.review_chat_imports(&inventory, selections)?)
    };
    let preferences = source.review_preferences(inventory)?;
    Ok(ReviewedImport {
        preferences,
        chats,
        cutover,
    })
}

fn write_json(mut output: impl Write, report: &impl Serialize) -> Result<()> {
    serde_json::to_writer_pretty(&mut output, report)?;
    writeln!(output)?;
    output.flush()?;
    Ok(())
}

fn finish_chat_import(report: &ChatImportReport) -> Result<()> {
    write_json(io::stdout().lock(), report)?;
    if report.failure.is_some() {
        return Err("Quip restarted after chat import stopped. Review the failure and rerun setup with the chats you still want to import.".into());
    }
    eprintln!("Run `quip resume` to open an imported chat.");
    Ok(())
}

pub(crate) fn user_service(paths: RuntimePaths, executable: PathBuf) -> Result<ServiceManager> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("HOME is required for the Quip user service")?;
    Ok(ServiceManager::new(
        ServiceSpec::for_current_user(paths, executable, home)?,
        Arc::new(SystemCommandRunner),
    )?)
}

/// The setup flags that shape what it installs and does after activation.
struct SetupChoices {
    model: Option<String>,
    allow_unqualified_gpu: bool,
}

async fn run_setup(
    paths: RuntimePaths,
    choices: SetupChoices,
    source: &LegacySource,
    import: Option<ReviewedImport>,
    token: &DownloadCancellation,
) -> Result<SetupEnd> {
    let executable = std::env::current_exe()?;
    let service = user_service(paths.clone(), executable.clone())?;
    let imported = import.as_ref().map(|import| &import.preferences);
    // Recover and bind the owned runtime before creating any backend files.
    // Creating a config leaf first would prevent binding a nested state path.
    service.recover_setup().await?;
    let store = SettingsStore::open(&paths.config)?;
    let _setup = busy_lock(store.lock_setup())?;
    let snapshot = match store.load() {
        Ok(snapshot) => Some(snapshot),
        Err(SettingsError::Missing) => None,
        Err(error) => return Err(error.into()),
    };
    let mut settings = snapshot
        .as_ref()
        .map(|current| current.settings.clone())
        .unwrap_or_default();
    if let Some(imported) = imported {
        imported.apply_global(&mut settings)?;
    } else if settings.execution.managed_model().is_none()
        && (source.config.join("settings.toml").is_file()
            || source.runtime.join(AGENT_DIR).is_dir())
    {
        eprintln!(
            "Found data from your previous setup. Run `quip setup --import-legacy --review-import` to review its settings and chats."
        );
    }
    let model = selected_model(
        &settings,
        choices
            .model
            .as_deref()
            .or_else(|| imported.and_then(LegacyPreferences::model)),
    )?;
    validate_instances(&settings.execution, imported)?;
    let _model = busy_lock(store.lock_model_download(model.id))?;
    let existing = tokio::select! {
        biased;
        () = token.cancelled() => return Err(DownloadError::Cancelled.into()),
        status = service.status() => status?,
    };
    let environment = prepare_environment(
        &paths.state.join(ENVIRONMENT_DIRECTORY),
        token,
        #[cfg(target_os = "linux")]
        provision::Build::for_setup(model, &settings.model_storage, &paths.config, &paths.state),
    )
    .await?;
    #[cfg(target_os = "linux")]
    environment.check_host_libraries().await?;
    let protected_model = if existing.daemon.is_some() {
        settings
            .execution
            .managed_model()
            .map(|active| settings.model_storage.destination(&paths.config, active))
            .transpose()?
    } else {
        None
    };
    if let Some(legacy) = prepare_model(
        &settings,
        &paths.config,
        model,
        protected_model.as_deref(),
        source,
        imported,
        token,
    )
    .await?
    {
        settings
            .model_storage
            .locations
            .insert(model.id.into(), legacy);
    }
    if settings.lightpanda {
        let browser = match settings.lightpanda_executable.take() {
            Some(browser) => browser,
            None => lightpanda::prepare(&paths.state, token).await?,
        };
        lightpanda::smoke(&browser, token).await?;
        settings.lightpanda_executable = Some(browser);
    }
    settings.execution = configure_engine(
        settings.execution,
        &environment,
        model.id,
        imported,
        choices.allow_unqualified_gpu,
    );
    if let Some(notice) = capacity_notice(&settings.execution) {
        eprintln!("Notice: {notice}");
    }
    #[cfg(target_os = "linux")]
    quip_runtime::engine::ManagedLlamaPlan::preflight(&settings, &paths, executable)?;
    #[cfg(not(target_os = "linux"))]
    settings.managed_omlx_plan(&paths.config, executable)?;
    check_cancelled(token)?;
    eprintln!("Checking for ripgrep and jq");
    if quip_runtime::utilities::provision(&paths.state, token)
        .await
        .is_err()
    {
        check_cancelled(token)?;
        eprintln!("{}", crate::utility_cli::UNAVAILABLE);
    }
    check_cancelled(token)?;
    if let Some(imported) = imported {
        imported.verify_sources(source)?;
    }
    settings.providers = external_models(
        settings.providers,
        crate::provider_cli::session_state(&paths),
        token,
    )
    .await?;

    eprintln!("Starting the Quip user service");
    let expected = snapshot.as_ref().map(|snapshot| &snapshot.stamp);
    let (activated, linger) = if import.as_ref().is_some_and(|import| import.cutover) {
        let activated = service
            .activate_setup_cutover(expected, settings, &source.runtime)
            .await?;
        eprintln!(
            "Quip now manages the legacy oMLX port. To restore your previous setup, run `quip migration rollback`."
        );
        (activated, None)
    } else {
        service
            .activate_setup_with_linger(expected, settings)
            .await?
    };
    if let Some(notice) = linger.and_then(Linger::notice) {
        eprintln!("Notice: {notice}");
    }
    if let Some(chats) = import.and_then(|import| import.chats) {
        check_cancelled(token)?;
        eprintln!("Importing the reviewed chats");
        let report = service.import_reviewed_chats(&activated, chats).await?;
        return Ok(SetupEnd::Imported(report));
    }
    Ok(SetupEnd::Activated)
}

/// Setup's last line, which says whether chats can use the model. Setup
/// does not start an engine that `quip engine stop` stopped, as on a shared
/// GPU host that released the GPU, so the daemon it activated leaves that
/// engine stopped.
fn finish_line(intent: std::result::Result<EngineIntent, RuntimeError>) -> String {
    match intent {
        Ok(EngineIntent::Inhibited) => "Quip is installed. The inference engine is stopped \
                                        (quip engine stop). Run `quip engine start` to use it."
            .into(),
        Ok(EngineIntent::Enabled | EngineIntent::Unrecorded) => {
            "Quip is ready. Run `quip` to start a chat.".into()
        }
        Err(error) => format!(
            "Quip is installed, but the inference engine's recorded state is unreadable: \
             {error}. Run `quip doctor`."
        ),
    }
}

/// The external models step (EP §8.3), on its own thread: a question
/// waits for a line on standard input, which Ctrl+C can't interrupt, so a
/// cancelled setup returns without waiting for the answer.
async fn external_models(
    saved: quip_runtime::settings::ProvidersSettings,
    session_state: PathBuf,
    token: &DownloadCancellation,
) -> Result<quip_runtime::settings::ProvidersSettings> {
    use std::io::IsTerminal;
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let env = quip_runtime::providers::EnvView::from_vars(std::env::vars_os());
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        let found = providers::survey(&env, &cwd, &saved, &session_state);
        let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
        let mut input = io::stdin().lock();
        let result = providers::step(
            &found,
            &saved,
            interactive.then_some(&mut input as &mut dyn io::BufRead),
            &mut io::stderr().lock(),
        );
        let _ = sender.send(result);
    });
    tokio::select! {
        result = receiver => Ok(result.map_err(|_| "the external models step stopped")??),
        () = token.cancelled() => Err(DownloadError::Cancelled.into()),
    }
}

/// Setup keeps saved capacities. It explains how to replace the earlier
/// defaults that earlier setup releases saved: the 8,192-token context, which
/// cannot hold Quip's prompt and tools, and the 1,024-token output pin.
fn capacity_notice(execution: &ExecutionSettings) -> Option<String> {
    match execution {
        ExecutionSettings::ManagedLlamaCpp(managed) => managed.previous_defaults_notice(),
        _ => None,
    }
}

fn selected_model(settings: &Settings, requested: Option<&str>) -> Result<&'static CatalogEntry> {
    let id = requested
        .or_else(|| settings.execution.managed_model())
        .unwrap_or(DEFAULT_MODEL_ID);
    catalog_entry(id).ok_or_else(|| "unknown managed model".into())
}

fn validate_instances(
    execution: &ExecutionSettings,
    imported: Option<&LegacyPreferences>,
) -> Result<()> {
    let instances = imported
        .and_then(LegacyPreferences::instances)
        .or(match execution {
            ExecutionSettings::ManagedOmlx(active) => active.instances,
            _ => None,
        });
    if let Some(instances) = instances {
        if cfg!(target_os = "linux") {
            if instances.get() > 1 {
                return Err("Linux chooses model copies automatically. Remove the saved oMLX instance count before importing".into());
            }
        } else {
            let reserve = match execution {
                ExecutionSettings::ManagedOmlx(mac) => mac.os_reserve_percent,
                _ => quip_runtime::ManagedOmlxSettings::DEFAULT_OS_RESERVE_PERCENT,
            };
            if instances.get()
                > quip_runtime::engine::omlx::maximum_instances_with_reserve(reserve)?
            {
                return Err(
                    "the saved oMLX instance count exceeds this Mac's memory budget".into(),
                );
            }
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn configure_engine(
    execution: ExecutionSettings,
    environment: &PlatformEnvironment,
    model: &str,
    imported: Option<&LegacyPreferences>,
    _allow_unqualified_gpu: bool,
) -> ExecutionSettings {
    use quip_runtime::settings::ManagedOmlxSettings;
    let mut managed = ManagedOmlxSettings::new(environment.python().into());
    match execution {
        ExecutionSettings::ManagedOmlx(previous) => managed = previous,
        ExecutionSettings::ExternalQwen(previous) => {
            managed.max_active_runs = previous.max_active_runs;
            managed.replay_thinking = previous.replay_thinking;
        }
        ExecutionSettings::ManagedLlamaCpp(previous) => {
            managed.max_active_runs = previous.max_active_runs;
            managed.replay_thinking = previous.replay_thinking;
            managed.idle_timeout_seconds = previous.idle_timeout_seconds;
        }
        ExecutionSettings::JournalOnly => {}
    }
    managed.python = environment.python().into();
    managed.model = model.into();
    if let Some(imported) = imported {
        imported.apply_engine(&mut managed);
    }
    ExecutionSettings::ManagedOmlx(managed)
}

#[cfg(target_os = "linux")]
fn configure_engine(
    execution: ExecutionSettings,
    _: &PlatformEnvironment,
    model: &str,
    imported: Option<&LegacyPreferences>,
    allow_unqualified_gpu: bool,
) -> ExecutionSettings {
    linux_settings(
        execution,
        model,
        imported.and_then(LegacyPreferences::idle_timeout_seconds),
        allow_unqualified_gpu,
    )
}

/// The managed llama.cpp profile setup saves. `--allow-unqualified-gpu`
/// sets the saved choice; without the flag setup keeps what was saved.
#[cfg(any(target_os = "linux", test))]
fn linux_settings(
    execution: ExecutionSettings,
    model: &str,
    imported_timeout: Option<u32>,
    allow_unqualified_gpu: bool,
) -> ExecutionSettings {
    let mut managed = quip_runtime::settings::ManagedLlamaSettings::default();
    match execution {
        ExecutionSettings::ManagedLlamaCpp(previous) => managed = previous,
        ExecutionSettings::ManagedOmlx(previous) => {
            managed.max_active_runs = previous.max_active_runs;
            managed.replay_thinking = previous.replay_thinking;
            managed.idle_timeout_seconds = previous.idle_timeout_seconds;
        }
        ExecutionSettings::ExternalQwen(previous) => {
            managed.max_active_runs = previous.max_active_runs;
            managed.replay_thinking = previous.replay_thinking;
        }
        ExecutionSettings::JournalOnly => {}
    }
    managed.model = model.into();
    if let Some(seconds) = imported_timeout {
        managed.idle_timeout_seconds = seconds;
    }
    managed.allow_unqualified_gpu |= allow_unqualified_gpu;
    ExecutionSettings::ManagedLlamaCpp(managed)
}

async fn prepare_environment(
    root: &Path,
    token: &DownloadCancellation,
    #[cfg(target_os = "linux")] build: provision::Build,
) -> Result<PlatformEnvironment> {
    let mut display = None;
    let progress = |event| match event {
        ProvisionProgress::Download(sample) => {
            display
                .get_or_insert_with(|| ProgressDisplay::new("Download", sample.total_bytes))
                .update(sample);
        }
        ProvisionProgress::Step(step) => {
            if let Some(display) = display.take() {
                display.finish(true);
            }
            eprintln!("{step}");
        }
    };
    #[cfg(target_os = "linux")]
    let result = build.provision(root, token, progress).await;
    #[cfg(not(target_os = "linux"))]
    let result = provision::provision(root, token, progress).await;
    if let Some(display) = display {
        display.finish(result.is_ok());
    }
    match result {
        Err(ProvisionError::Cancelled) => Err(DownloadError::Cancelled.into()),
        result => Ok(result?),
    }
}

async fn prepare_model(
    settings: &Settings,
    config: &Path,
    model: &CatalogEntry,
    protected_model: Option<&Path>,
    source: &LegacySource,
    imported: Option<&LegacyPreferences>,
    token: &DownloadCancellation,
) -> Result<Option<PathBuf>> {
    let destination = settings.model_storage.destination(config, model.id)?;
    check_model_destination(settings, config, model.id, &destination)?;
    let manifest = platform_manifest(model)?;
    if let Ok(ready) = platform_weights::verified_model_path(config, model.id, &destination) {
        // Verified GGUF files must still reproduce the GPU-resident bytes the
        // capacity plan uses under this release's llama.cpp placement.
        #[cfg(target_os = "linux")]
        platform_weights::check_verified_layout(config, model.id, &destination)?;
        // A location saved by an earlier setup can be in the earlier install.
        eprintln!(
            "Using verified model files in {}",
            source.shown_path(&ready)
        );
        return Ok(None);
    }

    let explicit_location = settings.model_storage.directory.is_some()
        || settings.model_storage.locations.contains_key(model.id);
    if !cfg!(target_os = "linux") && !explicit_location && !destination.try_exists()? {
        let candidates = match imported {
            Some(preferences) => preferences.review.inventory.models.clone(),
            None => source.model_candidates()?,
        };
        if let Some(legacy) = candidates.into_iter().find(|entry| entry.id == model.id) {
            check_model_destination(settings, config, model.id, &legacy.canonical_directory)?;
            let shown = legacy.shown_directory();
            match verify_model(
                config,
                model,
                (&legacy.canonical_directory, &shown),
                manifest.total_bytes(),
                token,
            )
            .await
            {
                Ok(directory) => {
                    eprintln!("Using verified model files from your previous setup in {shown}");
                    return Ok(Some(directory));
                }
                Err(error) if token.is_cancelled() => return Err(error),
                Err(error) => {
                    eprintln!("Could not verify the model of your previous setup: {error}")
                }
            }
        }
    }

    quip_runtime::models::storage::check_default_download(config, model, &destination)?;
    let missing = missing_model_bytes(&manifest, &destination)?;
    if missing > 0 {
        if let Some(imported) = imported {
            imported.protect_source_model(&destination)?;
        }
        if let Some(protected) = protected_model
            && fs::canonicalize(protected)
                .ok()
                .zip(fs::canonicalize(&destination).ok())
                .is_some_and(|(protected, selected)| protected == selected)
        {
            return Err("the running model directory is incomplete; choose a separate `quip model download --destination` before setup".into());
        }
        let destination = asset_download::prepare_destination(&destination)?;
        let free = rustix::fs::statvfs(&destination)?;
        let available = free.f_frsize.saturating_mul(free.f_bavail);
        if available < missing {
            return Err(format!(
                "{} needs {missing} more bytes, with {available} free in {}",
                model_name(model),
                destination.display()
            )
            .into());
        }
        let fetch = ModelFetch::for_settings(settings, model, &manifest, &destination);
        asset_download::run_model_fetch(fetch, token).await?;
    }
    let shown = destination.display().to_string();
    verify_model(
        config,
        model,
        (&destination, &shown),
        manifest.total_bytes(),
        token,
    )
    .await?;
    Ok(None)
}

fn missing_model_bytes(manifest: &ArtifactManifest, destination: &Path) -> io::Result<u64> {
    manifest
        .artifacts()
        .iter()
        .try_fold(0_u64, |bytes, artifact| {
            match fs::symlink_metadata(destination.join(artifact.path())) {
                Ok(metadata) if metadata.is_file() && metadata.len() == artifact.size() => {
                    Ok(bytes)
                }
                Ok(_) => Ok(bytes + artifact.size()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    Ok(bytes + artifact.size())
                }
                Err(error) => Err(error),
            }
        })
}

fn check_cancelled(token: &DownloadCancellation) -> Result<()> {
    if token.is_cancelled() {
        Err(DownloadError::Cancelled.into())
    } else {
        Ok(())
    }
}

fn busy_lock<T>(result: std::result::Result<T, SettingsError>) -> Result<T> {
    match result {
        Ok(value) => Ok(value),
        Err(SettingsError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
            Err(DownloadError::Busy.into())
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod linux_tests {
    use super::*;
    use quip_runtime::settings::{ExternalQwenSettings, ManagedLlamaSettings};

    #[test]
    fn linux_setup_preserves_the_saved_model_capacity_and_imports_only_the_timeout() {
        let settings = Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings {
                model: "qwen4-standard".into(),
                context_tokens: Some(16_384),
                output_tokens: Some(2_048),
                max_active_runs: 3,
                replay_thinking: false,
                ..ManagedLlamaSettings::default()
            }),
            ..Settings::default()
        };
        assert_eq!(
            selected_model(&settings, None).unwrap().id,
            "qwen4-standard"
        );
        assert_eq!(
            selected_model(&settings, Some(DEFAULT_MODEL_ID))
                .unwrap()
                .id,
            DEFAULT_MODEL_ID
        );
        let ExecutionSettings::ManagedLlamaCpp(managed) =
            linux_settings(settings.execution, "qwen4-standard", Some(180), false)
        else {
            panic!("expected managed Linux")
        };
        assert_eq!(managed.model, "qwen4-standard");
        assert_eq!(
            (managed.context_tokens, managed.output_tokens),
            (Some(16_384), Some(2_048))
        );
        assert_eq!(
            (managed.max_active_runs, managed.replay_thinking),
            (3, false)
        );
        assert_eq!(managed.idle_timeout_seconds, 180);
    }

    #[test]
    fn linux_setup_carries_shared_external_preferences_into_the_candidate_profile() {
        let execution = ExecutionSettings::ExternalQwen(ExternalQwenSettings {
            max_active_runs: 2,
            replay_thinking: false,
            ..Default::default()
        });
        let settings = Settings {
            execution: linux_settings(execution, DEFAULT_MODEL_ID, None, false),
            ..Settings::default()
        };
        let ExecutionSettings::ManagedLlamaCpp(managed) = &settings.execution else {
            panic!("expected managed Linux")
        };
        assert_eq!(managed.model, DEFAULT_MODEL_ID);
        assert_eq!(
            (managed.context_tokens, managed.output_tokens),
            (None, None)
        );
        assert_eq!(managed.configured_context_tokens(), 32_768);
        // The output limit follows the launched context.
        assert_eq!(managed.output_tokens_for(32_768), 4_096);
        assert_eq!(managed.max_active_runs, 2);
        assert!(!managed.replay_thinking);
        assert!(settings.validate().is_ok());
        assert_eq!(capacity_notice(&settings.execution), None);
    }

    #[test]
    fn linux_setup_keeps_saved_previous_defaults_and_explains_the_change() {
        // Earlier setup releases saved the old default explicitly. The saved
        // value cannot show whether the user chose it, so setup keeps it.
        let previous = Settings::from_toml(
            "schema_version = 1\nrevision = 3\n\n[execution]\nmode = \"managed_llama_cpp\"\n\
             model = \"qwen4-abliterated\"\nidle_timeout_seconds = 900\ncontext_tokens = 8192\n\
             output_tokens = 1024\nmax_active_runs = 64\nreplay_thinking = true\n",
        )
        .unwrap();
        let execution = linux_settings(previous.execution, DEFAULT_MODEL_ID, None, false);
        let ExecutionSettings::ManagedLlamaCpp(managed) = &execution else {
            panic!("expected managed Linux")
        };
        assert_eq!(
            (managed.context_tokens, managed.output_tokens),
            (Some(8_192), Some(1_024))
        );
        assert_eq!(
            capacity_notice(&execution).unwrap(),
            "The saved RTX 4090 profile uses 8,192 context tokens, the previous default. Quip's \
             system prompt and tools need about 7,300 tokens with the browser tools, so agent \
             turns cannot fit; without the pin the context is 32,768 tokens or a capacity \
             measurement. It also \
             pins output at 1,024 tokens, the previous default. Every reply, reasoning \
             included, stops there; without the pin a request can use an eighth of the chat's \
             context ceiling, up to 32,768 tokens. Setup keeps saved values because it cannot \
             tell whether you chose them. To use the current defaults, run `quip settings \
             edit`, delete the `context_tokens = 8192` and `output_tokens = 1024` lines under \
             [execution], and run `quip setup --linux-candidate` again."
        );
        // Either earlier default alone is explained alone.
        for (managed, line) in [
            (
                ManagedLlamaSettings {
                    context_tokens: Some(8_192),
                    ..ManagedLlamaSettings::default()
                },
                "`context_tokens = 8192` line",
            ),
            (
                ManagedLlamaSettings {
                    output_tokens: Some(1_024),
                    ..ManagedLlamaSettings::default()
                },
                "`output_tokens = 1024` line",
            ),
        ] {
            let notice =
                capacity_notice(&ExecutionSettings::ManagedLlamaCpp(managed.clone())).unwrap();
            assert!(
                notice.starts_with("The saved RTX 4090 profile")
                    && notice.contains("whether you chose this one. To use the current default,")
                    && notice.contains(line),
                "{notice}"
            );
            assert_eq!(notice.matches("previous default").count(), 1, "{notice}");
        }

        // A file without a context value never chose one and uses the current default.
        let unchosen = Settings::from_toml(
            "schema_version = 1\nrevision = 3\n\n[execution]\nmode = \"managed_llama_cpp\"\n",
        )
        .unwrap();
        let execution = linux_settings(unchosen.execution, DEFAULT_MODEL_ID, None, false);
        let ExecutionSettings::ManagedLlamaCpp(managed) = &execution else {
            panic!("expected managed Linux")
        };
        assert_eq!(managed.context_tokens, None);
        assert_eq!(managed.configured_context_tokens(), 32_768);
        assert_eq!(capacity_notice(&execution), None);

        for chosen in [4_096, 16_384, 65_536] {
            let execution = linux_settings(
                ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings {
                    context_tokens: Some(chosen),
                    output_tokens: Some(2_048),
                    ..ManagedLlamaSettings::default()
                }),
                DEFAULT_MODEL_ID,
                None,
                false,
            );
            let ExecutionSettings::ManagedLlamaCpp(managed) = &execution else {
                panic!("expected managed Linux")
            };
            assert_eq!(managed.context_tokens, Some(chosen));
            assert_eq!(capacity_notice(&execution), None);
        }
    }
}

#[cfg(test)]
mod preflight_tests {
    use super::*;
    use quip_runtime::capacity::host::{
        LinuxFacts, PlatformFacts,
        gpu::{GpuComputeApp, GpuDetails, GpuDevice, GpuFreeMemory, GpuUsage},
    };
    use quip_runtime::settings::ManagedLlamaSettings;

    struct Gpus {
        devices: Vec<GpuDevice>,
        free_mib: u64,
        apps: Vec<GpuComputeApp>,
        details: Vec<GpuDetails>,
        /// GPUs whose free memory is not `free_mib`.
        free: Vec<(&'static str, u64)>,
    }

    impl GpuInventory for Gpus {
        fn devices(&self) -> io::Result<Vec<GpuDevice>> {
            Ok(self.devices.clone())
        }
        fn details(&self) -> io::Result<Vec<GpuDetails>> {
            Ok(self.details.clone())
        }
        fn free_memory(&self) -> io::Result<Vec<GpuFreeMemory>> {
            Ok(self
                .devices
                .iter()
                .map(|device| GpuFreeMemory {
                    uuid: device.uuid.clone(),
                    free_mib: Some(
                        self.free
                            .iter()
                            .find(|(uuid, _)| *uuid == device.uuid)
                            .map_or(self.free_mib, |(_, mib)| *mib),
                    ),
                })
                .collect())
        }
        fn usage(&self) -> io::Result<Vec<GpuUsage>> {
            Ok(Vec::new())
        }
        fn compute_apps(&self) -> io::Result<Vec<GpuComputeApp>> {
            Ok(self.apps.clone())
        }
    }

    const UUID: &str = "GPU-00000001-2345-6789-abcd-ef0123456789";

    fn gpus(name: &str, compute: &str, memory_mib: u64, driver: &str, free_mib: u64) -> Gpus {
        Gpus {
            devices: vec![GpuDevice {
                uuid: UUID.into(),
                name: name.into(),
                compute_capability: Some(compute.into()),
                memory_total_mib: Some(memory_mib),
                driver: Some(driver.into()),
            }],
            free_mib,
            apps: Vec::new(),
            details: Vec::new(),
            free: Vec::new(),
        }
    }

    const SECOND: &str = "GPU-00000002-2345-6789-abcd-ef0123456789";
    const THIRD: &str = "GPU-00000003-2345-6789-abcd-ef0123456789";

    /// The details of the GPU `nvidia-smi` lists at `index`.
    fn indexed(uuid: &str, index: u32) -> GpuDetails {
        GpuDetails {
            uuid: uuid.into(),
            compute_mode: None,
            mig_enabled: None,
            display_active: Some(false),
            index: Some(index),
            pci_bus_id: None,
        }
    }

    /// Two RTX 4090s with 24,066 and 24,210 MiB free, and with `third` a
    /// GTX 1080 that cannot run the model.
    fn two_4090s(third: bool) -> Gpus {
        let mut gpus = rtx_4090(24_066);
        let mut second = gpus.devices[0].clone();
        second.uuid = SECOND.into();
        gpus.devices.push(second);
        gpus.details = vec![indexed(UUID, 0), indexed(SECOND, 1)];
        gpus.free = vec![(SECOND, 24_210)];
        if third {
            gpus.devices.push(GpuDevice {
                uuid: THIRD.into(),
                name: "NVIDIA GeForce GTX 1080".into(),
                compute_capability: Some("6.1".into()),
                memory_total_mib: Some(8_192),
                driver: Some("595.91.07".into()),
            });
            gpus.details.push(indexed(THIRD, 2));
            gpus.free.push((THIRD, 8_000));
        }
        gpus
    }

    /// A host that lists several GPUs says which ones the model uses and
    /// what each holds before the plan; one GPU too busy for its share is
    /// named in the notice.
    #[test]
    fn setup_names_each_gpu_of_a_split_and_a_gpu_too_busy_for_its_share() {
        let enough = DiskSpace {
            missing: 0,
            free: 1 << 40,
        };
        let (plan, _) = preflight(
            &linux(64 * 1024 * 1024),
            &two_4090s(false),
            EligibilityOptions::default(),
            enough,
            &|_| false,
        );
        let plan = plan.unwrap();
        assert_eq!(
            plan.lines[..4],
            [
                "GPUs: 2 of 2 used for one copy of the model, split by layers",
                "  GPU 0 (GPU-00000001…): NVIDIA GeForce RTX 4090, 24,564 MiB, 24,066 MiB free; \
                 layers 0–19 and the vision projector",
                "  GPU 1 (GPU-00000002…): NVIDIA GeForce RTX 4090, 24,564 MiB, 24,210 MiB free; \
                 layers 20–39 and the output layer",
                "Plan: Q3_K_M, predicted ceiling 933,888 tokens across 2 GPUs; Q4_K_M fits \
                 757,760 tokens on 2 GPUs. This plan uses Q3_K_M",
            ]
        );

        let (plan, _) = preflight(
            &linux(64 * 1024 * 1024),
            &two_4090s(true),
            EligibilityOptions::default(),
            enough,
            &|_| false,
        );
        let plan = plan.unwrap();
        assert_eq!(
            plan.lines[3],
            "  GPU 2 (GPU-00000003…): NVIDIA GeForce GTX 1080, 8,192 MiB, 8,000 MiB free; not \
             used, compute 6.1, needs 8.9"
        );

        let mut busy = two_4090s(false);
        busy.free = vec![(SECOND, 9_872)];
        let (plan, _) = preflight(
            &linux(64 * 1024 * 1024),
            &busy,
            EligibilityOptions::default(),
            enough,
            &|_| false,
        );
        let plan = plan.unwrap();
        assert!(
            plan.notices.contains(
                &"GPU 1 (GPU-00000002…) cannot hold its share of the model now: Q3_K_M needs \
                  10,393 MiB of free memory on it for a 32,768-token context. Setup continues, \
                  and the model can load once that memory is free."
                    .to_owned()
            ),
            "{:?}",
            plan.notices
        );
        // No tier is chosen, so the GPUs' lines name no layers.
        assert_eq!(
            plan.lines[1],
            "  GPU 0 (GPU-00000001…): NVIDIA GeForce RTX 4090, 24,564 MiB, 24,066 MiB free"
        );
        assert!(plan.lines[3].starts_with("Disk: "), "{:?}", plan.lines);
    }

    #[test]
    fn setup_explains_why_a_selected_gpu_is_unused() {
        let host = LinuxSetupHost {
            facts: &linux(64 * 1024 * 1024),
            gpus: &two_4090s(false),
            options: EligibilityOptions::default(),
            choice: &GpuChoice::budgets([(UUID.into(), 1), (SECOND.into(), 100)].into()),
            quip_process: &|_| false,
        };
        let eligible = Eligibility::llama(host.facts, host.gpus, host.options, host.choice);
        let selection = eligible.gpus.unwrap();
        let lines = gpu_lines(&host, &selection, &[GpuHolding::whole()]);
        assert!(lines[0].contains("1 of 2 used"));
        assert!(lines[1].contains("1% VRAM limit is too small for a split"));
        assert!(lines[2].contains("every layer, the vision projector"));
        let text_only = GpuHolding {
            projector: false,
            ..GpuHolding::whole()
        };
        let lines = gpu_lines(&host, &selection, &[text_only]);
        assert!(lines[2].contains("every layer and the output layer"));
        assert!(!lines[2].contains("projector"));
    }

    /// One listed GPU prints no GPU lines.
    #[test]
    fn setup_on_one_gpu_prints_no_gpu_lines() {
        let (plan, _) = preflight(
            &linux(64 * 1024 * 1024),
            &rtx_4090(24_066),
            EligibilityOptions::default(),
            DiskSpace {
                missing: 0,
                free: 1 << 40,
            },
            &|_| false,
        );
        let plan = plan.unwrap();
        assert!(plan.lines[0].starts_with("Plan: Q3_K_M, predicted ceiling 184,320 tokens;"));
        assert!(!plan.lines.iter().any(|line| line.starts_with("GPUs:")));
    }

    fn rtx_4090(free_mib: u64) -> Gpus {
        gpus(
            "NVIDIA GeForce RTX 4090",
            "8.9",
            24_564,
            "595.91.07",
            free_mib,
        )
    }

    fn linux(memory_total_kib: u64) -> HostFacts {
        HostFacts {
            os: "linux".into(),
            arch: "x86_64".into(),
            platform: PlatformFacts::Linux(LinuxFacts {
                memory_total_kib: Some(memory_total_kib),
                ..LinuxFacts::default()
            }),
        }
    }

    fn preflight(
        facts: &HostFacts,
        gpus: &Gpus,
        options: EligibilityOptions,
        space: DiskSpace,
        quip_process: &dyn Fn(u32) -> bool,
    ) -> (SendResult<LinuxSetupPlan>, Vec<&'static str>) {
        let model = catalog_entry(DEFAULT_MODEL_ID).unwrap();
        let asked = std::sync::Mutex::new(Vec::new());
        let result = plan_linux_setup(
            &LinuxSetupHost {
                facts,
                gpus,
                options,
                choice: &GpuChoice::All,
                quip_process,
            },
            model,
            linux_setup_tier(model),
            Path::new("/home/u/.quip/models"),
            &|tier| {
                asked.lock().unwrap().push(tier.id);
                Ok(space)
            },
        );
        (result, asked.into_inner().unwrap())
    }

    #[test]
    fn an_ineligible_host_lists_every_requirement_and_the_q3_disk_space_first() {
        let short = DiskSpace {
            missing: 30_615_031_392,
            free: 12_884_901_888,
        };
        let (result, asked) = preflight(
            &linux(32_000_000),
            &gpus("NVIDIA GeForce RTX 3080", "8.6", 10_240, "560.35.03", 9_000),
            EligibilityOptions::default(),
            short,
            &|_| false,
        );
        assert_eq!(asked, ["Q3_K_M"]);
        let message = result.unwrap_err().to_string();
        assert!(
            message.starts_with("Quip's managed inference cannot run on this machine:\n"),
            "{message}"
        );
        for line in [
            "  - NVIDIA GPU: need an RTX 4090 (compute 8.9, at least 24,000 MiB, driver \
             570.124.06 or newer",
            "  - System RAM: need at least 60 GiB",
            "  - Disk: Q3_K_M weights need 30,615,031,392 bytes in /home/u/.quip/models; \
             12,884,901,888 free",
        ] {
            assert!(message.contains(line), "{line:?} missing from:\n{message}");
        }
        assert!(message.contains("mode = \"external_qwen\""), "{message}");
        // No flag accepts a GPU that misses a requirement.
        assert!(!message.contains("--allow-unqualified-gpu"), "{message}");
    }

    #[test]
    fn an_eligible_host_prints_the_plan_and_a_disk_line_naming_q3_k_m() {
        let room = DiskSpace {
            missing: 30_615_031_392,
            free: 400_000_000_000,
        };
        let (result, _) = preflight(
            &linux(65_520_244),
            &rtx_4090(24_000),
            EligibilityOptions::default(),
            room,
            &|_| false,
        );
        let plan = result.unwrap();
        assert!(plan.notices.is_empty(), "{:?}", plan.notices);
        assert_eq!(plan.lines.len(), 2, "{:?}", plan.lines);
        assert!(
            plan.lines[0].starts_with("Plan: Q3_K_M, predicted ceiling "),
            "{}",
            plan.lines[0]
        );
        assert!(
            plan.lines[0].contains("; Q4_K_M needs 24,880 MiB of free GPU memory"),
            "{}",
            plan.lines[0]
        );
        assert_eq!(
            plan.lines[1],
            "Disk: Q3_K_M weights need 30,615,031,392 bytes in /home/u/.quip/models; \
             400,000,000,000 free"
        );

        // Verified weights need nothing more.
        let (result, _) = preflight(
            &linux(65_520_244),
            &rtx_4090(24_000),
            EligibilityOptions::default(),
            DiskSpace {
                missing: 0,
                free: 1,
            },
            &|_| false,
        );
        assert_eq!(
            result.unwrap().lines[1],
            "Disk: verified Q3_K_M weights in /home/u/.quip/models; nothing to download"
        );
    }

    #[test]
    fn only_busy_memory_is_worth_waiting_for_when_no_tier_fits() {
        assert_eq!(
            no_tier_notice(
                &NoTier::Busy {
                    tier: "Q3_K_M".into(),
                    requirement: "needs 20,081 MiB of free GPU memory for a 32,768-token context \
                                  with Q3_K_M (…); this GPU has 14,950 MiB free"
                        .into(),
                },
                "Q3_K_M"
            ),
            "The GPU cannot hold the model now: Q3_K_M needs 20,081 MiB of free GPU memory for \
             a 32,768-token context with Q3_K_M (…); this GPU has 14,950 MiB free. Setup \
             continues, and the model can load once that memory is free."
        );
        assert_eq!(
            no_tier_notice(
                &NoTier::Unfit {
                    tier: "Q3_K_M".into(),
                    requirement: "needs per-layer sizes for a split across 2 GPUs with Q3_K_M, \
                                  which this release does not have"
                        .into(),
                },
                "Q3_K_M"
            ),
            "The GPUs cannot hold the model: Q3_K_M needs per-layer sizes for a split across 2 \
             GPUs with Q3_K_M, which this release does not have. Setup installs Q3_K_M without \
             a capacity prediction."
        );
        assert_eq!(
            no_tier_notice(&NoTier::Unpinned, "Q3_K_M"),
            "No quantization tier of this model has download pins for llama.cpp, so setup \
             installs Q3_K_M without a capacity prediction."
        );
    }

    #[test]
    fn a_busy_gpu_is_a_notice_and_quip_s_own_worker_counts_as_free() {
        let room = DiskSpace {
            missing: 1,
            free: u64::MAX,
        };
        let mut busy = rtx_4090(4_000);
        let (result, _) = preflight(
            &linux(65_520_244),
            &busy,
            EligibilityOptions::default(),
            room,
            &|_| false,
        );
        let plan = result.unwrap();
        assert_eq!(plan.lines.len(), 1, "{:?}", plan.lines);
        assert!(
            plan.notices[0].starts_with("The GPU cannot hold the model now: Q3_K_M needs ")
                && plan.notices[0].contains("the model can load"),
            "{:?}",
            plan.notices
        );

        // The same memory held by Quip's own worker is free for the plan.
        busy.apps = vec![GpuComputeApp {
            gpu_uuid: UUID.into(),
            pid: 42,
            used_mib: Some(20_000),
        }];
        let (result, _) = preflight(
            &linux(65_520_244),
            &busy,
            EligibilityOptions::default(),
            room,
            &|pid| pid == 42,
        );
        let plan = result.unwrap();
        assert!(plan.notices.is_empty(), "{:?}", plan.notices);
        assert!(
            plan.lines[0].starts_with("Plan: Q3_K_M"),
            "{:?}",
            plan.lines
        );
    }

    #[test]
    fn an_unqualified_gpu_needs_the_flag_and_the_flag_is_saved() {
        let room = DiskSpace {
            missing: 1,
            free: u64::MAX,
        };
        let ada = || {
            gpus(
                "NVIDIA RTX 6000 Ada Generation",
                "8.9",
                49_140,
                "595.91.07",
                40_000,
            )
        };
        let (refused, _) = preflight(
            &linux(65_520_244),
            &ada(),
            EligibilityOptions::default(),
            room,
            &|_| false,
        );
        let message = refused.unwrap_err().to_string();
        assert!(
            message.contains("NVIDIA GPU: need an RTX 4090"),
            "{message}"
        );
        // The refusal names the flag that accepts the GPU.
        assert!(
            message.ends_with(
                "\nTo use the NVIDIA RTX 6000 Ada Generation anyway, pass \
                 --allow-unqualified-gpu; its measurements will say the GPU is unqualified."
            ),
            "{message}"
        );
        let allowed = EligibilityOptions {
            allow_unqualified_gpu: true,
        };
        let (result, _) = preflight(&linux(65_520_244), &ada(), allowed, room, &|_| false);
        let plan = result.unwrap();
        assert!(
            plan.lines[0].starts_with("Plan: Q3_K_M"),
            "{:?}",
            plan.lines
        );

        // Setup saves the flag, and a later setup without it keeps the choice.
        let ExecutionSettings::ManagedLlamaCpp(managed) =
            linux_settings(ExecutionSettings::JournalOnly, DEFAULT_MODEL_ID, None, true)
        else {
            panic!("expected managed Linux")
        };
        assert!(managed.allow_unqualified_gpu);
        let ExecutionSettings::ManagedLlamaCpp(kept) = linux_settings(
            ExecutionSettings::ManagedLlamaCpp(managed),
            DEFAULT_MODEL_ID,
            None,
            false,
        ) else {
            panic!("expected managed Linux")
        };
        assert!(kept.allow_unqualified_gpu);
        assert!(
            !ManagedLlamaSettings::default()
                .gpu_options()
                .allow_unqualified_gpu
        );
    }

    #[test]
    fn setup_flags_parse_and_conflicting_ones_are_refused() {
        use clap::Parser;
        #[derive(Parser)]
        struct Command {
            #[command(flatten)]
            setup: SetupArgs,
        }
        assert!(Command::try_parse_from(["setup", "--allow-unqualified-gpu"]).is_err());
        let parsed =
            Command::try_parse_from(["setup", "--linux-candidate", "--allow-unqualified-gpu"])
                .unwrap();
        assert!(parsed.setup.allow_unqualified_gpu);

        // The probe after activation can be skipped or forced, not both.
        let skip = Command::try_parse_from(["setup", "--skip-probe"]).unwrap();
        assert!(skip.setup.skip_probe && !skip.setup.reprobe);
        let reprobe = Command::try_parse_from(["setup", "--reprobe"]).unwrap();
        assert!(reprobe.setup.reprobe && !reprobe.setup.skip_probe);
        assert!(Command::try_parse_from(["setup", "--skip-probe", "--reprobe"]).is_err());
    }

    #[test]
    fn free_space_is_read_where_setup_will_create_the_directory() {
        let root = tempfile::tempdir().unwrap();
        let free = free_bytes_near(&root.path().join("models/not yet/created")).unwrap();
        assert!(free > 0);
    }
}

#[cfg(test)]
mod finish_tests {
    use super::*;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    /// A private state directory whose intent file holds `intent`, as `quip
    /// engine stop` or `quip engine start` leaves it.
    fn state_with(intent: Option<&[u8]>) -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state dir");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        if let Some(intent) = intent {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(state.join("inference-engine"))
                .unwrap()
                .write_all(intent)
                .unwrap();
        }
        (root, state)
    }

    #[test]
    fn setup_says_the_engine_is_stopped_instead_of_ready_when_it_is_inhibited() {
        let (_root, state) = state_with(Some(b"inhibited-v1\n"));
        let line = finish_line(read_engine_intent(&state));
        assert!(!line.contains("Quip is ready"), "{line}");
        assert_eq!(
            line,
            "Quip is installed. The inference engine is stopped (quip engine stop). Run `quip \
             engine start` to use it."
        );

        // An enabled or unrecorded intent keeps the line earlier releases
        // printed.
        for intent in [Some(&b"enabled-v1\n"[..]), None] {
            let (_root, state) = state_with(intent);
            assert_eq!(
                finish_line(read_engine_intent(&state)),
                "Quip is ready. Run `quip` to start a chat."
            );
        }

        let (_root, state) = state_with(Some(b"probing-v1\n"));
        let line = finish_line(read_engine_intent(&state));
        assert!(!line.contains("Quip is ready"), "{line}");
        assert!(line.contains("invalid managed engine intent"), "{line}");
    }
}
