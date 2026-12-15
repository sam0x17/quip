//! Importing a Quip chat from inside Claude Code or Codex. Only the
//! foreground client's environment selects these profiles.
use clap::{Subcommand, ValueEnum};
use quip_runtime::{
    RuntimePaths,
    settings::{SettingsError, SettingsStore},
};
use rustix::fs::{self, AtFlags, FlockOperation, Mode, OFlags, RenameFlags};
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::OsStr,
    fs::File,
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

const DOCUMENT: &str = "SKILL.md";
const OPT_OUT: &[u8] = b"Quip companion disabled v1\n";
const READ: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

#[derive(Subcommand)]
pub(crate) enum Skills {
    /// Manage Quip import skills in existing Claude Code and Codex profiles.
    Companion {
        /// Remove opts out of automatic installation until you run install.
        #[arg(value_enum, default_value = "status")]
        action: Action,
        /// Limit the operation to one tool. Defaults to both.
        #[arg(value_enum)]
        target: Option<Target>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Action {
    Status,
    Install,
    Remove,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Target {
    Claude,
    Codex,
}

const TARGETS: [Target; 2] = [Target::Claude, Target::Codex];

impl Target {
    fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    fn skill(self) -> &'static str {
        // Some profiles share the same skills directory.
        match self {
            Self::Claude => "import-quip-to-claude",
            Self::Codex => "import-quip-to-codex",
        }
    }

    fn home(self) -> io::Result<PathBuf> {
        let key = match self {
            Self::Claude => "CLAUDE_CONFIG_DIR",
            Self::Codex => "CODEX_HOME",
        };
        if let Some(path) = env::var_os(key).filter(|value| !value.is_empty()) {
            return Ok(PathBuf::from(path));
        }
        let home = env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is unset"))?;
        Ok(PathBuf::from(home).join(format!(".{}", self.id())))
    }

    fn template(self) -> &'static str {
        match self {
            Self::Claude => include_str!("companion/claude/import-quip-to-claude/SKILL.md"),
            Self::Codex => include_str!("companion/codex/import-quip-to-codex/SKILL.md"),
        }
    }

    /// The digest covers every byte of the installed template, including
    /// its metadata. A user edit leaves the stamp stale, so we keep it.
    fn document(self, template: &str) -> String {
        format!(
            "{template}\n<!-- Quip {} companion v1 {} -->\n",
            self.id(),
            Sha256::digest(template)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        )
    }

    fn owns(self, bytes: &[u8]) -> bool {
        std::str::from_utf8(bytes)
            .ok()
            .and_then(|s| s.rsplit_once("\n<!-- Quip "))
            .is_some_and(|(template, _)| self.document(template).as_bytes() == bytes)
    }
}

/// Automatic maintenance is optional. Bad settings, symlinks, a busy
/// installer or an unwritable profile must never prevent setup or chat.
pub(crate) fn refresh(paths: &RuntimePaths) {
    if paths.launch.no_skills || env::var_os("HOME").is_none() {
        return;
    }
    let settings = match SettingsStore::open(&paths.config).and_then(|store| store.load()) {
        Ok(snapshot) => snapshot.settings.skills,
        Err(SettingsError::Missing) => Default::default(),
        Err(_) => return,
    };
    if !settings.enabled {
        return;
    }
    for (target, enabled) in [
        (Target::Claude, settings.claude),
        (Target::Codex, settings.codex),
    ] {
        if enabled
            && !settings
                .disabled_skills
                .iter()
                .any(|name| name == target.skill())
        {
            let _ = maintain(&paths.config, target, None);
        }
    }
}

pub(crate) fn run(
    paths: &RuntimePaths,
    Skills::Companion { action, target }: Skills,
) -> io::Result<()> {
    let mut failures = false;
    for tool in TARGETS {
        if target.is_some_and(|only| tool != only) {
            continue;
        }
        let skill = tool.skill();
        match maintain(&paths.config, tool, Some(action)) {
            Ok(status) => println!("{} {skill} {status}", tool.id()),
            Err(error) => {
                eprintln!("{} {skill} unavailable ({})", tool.id(), error.kind());
                failures = true;
            }
        }
    }
    if action == Action::Status {
        println!(
            "After an upgrade, the first eligible foreground chat launch refreshes enabled skills."
        );
    }
    if failures {
        return Err(io::Error::other(
            "could not manage every selected companion skill",
        ));
    }
    Ok(())
}

/// Removal applies to this Quip configuration, even for future profiles,
/// and to the existing destination even when multiple Quip configs share it.
/// Both locks are nonblocking. An installer never waits on another client.
fn maintain(config: &Path, target: Target, action: Option<Action>) -> io::Result<&'static str> {
    let removing = action == Some(Action::Remove);
    let explicit = action == Some(Action::Install);
    let config = directory(config, removing)?;
    let key = format!("disable-{}-companion", target.id());
    let disabled = if let Some(config) = &config {
        if config.metadata()?.mode() & 0o077 != 0 {
            return Err(io::Error::other("expected private Quip configuration"));
        }
        lock(config, action)?;
        preference(config, &key, removing)?
    } else {
        false
    };
    if disabled && !removing && !explicit {
        return Ok("disabled");
    }
    let Some(home) = directory(&target.home()?, false)? else {
        return Ok(if disabled {
            "disabled"
        } else {
            "profile absent"
        });
    };
    if !config.as_ref().is_some_and(|dir| same(dir, &home)) {
        lock(&home, action)?;
    }
    let shared_key = format!(".quip-{key}");
    let shared_disabled = preference(&home, &shared_key, removing)?;
    if shared_disabled && !removing && !explicit {
        return Ok("disabled");
    }
    let result = update_skill(&home, target, action)?;
    if explicit && matches!(result, "installed" | "updated") {
        // Failed installs and preserved user files never clear an opt-out.
        if shared_disabled {
            withdraw(&home, &shared_key, OPT_OUT)?;
        }
        if disabled && let Some(config) = &config {
            withdraw(config, &key, OPT_OUT)?;
        }
    }
    Ok(result)
}

