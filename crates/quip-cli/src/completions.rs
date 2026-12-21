//! Offline completion scripts for command-line model selection.

use quip_models::catalog::MODEL_CATALOG;
use rustix::fs::{AtFlags, FileType, Mode, OFlags, mkdirat, open, openat, statat};
use std::{
    fs::{File, TryLockError},
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Shell {
    Bash,
    Zsh,
    Fish,
}

pub(crate) fn run(shell: Shell) -> io::Result<()> {
    io::stdout().lock().write_all(script(shell).as_bytes())
}

impl Shell {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
        }
    }

    pub(crate) fn detect(shell: &Path) -> Option<Self> {
        match shell.file_name()?.to_str()? {
            "zsh" => Some(Self::Zsh),
            "bash" => Some(Self::Bash),
            "fish" => Some(Self::Fish),
            _ => None,
        }
    }

    pub(crate) fn profile(self, home: &Path) -> PathBuf {
        home.join(match self {
            Self::Bash => ".bashrc",
            Self::Zsh => ".zshrc",
            Self::Fish => ".config/fish/completions/quip.fish",
        })
    }

    /// Returns true when setup added completions, false for a repeat install.
    pub(crate) fn install(self, home: &Path) -> io::Result<bool> {
        install(home, self)
    }
}

// These scripts never invoke Quip. Tab works even while the daemon is down.
fn script(shell: Shell) -> String {
    let ids = MODEL_CATALOG
        .iter()
        .map(|model| model.id)
        .collect::<Vec<_>>()
        .join(" ");
    // The catalog is compiled in. Keep interpolated words shell-safe even
    // if a future ID is unsuitable for a completion script.
    assert!(
        ids.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._- ".contains(&c))
    );
    match shell {
        Shell::Bash => BASH,
        Shell::Zsh => ZSH,
        Shell::Fish => FISH,
    }
    .replace("@models@", &ids)
}

const ZSH: &str = r#"if (( ! $+functions[compdef] )); then
    autoload -Uz compinit && compinit -i -D
fi
_quip_models() {
    local -i i=2 group=0
    while (( i < CURRENT )); do
        case $words[i] in
            --config-dir|--state-dir|--tui-mode) (( i += 2 )) ;;
            --config-dir=*|--state-dir=*|--tui-mode=*) (( ++i )) ;;
            model|models)
                (( group == 0 )) || break
                group=1
                (( ++i )) ;;
            *) break ;;
        esac
    done
    if (( ! group || i >= CURRENT )); then
        _files
        return
    fi
    shift $(( i - 1 )) words
    (( CURRENT -= i - 1 ))
    local -a globals=(
        '--config-dir=:directory:_files -/' '--state-dir=:directory:_files -/'
        '*--tui-mode=:mode:(fullscreen regular)'
    )
    case $words[1] in
        download)
            _arguments "${globals[@]}" '(1)--model=:model:(@models@)' \
                '--destination=:directory:_files -/' \
                '(--model)1:model:(@models@)' ;;
        install)
            _arguments "${globals[@]}" '--destination=:directory:_files -/' '--detach' \
                '1:model:(@models@)' ;;
        verify) _arguments "${globals[@]}" '1:model:(@models@)' ;;
        *) _files ;;
    esac
}
compdef _quip_models quip
"#;

// Bash treats '=' as a word break by default. Some users remove it from
// COMP_WORDBREAKS, so handle both a single --model=ID word and split words.
const BASH: &str = r#"_quip_models() {
    COMPREPLY=()
    (( COMP_CWORD >= 3 )) || return 0
    local i arg choice group= action= want= prefix= used= cur="${COMP_WORDS[COMP_CWORD]}"
    for (( i=1; i<COMP_CWORD; i++ )); do
        arg="${COMP_WORDS[i]}"
        if [[ -n $want ]]; then
            [[ $arg == '=' ]] || want=
            continue
        fi
        case "$arg" in
            --config-dir|--state-dir) want=dir; continue ;;
            --tui-mode) want=mode; continue ;;
            --config-dir=*|--state-dir=*|--tui-mode=*) continue ;;
        esac
        if [[ -z $group ]]; then
            case "$arg" in model|models) group=$arg ;; *) return 0 ;; esac
            continue
        fi
        if [[ -z $action ]]; then
            case "$arg" in download|install|verify) action=$arg ;; *) return 0 ;; esac
            continue
        fi
        case "$arg" in
            --destination) want=dir ;;
            --destination=*) ;;
            --model) want=model; used=1 ;;
            --model=*|[!-]*) used=1 ;;
        esac
    done
    [[ -n $action ]] || return 0
    case "$cur" in
        --destination=*|--config-dir=*|--state-dir=*) want=dir; prefix=${cur%%=*}=; cur=${cur#*=} ;;
        --model=*) want=model; prefix=--model=; cur=${cur#*=} ;;
        '=') cur= ;;
    esac
    if [[ $want == dir ]]; then
        while IFS= read -r choice; do
            COMPREPLY+=("$prefix$choice")
        done < <(compgen -d -- "$cur")
    elif [[ $want == model && $action == download || -z $want && -z $used ]]; then
        for choice in @models@; do
            [[ $choice == "$cur"* ]] && COMPREPLY+=("$prefix$choice")
        done
    fi
    return 0
}
complete -o default -o filenames -F _quip_models quip
"#;

