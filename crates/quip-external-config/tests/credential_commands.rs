//! Credential commands (EP §4.1.4, §4.2.5, §4.3.4, §4.4): real processes for
//! the run rules (process group, timeout, `cwd`, `PATH`, standard error) and
//! a manual clock and scripted runner for the cache rules (TTL, JWT `exp`,
//! rejection, single flight, the failure cutoff). Every value is a sentinel.
#![cfg(feature = "credentials")]

mod support;

use quip_external_config::{
    EnvView, Secret,
    command::{
        self, Clock, CommandCredential, CommandFailure, CommandKind, CommandSpec, CredentialCache,
        DEFAULT_TTL, FailureKind, HELPER_ATTEMPTS, MAX_CREDENTIAL_BYTES, MAX_STDERR_BYTES, Runner,
    },
    scrub::Scrubber,
};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Barrier, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use support::sentinel::Sentinel;

const FAKE_ANT: &str = include_str!("../../../fixtures/fake-cli/ant");

/// A home directory, canonical so `pwd -P` compares equal on macOS.
struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn env(&self, more: &[(&str, &str)]) -> EnvView {
        let mut env = EnvView::from_vars([("HOME", self.path()), ("PATH", "/usr/bin:/bin".into())]);
        for (name, value) in more {
            env = env.with(*name, *value);
        }
        env
    }

    /// Writes an executable script and waits until it can run: a fork by
    /// another test thread can hold the write open for a moment (ETXTBSY).
    fn script(&self, relative: &str, body: &str) -> PathBuf {
        let path = self.path().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        for _ in 0..200 {
            match std::process::Command::new(&path)
                .arg("--settle")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
            {
                Err(error) if error.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                _ => break,
            }
        }
        path
    }
}

fn helper(home: &Home, command: &str, env: &EnvView) -> CommandSpec {
    CommandSpec::claude_helper(
        &Secret::new(command),
        "user settings",
        env,
        DEFAULT_TTL,
        &Scrubber::default(),
    )
    .unwrap_or_else(|refusal| panic!("refused {refusal:?} in {}", home.path().display()))
}

fn output(result: Result<Secret, CommandFailure>) -> String {
    let secret = result.unwrap_or_else(|failure| panic!("failed: {failure}"));
    // Tests may read the value; only the HTTP layer may expose it in Quip.
    #[allow(clippy::disallowed_methods)]
    secret.expose().to_owned()
}

