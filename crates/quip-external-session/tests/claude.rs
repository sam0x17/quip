mod support;

use quip_external_session::{
    DiscoveryLimits, Scope,
    claude::{
        MAX_SLUG_LEN, ProjectsDir, SlugError, discover, is_session_id, projects_dir, projects_root,
        slug, slug_for,
        summary::{self, TitleSource},
    },
};
use serde_json::json;
use std::{fs, path::Path};
use support::*;

fn user(id: &str, cwd: &Path, text: &str) -> serde_json::Value {
    json!({"type":"user","uuid":format!("u-{text}"),"sessionId":id,"cwd":cwd,
           "gitBranch":"main","version":"2.1.340","entrypoint":"cli",
           "message":{"role":"user","content":text}})
}

fn assistant(id: &str, cwd: &Path) -> serde_json::Value {
    json!({"type":"assistant","uuid":"a-1","sessionId":id,"cwd":cwd,
           "message":{"role":"assistant","content":[{"type":"text","text":"Done."}]}})
}

#[test]
fn slugs_follow_claude_codes_replacement() {
    assert_eq!(slug_for("/Users/u/my project"), "-Users-u-my-project");
    assert_eq!(slug_for("/w/a.b_c-d"), "-w-a-b-c-d");
    // NFD input is composed first, so the accented letter is one character.
    assert_eq!(slug_for("/w/cafe\u{301}"), "-w-caf-");
    assert_eq!(slug_for("/w/caf\u{e9}"), "-w-caf-");
    // Non-ASCII letters are replaced; astral characters count twice (UTF-16).
    assert_eq!(slug_for("/w/\u{65e5}\u{672c}"), "-w---");
    assert_eq!(slug_for("/w/\u{1F600}x"), "-w---x");
    assert!(is_session_id(ID_A));
    assert!(!is_session_id("not-a-session"));
    assert!(!is_session_id(&ID_A.replace('-', "")));
}

#[test]
fn slug_resolves_symlinks_through_realpath() {
    let (_dir, root) = temp();
    let real = root.join("real");
    fs::create_dir(&real).unwrap();
    let link = root.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert_eq!(slug(&link).unwrap(), slug_for(real.to_str().unwrap()));
    assert!(matches!(
        slug(&root.join("missing")),
        Err(SlugError::Canonicalize(_))
    ));
}

#[cfg(target_os = "macos")]
#[test]
fn tmp_is_private_tmp_on_macos() {
    assert_eq!(slug(Path::new("/tmp")).unwrap(), "-private-tmp");
}

#[test]
fn slugs_up_to_200_characters_are_exact_and_longer_ones_reuse_prefixed_dirs() {
    let (_dir, root) = temp();
    let config = root.join("config");
    let base = root.to_str().unwrap().len();

    let exact = root.join("a".repeat(MAX_SLUG_LEN - base - 1));
    fs::create_dir(&exact).unwrap();
    let exact_slug = slug(&exact).unwrap();
    assert_eq!(exact_slug.len(), MAX_SLUG_LEN);
    assert_eq!(
        projects_dir(&config, &exact).unwrap(),
        ProjectsDir::Exact {
            path: projects_root(&config).join(&exact_slug),
            slug: exact_slug,
        }
    );

    let long = root.join("b".repeat(MAX_SLUG_LEN - base));
    fs::create_dir(&long).unwrap();
    let long_slug = slug(&long).unwrap();
    assert_eq!(long_slug.len(), MAX_SLUG_LEN + 1);
    let prefix = format!("{}-", &long_slug[..MAX_SLUG_LEN]);
    assert_eq!(
        projects_dir(&config, &long).unwrap(),
        ProjectsDir::Unresolved {
            prefix: prefix.clone()
        }
    );
    assert!(
        projects_dir(&config, &long)
            .unwrap()
            .candidates()
            .is_empty()
    );

    let first = projects_root(&config).join(format!("{prefix}x1y2"));
    let second = projects_root(&config).join(format!("{prefix}z3"));
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();
    // The bare prefix is not a hashed directory.
    fs::create_dir_all(projects_root(&config).join(&prefix)).unwrap();
    let dir = projects_dir(&config, &long).unwrap();
    assert!(dir.shared());
    assert_eq!(dir.candidates(), vec![first, second]);
}