const FISH: &str = r#"function __quip_model_action
    set -l words (commandline -opc)
    set -l operands
    set -l skip 0
    for arg in $words[2..-1]
        if test $skip = 1
            set skip 0
        else
            switch "$arg"
                case --config-dir --state-dir --tui-mode --destination
                    set skip 1
                case '--config-dir=*' '--state-dir=*' '--tui-mode=*' '--destination=*' --detach
                case '*'
                    set -a operands "$arg"
            end
        end
    end
    test (count $operands) -ge 2; and contains -- "$operands[1]" model models; or return 1
    if set -q argv[1]
        contains -- "$operands[2]" $argv
    else
        test $skip = 0; and test (count $operands) -eq 2; and contains -- "$operands[2]" download install verify
    end
end
complete -c quip -n __quip_model_action -f -a '@models@'
complete -c quip -n '__quip_model_action download' -l model -x -a '@models@'
complete -c quip -n '__quip_model_action download install' -l destination -x -a '(__fish_complete_directories)'
"#;

const MARKER: &str = "# Quip model completions";
const MAX_PROFILE: u64 = 1024 * 1024;

// Installation is an explicit setup choice. Keep existing bytes, permissions
// and user edits. An embedded script needs no subprocess or PATH lookup when
// a new shell starts, including on machines where Quip was later removed.
fn install(home: &Path, shell: Shell) -> io::Result<bool> {
    if !home.is_absolute() || home.canonicalize()? != home {
        return Err(io::Error::other(
            "expected an absolute, physical home directory",
        ));
    }
    let path = shell.profile(home);
    let mut parts = path.strip_prefix(home).unwrap().iter();
    let name = parts.next_back().unwrap();
    let directory = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = File::from(open(home, directory, Mode::empty())?);
    check_owner(&dir.metadata()?)?;
    for part in parts {
        match mkdirat(&dir, part, Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        dir = File::from(openat(&dir, part, directory, Mode::empty())?);
        check_owner(&dir.metadata()?)?;
    }

    let mut flags =
        OFlags::RDWR | OFlags::APPEND | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    match statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode).is_file() => {}
        Ok(_) => return Err(io::Error::other("expected a regular shell profile")),
        Err(rustix::io::Errno::NOENT) => flags |= OFlags::CREATE | OFlags::EXCL,
        Err(error) => return Err(error.into()),
    }
    let file = File::from(openat(&dir, name, flags, Mode::from_raw_mode(0o600))?);
    with_profile_lock(&file, || append_script(&file, &dir, name, shell))
}

fn with_profile_lock(file: &File, edit: impl FnOnce() -> io::Result<bool>) -> io::Result<bool> {
    file.try_lock().map_err(|err| match err {
        TryLockError::WouldBlock => io::Error::other("shell profile is in use"),
        TryLockError::Error(err) => err,
    })?;
    let result = edit();
    // A concurrent fork can retain this open description until exec.
    // Release the lock even when setup finds the script already installed.
    file.unlock()?;
    result
}

