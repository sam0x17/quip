use super::super::{ServiceError, ServiceResult, ownership::hash};
use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    fs::{self, File, Metadata},
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

const MAX_PLIST_BYTES: u64 = 64 * 1024;
const MAX_SERVER_SCRIPT_BYTES: u64 = 16 * 1024;
const SYSTEM_PATH: &str = "/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin";
// Both shipped configure.py variants point to the same pinned scripts/serve.py.
const SERVER_SCRIPT_SHA256: &str =
    "488eb1845b64f0f81dfa0852df9e86693ddc57daf50fd217eeea1780ec827c6a";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Registration {
    pub(super) label: String,
    pub(super) path: PathBuf,
    pub(super) program: PathBuf,
    pub(super) digest: String,
    arguments: Vec<String>,
    working_directory: PathBuf,
}

impl Registration {
    pub(super) fn verify_loaded(&self, output: &str) -> ServiceResult<()> {
        let mut arguments = output
            .lines()
            .skip_while(|line| *line != "\targuments = {")
            .skip(1);
        for argument in &self.arguments {
            if arguments.next().and_then(|line| line.strip_prefix("\t\t")) != Some(argument) {
                return Err(ownership("differs from the arguments loaded by launchd"));
            }
        }
        if arguments.next() != Some("\t}")
            || output
                .lines()
                .find_map(|line| line.strip_prefix("\tworking directory = "))
                .map(Path::new)
                != Some(self.working_directory.as_path())
        {
            return Err(ownership("differs from the command loaded by launchd"));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct LaunchAgent {
    label: String,
    program_arguments: Vec<String>,
    working_directory: PathBuf,
    environment_variables: Environment,
    run_at_load: bool,
    keep_alive: KeepAlive,
    throttle_interval: u64,
    standard_out_path: PathBuf,
    standard_error_path: PathBuf,
    process_type: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Environment {
    #[serde(rename = "PATH")]
    path: String,
    // The earlier launcher's runtime variable, as its launch agent wrote it.
    #[serde(rename = "QWEN_PI_HOME")]
    legacy_home: Option<PathBuf>,
    #[serde(rename = "PYTHONUNBUFFERED")]
    python_unbuffered: String,
    #[serde(rename = "HF_HUB_OFFLINE")]
    hf_hub_offline: String,
    #[serde(rename = "TOKENIZERS_PARALLELISM")]
    tokenizers_parallelism: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct KeepAlive {
    successful_exit: bool,
}

pub(super) fn inspect(
    path: &Path,
    label: &str,
    runtime: &Path,
    uid: u32,
) -> ServiceResult<Option<Registration>> {
    if path.file_name() != Some(OsStr::new(&format!("{label}.plist"))) || !absolute(path) {
        return Err(ownership("has an unexpected property list path"));
    }
    let Some(bytes) = read_owned_file(path, uid, MAX_PLIST_BYTES)? else {
        return Ok(None);
    };
    owned_directory(
        path.parent()
            .ok_or_else(|| ownership("has no LaunchAgents directory"))?,
        uid,
    )?;
    let agent: LaunchAgent = plist::from_reader_xml(bytes.as_slice())
        .map_err(|_| ownership("has an unexpected property list format"))?;
    if agent.label != label
        || !agent.run_at_load
        || agent.keep_alive.successful_exit
        || agent.throttle_interval != 20
        || agent.process_type != "Interactive"
    {
        return Err(ownership("has unexpected launch settings"));
    }
    let [
        program,
        script,
        serve,
        base_option,
        base,
        model_option,
        model,
        cache_option,
    ] = agent.program_arguments.as_slice()
    else {
        return Err(ownership("has unexpected command arguments"));
    };
    if serve != "serve"
        || base_option != "--base-path"
        || model_option != "--model-dir"
        || cache_option != "--no-hf-cache"
    {
        return Err(ownership("has unexpected command arguments"));
    }
    let program = PathBuf::from(program);
    let runtime = owned_directory(runtime, uid)?;
    let program_runtime = inspect_program(&program, &runtime, uid)?;
    inspect_paths(
        &agent,
        program_runtime,
        &runtime,
        Path::new(base),
        Path::new(model),
        uid,
    )?;
    inspect_script(Path::new(script), &agent.working_directory, uid)?;
    Ok(Some(Registration {
        label: label.to_owned(),
        path: path.to_owned(),
        program,
        digest: hash(&bytes),
        arguments: agent.program_arguments,
        working_directory: agent.working_directory,
    }))
}

fn inspect_program<'a>(program: &'a Path, runtime: &Path, uid: u32) -> ServiceResult<&'a Path> {
    let program_runtime = program
        .ancestors()
        .nth(3)
        .filter(|_| program.ends_with("venv/bin/python"))
        .ok_or_else(|| ownership("does not use the legacy virtual environment"))?;
    if canonical_directory(program_runtime)? != runtime {
        return Err(ownership(
            "uses a virtual environment from a different runtime",
        ));
    }
    let python = fs::metadata(program)?;
    if !python.is_file()
        || (python.uid() != uid && python.uid() != 0)
        || python.mode() & 0o022 != 0
        || python.mode() & 0o111 == 0
    {
        return Err(ownership("uses an unowned or invalid Python executable"));
    }
    Ok(program_runtime)
}

fn inspect_paths(
    agent: &LaunchAgent,
    program_runtime: &Path,
    runtime: &Path,
    base: &Path,
    model: &Path,
    uid: u32,
) -> ServiceResult<()> {
    let base = owned_directory(base, uid)?;
    let model = canonical_directory(model)?;
    if base != owned_directory(&runtime.join("omlx"), uid)?
        || !["models", "instances"].iter().any(|directory| {
            canonical_directory(&runtime.join(directory)).is_ok_and(|expected| expected == model)
        })
        || agent.standard_out_path != program_runtime.join("logs/server.stdout.log")
        || agent.standard_error_path != program_runtime.join("logs/server.stderr.log")
    {
        return Err(ownership("uses paths from a different runtime"));
    }

    let environment = &agent.environment_variables;
    let runtime_path = program_runtime.display();
    let expected_path = if let Some(home) = &environment.legacy_home {
        if canonical_directory(home)? != runtime {
            return Err(ownership("uses an environment from a different runtime"));
        }
        format!("{runtime_path}/venv/bin:{runtime_path}/bin:{SYSTEM_PATH}")
    } else {
        format!("{runtime_path}/venv/bin:{SYSTEM_PATH}")
    };
    if environment.path != expected_path
        || environment.python_unbuffered != "1"
        || environment.hf_hub_offline != "1"
        || environment.tokenizers_parallelism != "false"
    {
        return Err(ownership("has unexpected environment variables"));
    }
    Ok(())
}

fn inspect_script(script: &Path, workdir: &Path, uid: u32) -> ServiceResult<()> {
    let workdir = owned_directory(workdir, uid)?;
    if !absolute(script)
        || !script.ends_with("scripts/serve.py")
        || fs::canonicalize(script)? != workdir.join("scripts/serve.py")
    {
        return Err(ownership("does not run the legacy server script"));
    }
    let scripts = owned_directory(&workdir.join("scripts"), uid)?;
    let matches = read_owned_file(&scripts.join("serve.py"), uid, MAX_SERVER_SCRIPT_BYTES)?
        .is_some_and(|bytes| hash(&bytes) == SERVER_SCRIPT_SHA256);
    if !matches {
        return Err(ownership("does not run the pinned legacy server script"));
    }
    Ok(())
}

fn absolute(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|part| part == Component::ParentDir)
}

fn canonical_directory(path: &Path) -> ServiceResult<PathBuf> {
    if !absolute(path) {
        return Err(ownership("requires an absolute directory path"));
    }
    let canonical = fs::canonicalize(path)?;
    if !fs::symlink_metadata(&canonical)?.is_dir() {
        return Err(ownership("has an invalid directory path"));
    }
    Ok(canonical)
}

pub(super) fn owned_directory(path: &Path, uid: u32) -> ServiceResult<PathBuf> {
    let path = canonical_directory(path)?;
    let metadata = fs::symlink_metadata(&path)?;
    if metadata.uid() != uid || metadata.mode() & 0o022 != 0 {
        return Err(ownership(
            "uses a directory without exclusive user write access",
        ));
    }
    Ok(path)
}

pub(super) fn read_owned_file(path: &Path, uid: u32, limit: u64) -> ServiceResult<Option<Vec<u8>>> {
    let named = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !named.is_file() || named.uid() != uid || named.nlink() != 1 || named.mode() & 0o022 != 0 {
        return Err(ownership("file is not an owned, single-link regular file"));
    }
    let flags =
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY;
    let mut file =
        File::from(rustix::fs::open(path, flags, Mode::empty()).map_err(io::Error::from)?);
    let before = file.metadata()?;
    if !same_contents(&named, &before) {
        return Err(ownership("file changed while opening it"));
    }
    if before.len() > limit {
        return Err(ownership("file exceeds its size limit"));
    }
    let mut bytes = Vec::new();
    file.by_ref().take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(ownership("file exceeds its size limit"));
    }
    if bytes.len() as u64 != before.len()
        || !same_contents(&before, &file.metadata()?)
        || !same_contents(&before, &fs::symlink_metadata(path)?)
    {
        return Err(ownership("file changed while reading it"));
    }
    Ok(Some(bytes))
}

fn same_contents(first: &Metadata, second: &Metadata) -> bool {
    first.dev() == second.dev()
        && first.ino() == second.ino()
        && first.len() == second.len()
        && first.mode() == second.mode()
        && first.uid() == second.uid()
        && first.nlink() == second.nlink()
        && first.mtime() == second.mtime()
        && first.mtime_nsec() == second.mtime_nsec()
        && first.ctime() == second.ctime()
        && first.ctime_nsec() == second.ctime_nsec()
}

fn ownership(problem: &str) -> ServiceError {
    ServiceError::Ownership(format!("registration of your previous setup {problem}"))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::os::unix::fs::{PermissionsExt, symlink};

    const SERVER_SCRIPT: &str = r#"#!/usr/bin/env python3
"""Start the pinned oMLX CLI with this harness's Qwen4 cache fix."""
import sys

from omlx.cli import main
from omlx_compat import apply


if __name__ == "__main__":
    apply()
    print("Qwen4 harness: oMLX 0.8.5 pooled-indexer cache fix enabled", file=sys.stderr, flush=True)
    main()
"#;

    struct Fixture {
        _root: tempfile::TempDir,
        runtime: PathBuf,
        launch_agent: PathBuf,
        program: PathBuf,
        script: PathBuf,
        plist: Value,
        uid: u32,
    }

    pub(in crate::service) fn setup_fixture(
        home: &Path,
    ) -> (tempfile::TempDir, PathBuf, &'static str) {
        let mut fixture = Fixture::new(true);
        let agents = home.join("Library/LaunchAgents");
        fs::create_dir_all(&agents).unwrap();
        fixture.launch_agent = agents.join(fixture.launch_agent.file_name().unwrap());
        fixture.write();
        fs::write(fixture.runtime.join(".setup.lock"), b"").unwrap();
        let settings = json!({"server": {"host": "127.0.0.1", "port": super::super::PORT}});
        fs::write(
            fixture.runtime.join("omlx/settings.json"),
            settings.to_string(),
        )
        .unwrap();
        (fixture._root, fixture.runtime, super::super::LABELS[1])
    }

    impl Fixture {
        fn new(historical: bool) -> Self {
            let root = tempfile::tempdir().unwrap();
            let canonical = root.path().join("qwen4-abliterated-harness");
            let alias = root.path().join("previous-runtime");
            let runtime = if historical { &canonical } else { &alias };
            let workdir = if historical {
                root.path().join("harness-checkout")
            } else {
                canonical.join("app/0.1.1-2add738203922087")
            };
            let launch_agents = root.path().join("LaunchAgents");
            let venv = root.path().join("shared-venv");
            let weights = root.path().join("shared-models");
            let python = root.path().join("uv-python");
            for directory in [
                canonical.join("omlx"),
                venv.join("bin"),
                workdir.join("scripts"),
                launch_agents.clone(),
                weights.clone(),
            ] {
                fs::create_dir_all(directory).unwrap();
            }
            fs::write(&python, b"fixture executable").unwrap();
            fs::set_permissions(&python, fs::Permissions::from_mode(0o700)).unwrap();
            symlink(&python, venv.join("bin/python")).unwrap();
            symlink(&venv, canonical.join("venv")).unwrap();
            let model_directory = if historical { "models" } else { "instances" };
            symlink(&weights, canonical.join(model_directory)).unwrap();
            symlink(&canonical, &alias).unwrap();
            let label = if historical {
                "com.sam.qwen4-abliterated-harness"
            } else {
                super::super::LABELS[0]
            };
            let program = runtime.join("venv/bin/python");
            let script = workdir.join("scripts/serve.py");
            fs::write(&script, SERVER_SCRIPT).unwrap();
            let mut environment = json!({
                "PYTHONUNBUFFERED": "1",
                "HF_HUB_OFFLINE": "1",
                "TOKENIZERS_PARALLELISM": "false",
            });
            let display = runtime.display();
            environment["PATH"] = if historical {
                json!(format!("{display}/venv/bin:{SYSTEM_PATH}"))
            } else {
                environment[crate::migration::RUNTIME_VARS[0]] = json!(runtime);
                json!(format!("{display}/venv/bin:{display}/bin:{SYSTEM_PATH}"))
            };
            let plist = json!({
                "Label": label,
                "ProgramArguments": [
                    program, script, "serve", "--base-path", runtime.join("omlx"),
                    "--model-dir", runtime.join(model_directory), "--no-hf-cache",
                ],
                "WorkingDirectory": workdir,
                "EnvironmentVariables": environment,
                "RunAtLoad": true,
                "KeepAlive": {"SuccessfulExit": false},
                "ThrottleInterval": 20,
                "StandardOutPath": runtime.join("logs/server.stdout.log"),
                "StandardErrorPath": runtime.join("logs/server.stderr.log"),
                "ProcessType": "Interactive",
            });
            Self {
                _root: root,
                runtime: canonical,
                launch_agent: launch_agents.join(format!("{label}.plist")),
                program,
                script,
                plist,
                uid: rustix::process::geteuid().as_raw(),
            }
        }

        fn write(&self) {
            let mut bytes = Vec::new();
            plist::to_writer_xml(&mut bytes, &self.plist).unwrap();
            fs::write(&self.launch_agent, bytes).unwrap();
        }

        fn inspect(&self) -> ServiceResult<Option<Registration>> {
            inspect(
                &self.launch_agent,
                self.plist["Label"].as_str().unwrap(),
                &self.runtime,
                self.uid,
            )
        }
    }

    #[test]
    fn both_shipped_layouts_support_symlinked_runtime_venv_and_model_directories() {
        for historical in [true, false] {
            let fixture = Fixture::new(historical);
            assert_eq!(fixture.inspect().unwrap(), None);
            fixture.write();
            let bytes = fs::read(&fixture.launch_agent).unwrap();
            let registration = fixture.inspect().unwrap().unwrap();
            assert_eq!(registration.path, fixture.launch_agent);
            assert_eq!(registration.program, fixture.program);
            assert_eq!(registration.digest, hash(&bytes));
            assert_eq!(fs::read(&fixture.launch_agent).unwrap(), bytes);
        }
    }

    #[test]
    fn rejects_replacement_program_and_unrelated_runtime() {
        let mut fixture = Fixture::new(false);
        fixture.plist["Program"] = json!("/bin/sh");
        fixture.write();
        assert!(matches!(fixture.inspect(), Err(ServiceError::Ownership(_))));
        fixture.plist.as_object_mut().unwrap().remove("Program");
        fixture.plist["ProgramArguments"][0] = json!("/bin/sh");
        fixture.write();
        assert!(matches!(fixture.inspect(), Err(ServiceError::Ownership(_))));
        fixture.plist["ProgramArguments"][0] = json!(fixture.program);
        fixture.plist["ProgramArguments"][6] = json!(fixture.runtime);
        fixture.write();
        assert!(matches!(fixture.inspect(), Err(ServiceError::Ownership(_))));
    }

    #[test]
    fn loaded_arguments_must_match_the_reviewed_property_list() {
        let fixture = Fixture::new(false);
        fixture.write();
        let registration = fixture.inspect().unwrap().unwrap();
        let mut output = String::from("\targuments = {\n");
        for argument in &registration.arguments {
            output.push_str(&format!("\t\t{argument}\n"));
        }
        output.push_str(&format!(
            "\t}}\n\tworking directory = {}\n",
            registration.working_directory.display()
        ));
        registration.verify_loaded(&output).unwrap();
        assert!(
            registration
                .verify_loaded(&output.replace("--model-dir", "--ignored"))
                .is_err()
        );
        assert!(
            registration
                .verify_loaded(&output.replace("working directory = ", "other = "))
                .is_err()
        );
    }

    #[test]
    fn rejects_unpinned_script_and_extra_environment() {
        let mut fixture = Fixture::new(false);
        fixture.plist["EnvironmentVariables"]["PYTHONPATH"] = json!("/other/location");
        fixture.write();
        assert!(matches!(fixture.inspect(), Err(ServiceError::Ownership(_))));
        fixture.plist["EnvironmentVariables"]
            .as_object_mut()
            .unwrap()
            .remove("PYTHONPATH");
        fixture.write();
        fs::write(fixture.script.as_path(), b"modified launcher").unwrap();
        assert!(matches!(fixture.inspect(), Err(ServiceError::Ownership(_))));
    }

    #[test]
    fn rejects_unowned_linked_or_oversized_registration() {
        let fixture = Fixture::new(false);
        fixture.write();
        let uid = fixture.uid ^ 1;
        assert!(matches!(
            inspect(
                &fixture.launch_agent,
                fixture.plist["Label"].as_str().unwrap(),
                &fixture.runtime,
                uid,
            ),
            Err(ServiceError::Ownership(_))
        ));
        let alias = fixture.launch_agent.with_extension("alias");
        fs::hard_link(&fixture.launch_agent, &alias).unwrap();
        assert!(matches!(fixture.inspect(), Err(ServiceError::Ownership(_))));
        fs::remove_file(&alias).unwrap();
        fs::rename(&fixture.launch_agent, &alias).unwrap();
        symlink(&alias, &fixture.launch_agent).unwrap();
        assert!(matches!(fixture.inspect(), Err(ServiceError::Ownership(_))));
        fs::remove_file(&fixture.launch_agent).unwrap();
        fs::rename(&alias, &fixture.launch_agent).unwrap();
        fs::set_permissions(&fixture.launch_agent, fs::Permissions::from_mode(0o664)).unwrap();
        assert!(matches!(fixture.inspect(), Err(ServiceError::Ownership(_))));
        fs::set_permissions(&fixture.launch_agent, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(
            &fixture.launch_agent,
            vec![b' '; MAX_PLIST_BYTES as usize + 1],
        )
        .unwrap();
        assert!(matches!(fixture.inspect(), Err(ServiceError::Ownership(_))));
    }
}