#[test]
fn titles_follow_the_picker_order() {
    let cwd = Path::new("/w/demo");
    let first = user(ID_A, cwd, "First real prompt");
    let lines = |extra: &[serde_json::Value]| {
        let mut all = vec![first.to_string().into_bytes()];
        all.extend(extra.iter().map(|line| line.to_string().into_bytes()));
        all
    };
    let title = |lines: &[Vec<u8>]| {
        summary::summarize_lines(lines.iter().map(Vec::as_slice), std::iter::empty())
            .title
            .unwrap()
    };
    assert_eq!(
        title(&lines(&[])),
        ("First real prompt".into(), TitleSource::FirstPrompt)
    );
    let summary_line = json!({"type":"summary","summary":"Old summary","leafUuid":"x"});
    let last = json!({"type":"last-prompt","lastPrompt":"Most recent prompt","sessionId":ID_A});
    let ai = json!({"type":"ai-title","aiTitle":"Generated title","sessionId":ID_A});
    let custom = json!({"type":"custom-title","customTitle":"  My\n title ","sessionId":ID_A});
    assert_eq!(
        title(&lines(std::slice::from_ref(&summary_line))).1,
        TitleSource::Summary
    );
    assert_eq!(
        title(&lines(&[summary_line.clone(), last.clone()])).1,
        TitleSource::LastPrompt
    );
    assert_eq!(
        title(&lines(&[ai.clone(), summary_line.clone(), last.clone()])).1,
        TitleSource::AiTitle
    );
    assert_eq!(
        title(&lines(&[custom, ai, summary_line, last])),
        ("My title".into(), TitleSource::CustomTitle)
    );
}

#[test]
fn the_first_prompt_skips_harness_lines() {
    let cwd = Path::new("/w/demo");
    let lines = [
        json!({"type":"session-owner","ownerAccountId":"SENTINEL-OWNER-ID","uuid":"o"}),
        json!({"type":"user","uuid":"m","isMeta":true,"cwd":cwd,"message":{"role":"user","content":"meta text"}}),
        json!({"type":"user","uuid":"c","cwd":cwd,"message":{"role":"user","content":"<command-name>/clear</command-name>"}}),
        json!({"type":"user","uuid":"r","cwd":cwd,"message":{"role":"user",
               "content":[{"type":"tool_result","tool_use_id":"t","content":"output"}]}}),
        json!({"type":"user","uuid":"k","isCompactSummary":true,"cwd":cwd,"message":{"role":"user","content":"compact"}}),
        json!({"type":"user","uuid":"g","cwd":cwd,"message":{"role":"user",
               "content":[{"type":"image","source":{}},{"type":"text","text":"Genuine\tprompt"}]}}),
    ];
    let bytes: Vec<Vec<u8>> = lines
        .iter()
        .map(|line| line.to_string().into_bytes())
        .collect();
    let summary = summary::summarize_lines(bytes.iter().map(Vec::as_slice), std::iter::empty());
    assert_eq!(summary.first_prompt.as_deref(), Some("Genuine prompt"));
    assert_eq!(summary.cwd.as_deref(), Some("/w/demo"));
    assert!(summary.has_chain && !summary.sidechain);
    assert!(!format!("{summary:?}").contains("SENTINEL-OWNER-ID"));
}