fn append_script(
    mut file: &File,
    dir: &File,
    name: &std::ffi::OsStr,
    shell: Shell,
) -> io::Result<bool> {
    let meta = file.metadata()?;
    check_owner(&meta)?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > MAX_PROFILE {
        return Err(io::Error::other(
            "expected a regular shell profile of at most 1 MiB without hard links",
        ));
    }
    let mut body = String::new();
    (&mut file)
        .take(MAX_PROFILE + 1)
        .read_to_string(&mut body)?;
    let script = script(shell);
    if body.contains(&script) {
        return Ok(false);
    }
    if body.lines().any(|line| line == MARKER) || (shell == Shell::Fish && !body.is_empty()) {
        return Err(io::Error::other("preserving existing Quip completions"));
    }
    let current = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let opened = rustix::fs::fstat(file)?;
    if current.st_dev != opened.st_dev
        || current.st_ino != opened.st_ino
        || meta.len() != body.len() as u64
        || file.metadata()?.modified()? != meta.modified()?
    {
        return Err(io::Error::other("shell profile changed during setup"));
    }
    let separator = if body.is_empty() { "" } else { "\n\n" };
    let block = format!("{separator}{MARKER}\n{script}");
    if meta.len() + block.len() as u64 > MAX_PROFILE {
        return Err(io::Error::other("shell profile would exceed 1 MiB"));
    }
    if let Err(error) = file
        .write_all(block.as_bytes())
        .and_then(|()| file.sync_all())
    {
        rollback_append(file, body.as_bytes(), block.as_bytes())?;
        return Err(error);
    }
    Ok(true)
}

/// A short write can leave an unfinished function in a startup file.
/// Only undo our append while the locked file still contains that prefix.
fn rollback_append(file: &File, original: &[u8], block: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let size = file.metadata()?.len();
    if size <= original.len() as u64 || size > (original.len() + block.len()) as u64 {
        return Ok(());
    }
    let mut current = vec![0; size as usize];
    file.read_exact_at(&mut current, 0)?;
    if let Some(suffix) = current.strip_prefix(original)
        && block.starts_with(suffix)
        && file.metadata()?.len() == size
    {
        file.set_len(original.len() as u64)?;
        file.sync_all()?;
    }
    Ok(())
}