fn same(first: &File, second: &File) -> bool {
    matches!(
        (first.metadata(), second.metadata()),
        (Ok(a), Ok(b)) if (a.dev(), a.ino()) == (b.dev(), b.ino())
    )
}

fn lock(dir: &File, action: Option<Action>) -> io::Result<()> {
    if action != Some(Action::Status) {
        fs::flock(dir, FlockOperation::NonBlockingLockExclusive)?;
    }
    Ok(())
}

fn preference(dir: &File, name: &str, removing: bool) -> io::Result<bool> {
    match read(dir, name)? {
        Some(bytes) if bytes == OPT_OUT => Ok(true),
        Some(_) => Err(io::Error::other("unrecognized opt-out file")),
        None if removing => {
            publish(dir, name, OPT_OUT, None)?;
            Ok(true)
        }
        None => Ok(false),
    }
}

fn update_skill(home: &File, target: Target, action: Option<Action>) -> io::Result<&'static str> {
    let removing = action == Some(Action::Remove);
    let installing = action.is_none() || action == Some(Action::Install);
    let skill = target.skill();
    let Some(skills) = child(home, OsStr::new("skills"), installing)? else {
        return Ok(if removing { "disabled" } else { "absent" });
    };
    ensure_owned(&skills)?;
    let expected = target.document(target.template());
    let Some(folder) = child(&skills, OsStr::new(skill), false)? else {
        if !installing {
            return Ok(if removing { "disabled" } else { "absent" });
        }
        install(&skills, skill, expected.as_bytes())?;
        return Ok("installed");
    };
    ensure_owned(&folder)?;
    let Some(current) = read(&folder, DOCUMENT)?.filter(|body| target.owns(body)) else {
        return Ok(if removing {
            "disabled, preserved user files"
        } else {
            "preserved user files"
        });
    };
    if removing {
        withdraw(&folder, DOCUMENT, &current)?;
        remove_empty(&skills, skill, &folder);
        return Ok("removed and disabled");
    }
    if current == expected.as_bytes() {
        return Ok("installed");
    }
    if !installing {
        return Ok("update available");
    }
    publish(&folder, DOCUMENT, expected.as_bytes(), Some(&current))?;
    Ok("updated")
}