#[test]
fn a_helper_runs_in_home_with_only_absolute_path_entries() {
    let home = Home::new();
    let good = tempfile::tempdir().unwrap();
    let good_bin = good.path().canonicalize().unwrap();
    std::fs::write(
        good_bin.join("get-key"),
        "#!/bin/sh\necho from-absolute-entry\n",
    )
    .unwrap();
    std::fs::set_permissions(
        good_bin.join("get-key"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    // A repository could plant these where relative entries would find
    // them: in the working folder itself and in `bin/` under it.
    home.script("get-key", "#!/bin/sh\necho planted-dot\n");
    home.script("bin/get-key", "#!/bin/sh\necho planted-relative\n");
    let path = format!(".::bin:{}:/usr/bin:/bin", good_bin.display());
    let env = home.env(&[("PATH", &path)]);
    let spec = helper(&home, "get-key", &env);
    assert_eq!(spec.cwd(), home.path());
    assert_eq!(
        spec.env().get("PATH"),
        Some(format!("{}:/usr/bin:/bin", good_bin.display()).as_str())
    );
    assert_eq!(output(command::run(&spec)), "from-absolute-entry");

    // With nothing absolute left, the fallback PATH applies, never the
    // working folder.
    let env = home.env(&[("PATH", ".:bin:")]);
    let failure = command::run(&helper(&home, "get-key", &env)).unwrap_err();
    assert_eq!(failure.kind, FailureKind::Exit(127));

    let spec = helper(&home, "pwd -P", &home.env(&[]));
    assert_eq!(
        output(command::run(&spec)),
        home.path().display().to_string()
    );
}

#[test]
fn a_relative_helper_is_refused_and_home_is_required() {
    let home = Home::new();
    let env = home.env(&[]);
    for relative in ["./get-key", "bin/get-key --json"] {
        let refused = CommandSpec::claude_helper(
            &Secret::new(relative),
            "user settings",
            &env,
            DEFAULT_TTL,
            &Scrubber::default(),
        );
        assert_eq!(
            refused.err(),
            Some(command::HelperRefusal::Relative),
            "{relative}"
        );
    }
    let no_home = EnvView::from_vars([("PATH", "/bin")]);
    let refused = CommandSpec::claude_helper(
        &Secret::new("get-key"),
        "user settings",
        &no_home,
        DEFAULT_TTL,
        &Scrubber::default(),
    );
    assert_eq!(refused.err(), Some(command::HelperRefusal::NoHome));
}

#[test]
fn stdin_is_null_and_child_session_variables_are_gone() {
    let home = Home::new();
    let env = home.env(&[
        ("CLAUDECODE", "1"),
        ("CLAUDE_CODE_CHILD_X", "1"),
        ("KEEP", "kept"),
    ]);
    // `cat` reads /dev/null and ends at once; a terminal or pipe would hang.
    let spec = helper(
        &home,
        "cat; echo ${CLAUDECODE-unset}-${CLAUDE_CODE_CHILD_X-unset}-$KEEP",
        &env,
    );
    assert_eq!(output(command::run(&spec)), "unset-unset-kept");
}

#[test]
fn the_timeout_kills_the_whole_process_group() {
    let home = Home::new();
    let pid_file = home.path().join("child.pid");
    let spec = helper(
        &home,
        &format!("sleep 30 & echo $! > '{}'; sleep 30", pid_file.display()),
        &home.env(&[]),
    )
    .with_timeout(Duration::from_millis(400));
    let started = Instant::now();
    let failure = command::run(&spec).unwrap_err();
    assert_eq!(
        failure.kind,
        FailureKind::TimedOut(Duration::from_millis(400))
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let pid = rustix::process::Pid::from_raw(pid).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while rustix::process::test_kill_process(pid).is_ok() {
        assert!(
            Instant::now() < deadline,
            "the helper's background child survived the timeout"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_background_child_holding_the_pipe_ends_at_the_deadline() {
    let home = Home::new();
    let spec = helper(&home, "echo token-value-123; sleep 30 &", &home.env(&[]))
        .with_timeout(Duration::from_millis(400));
    let started = Instant::now();
    let failure = command::run(&spec).unwrap_err();
    assert!(matches!(failure.kind, FailureKind::TimedOut(_)));
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn failures_keep_one_scrubbed_stderr_line_and_never_the_output() {
    let home = Home::new();
    let printed = Sentinel::new();
    let token = Sentinel::new();
    let known = Sentinel::new();
    let env = home.env(&[("MY_API_TOKEN", token.as_str())]);
    let known_env = EnvView::from_vars([("SETTINGS_TOKEN", known.as_str())]);
    let scrubber = Scrubber::from_env(&known_env);
    let script = format!(
        "echo {printed}; echo; echo \"denied for {printed} with $MY_API_TOKEN and {known}\" >&2; \
         echo second line >&2; exit 2",
        printed = printed.as_str(),
        known = known.as_str(),
    );
    let spec = CommandSpec::claude_helper(
        &Secret::new(&script),
        "user settings",
        &env,
        DEFAULT_TTL,
        &scrubber,
    )
    .unwrap();
    let failure = command::run(&spec).unwrap_err();
    assert_eq!(failure.kind, FailureKind::Exit(2));
    let line = failure.stderr.clone().unwrap();
    assert!(
        line.starts_with("denied for <redacted> with <redacted> and <redacted>"),
        "{line}"
    );
    assert!(!line.contains("second line"));
    let (code, text) = command::failure_reason(&spec, &failure);
    assert_eq!(code, "claude.helper_failed");
    for sentinel in [&printed, &token, &known] {
        sentinel.assert_absent(
            "the failure",
            format!("{failure:?} {failure} {text} {spec:?}"),
        );
    }

    // A long stderr is cut to 512 bytes after scrubbing.
    let spec = helper(&home, "printf 'x%.0s' $(seq 1 3000) >&2; exit 1", &env);
    let failure = command::run(&spec).unwrap_err();
    assert!(failure.stderr.unwrap().len() <= MAX_STDERR_BYTES);
}

#[test]
fn empty_large_and_binary_output_fail() {
    let home = Home::new();
    let env = home.env(&[]);
    let run = |script: &str| command::run(&helper(&home, script, &env)).unwrap_err().kind;
    assert_eq!(run("echo '   '"), FailureKind::Empty);
    assert_eq!(
        run(&format!(
            "head -c {} /dev/zero | tr '\\0' a",
            MAX_CREDENTIAL_BYTES + 10
        )),
        FailureKind::TooLarge
    );
    assert_eq!(run("printf '\\377\\376key'"), FailureKind::NotUtf8);
    // Trimmed, with an inner space kept.
    assert_eq!(
        output(command::run(&helper(&home, "printf '  a b  \\n'", &env))),
        "a b"
    );
}

#[test]
fn a_codex_command_takes_its_arguments_and_cwd_and_a_path_under_cwd() {
    let home = Home::new();
    let cwd = home.path().join("codex-home");
    std::fs::create_dir(&cwd).unwrap();
    home.script(
        "codex-home/bin/token",
        "#!/bin/sh\nprintf '%s|%s|%s\\n' \"$1\" \"$2\" \"$(pwd -P)\"\n",
    );
    let env = home.env(&[]);
    let spec = CommandSpec::codex_auth(
        "gateway",
        &Secret::new("bin/token"),
        &[Secret::new("--audience"), Secret::new("a b")],
        cwd.clone(),
        Duration::from_secs(5),
        Some(Duration::from_secs(300)),
        &env,
        &Scrubber::default(),
    );
    assert_eq!(spec.kind(), CommandKind::CodexAuth);
    assert_eq!(
        output(command::run(&spec)),
        format!("--audience|a b|{}", cwd.display())
    );
    assert_eq!(spec.label(), "the auth command of model_providers.gateway");

    // A bare name is looked up on the sanitized PATH; a missing one is
    // NotFound.
    let missing = CommandSpec::codex_auth(
        "gateway",
        &Secret::new("quip-no-such-token-command"),
        &[],
        cwd,
        Duration::from_secs(5),
        None,
        &env,
        &Scrubber::default(),
    );
    assert_eq!(
        command::run(&missing).unwrap_err().kind,
        FailureKind::NotFound
    );

    // A failure names the command and keeps one line of its stderr.
    let failing = CommandSpec::codex_auth(
        "gateway",
        &Secret::new("/bin/sh"),
        &[
            Secret::new("-c"),
            Secret::new("echo 'token service unavailable' >&2; exit 2"),
        ],
        home.path(),
        Duration::from_secs(5),
        None,
        &env,
        &Scrubber::default(),
    );
    let failure = command::run(&failing).unwrap_err();
    assert_eq!(failure.attempts, 1);
    let (code, text) = command::failure_reason(&failing, &failure);
    assert_eq!(code, "codex.auth_command_failed");
    assert_eq!(
        text,
        "The auth command of model_providers.gateway failed (exited with status 2: token \
         service unavailable), so Quip has no token to send. Codex would fail the same way; \
         fix the command in your Codex configuration."
    );
}

#[test]
fn the_fake_ant_runs_from_home_with_exactly_its_three_arguments() {
    let home = Home::new();
    let bin = home.path().join("bin");
    home.script("bin/ant", FAKE_ANT);
    let log = home.path().join("fake-cli.log");
    let token = Sentinel::new();
    let env = home.env(&[
        ("PATH", &format!("{}:/usr/bin:/bin", bin.display())),
        ("FAKE_CLI_LOG", log.to_str().unwrap()),
        ("FAKE_ANT_TOKEN", token.as_str()),
    ]);
    let spec = CommandSpec::ant(&env, &Scrubber::default()).unwrap();
    assert_eq!(spec.kind(), CommandKind::AntToken);
    assert_eq!(output(command::run(&spec)), token.as_str());
    let logged = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        logged.lines().last().unwrap(),
        format!(
            "ant\tPWD={}\tauth print-credentials --access-token",
            home.path().display()
        )
    );

    let failing = home.env(&[
        ("PATH", &format!("{}:/usr/bin:/bin", bin.display())),
        ("FAKE_ANT_FAIL", "not signed in; run ant auth login"),
    ]);
    let spec = CommandSpec::ant(&failing, &Scrubber::default()).unwrap();
    let failure = command::run(&spec).unwrap_err();
    let (code, text) = command::failure_reason(&spec, &failure);
    assert_eq!(code, "claude.ant_failed");
    assert_eq!(
        text,
        "`ant auth print-credentials --access-token` failed (exited with status 1: not signed \
         in; run ant auth login). Run `ant auth login` to sign in again, or set \
         ANTHROPIC_API_KEY."
    );
}

/// A clock the test moves by hand.
struct ManualClock {
    start: Instant,
    offset: Mutex<Duration>,
    wall: Mutex<SystemTime>,
}

impl ManualClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            start: Instant::now(),
            offset: Mutex::default(),
            wall: Mutex::new(UNIX_EPOCH + Duration::from_secs(1_800_000_000)),
        })
    }

    fn advance(&self, by: Duration) {
        *self.offset.lock().unwrap() += by;
        *self.wall.lock().unwrap() += by;
    }

    fn wall_secs(&self) -> u64 {
        self.wall
            .lock()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        self.start + *self.offset.lock().unwrap()
    }

    fn wall(&self) -> SystemTime {
        *self.wall.lock().unwrap()
    }
}

/// A runner that answers from a script of results and counts its runs.
struct Script {
    runs: AtomicU32,
    answers: Mutex<Vec<Result<String, FailureKind>>>,
    delay: Duration,
}

impl Script {
    fn new(answers: Vec<Result<String, FailureKind>>) -> Arc<Self> {
        Self::slow(answers, Duration::ZERO)
    }

    fn slow(answers: Vec<Result<String, FailureKind>>, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            runs: AtomicU32::new(0),
            answers: Mutex::new(answers),
            delay,
        })
    }

    fn runs(&self) -> u32 {
        self.runs.load(Ordering::SeqCst)
    }

    fn runner(self: &Arc<Self>) -> Arc<Runner> {
        let script = Arc::clone(self);
        Arc::new(move |_spec: &CommandSpec| {
            std::thread::sleep(script.delay);
            let index = script.runs.fetch_add(1, Ordering::SeqCst) as usize;
            let answers = script.answers.lock().unwrap();
            match answers.get(index).or(answers.last()).unwrap() {
                Ok(value) => Ok(Secret::new(value)),
                Err(kind) => Err(CommandFailure {
                    kind: *kind,
                    attempts: 1,
                    stderr: Some("helper said no".into()),
                }),
            }
        })
    }
}