fn check_owner(meta: &std::fs::Metadata) -> io::Result<()> {
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o022 != 0 {
        return Err(io::Error::other(
            "expected a shell profile writable only by its owner",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    #[test]
    fn scripts_include_the_catalog_for_download_and_verification() {
        for (name, shell) in [
            ("bash", Shell::Bash),
            ("zsh", Shell::Zsh),
            ("fish", Shell::Fish),
        ] {
            assert_eq!(Shell::detect(&Path::new("/bin").join(name)), Some(shell));
            let text = script(shell);
            assert!(!text.contains("@models@"));
            for model in MODEL_CATALOG {
                assert!(text.contains(model.id));
            }
            for word in ["models", "download", "verify", "destination"] {
                assert!(text.contains(word));
            }
        }
        assert_eq!(Shell::detect(Path::new("/bin/sh")), None);
    }

    #[test]
    fn installed_shells_find_model_ids_around_global_options() {
        // No profile or Quip executable is needed. Bash exposes the function's
        // replies directly, and Fish has a noninteractive completion command.
        // For Zsh, capture the arguments handed to the interactive completer.
        let home = tempfile::tempdir().unwrap();
        for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
            let mut program = String::new();
            let options: &[&str] = match shell {
                Shell::Bash => &["--noprofile", "--norc"],
                Shell::Zsh => {
                    program.push_str("compdef() { :; }\n_files() { :; }\n");
                    &["-f"]
                }
                Shell::Fish => &["--no-config"],
            };
            program.push_str(&script(shell));
            for (line, action) in [
                ("quip model download", "download"),
                (
                    "quip --config-dir config models download --model",
                    "download",
                ),
                ("quip --config-dir=config model install --detach", "install"),
                ("quip models --config-dir config verify", "verify"),
                ("quip model --config-dir=config download", "download"),
                ("quip models install --config-dir config", "install"),
                ("quip model verify --config-dir=config", "verify"),
                (
                    "quip --state-dir state models --tui-mode regular download --destination dir",
                    "download",
                ),
            ] {
                let example = match shell {
                    Shell::Bash => {
                        // Cover Bash's default word break at '=' as well as
                        // a single joined option when it is disabled.
                        let words = line
                            .replace("verify --config-dir=config", "verify --config-dir = config");
                        format!(
                            "COMP_WORDS=({words} '')\nCOMP_CWORD=$((${{#COMP_WORDS[@]}}-1))\n\
                             _quip_models\nprintf '%s\\n' \"${{COMPREPLY[@]}}\"\n"
                        )
                    }
                    Shell::Zsh => format!(
                        "_arguments() {{\n\
                            [[ $words[1] == {action} && $CURRENT == $#words ]] || return 1\n\
                            [[ \"$*\" == *'--config-dir='* ]] || return 1\n\
                            print -r -- \"$@\"\n\
                         }}\nwords=({line} '')\nCURRENT=$#words\n_quip_models\n"
                    ),
                    Shell::Fish => format!("complete -C '{line} '\n"),
                };
                let result = std::process::Command::new(shell.name())
                    .env_clear()
                    .env("HOME", home.path())
                    .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                    .current_dir(home.path())
                    .args(options)
                    .arg("-c")
                    .arg(format!("{program}{example}"))
                    .output();
                let output = match result {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                    result => result.unwrap(),
                };
                assert!(output.status.success(), "{shell:?} {line}: {output:?}");
                let replies = String::from_utf8(output.stdout).unwrap();
                for model in MODEL_CATALOG {
                    assert!(replies.contains(model.id), "{shell:?} {line}: {replies:?}");
                }
            }
        }
    }

    #[test]
    fn inherited_file_descriptors_do_not_keep_shell_profiles_busy() {
        let profile = tempfile::NamedTempFile::new().unwrap();
        let other = profile.reopen().unwrap();
        for changed in [true, false] {
            let mut inherited = None;
            let result = with_profile_lock(profile.as_file(), || {
                inherited = Some(profile.as_file().try_clone()?);
                assert!(matches!(other.try_lock(), Err(TryLockError::WouldBlock)));
                Ok(changed)
            });
            assert_eq!(result.unwrap(), changed);
            other.try_lock().unwrap();
            other.unlock().unwrap();
            drop(inherited);
        }
    }

    #[test]
    fn setup_appends_once_without_replacing_user_content() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        for shell in [Shell::Zsh, Shell::Bash, Shell::Fish] {
            let path = shell.profile(&home);
            if shell != Shell::Fish {
                fs::write(&path, b"export MY_SETTING=ok").unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            }
            assert!(shell.install(&home).unwrap());
            let installed = fs::read_to_string(&path).unwrap();
            assert!(installed.ends_with(&script(shell)));
            if shell != Shell::Fish {
                assert!(installed.starts_with("export MY_SETTING=ok\n"));
            }
            assert!(!shell.install(&home).unwrap());
            assert_eq!(fs::read_to_string(&path).unwrap(), installed);
            let edited = format!("{MARKER}\n# my changes\n");
            fs::write(&path, &edited).unwrap();
            assert!(shell.install(&home).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        }
    }

    #[test]
    fn a_short_append_is_undone_without_removing_an_unrelated_edit() {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"original\n# Qu").unwrap();
        rollback_append(&file, b"original", b"\n# Quip").unwrap();
        assert_eq!(file.metadata().unwrap().len(), 8);
        use std::os::unix::fs::FileExt;
        file.write_all_at(b"edit", 8).unwrap();
        rollback_append(&file, b"original", b"\n# Quip").unwrap();
        let mut contents = [0; 12];
        file.read_exact_at(&mut contents, 0).unwrap();
        assert_eq!(&contents, b"originaledit");
    }

    #[test]
    fn setup_leaves_linked_shared_and_busy_profiles_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        let file = Shell::Bash.profile(&home);
        fs::write(&file, b"# profile").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        let alias = Shell::Zsh.profile(&home);
        symlink(&file, &alias).unwrap();
        assert!(Shell::Zsh.install(&home).is_err());
        fs::remove_file(&alias).unwrap();
        fs::hard_link(&file, &alias).unwrap();
        assert!(Shell::Zsh.install(&home).is_err());
        fs::remove_file(alias).unwrap();
        let lock = File::open(&file).unwrap();
        lock.try_lock().unwrap();
        assert!(Shell::Bash.install(&home).is_err());
        drop(lock);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(Shell::Bash.install(&home).is_err());
        assert_eq!(fs::read(file).unwrap(), b"# profile");
        let other = home.join("other");
        fs::create_dir(&other).unwrap();
        symlink(&other, home.join(".config")).unwrap();
        assert!(Shell::Fish.install(&home).is_err());
        assert!(!other.join("fish").exists());
    }
}