/// A crash before the directory rename cannot strand an empty public
/// folder that future installs would have to treat as user-owned.
fn install(skills: &File, skill: &str, bytes: &[u8]) -> io::Result<()> {
    let stage = format!(".quip-{}", quip_types::CommandId::new());
    let stage = stage.as_str();
    fs::mkdirat(skills, stage, Mode::from_raw_mode(0o700))?;
    let folder = open_dir(skills, OsStr::new(stage))?;
    let result = publish(&folder, DOCUMENT, bytes, None).and_then(|()| {
        fs::renameat_with(skills, stage, skills, skill, RenameFlags::NOREPLACE)?;
        Ok(())
    });
    if let Err(error) = result {
        let _ = withdraw(&folder, DOCUMENT, bytes);
        remove_empty(skills, stage, &folder);
        return Err(error);
    }
    skills.sync_all()
}

fn remove_empty(skills: &File, name: &str, folder: &File) {
    if let Ok(current) = open_dir(skills, OsStr::new(name))
        && same(folder, &current)
    {
        // A user may have added other files. Never recurse.
        let _ = fs::unlinkat(skills, name, AtFlags::REMOVEDIR);
    }
}

/// Pin each path component and never follow a user or project symlink.
fn directory(path: &Path, create: bool) -> io::Result<Option<File>> {
    if !path.is_absolute() || path.file_name().is_none() {
        return Err(io::Error::other("expected an absolute directory"));
    }
    // macOS has system aliases /tmp -> private/tmp and /var -> private/var.
    // Keep refusing links supplied by the user below those roots.
    #[cfg(target_os = "macos")]
    let physical = ["tmp", "var"].into_iter().find_map(|name| {
        let root = Path::new("/").join(name);
        let suffix = path.strip_prefix(&root).ok()?;
        let link = std::fs::symlink_metadata(&root).ok()?;
        let canonical = Path::new("/private").join(name);
        (link.uid() == 0 && link.is_symlink() && root.canonicalize().ok()? == canonical)
            .then(|| canonical.join(suffix))
    });
    #[cfg(target_os = "macos")]
    let path = physical.as_deref().unwrap_or(path);
    let mut dir = File::open("/")?;
    for component in path.components().skip(1) {
        let Component::Normal(name) = component else {
            return Err(io::Error::other("unsafe path component"));
        };
        let Some(next) = child(&dir, name, create)? else {
            return Ok(None);
        };
        dir = next;
    }
    ensure_owned(&dir)?;
    Ok(Some(dir))
}

fn ensure_owned(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o022 != 0 {
        return Err(io::Error::other("unsafe ownership or permissions"));
    }
    Ok(())
}

fn open_dir(parent: &File, name: &OsStr) -> io::Result<File> {
    Ok(fs::openat(parent, name, READ | OFlags::DIRECTORY, Mode::empty())?.into())
}