#[test]
fn discovery_by_id_prefers_the_newest_copy() {
    let (_dir, root) = temp();
    let config = root.join("config");
    let projects = projects_root(&config);
    let older = projects.join("-w-one").join(format!("{ID_A}.jsonl"));
    let newer = projects.join("-w-two").join(format!("{ID_A}.jsonl"));
    write_lines(&older, &[user(ID_A, Path::new("/w/one"), "hello")]);
    write_lines(&newer, &[user(ID_A, Path::new("/w/two"), "hello")]);
    set_mtime(&older, 1_000);
    set_mtime(&newer, 2_000);
    let found = discover::find_by_id(&config, ID_A, DiscoveryLimits::default())
        .unwrap()
        .unwrap();
    assert_eq!(found.newest.path, newer);
    assert_eq!(found.newest.project_dir, "-w-two");
    assert_eq!(found.others.len(), 1);
    assert_eq!(found.others[0].path, older);
    assert!(
        discover::find_by_id(&config, ID_B, DiscoveryLimits::default())
            .unwrap()
            .is_none()
    );
    assert!(
        discover::find_by_id(&config, "../../etc/passwd", DiscoveryLimits::default())
            .unwrap()
            .is_none()
    );
}

#[test]
fn listing_is_newest_first_and_skips_subagents_and_empty_files() {
    let (_dir, root) = temp();
    let config = root.join("config");
    let work = root.join("work");
    fs::create_dir(&work).unwrap();
    let dir = projects_root(&config).join(slug(&work).unwrap());
    let a = dir.join(format!("{ID_A}.jsonl"));
    let b = dir.join(format!("{ID_B}.jsonl"));
    let side = dir.join(format!("{ID_C}.jsonl"));
    let empty = dir.join(format!("{ID_D}.jsonl"));
    write_lines(&a, &[user(ID_A, &work, "older"), assistant(ID_A, &work)]);
    write_lines(&b, &[user(ID_B, &work, "newer")]);
    write_lines(
        &side,
        &[
            json!({"type":"user","uuid":"s","isSidechain":true,"cwd":work,
                  "message":{"role":"user","content":"subagent"}}),
        ],
    );
    write_lines(
        &empty,
        &[json!({"type":"file-history-snapshot","messageId":"m"})],
    );
    // Subagent transcripts sit one level deeper and are never visited.
    write_lines(
        &dir.join(ID_A).join("subagents").join("agent-1.jsonl"),
        &[user(ID_A, &work, "nested")],
    );
    // Not a session id, and a symlink: both skipped.
    write_lines(&dir.join("notes.jsonl"), &[user(ID_A, &work, "notes")]);
    std::os::unix::fs::symlink(&a, dir.join("55555555-5555-4555-8555-555555555555.jsonl")).unwrap();
    for (path, time) in [(&a, 1_000), (&b, 2_000), (&side, 3_000), (&empty, 4_000)] {
        set_mtime(path, time);
    }

    let listing = discover::list(
        &config,
        &Scope::Cwd(work.clone()),
        10,
        DiscoveryLimits::default(),
    )
    .unwrap();
    let ids: Vec<_> = listing
        .sessions
        .iter()
        .map(|s| s.file.session_id.as_str())
        .collect();
    assert_eq!(ids, [ID_B, ID_A]);
    assert!(!listing.truncated);
    assert_eq!(listing.skipped_symlinks, 1);
    assert_eq!(
        listing.sessions[0].summary.title.as_ref().unwrap().0,
        "newer"
    );
    assert_eq!(
        listing.sessions[0].summary.git_branch.as_deref(),
        Some("main")
    );
    assert_eq!(listing.searched, vec![dir.clone()]);

    let limited = discover::list(&config, &Scope::All, 1, DiscoveryLimits::default()).unwrap();
    assert_eq!(limited.sessions.len(), 1);
    assert!(limited.truncated);

    let latest = discover::latest_for_cwd(&config, &work, DiscoveryLimits::default())
        .unwrap()
        .unwrap();
    assert_eq!(latest.file.session_id, ID_B);

    // A store with no projects directory lists nothing.
    let none = discover::list(
        &root.join("empty"),
        &Scope::All,
        10,
        DiscoveryLimits::default(),
    )
    .unwrap();
    assert!(none.sessions.is_empty());
}