fn spec_of(kind: CommandKind, ttl: Option<Duration>) -> CommandSpec {
    let env = EnvView::from_vars([("HOME", "/home/u"), ("PATH", "/bin")]);
    let scrubber = Scrubber::default();
    match kind {
        CommandKind::ClaudeHelper => CommandSpec::claude_helper(
            &Secret::new("get-key"),
            "user settings",
            &env,
            ttl.unwrap_or(DEFAULT_TTL),
            &scrubber,
        )
        .unwrap(),
        CommandKind::CodexAuth => CommandSpec::codex_auth(
            "gateway",
            &Secret::new("/bin/token"),
            &[],
            PathBuf::from("/home/u/.codex"),
            Duration::from_secs(5),
            ttl,
            &env,
            &scrubber,
        ),
        CommandKind::AntToken => CommandSpec::ant(&env, &scrubber).unwrap(),
    }
}

fn value(credential: &CommandCredential) -> String {
    let fresh = credential.current().unwrap();
    #[allow(clippy::disallowed_methods)]
    fresh.secret.expose().to_owned()
}

fn jwt(exp: u64) -> String {
    use base64::Engine as _;
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(format!(r#"{{"exp":{exp},"sub":"quip-test"}}"#));
    format!("eyJhbGciOiJub25lIn0.{payload}.c2lnbmF0dXJl")
}

#[test]
fn a_value_is_reused_for_its_ttl_and_then_run_again() {
    let clock = ManualClock::new();
    let script = Script::new(vec![Ok("first-value".into()), Ok("second-value".into())]);
    let cache = CredentialCache::with(clock.clone(), script.runner());
    let credential = cache.credential(Arc::new(spec_of(
        CommandKind::ClaudeHelper,
        Some(Duration::from_secs(60)),
    )));
    assert_eq!(value(&credential), "first-value");
    clock.advance(Duration::from_secs(59));
    assert_eq!(value(&credential), "first-value");
    assert_eq!(script.runs(), 1);
    clock.advance(Duration::from_secs(1));
    assert_eq!(value(&credential), "second-value");
    assert_eq!(script.runs(), 2);

    // Another handle on the same spec shares the entry and its value.
    let again = cache.credential(Arc::new(spec_of(
        CommandKind::ClaudeHelper,
        Some(Duration::from_secs(60)),
    )));
    assert!(again.same_entry(&credential));
    assert_eq!(value(&again), "second-value");
    assert_eq!(script.runs(), 2);

    // The same command with another refresh interval or timeout, as two
    // Codex providers can configure it, keeps its own value.
    let codex = || spec_of(CommandKind::CodexAuth, Some(Duration::from_secs(60)));
    assert_eq!(codex().key(), codex().key());
    for other in [
        spec_of(CommandKind::CodexAuth, Some(Duration::from_secs(120))),
        spec_of(CommandKind::CodexAuth, None),
        codex().with_timeout(Duration::from_secs(9)),
    ] {
        assert_ne!(other.key(), codex().key());
    }
}

#[test]
fn a_jwt_is_run_again_once_its_exp_passes_for_the_helper_and_ant_only() {
    for kind in [
        CommandKind::ClaudeHelper,
        CommandKind::AntToken,
        CommandKind::CodexAuth,
    ] {
        let clock = ManualClock::new();
        let now = clock.wall_secs();
        let script = Script::new(vec![Ok(jwt(now + 30)), Ok(jwt(now + 600))]);
        let cache = CredentialCache::with(clock.clone(), script.runner());
        let credential = cache.credential(Arc::new(spec_of(kind, Some(DEFAULT_TTL))));
        assert_eq!(value(&credential), jwt(now + 30));
        clock.advance(Duration::from_secs(29));
        assert_eq!(value(&credential), jwt(now + 30), "{kind:?}");
        clock.advance(Duration::from_secs(1));
        let expected = if kind.honours_jwt_expiry() {
            jwt(now + 600)
        } else {
            jwt(now + 30)
        };
        assert_eq!(value(&credential), expected, "{kind:?}");
    }
}

#[test]
fn without_a_refresh_interval_only_a_rejection_runs_it_again() {
    let clock = ManualClock::new();
    let script = Script::new(vec![Ok("first-value".into()), Ok("second-value".into())]);
    let cache = CredentialCache::with(clock.clone(), script.runner());
    let credential = cache.credential(Arc::new(spec_of(CommandKind::CodexAuth, None)));
    let first = credential.current().unwrap();
    clock.advance(Duration::from_secs(86_400));
    assert_eq!(value(&credential), "first-value");
    credential.reject(first.generation);
    let second = credential.current().unwrap();
    assert_ne!(second.generation, first.generation);
    assert_eq!(value(&credential), "second-value");
    // A late rejection of the old value keeps the new one.
    credential.reject(first.generation);
    assert_eq!(value(&credential), "second-value");
    assert_eq!(script.runs(), 2);
}

#[test]
fn concurrent_requests_share_one_run() {
    let clock = ManualClock::new();
    let script = Script::slow(vec![Ok("shared-value".into())], Duration::from_millis(150));
    let cache = Arc::new(CredentialCache::with(clock, script.runner()));
    let spec = Arc::new(spec_of(CommandKind::ClaudeHelper, None));
    let barrier = Arc::new(Barrier::new(8));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let credential = cache.credential(Arc::clone(&spec));
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                value(&credential)
            })
        })
        .collect();
    for thread in threads {
        assert_eq!(thread.join().unwrap(), "shared-value");
    }
    assert_eq!(script.runs(), 1);
}