fn child(parent: &File, name: &OsStr, create: bool) -> io::Result<Option<File>> {
    match open_dir(parent, name) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound && create => {
            match fs::mkdirat(parent, name, Mode::from_raw_mode(0o700)) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
            open_dir(parent, name).map(Some)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn read(parent: &File, name: &str) -> io::Result<Option<Vec<u8>>> {
    let file = match fs::openat(parent, name, READ, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure_owned(&file)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.mode() & 0o200 == 0
        || metadata.len() > 64 * 1024
    {
        return Err(io::Error::other("not a managed file"));
    }
    let mut bytes = Vec::new();
    file.take(64 * 1024 + 1).read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

/// Move the entry aside without clobbering anything. Check the entry we
/// actually moved before removing it. A concurrent edit or link survives,
/// at the original name or, if another writer claimed it, in quarantine.
fn withdraw(parent: &File, name: &str, expected: &[u8]) -> io::Result<()> {
    let temp = format!(".quip-{}", quip_types::CommandId::new());
    let temp = temp.as_str();
    fs::renameat_with(parent, name, parent, temp, RenameFlags::NOREPLACE)?;
    if matches!(read(parent, temp), Ok(Some(bytes)) if bytes == expected) {
        fs::unlinkat(parent, temp, AtFlags::empty())?;
        return parent.sync_all();
    }
    fs::renameat_with(parent, temp, parent, name, RenameFlags::NOREPLACE)?;
    Err(io::Error::other("file changed during removal"))
}

/// A first install never replaces a concurrent writer. Exchange upgrades
/// so we can verify the displaced file, even if an editor just replaced it.
fn publish(parent: &File, name: &str, bytes: &[u8], before: Option<&[u8]>) -> io::Result<()> {
    let temp = format!(".quip-{}", quip_types::CommandId::new());
    let temp = temp.as_str();
    let mut file = File::from(fs::openat(
        parent,
        temp,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?);
    let mode = if before.is_some() {
        RenameFlags::EXCHANGE
    } else {
        RenameFlags::NOREPLACE
    };
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::renameat_with(parent, temp, parent, name, mode)?;
        Ok::<_, io::Error>(())
    })();
    if let Err(error) = result {
        let _ = fs::unlinkat(parent, temp, AtFlags::empty());
        return Err(error);
    }
    if let Some(before) = before {
        if !matches!(read(parent, temp), Ok(Some(body)) if body == before) {
            // Never overwrite another edit made after the swap. If it
            // cannot be restored, leave the displaced file in place.
            if matches!(read(parent, name), Ok(Some(body)) if body == bytes) {
                fs::renameat_with(parent, temp, parent, name, RenameFlags::EXCHANGE)?;
                withdraw(parent, temp, bytes)?;
            }
            return Err(io::Error::other("file changed during upgrade"));
        }
        fs::unlinkat(parent, temp, AtFlags::empty())?;
    }
    parent.sync_all()
}

#[cfg(test)]
mod tests {
    use super::{DOCUMENT, install, publish, withdraw};
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    #[test]
    fn companion_replacement_or_removal_restores_a_racing_edit_or_link() {
        let root = tempfile::tempdir().unwrap();
        let dir = fs::File::open(root.path()).unwrap();
        let doc = root.path().join(DOCUMENT);
        let edited = b"written by the user";
        fs::write(&doc, edited).unwrap();
        fs::set_permissions(&doc, fs::Permissions::from_mode(0o600)).unwrap();

        // The initially read template has since been replaced.
        assert!(publish(&dir, DOCUMENT, b"new", Some(b"previous")).is_err());
        assert_eq!(fs::read(&doc).unwrap(), edited);
        assert!(withdraw(&dir, DOCUMENT, b"previous").is_err());
        assert_eq!(fs::read(&doc).unwrap(), edited);

        let other = root.path().join("user copy");
        fs::rename(&doc, &other).unwrap();
        symlink(&other, &doc).unwrap();
        assert!(publish(&dir, DOCUMENT, b"new", Some(b"previous")).is_err());
        assert_eq!(fs::read_link(&doc).unwrap(), other);
        assert!(withdraw(&dir, DOCUMENT, b"previous").is_err());
        assert_eq!(fs::read_link(&doc).unwrap(), other);
        assert_eq!(fs::read(other).unwrap(), edited);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
    }

    #[test]
    fn companion_first_install_never_takes_an_existing_directory() {
        let root = tempfile::tempdir().unwrap();
        let dir = fs::File::open(root.path()).unwrap();
        let name = "user-skill";
        let user = root.path().join(name);
        fs::create_dir(&user).unwrap();
        assert!(install(&dir, name, b"new").is_err());
        assert_eq!(fs::read_dir(user).unwrap().count(), 0);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }
}