#[test]
fn long_slug_directories_are_filtered_by_recorded_cwd() {
    let (_dir, root) = temp();
    let config = root.join("config");
    let base = root.to_str().unwrap().len();
    let mine = root.join(format!("{}x", "c".repeat(MAX_SLUG_LEN - base)));
    let theirs = root.join(format!("{}y", "c".repeat(MAX_SLUG_LEN - base)));
    fs::create_dir(&mine).unwrap();
    fs::create_dir(&theirs).unwrap();
    let prefix = &slug(&mine).unwrap()[..MAX_SLUG_LEN];
    assert_eq!(prefix, &slug(&theirs).unwrap()[..MAX_SLUG_LEN]);
    let shared = projects_root(&config).join(format!("{prefix}-abc"));
    write_lines(
        &shared.join(format!("{ID_A}.jsonl")),
        &[user(ID_A, &mine, "mine")],
    );
    write_lines(
        &shared.join(format!("{ID_B}.jsonl")),
        &[user(ID_B, &theirs, "theirs")],
    );
    let listing =
        discover::list(&config, &Scope::Cwd(mine), 10, DiscoveryLimits::default()).unwrap();
    let ids: Vec<_> = listing
        .sessions
        .iter()
        .map(|s| s.file.session_id.as_str())
        .collect();
    assert_eq!(ids, [ID_A]);
}

#[test]
fn scan_limits_bound_the_listing() {
    let (_dir, root) = temp();
    let config = root.join("config");
    let dir = projects_root(&config).join("-w");
    for (index, id) in [ID_A, ID_B, ID_C].into_iter().enumerate() {
        let path = dir.join(format!("{id}.jsonl"));
        write_lines(&path, &[user(id, Path::new("/w"), "p")]);
        set_mtime(&path, 1_000 + index as u64);
    }
    let limits = DiscoveryLimits {
        max_scans: 2,
        ..DiscoveryLimits::default()
    };
    let listing = discover::list(&config, &Scope::All, 10, limits).unwrap();
    assert_eq!(listing.sessions.len(), 2);
    assert!(listing.bounded && !listing.truncated);
    let limits = DiscoveryLimits {
        max_files: 1,
        ..DiscoveryLimits::default()
    };
    let listing = discover::list(&config, &Scope::All, 10, limits).unwrap();
    assert_eq!(listing.sessions.len(), 1);
    assert!(listing.bounded && !listing.truncated);
}

#[test]
fn truncated_means_another_session_would_have_been_listed() {
    let (_dir, root) = temp();
    let config = root.join("config");
    let work = root.join("work");
    fs::create_dir(&work).unwrap();
    let dir = projects_root(&config).join(slug(&work).unwrap());
    let shown = dir.join(format!("{ID_A}.jsonl"));
    write_lines(&shown, &[user(ID_A, &work, "shown")]);
    // An older subagent file and an older file with no conversation: neither
    // would be listed.
    let side = dir.join(format!("{ID_B}.jsonl"));
    write_lines(
        &side,
        &[
            json!({"type":"user","uuid":"s","isSidechain":true,"cwd":work,
                  "message":{"role":"user","content":"subagent"}}),
        ],
    );
    let empty = dir.join(format!("{ID_C}.jsonl"));
    write_lines(&empty, &[json!({"type":"file-history-snapshot"})]);
    set_mtime(&shown, 3_000);
    set_mtime(&side, 2_000);
    set_mtime(&empty, 1_000);
    let limits = DiscoveryLimits::default();
    for scope in [Scope::Cwd(work.clone()), Scope::All] {
        let listing = discover::list(&config, &scope, 1, limits).unwrap();
        assert_eq!(listing.sessions.len(), 1);
        assert!(!listing.truncated && !listing.bounded, "{scope:?}");
    }
    let older = dir.join(format!("{ID_D}.jsonl"));
    write_lines(&older, &[user(ID_D, &work, "older")]);
    set_mtime(&older, 500);
    let listing = discover::list(&config, &Scope::Cwd(work), 1, limits).unwrap();
    assert_eq!(listing.sessions.len(), 1);
    assert!(listing.truncated && !listing.bounded);
}

