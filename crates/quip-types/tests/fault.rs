//! The fault facility with and without the `fault-injection` feature.
//!
//! `cargo test -p quip-types` builds this target without the feature, and a
//! workspace test build with it, so CI runs both halves. Tests that install
//! plans give each entry a private scope, except the exclusive-lock test,
//! which alone uses `compaction.after_checkpoint`.

use quip_types::fault::{self, Role};
use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// A private directory under the system temporary directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("quip-fault-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const HELPER_OUTPUT: &str = "QUIP_TYPES_FAULT_HELPER_OUTPUT";

/// Runs `environment_helper` in a new copy of this test binary with
/// `QUIP_FAULTS` set to `plan`, returning its exit code and what it wrote.
fn run_helper(plan: impl AsRef<OsStr>) -> (Option<i32>, Option<String>) {
    let scratch = Scratch::new();
    let output = scratch.path().join("result");
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "environment_helper",
            "--ignored",
            "--test-threads=1",
        ])
        .env(fault::FAULTS_VARIABLE, plan)
        .env_remove(fault::MARKERS_VARIABLE)
        .env(HELPER_OUTPUT, &output)
        .output()
        .unwrap();
    (status.status.code(), fs::read_to_string(&output).ok())
}

#[test]
#[ignore = "launched by the environment plan tests"]
fn environment_helper() {
    let Some(output) = std::env::var_os(HELPER_OUTPUT) else {
        return;
    };
    let result = fault::init_from_env(Role::Cli);
    quip_types::fault_point!("tool.dispatch.after_start");
    fs::write(output, format!("{result:?}")).unwrap();
}

#[test]
fn the_environment_is_read_only_with_the_feature() {
    let (code, written) =
        run_helper("cli:tool.dispatch.after_start=exit:91;cli:no.such.point=pause");
    assert_eq!(code, Some(0));
    let written = written.expect("the helper ran");
    if fault::ENABLED {
        assert!(
            written.starts_with("Err(UnknownPoint { point: \"no.such.point\" })"),
            "{written}"
        );
    } else {
        // The plan is never read: neither the typo nor the exit takes effect.
        assert_eq!(written, "Ok(())");
    }
}

#[cfg(not(feature = "fault-injection"))]
mod without_the_feature {
    use super::*;
    use quip_types::fault::{Action, Errno, FaultPlan};

    #[test]
    fn every_point_is_inert() {
        const { assert!(!fault::ENABLED) };
        assert!(!fault::reserved(OsStr::new("QUIP_FAULTS")));
        assert!(!fault::reserved(OsStr::new("QUIP_FAULT_MARKERS")));
        fault::hit("no.such.point", None, None);
        assert!(fault::io("blob.write.data", None, None).is_none());
        assert!(fault::param("journal.max_page_count", None).is_none());
        // Plans still parse and are checked, so a test can be written before
        // it can run.
        assert_eq!(
            FaultPlan::parse("cli:blob.write.data=error:ENOSPC").unwrap(),
            FaultPlan::new().cli("blob.write.data", Action::Error(Errno::Enospc))
        );
        assert!(FaultPlan::parse("daemon:setup.activate/strated=hang").is_err());
    }

    #[test]
    #[should_panic(expected = "enable quip-types/fault-injection in this crate's dev-dependencies")]
    fn installing_a_plan_panics() {
        let scratch = Scratch::new();
        let _guard = FaultPlan::new()
            .at("blob.write.data", Action::Error(Errno::Enospc))
            .scoped(scratch.path())
            .install();
    }

    #[test]
    #[should_panic(expected = "enable quip-types/fault-injection in this crate's dev-dependencies")]
    fn passing_a_plan_to_a_process_panics() {
        let _ = FaultPlan::new()
            .daemon("tool.dispatch.after_start", Action::Pause)
            .to_env();
    }
}

