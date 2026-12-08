use super::{
    ProvisionError, ProvisionProgress, archive,
    pins::{COMPAT, Pins},
    process,
};
use quip_models::download::DownloadCancellation;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};
use tokio::process::Command;

const INSPECT_ENVIRONMENT: &str = r#"
from importlib.metadata import distributions
import json
import platform
import re
import sys

print(json.dumps({
    "version": platform.python_version(),
    "architecture": platform.machine(),
    "prefix": sys.prefix,
    "base_prefix": sys.base_prefix,
    "distributions": [
        [re.sub(r"[-_.]+", "-", dist.metadata["Name"]).lower(), dist.version]
        for dist in distributions()
    ],
}))
"#;

pub(super) async fn install(
    pins: &Pins,
    assets: &Path,
    generation: &Path,
    cancellation: &DownloadCancellation,
    mut progress: impl FnMut(ProvisionProgress),
) -> Result<(), ProvisionError> {
    let work = generation.join("work");
    fs::create_dir(&work)?;
    progress(ProvisionProgress::Step(
        "Preparing the pinned Python and uv",
    ));
    archive::unpack(&assets.join(&pins.python.path), generation, cancellation).await?;
    archive::unpack(&assets.join(&pins.uv.path), &work, cancellation).await?;
    let installer = Installer {
        uv: work.join("uv-aarch64-apple-darwin/uv"),
        base_python: generation.join("python/bin/python3.13"),
        work,
        cancellation,
    };
    installer.verify_bootstrap(pins).await?;

    let build_environment = installer.work.join("build-venv");
    let build_python = build_environment.join("bin/python");
    installer.create_venv(&build_environment).await?;
    let build_wheels = pins
        .wheels
        .iter()
        .filter(|pin| pin.build_only || matches!(pin.name.as_str(), "setuptools" | "packaging"))
        .map(|pin| assets.join(&pin.path));
    installer
        .install_wheels(
            &build_python,
            build_wheels,
            "installing the pinned wheel build tools",
        )
        .await?;

    progress(ProvisionProgress::Step(
        "Building the pinned MLX source packages",
    ));
    let mut built = Vec::with_capacity(pins.sources.len());
    for (index, pin) in pins.sources.iter().enumerate() {
        let source = installer.work.join(format!("source-{index}"));
        let output = installer.work.join(format!("wheel-{index}"));
        fs::create_dir(&source)?;
        fs::create_dir(&output)?;
        archive::unpack(&assets.join(&pin.path), &source, cancellation).await?;
        let source = archive::single_source(&source)?;
        let mut command = installer.uv();
        command
            .args([
                "build",
                "--wheel",
                "--no-build-logs",
                "--no-index",
                "--no-build-isolation",
                "--python",
            ])
            .arg(&build_python)
            .arg("--out-dir")
            .arg(&output)
            .arg(source)
            .env("SOURCE_DATE_EPOCH", "315532800");
        if pin.name == "mlx-lm" {
            // GitHub commit archives omit .git. Record the version produced by
            // this exact commit in the baseline environment.
            command.env("SETUPTOOLS_SCM_PRETEND_VERSION_FOR_MLX_LM", &pin.version);
        }
        installer
            .run(command, "building a pinned MLX wheel")
            .await?;
        built.push(built_wheel(&output)?);
    }

    progress(ProvisionProgress::Step(
        "Installing and checking the pinned oMLX environment",
    ));
    let venv = generation.join("venv");
    let python = venv.join("bin/python");
    installer.create_venv(&venv).await?;
    let wheels = pins
        .wheels
        .iter()
        .filter(|pin| !pin.build_only)
        .map(|pin| assets.join(&pin.path));
    installer
        .install_wheels(
            &python,
            wheels.chain(built),
            "installing verified oMLX wheels",
        )
        .await?;
    installer
        .verify_environment(pins, generation, &python)
        .await?;
    fs::remove_dir_all(installer.work)?;
    Ok(())
}

struct Installer<'a> {
    uv: PathBuf,
    base_python: PathBuf,
    work: PathBuf,
    cancellation: &'a DownloadCancellation,
}