#[test]
fn symlinks_below_projects_are_skipped_by_every_lookup() {
    let (_dir, root) = temp();
    let config = root.join("config");
    let work = root.join("work");
    fs::create_dir_all(&config).unwrap();
    fs::create_dir(&work).unwrap();
    let disk = root.join("disk/projects");
    let moved = disk.join(slug(&work).unwrap());
    write_lines(
        &moved.join(format!("{ID_A}.jsonl")),
        &[user(ID_A, &work, "moved")],
    );
    let limits = DiscoveryLimits::default();
    let lookups = || {
        let folder = discover::list(&config, &Scope::Cwd(work.clone()), 10, limits).unwrap();
        let all = discover::list(&config, &Scope::All, 10, limits).unwrap();
        let by_id = discover::find_by_id(&config, ID_A, limits).unwrap();
        (folder, all, by_id)
    };

    // `projects/` itself moved to another disk behind a symlink is followed.
    std::os::unix::fs::symlink(&disk, projects_root(&config)).unwrap();
    let (folder, all, by_id) = lookups();
    assert_eq!(folder.sessions.len(), 1);
    assert_eq!(all.sessions.len(), 1);
    assert!(by_id.is_some());
    assert_eq!((folder.skipped_symlinks, all.skipped_symlinks), (0, 0));

    // A symlinked slug directory below it is skipped by all three lookups.
    fs::remove_file(projects_root(&config)).unwrap();
    fs::create_dir(projects_root(&config)).unwrap();
    std::os::unix::fs::symlink(&moved, projects_root(&config).join(slug(&work).unwrap())).unwrap();
    let (folder, all, by_id) = lookups();
    assert!(folder.sessions.is_empty() && all.sessions.is_empty());
    assert!(by_id.is_none());
    assert_eq!((folder.skipped_symlinks, all.skipped_symlinks), (1, 1));
}

#[test]
fn folders_that_share_a_slug_list_only_their_own_sessions() {
    let (_dir, root) = temp();
    let config = root.join("config");
    let dashed = root.join("a-b");
    let nested = root.join("a/b");
    fs::create_dir_all(&dashed).unwrap();
    fs::create_dir_all(nested.join("sub")).unwrap();
    assert_eq!(slug(&dashed).unwrap(), slug(&nested).unwrap());
    let dir = projects_root(&config).join(slug(&nested).unwrap());
    let theirs = dir.join(format!("{ID_A}.jsonl"));
    write_lines(&theirs, &[user(ID_A, &dashed, "dashed")]);
    // Started in a/b; the agent later changed into a/b/sub, and only that
    // later folder is in the scanned lines.
    let below = dir.join(format!("{ID_B}.jsonl"));
    write_lines(&below, &[user(ID_B, &nested.join("sub"), "below")]);
    let unknown = dir.join(format!("{ID_C}.jsonl"));
    write_lines(
        &unknown,
        &[json!({"type":"user","uuid":"u","sessionId":ID_C,
                 "message":{"role":"user","content":"no folder"}})],
    );
    set_mtime(&theirs, 3_000);
    set_mtime(&below, 2_000);
    set_mtime(&unknown, 1_000);
    let limits = DiscoveryLimits::default();
    let ids = |cwd: &Path| -> Vec<String> {
        discover::list(&config, &Scope::Cwd(cwd.to_path_buf()), 10, limits)
            .unwrap()
            .sessions
            .into_iter()
            .map(|s| s.file.session_id)
            .collect()
    };
    assert_eq!(ids(&nested), [ID_B, ID_C]);
    assert_eq!(ids(&dashed), [ID_A, ID_C]);
    let latest = discover::latest_for_cwd(&config, &nested, limits)
        .unwrap()
        .unwrap();
    assert_eq!(latest.file.session_id, ID_B);
    // The whole store still lists all three.
    let all = discover::list(&config, &Scope::All, 10, limits).unwrap();
    assert_eq!(all.sessions.len(), 3);
}