#[cfg(feature = "fault-injection")]
mod with_the_feature {
    use super::*;
    use quip_types::fault::{
        Action, DEFAULT_EXIT_CODE, Errno, FaultError, FaultPlan, KNOWN_POINTS,
    };
    use std::{
        future::Future,
        io::ErrorKind,
        os::unix::fs::symlink,
        pin::pin,
        sync::{Arc, mpsc},
        task::{Context, Poll, Wake, Waker},
        thread,
        time::{Duration, Instant},
    };

    /// Polls a future on this thread until it completes.
    fn block_on<F: Future>(future: F) -> F::Output {
        struct Unpark(thread::Thread);
        impl Wake for Unpark {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }
        let waker = Waker::from(Arc::new(Unpark(thread::current())));
        let mut context = Context::from_waker(&waker);
        let mut future = pin!(future);
        loop {
            if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
                return value;
            }
            thread::park();
        }
    }

    fn raw(error: Option<std::io::Error>) -> Option<i32> {
        error.map(|error| error.raw_os_error().expect("an operating-system error"))
    }

    #[test]
    fn the_catalog_is_the_failure_matrix_list() {
        const { assert!(fault::ENABLED) };
        assert_eq!(
            KNOWN_POINTS,
            [
                "journal.commit.before",
                "journal.commit.after",
                "journal.max_page_count",
                "first_turn.prepare",
                "first_turn.resolve",
                "blob.write.data",
                "blob.write.before_publish",
                "environment.save.before_rename",
                "settings.write.before_rename",
                "settings.write.after_rename",
                "settings.vanished_grace_ms",
                "setup.activate",
                "setup.restore",
                "tool.dispatch.after_start",
                "tool.settle.after_commit",
                "compaction.after_checkpoint",
                "workspace.integrate.after_bind",
                "workspace.integrate.before_confirm",
            ]
        );
    }

    #[test]
    fn plans_round_trip_through_the_environment_syntax() {
        let text = " daemon:journal.commit.after/append_node=pause@7 ;\
            cli:settings.write.before_rename/settings.toml=error:ENOSPC~/tmp/a dir;\
            daemon:journal.max_page_count=param:8;;\
            cli:tool.settle.after_commit=exit;\
            daemon:setup.activate/started=hang;\
            cli:blob.write.data=delay:250@2~/x=y@z~w";
        let built = FaultPlan::new()
            .daemon("journal.commit.after/append_node", Action::Pause)
            .on_hit(7)
            .cli(
                "settings.write.before_rename/settings.toml",
                Action::Error(Errno::Enospc),
            )
            .scoped("/tmp/a dir")
            .daemon("journal.max_page_count", Action::Param(8))
            .cli("tool.settle.after_commit", Action::Exit(DEFAULT_EXIT_CODE))
            .daemon("setup.activate/started", Action::Hang)
            .cli("blob.write.data", Action::Delay(Duration::from_millis(250)))
            .on_hit(2)
            .scoped("/x=y@z~w");
        assert_eq!(FaultPlan::parse(text).unwrap(), built);

        let markers = Scratch::new();
        let variables = built.clone().markers(markers.path()).to_env();
        assert_eq!(variables.len(), 2);
        assert_eq!(variables[0].0, "QUIP_FAULTS");
        assert_eq!(
            variables[1],
            ("QUIP_FAULT_MARKERS".into(), markers.path().into())
        );
        let rendered = variables[0].1.to_str().unwrap();
        assert_eq!(
            rendered,
            "daemon:journal.commit.after/append_node=pause@7;\
             cli:settings.write.before_rename/settings.toml=error:ENOSPC~/tmp/a dir;\
             daemon:journal.max_page_count=param:8;\
             cli:tool.settle.after_commit=exit:86;\
             daemon:setup.activate/started=hang;\
             cli:blob.write.data=delay:250@2~/x=y@z~w"
        );
        assert_eq!(FaultPlan::parse(rendered).unwrap(), built);
        assert_eq!(FaultPlan::new().to_env().len(), 1);
    }

    #[test]
    fn unknown_points_unsupported_actions_and_malformed_entries_are_rejected() {
        let error = FaultPlan::parse("daemon:journal.comit.after=pause").unwrap_err();
        assert_eq!(
            error,
            FaultError::UnknownPoint {
                point: "journal.comit.after".into()
            }
        );
        assert!(
            error
                .to_string()
                .contains("journal.commit.after, journal.max_page_count"),
            "{error}"
        );
        for (entry, action) in [
            ("cli:tool.dispatch.after_start=hang", "hang"),
            (
                "cli:tool.dispatch.after_start=error:EIO",
                "fail with an error",
            ),
            ("cli:blob.write.data=pause", "pause"),
            ("cli:environment.save.before_rename=exit", "exit"),
            ("daemon:setup.restore=pause", "pause"),
            ("daemon:journal.commit.before=param:1", "supply a parameter"),
            ("daemon:journal.max_page_count=delay:5", "delay"),
            ("daemon:first_turn.prepare=error:EIO", "fail with an error"),
            ("daemon:first_turn.resolve=delay:5", "delay"),
        ] {
            let error = FaultPlan::parse(entry).unwrap_err();
            assert!(
                matches!(&error, FaultError::Unsupported { action: found, .. } if *found == action),
                "{entry}: {error:?}"
            );
        }
        for (entry, reason) in [
            (
                "tool.dispatch.after_start=pause",
                "expected role:point=action",
            ),
            (
                "worker:tool.dispatch.after_start=pause",
                "the role must be daemon or cli",
            ),
            (
                "cli:tool.dispatch.after_start",
                "expected role:point=action",
            ),
            ("cli:tool.dispatch.after_start=stop", "the action must be"),
            (
                "cli:blob.write.data=error:ENOENT",
                "the error must be ENOSPC",
            ),
            (
                "cli:tool.dispatch.after_start=exit:x",
                "the exit code must be a whole number from 1 to 255",
            ),
            (
                "cli:tool.dispatch.after_start=exit:0",
                "the exit code must be a whole number from 1 to 255",
            ),
            (
                "cli:tool.dispatch.after_start=exit:256",
                "the exit code must be a whole number from 1 to 255",
            ),
            (
                "cli:tool.dispatch.after_start=exit:-1",
                "the exit code must be a whole number from 1 to 255",
            ),
            ("cli:blob.write.data=delay:-1", "the delay must be"),
            (
                "cli:journal.max_page_count=param:-1",
                "the parameter must be",
            ),
            (
                "cli:tool.dispatch.after_start=pause@0",
                "the hit must be a whole number",
            ),
            (
                "cli:tool.dispatch.after_start=pause@x",
                "the hit must be a whole number",
            ),
            (
                "cli:tool.dispatch.after_start=pause~relative",
                "the scope must be an absolute path",
            ),
            (
                "cli:tool.dispatch.after_start/=pause",
                "a qualifier must be non-empty",
            ),
        ] {
            match FaultPlan::parse(entry) {
                Err(FaultError::Invalid {
                    entry: found,
                    reason: why,
                }) => {
                    assert_eq!(found, entry.trim());
                    assert!(why.starts_with(reason), "{entry}: {why}");
                }
                other => panic!("{entry}: {other:?}"),
            }
        }
    }

    #[test]
    #[should_panic(expected = "unknown fault point \"tool.dispatch\"")]
    fn builders_panic_on_an_unknown_point() {
        let _ = FaultPlan::new().at("tool.dispatch", Action::Pause);
    }

    #[test]
    #[should_panic(expected = "fault point tool.dispatch.after_start cannot hang")]
    fn builders_panic_on_an_unsupported_action() {
        let _ = FaultPlan::new().daemon("tool.dispatch.after_start", Action::Hang);
    }

    #[test]
    fn qualifiers_must_be_ones_the_points_call_sites_pass() {
        // Command kinds and file names are open sets; setup steps are fixed.
        for entry in [
            "daemon:journal.commit.before/append_node=pause",
            "daemon:first_turn.prepare=delay:5",
            "daemon:first_turn.resolve=error:EIO",
            "daemon:journal.commit.after/agent.send_mail=exit",
            "cli:settings.write.before_rename/settings.toml=error:EIO",
            "cli:settings.write.after_rename/receipt-1.json=pause",
        ] {
            assert!(FaultPlan::parse(entry).is_ok(), "{entry}");
        }
        for step in [
            "saved",
            "stopped",
            "legacy_parked",
            "settings_applied",
            "installed",
            "started",
            "ready",
            "cutover_committed",
        ] {
            let _ = FaultPlan::new().daemon(&format!("setup.activate/{step}"), Action::Hang);
        }
        for step in [
            "marked",
            "stopped",
            "settings_restored",
            "legacy_restored",
            "install_restored",
            "started",
        ] {
            let _ = FaultPlan::new().daemon(&format!("setup.restore/{step}"), Action::Hang);
        }

        for (entry, point, qualifier) in [
            (
                "cli:tool.dispatch.after_start/typo=exit",
                "tool.dispatch.after_start",
                "typo",
            ),
            (
                "daemon:journal.max_page_count/x=param:8",
                "journal.max_page_count",
                "x",
            ),
            (
                "daemon:first_turn.prepare/x=delay:5",
                "first_turn.prepare",
                "x",
            ),
            (
                "daemon:first_turn.resolve/x=error:EIO",
                "first_turn.resolve",
                "x",
            ),
            (
                "cli:blob.write.before_publish/digest=pause",
                "blob.write.before_publish",
                "digest",
            ),
        ] {
            let error = FaultPlan::parse(entry).unwrap_err();
            assert_eq!(
                error,
                FaultError::Unqualified {
                    point,
                    qualifier: qualifier.into()
                },
                "{entry}"
            );
            assert_eq!(
                error.to_string(),
                format!(
                    "fault point {point} takes no qualifier, so {point}/{qualifier} would never \
                     fire"
                )
            );
        }
        let error = FaultPlan::parse("daemon:setup.activate/strated=hang").unwrap_err();
        assert!(
            matches!(
                &error,
                FaultError::UnknownQualifier { point: "setup.activate", qualifier, .. }
                    if qualifier == "strated"
            ),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "fault point setup.activate has no qualifier \"strated\"; its qualifiers are saved, \
             stopped, legacy_parked, settings_applied, installed, started, ready, \
             cutover_committed"
        );
        let error = FaultPlan::parse("daemon:setup.restore/ready=error:EIO").unwrap_err();
        assert!(
            error.to_string().ends_with(
                "its qualifiers are marked, stopped, settings_restored, legacy_restored, \
                 install_restored, started"
            ),
            "{error}"
        );
    }

    #[test]
    #[should_panic(expected = "fault point setup.restore has no qualifier \"saved\"")]
    fn builders_panic_on_a_qualifier_the_point_never_sees() {
        let _ = FaultPlan::new().daemon("setup.restore/saved", Action::Hang);
    }

    #[test]
    #[should_panic(expected = "fault point compaction.after_checkpoint takes no qualifier")]
    fn builders_panic_on_a_qualifier_for_an_unqualified_point() {
        let _ = FaultPlan::new().at("compaction.after_checkpoint/x", Action::Pause);
    }

    #[test]
    fn exit_codes_run_from_1_to_255() {
        for code in [1, 86, 255] {
            assert_eq!(
                FaultPlan::parse(&format!("cli:tool.dispatch.after_start=exit:{code}")).unwrap(),
                FaultPlan::new().cli("tool.dispatch.after_start", Action::Exit(code))
            );
        }
    }

    #[test]
    #[should_panic(
        expected = "invalid fault entry \"tool.dispatch.after_start\": the exit code must be a \
                    whole number from 1 to 255"
    )]
    fn builders_panic_on_an_exit_code_that_would_read_as_success() {
        let _ = FaultPlan::new().cli("tool.dispatch.after_start", Action::Exit(256));
    }

    #[test]
    #[should_panic(expected = "has no scope")]
    fn in_process_plans_need_a_scope() {
        let _guard = FaultPlan::new()
            .at("blob.write.data", Action::Error(Errno::Eio))
            .install();
    }

    #[test]
    #[should_panic(expected = "an environment plan gives every entry a role")]
    fn environment_plans_need_roles() {
        let _ = FaultPlan::new()
            .at("blob.write.data", Action::Error(Errno::Eio))
            .to_env();
    }

    #[test]
    #[should_panic(
        expected = "scope \"/tmp/quip fault \" must be UTF-8 without ';' or trailing whitespace"
    )]
    fn environment_plans_refuse_a_scope_that_parsing_would_trim() {
        // Parsing trims each entry, so this scope would come back as
        // "/tmp/quip fault" and match another directory's sites.
        let _ = FaultPlan::new()
            .cli("tool.dispatch.after_start", Action::Pause)
            .scoped("/tmp/quip fault ")
            .to_env();
    }

    #[test]
    #[should_panic(expected = "must be UTF-8 without ';' or trailing whitespace")]
    fn environment_plans_refuse_a_scope_with_a_separator() {
        let _ = FaultPlan::new()
            .cli("tool.dispatch.after_start", Action::Pause)
            .scoped("/tmp/a;b")
            .to_env();
    }

    #[test]
    fn error_numbers_are_the_platform_errors() {
        for (errno, name) in [
            (Errno::Enospc, "ENOSPC"),
            (Errno::Eio, "EIO"),
            (Errno::Edquot, "EDQUOT"),
            (Errno::Eacces, "EACCES"),
        ] {
            assert_eq!(errno.name(), name);
            assert_eq!(errno.to_io_error().raw_os_error(), Some(errno.raw()));
            assert_eq!(
                FaultPlan::parse(&format!("cli:blob.write.data=error:{name}")).unwrap(),
                FaultPlan::new().cli("blob.write.data", Action::Error(errno))
            );
        }
        let enospc = Errno::Enospc.to_io_error();
        assert_eq!(enospc.kind(), ErrorKind::StorageFull);
        assert!(
            enospc.to_string().contains("No space left on device"),
            "{enospc}"
        );
        assert_eq!(Errno::Edquot.to_io_error().kind(), ErrorKind::QuotaExceeded);
        assert_eq!(
            Errno::Eacces.to_io_error().kind(),
            ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn only_the_plan_variables_are_reserved() {
        assert!(fault::reserved(OsStr::new("QUIP_FAULTS")));
        assert!(fault::reserved(OsStr::new("QUIP_FAULT_MARKERS")));
        for name in ["QUIP_FAULT", "QUIP_FAULTS_X", "quip_faults", "PATH", ""] {
            assert!(!fault::reserved(OsStr::new(name)), "{name}");
        }
    }

    #[test]
    fn scoped_faults_fire_only_under_their_scope_from_any_thread() {
        let inside = Scratch::new();
        let outside = Scratch::new();
        let guard = FaultPlan::new()
            .at("blob.write.data", Action::Error(Errno::Enospc))
            .scoped(inside.path())
            .install();
        let target = inside.path().join("blobs/.partial-1");
        let elsewhere = outside.path().join("blobs/.partial-1");
        let (sender, receiver) = mpsc::channel();
        thread::scope(|scope| {
            for site in [target.clone(), elsewhere.clone()] {
                let sender = sender.clone();
                scope.spawn(move || {
                    let error = raw(fault::io("blob.write.data", None, Some(&site)));
                    sender.send((site, error)).unwrap();
                });
            }
        });
        drop(sender);
        let mut results: Vec<_> = receiver.iter().collect();
        results.sort();
        let mut expected = vec![(target, Some(28)), (elsewhere, None)];
        expected.sort();
        assert_eq!(results, expected);
        // A scope-less call site never matches a scoped entry.
        assert!(fault::io("blob.write.data", None, None).is_none());
        // The out-of-scope and scope-less calls did not count.
        assert_eq!(guard.hits("blob.write.data"), 1);
    }

    #[test]
    fn scopes_match_through_symbolic_links_and_missing_files() {
        let scratch = Scratch::new();
        let real = scratch.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = scratch.path().join("link");
        symlink(&real, &link).unwrap();
        let canonical_real = fs::canonicalize(&real).unwrap();
        let canonical_link_view = fs::canonicalize(&link).unwrap();
        assert_eq!(canonical_real, canonical_link_view);

        // An entry scoped through the link matches a site that names the real
        // directory, and the other way round, even for files not yet created.
        let _through_link = FaultPlan::new()
            .at("settings.write.before_rename", Action::Error(Errno::Eio))
            .scoped(&link)
            .install();
        let _through_real = FaultPlan::new()
            .at("settings.write.after_rename", Action::Error(Errno::Eacces))
            .scoped(&real)
            .install();
        assert_eq!(
            raw(fault::io(
                "settings.write.before_rename",
                Some("settings.toml"),
                Some(&canonical_real.join("not yet/settings.toml"))
            )),
            Some(5)
        );
        assert_eq!(
            raw(fault::io(
                "settings.write.after_rename",
                Some("settings.toml"),
                Some(&link.join("settings.toml"))
            )),
            Some(13)
        );
        // A sibling whose name merely starts with the scope's name is outside.
        let sibling = scratch.path().join("real-other");
        fs::create_dir(&sibling).unwrap();
        assert!(
            fault::io(
                "settings.write.after_rename",
                Some("settings.toml"),
                Some(&sibling)
            )
            .is_none()
        );
    }

    #[test]
    fn a_site_path_that_climbs_out_of_the_scope_is_outside_it() {
        let scratch = Scratch::new();
        let inside = scratch.path().join("inside");
        let outside = scratch.path().join("outside");
        fs::create_dir_all(inside.join("sub")).unwrap();
        fs::create_dir(&outside).unwrap();
        let _guard = FaultPlan::new()
            .at("blob.write.data", Action::Error(Errno::Eio))
            .scoped(&inside)
            .install();
        let fires = |site: PathBuf| fault::io("blob.write.data", None, Some(&site)).is_some();
        // Each of these starts with the scope as written.
        assert!(!fires(inside.join("../outside/blob")));
        assert!(!fires(inside.join("../outside/missing/blob")));
        assert!(!fires(inside.join("../not-yet/blob")));
        assert!(!fires(inside.join("missing/../../outside/blob")));
        assert!(!fires(inside.join("sub/../../outside")));
        // These climb but stay inside, through existing and missing
        // directories alike.
        assert!(fires(inside.join("sub/../blob")));
        assert!(fires(inside.join("missing/../blob")));
        assert!(fires(inside.join("missing/deeper/../../sub/blob")));
        assert!(fires(outside.join("../inside/blob")));
    }

    #[test]
    fn qualifiers_and_hit_numbers_select_calls() {
        let scratch = Scratch::new();
        let site = scratch.path();
        let guard = FaultPlan::new()
            .at(
                "journal.commit.before/append_node",
                Action::Error(Errno::Enospc),
            )
            .on_hit(2)
            .scoped(site)
            .at(
                "journal.commit.before/rename_session",
                Action::Error(Errno::Eio),
            )
            .scoped(site)
            .install();
        let commit = |kind: Option<&str>| raw(fault::io("journal.commit.before", kind, Some(site)));
        assert_eq!(commit(Some("append_node")), None);
        assert_eq!(commit(Some("rename_session")), Some(5));
        assert_eq!(commit(Some("create_session")), None);
        assert_eq!(commit(Some("append_node")), Some(28));
        assert_eq!(commit(Some("append_node")), None);
        assert_eq!(commit(Some("rename_session")), Some(5));
        // Three append_node matches and two rename_session matches.
        assert_eq!(guard.hits("journal.commit.before"), 5);
        assert_eq!(guard.hits("journal.commit.after"), 0);
    }

    #[test]
    fn an_unqualified_entry_matches_every_qualifier_and_params_are_supplied() {
        let scratch = Scratch::new();
        let site = scratch.path().join("journal.sqlite3");
        let guard = FaultPlan::new()
            .at(
                "journal.commit.after",
                Action::Delay(Duration::from_millis(1)),
            )
            .scoped(scratch.path())
            .at("journal.max_page_count", Action::Param(8))
            .scoped(scratch.path())
            .install();
        for kind in ["append_node", "agent.send_mail"] {
            assert!(fault::io("journal.commit.after", Some(kind), Some(&site)).is_none());
        }
        assert_eq!(guard.hits("journal.commit.after"), 2);
        assert_eq!(fault::param("journal.max_page_count", Some(&site)), Some(8));
        assert_eq!(fault::param("journal.max_page_count", None), None);
    }

    #[test]
    fn dropping_the_guard_removes_its_entries() {
        let scratch = Scratch::new();
        let site = scratch.path().join("environments");
        let guard = FaultPlan::new()
            .at(
                "environment.save.before_rename",
                Action::Error(Errno::Edquot),
            )
            .scoped(scratch.path())
            .install();
        assert!(fault::io("environment.save.before_rename", None, Some(&site)).is_some());
        drop(guard);
        assert!(fault::io("environment.save.before_rename", None, Some(&site)).is_none());
    }

    #[test]
    fn delays_wait_before_the_site_continues() {
        let scratch = Scratch::new();
        let _guard = FaultPlan::new()
            .at(
                "tool.settle.after_commit",
                Action::Delay(Duration::from_millis(50)),
            )
            .scoped(scratch.path())
            .install();
        let started = Instant::now();
        quip_types::fault_point!("tool.settle.after_commit", scope = scratch.path());
        assert!(started.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    fn asynchronous_sites_delay_fail_and_hang_with_a_marker() {
        let scratch = Scratch::new();
        let markers = scratch.path().join("markers");
        fs::create_dir(&markers).unwrap();
        let state = scratch.path().join("state");
        let _guard = FaultPlan::new()
            .markers(&markers)
            .at(
                "setup.activate/saved",
                Action::Delay(Duration::from_millis(30)),
            )
            .scoped(&state)
            .at("setup.activate/stopped", Action::Error(Errno::Eio))
            .scoped(&state)
            .at("setup.restore/marked", Action::Hang)
            .scoped(&state)
            .install();
        let started = Instant::now();
        assert!(
            block_on(fault::io_async(
                "setup.activate",
                Some("saved"),
                Some(&state)
            ))
            .is_none()
        );
        assert!(started.elapsed() >= Duration::from_millis(30));
        assert_eq!(
            raw(block_on(fault::io_async(
                "setup.activate",
                Some("stopped"),
                Some(&state)
            ))),
            Some(5)
        );

        let hang = fault::io_async("setup.restore", Some("marked"), Some(&state));
        let mut hang = pin!(hang);
        let mut context = Context::from_waker(Waker::noop());
        assert!(hang.as_mut().poll(&mut context).is_pending());
        assert!(hang.as_mut().poll(&mut context).is_pending());
        let marker = markers.join(format!("setup.restore.{}.reached", std::process::id()));
        assert!(marker.is_file(), "no hang marker at {marker:?}");
    }

    #[test]
    #[should_panic(
        expected = "fault point blob.write.data accepts actions that fault_point! cannot perform"
    )]
    fn a_site_that_cannot_perform_its_points_actions_panics() {
        fault::hit("blob.write.data", None, None);
    }

    #[test]
    #[should_panic(
        expected = "fault point journal.commit.before needs a non-empty qualifier at every call site"
    )]
    fn a_site_that_omits_its_points_qualifier_panics() {
        let _ = fault::io("journal.commit.before", None, None);
    }

    #[test]
    #[should_panic(
        expected = "fault point tool.dispatch.after_start takes no qualifier, but a call site \
                    passed \"x\""
    )]
    fn a_site_that_qualifies_an_unqualified_point_panics() {
        quip_types::fault_point!("tool.dispatch.after_start", "x");
    }

    #[test]
    #[should_panic(expected = "fault point setup.activate has no qualifier \"strated\"")]
    fn a_site_naming_an_unknown_step_panics() {
        let _ = block_on(fault::io_async("setup.activate", Some("strated"), None));
    }

    #[test]
    #[should_panic(expected = "fault site names unknown point \"blob.write\"")]
    fn a_site_naming_an_unknown_point_panics() {
        let _ = fault::io("blob.write", None, None);
    }

    #[test]
    fn the_fault_io_macro_returns_the_injected_error() {
        fn save(site: &Path) -> std::io::Result<&'static str> {
            quip_types::fault_io!(
                "settings.write.before_rename",
                "settings.toml",
                scope = site
            );
            Ok("published")
        }
        let scratch = Scratch::new();
        let _guard = FaultPlan::new()
            .at(
                "settings.write.before_rename/settings.toml",
                Action::Error(Errno::Enospc),
            )
            .on_hit(1)
            .scoped(scratch.path())
            .install();
        let error = save(scratch.path()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::StorageFull);
        assert_eq!(save(scratch.path()).unwrap(), "published");
    }

    #[test]
    fn exclusive_plans_may_be_unscoped_and_wait_for_each_other() {
        let first = FaultPlan::new()
            .at(
                "compaction.after_checkpoint",
                Action::Delay(Duration::from_millis(1)),
            )
            .install_exclusive();
        quip_types::fault_point!("compaction.after_checkpoint");
        assert_eq!(first.hits("compaction.after_checkpoint"), 1);
        let (sender, receiver) = mpsc::channel();
        let waiter = thread::spawn(move || {
            let second = FaultPlan::new()
                .at(
                    "compaction.after_checkpoint",
                    Action::Delay(Duration::from_millis(1)),
                )
                .install_exclusive();
            sender.send(()).unwrap();
            drop(second);
        });
        assert!(
            receiver.recv_timeout(Duration::from_millis(100)).is_err(),
            "a second exclusive plan was installed while the first was active"
        );
        drop(first);
        receiver.recv_timeout(Duration::from_secs(10)).unwrap();
        waiter.join().unwrap();
    }

    #[test]
    fn environment_plans_apply_only_to_their_role() {
        let (code, written) = run_helper("cli:tool.dispatch.after_start=exit:91");
        assert_eq!((code, written), (Some(91), None));
        let (code, written) = run_helper("daemon:tool.dispatch.after_start=exit:91");
        assert_eq!((code, written.as_deref()), (Some(0), Some("Ok(())")));
        let (code, written) = run_helper("cli:tool.dispatch.after_start=exit:91@2");
        assert_eq!((code, written.as_deref()), (Some(0), Some("Ok(())")));
    }

    #[test]
    fn an_environment_plan_that_is_not_utf_8_is_refused() {
        use std::os::unix::ffi::OsStrExt;
        let (code, written) = run_helper(OsStr::from_bytes(b"cli:tool.dispatch.after_start=\xff"));
        assert_eq!(
            (code, written.as_deref()),
            (Some(0), Some("Err(NotUnicode)"))
        );
        // The caller names the variable.
        assert_eq!(
            FaultError::NotUnicode.to_string(),
            "the plan is not valid UTF-8"
        );
    }

    #[test]
    fn an_environment_plan_with_a_qualifier_no_site_passes_is_refused() {
        // The entry is for the other role, and is checked all the same.
        let (code, written) = run_helper("daemon:journal.max_page_count/x=param:8");
        assert_eq!(code, Some(0));
        let written = written.expect("the helper ran");
        assert!(
            written.starts_with("Err(Unqualified { point: \"journal.max_page_count\""),
            "{written}"
        );
    }
}