impl Installer<'_> {
    fn command(&self, executable: &Path) -> Command {
        let mut command = Command::new(executable);
        command
            .current_dir(&self.work)
            .env_clear()
            .env("HOME", &self.work)
            .env("PATH", "/usr/bin:/bin")
            .env("TMPDIR", &self.work)
            .env("UV_CACHE_DIR", self.work.join("uv-cache"))
            .env("UV_NO_PROGRESS", "1")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("HF_HUB_OFFLINE", "1")
            .env("TOKENIZERS_PARALLELISM", "false");
        command
    }

    fn uv(&self) -> Command {
        let mut command = self.command(&self.uv);
        command.args(["--offline", "--no-config", "--no-python-downloads"]);
        command
    }

    async fn run(&self, command: Command, step: &'static str) -> Result<Vec<u8>, ProvisionError> {
        process::run(command, step, self.cancellation).await
    }

    async fn verify_bootstrap(&self, pins: &Pins) -> Result<(), ProvisionError> {
        let mut uv = self.uv();
        uv.arg("--version");
        let version = self.run(uv, "checking the pinned uv binary").await?;
        if String::from_utf8_lossy(&version).split_whitespace().nth(1) != Some(&pins.uv.version) {
            return Err(ProvisionError::Invalid(
                "provisioned uv version differs from its pin",
            ));
        }
        let mut python = self.command(&self.base_python);
        python.args(["-I", "-B", "--version"]);
        let version = self.run(python, "checking the pinned CPython").await?;
        if String::from_utf8_lossy(&version).trim() != format!("Python {}", pins.python.version) {
            return Err(ProvisionError::Invalid(
                "provisioned CPython version differs from its pin",
            ));
        }
        Ok(())
    }

    async fn create_venv(&self, directory: &Path) -> Result<(), ProvisionError> {
        let mut command = self.uv();
        command
            .args(["venv", "--python"])
            .arg(&self.base_python)
            .arg(directory);
        self.run(command, "creating an oMLX virtual environment")
            .await?;
        Ok(())
    }

    async fn install_wheels(
        &self,
        python: &Path,
        wheels: impl IntoIterator<Item = PathBuf>,
        step: &'static str,
    ) -> Result<(), ProvisionError> {
        let mut command = self.uv();
        command
            .args([
                "pip",
                "install",
                "--no-index",
                "--no-deps",
                "--no-build",
                "--link-mode",
                "copy",
                "--python",
            ])
            .arg(python)
            .args(wheels);
        self.run(command, step).await?;
        Ok(())
    }

    async fn verify_environment(
        &self,
        pins: &Pins,
        generation: &Path,
        python: &Path,
    ) -> Result<(), ProvisionError> {
        let mut inspect = self.command(python);
        inspect.args(["-I", "-B", "-c", INSPECT_ENVIRONMENT]);
        let output = self
            .run(inspect, "checking the oMLX distribution inventory")
            .await?;
        verify_inventory(&output, pins, generation)?;
        let mut check = self.uv();
        check.args(["pip", "check", "--python"]).arg(python);
        self.run(check, "checking oMLX dependency consistency")
            .await?;
        let mut help = self.command(python);
        help.args(["-I", "-B", "-c", COMPAT, "--help"]);
        self.run(help, "importing the patched oMLX command").await?;
        Ok(())
    }
}

fn built_wheel(directory: &Path) -> Result<PathBuf, ProvisionError> {
    let wheels = fs::read_dir(directory)?.collect::<Result<Vec<_>, _>>()?;
    let mut wheels = wheels
        .into_iter()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "whl"));
    let wheel = wheels.next().ok_or(ProvisionError::Invalid(
        "the MLX source build did not produce a wheel",
    ))?;
    if wheels.next().is_some() || !wheel.file_type()?.is_file() {
        return Err(ProvisionError::Invalid(
            "the MLX source build produced an unexpected wheel layout",
        ));
    }
    Ok(wheel.path())
}

#[derive(Deserialize)]
struct Inventory {
    version: String,
    architecture: String,
    prefix: PathBuf,
    base_prefix: PathBuf,
    distributions: Vec<(String, String)>,
}

fn verify_inventory(bytes: &[u8], pins: &Pins, generation: &Path) -> Result<(), ProvisionError> {
    let inventory: Inventory = serde_json::from_slice(bytes).map_err(|_| {
        ProvisionError::Invalid("could not inspect the provisioned oMLX environment")
    })?;
    if inventory.version != pins.python.version
        || inventory.architecture != "arm64"
        || inventory.prefix != generation.join("venv")
        || inventory.base_prefix != generation.join("python")
    {
        return Err(ProvisionError::Invalid(
            "oMLX Python does not belong to the pinned local generation",
        ));
    }
    let expected: BTreeMap<_, _> = pins
        .engine_distributions()
        .map(|pin| (&pin.name, &pin.version))
        .collect();
    let installed: BTreeMap<_, _> = inventory
        .distributions
        .iter()
        .map(|(name, version)| (name, version))
        .collect();
    if installed.len() != inventory.distributions.len() || installed != expected {
        return Err(ProvisionError::Invalid(
            "installed oMLX packages differ from their exact pins",
        ));
    }
    Ok(())
}