#[test]
fn concurrent_requests_share_one_failed_refresh() {
    let script = Script::slow(vec![Err(FailureKind::Exit(1))], Duration::from_millis(50));
    let cache = Arc::new(CredentialCache::with(ManualClock::new(), script.runner()));
    let spec = Arc::new(spec_of(CommandKind::ClaudeHelper, None));
    let barrier = Arc::new(Barrier::new(4));
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let credential = cache.credential(Arc::clone(&spec));
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                credential.current().unwrap_err()
            })
        })
        .collect();
    for thread in threads {
        assert_eq!(thread.join().unwrap().attempts, HELPER_ATTEMPTS);
    }
    assert_eq!(script.runs(), HELPER_ATTEMPTS);
}

#[test]
fn a_helper_stops_after_three_failures_in_a_row_and_the_next_refresh_tries_again() {
    let script = Script::new(vec![
        Err(FailureKind::Exit(1)),
        Err(FailureKind::TimedOut(Duration::from_secs(60))),
        Err(FailureKind::Exit(2)),
        Err(FailureKind::Exit(1)),
        Ok("recovered-value".into()),
    ]);
    let cache = CredentialCache::with(ManualClock::new(), script.runner());
    let credential = cache.credential(Arc::new(spec_of(CommandKind::ClaudeHelper, None)));
    let failure = credential.current().unwrap_err();
    assert_eq!(failure.attempts, 3);
    assert_eq!(failure.kind, FailureKind::Exit(2));
    assert_eq!(script.runs(), 3);
    let (code, text) = command::failure_reason(credential.spec(), &failure);
    assert_eq!(code, "claude.helper_failed");
    assert_eq!(
        text,
        "apiKeyHelper in user settings failed 3 times in a row (exited with status 2: helper \
         said no). Quip runs it again on your next message; fix the helper, or set \
         ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN in this environment."
    );
    // The next turn's refresh starts a new count: one more failure, then a
    // success within it.
    assert_eq!(value(&credential), "recovered-value");
    assert_eq!(script.runs(), 5);

    // A Codex command and ant run once per refresh, as Codex does.
    for kind in [CommandKind::CodexAuth, CommandKind::AntToken] {
        let script = Script::new(vec![Err(FailureKind::Exit(1))]);
        let cache = CredentialCache::with(ManualClock::new(), script.runner());
        let credential = cache.credential(Arc::new(spec_of(kind, None)));
        assert_eq!(credential.current().unwrap_err().attempts, 1);
        assert_eq!(script.runs(), 1);
    }
}

#[test]
fn recent_values_feed_the_redactor_and_pruning_keeps_what_is_held() {
    let clock = ManualClock::new();
    let first = Sentinel::new();
    let second = Sentinel::new();
    let script = Script::new(vec![
        Ok(first.as_str().to_owned()),
        Ok(second.as_str().to_owned()),
    ]);
    let cache = CredentialCache::with(clock.clone(), script.runner());
    let credential = cache.credential(Arc::new(spec_of(
        CommandKind::ClaudeHelper,
        Some(Duration::from_secs(60)),
    )));
    let fresh = credential.current().unwrap();
    credential.reject(fresh.generation);
    credential.current().unwrap();
    let names = credential.redaction_credentials();
    assert_eq!(
        names.names().collect::<Vec<_>>(),
        ["apiKeyHelper", "apiKeyHelper"]
    );
    assert_eq!(credential.recent().len(), 2);
    for sentinel in [&first, &second] {
        sentinel.assert_absent(
            "the debug forms",
            format!("{credential:?} {names:?} {fresh:?}"),
        );
    }
    cache.prune();
    assert_eq!(cache.len(), 1, "a held entry stays");
    drop(credential);
    cache.prune();
    assert_eq!(cache.len(), 1, "a fresh value stays until it is stale");
    clock.advance(Duration::from_secs(60));
    cache.prune();
    assert!(cache.is_empty());

    // A rejected value, and a JWT past its `exp`, are stale without a
    // refresh interval.
    let now = clock.wall_secs();
    let script = Script::new(vec![Ok("rejected-value".into()), Ok(jwt(now + 30))]);
    let cache = CredentialCache::with(clock.clone(), script.runner());
    let rejected = cache.credential(Arc::new(spec_of(CommandKind::CodexAuth, None)));
    let fresh = rejected.current().unwrap();
    rejected.reject(fresh.generation);
    drop(rejected);
    let expiring = cache.credential(Arc::new(spec_of(CommandKind::AntToken, None)));
    expiring.current().unwrap();
    drop(expiring);
    cache.prune();
    assert_eq!(cache.len(), 1, "only the JWT is still fresh");
    clock.advance(Duration::from_secs(30));
    cache.prune();
    assert!(cache.is_empty());
}

#[test]
fn real_concurrent_refreshes_run_the_helper_once() {
    let home = Home::new();
    let log = home.path().join("runs.log");
    let spec = Arc::new(helper(
        &home,
        &format!(
            "echo run >> '{}'; sleep 0.2; echo shared-real-value",
            log.display()
        ),
        &home.env(&[]),
    ));
    let cache = Arc::new(CredentialCache::new());
    let threads: Vec<_> = (0..6)
        .map(|_| {
            let credential = cache.credential(Arc::clone(&spec));
            std::thread::spawn(move || value(&credential))
        })
        .collect();
    for thread in threads {
        assert_eq!(thread.join().unwrap(), "shared-real-value");
    }
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
    let standalone = CommandCredential::standalone(helper(&home, "echo alone", &home.env(&[])));
    assert_eq!(value(&standalone), "alone");
    assert!(Path::new(&log).exists());
}
