mod support;

use quip_external_session::{
    DiscoveryLimits, LocalDateTime, Scope,
    codex::{
        archived_root,
        discover::{self, CodexTitleSource},
        filename::{date_dir, parse_rollout_file_name, rollout_file_name},
        index, is_contextual_fragment, is_injected, request_text, session_index_path,
        sessions_root, summary,
    },
};
use serde_json::json;
use std::{fs, path::Path};
use support::*;

fn meta(thread: &str, cwd: &Path) -> serde_json::Value {
    json!({"timestamp":"2026-12-09T14:00:00.000Z","type":"session_meta","payload":{
        "id":thread,"timestamp":"2026-12-09T14:00:00.000Z","cwd":cwd,"originator":"codex_cli_rs",
        "cli_version":"0.175.0","model_provider":"openai","source":"cli",
        "creator_account_id":"SENTINEL-ACCOUNT","creator_user_id":"SENTINEL-USER",
        "base_instructions":{"text":"SENTINEL-INSTRUCTIONS"},
        "git":{"branch":"main","commit_hash":"abc"}}})
}

fn user_item(text: &str) -> serde_json::Value {
    json!({"timestamp":"2026-12-09T14:00:01.000Z","type":"response_item","payload":{
        "type":"message","role":"user","content":[{"type":"input_text","text":text}]}})
}

fn turn_context(model: &str) -> serde_json::Value {
    json!({"timestamp":"2026-12-09T14:00:01.000Z","type":"turn_context","payload":{
        "cwd":"/w","approval_policy":"never","permission_profile":"x","model":model}})
}

fn rollout(home: &Path, day: &str, stamp: &str, thread: &str) -> std::path::PathBuf {
    sessions_root(home)
        .join(day)
        .join(format!("rollout-{stamp}-{thread}.jsonl"))
}

fn summarize(lines: &[serde_json::Value]) -> summary::RolloutSummary {
    let bytes: Vec<Vec<u8>> = lines
        .iter()
        .map(|line| line.to_string().into_bytes())
        .collect();
    summary::summarize_lines(bytes.iter().map(Vec::as_slice), std::iter::empty())
}

#[test]
fn rollout_file_names_parse_and_render() {
    let name =
        parse_rollout_file_name(&format!("rollout-2026-12-09T15-47-03-{THREAD_A}.jsonl")).unwrap();
    assert_eq!(
        name.local,
        LocalDateTime {
            year: 2026,
            month: 12,
            day: 9,
            hour: 15,
            minute: 47,
            second: 3
        }
    );
    assert_eq!(name.thread_id, THREAD_A);
    assert_eq!(name.rollout_id, None);
    assert!(!name.compressed);

    let rewritten = parse_rollout_file_name(&format!(
        "rollout-2026-12-09T15-47-03-{THREAD_A}_r2.jsonl.zst"
    ))
    .unwrap();
    assert_eq!(rewritten.rollout_id.as_deref(), Some("r2"));
    assert!(rewritten.compressed);

    for bad in [
        format!("rollout-2026-13-09T15-47-03-{THREAD_A}.jsonl"),
        format!("rollout-2026-02-30T15-47-03-{THREAD_A}.jsonl"),
        format!("rollout-2026-12-09T24-00-00-{THREAD_A}.jsonl"),
        format!("rollout-2026-12-09 15-47-03-{THREAD_A}.jsonl"),
        format!("rollout-2026-12-09T15-47-03-{THREAD_A}.jsonl.tmp"),
        format!("rollout-2026-12-09T15-47-03-{THREAD_A}_.jsonl"),
        format!("rollout-2026-12-09T15-47-03-{THREAD_A}_a/b.jsonl"),
        "rollout-2026-12-09T15-47-03-not-a-uuid.jsonl".to_owned(),
        format!("session-2026-12-09T15-47-03-{THREAD_A}.jsonl"),
    ] {
        assert!(parse_rollout_file_name(&bad).is_none(), "{bad}");
    }

    // 20:47:03Z written at UTC-5 is named 15:47:03 local time.
    let utc_ms = 1_796_849_223_000; // 2026-12-09T20:47:03Z
    let name = rollout_file_name(utc_ms, -5 * 3600, THREAD_A);
    assert_eq!(
        name,
        format!("rollout-2026-12-09T15-47-03-{THREAD_A}.jsonl")
    );
    let parsed = parse_rollout_file_name(&name).unwrap();
    assert_eq!(date_dir(&parsed.local), Path::new("2026/12/09"));
    // Across midnight the local date is the previous day.
    let name = rollout_file_name(1_796_860_800_000, -5 * 3600, THREAD_A); // 2026-12-10T00:00:00Z
    assert_eq!(
        name,
        format!("rollout-2026-12-09T19-00-00-{THREAD_A}.jsonl")
    );
}

#[test]
fn contextual_fragments_match_as_codex_matches_them() {
    // Markers match without regard to ASCII case; both ends are needed.
    assert!(is_contextual_fragment(
        "  <SUBAGENT_NOTIFICATION>{}</Subagent_Notification>\n"
    ));
    assert!(!is_contextual_fragment("<subagent_notification> started"));
    // Internal context needs a lowercase source name.
    assert!(is_contextual_fragment(
        "<codex_internal_context source=\"memory_2\">\nx\n</codex_internal_context>"
    ));
    assert!(!is_contextual_fragment(
        "<codex_internal_context source=\"Memory\">x</codex_internal_context>"
    ));
    assert!(!is_contextual_fragment(
        "<codex_internal_context source=\"\">x</codex_internal_context>"
    ));
    // External context closes with its own key.
    assert!(is_contextual_fragment("<external_ci>x</external_ci>"));
    assert!(!is_contextual_fragment("<external_ci>x</external_cd>"));
    // A hook prompt needs a run id.
    assert!(is_contextual_fragment(
        "<hook_prompt hook_run_id=\"r1\">x</hook_prompt>"
    ));
    assert!(!is_contextual_fragment(
        "<hook_prompt hook_run_id=\" \">x</hook_prompt>"
    ));
    assert!(!is_contextual_fragment(
        "Warning: apply_patch was requested via exec_command."
    ));
}

#[test]
fn injected_context_is_not_a_prompt() {
    assert!(is_injected("<environment_context>\n<cwd>/w</cwd>"));
    assert!(is_injected("  # AGENTS.md instructions for /w"));
    assert!(is_injected(
        "<codex_internal_context source=\"goal\">continue"
    ));
    assert!(!is_injected("Please fix the build"));
    assert!(is_injected(
        "<user_shell_command>\n<command>ls</command>\n</user_shell_command>"
    ));
    assert_eq!(request_text("ctx\n## My request:\nDo it"), "Do it");
    assert_eq!(request_text("Do it"), "Do it");
}

#[test]
fn summaries_read_only_listing_fields() {
    let summary = summarize(&[
        meta(THREAD_A, Path::new("/w/demo")),
        user_item("<environment_context>\n<cwd>/w</cwd>"),
        user_item("# AGENTS.md instructions for /w"),
        user_item("Context\n## My request:\nFix the parser"),
        turn_context("gpt-test"),
    ]);
    assert!(summary.has_meta);
    assert_eq!(summary.thread_id.as_deref(), Some(THREAD_A));
    assert_eq!(summary.cwd.as_deref(), Some("/w/demo"));
    assert_eq!(summary.model_provider.as_deref(), Some("openai"));
    assert_eq!(summary.source.as_deref(), Some("cli"));
    assert_eq!(summary.git_branch.as_deref(), Some("main"));
    assert_eq!(summary.model.as_deref(), Some("gpt-test"));
    assert_eq!(summary.first_prompt.as_deref(), Some("Fix the parser"));
    assert!(!summary.subagent);
    let debug = format!("{summary:?}");
    assert!(!debug.contains("SENTINEL"), "{debug}");
}

#[test]
fn confirmed_prompts_win_and_subagents_are_detected() {
    let confirmed = summarize(&[
        meta(THREAD_A, Path::new("/w")),
        user_item("<turn_aborted>"),
        user_item("Unconfirmed text"),
        json!({"type":"event_msg","payload":{"type":"item_completed","item":{
            "type":"UserMessage","content":[{"type":"text","text":"Confirmed text"}]}}}),
    ]);
    assert_eq!(confirmed.first_prompt.as_deref(), Some("Confirmed text"));
    let legacy = summarize(&[
        meta(THREAD_A, Path::new("/w")),
        json!({"type":"event_msg","payload":{"type":"user_message","message":"Legacy text","images":[]}}),
    ]);
    assert_eq!(legacy.first_prompt.as_deref(), Some("Legacy text"));

    let mut sub = meta(THREAD_B, Path::new("/w"));
    sub["payload"]["source"] = json!({"subagent":{"thread_spawn":{"parent_thread_id":THREAD_A}}});
    let summary = summarize(&[sub]);
    assert_eq!(summary.source.as_deref(), Some("subagent"));
    assert!(summary.subagent);
    let mut child = meta(THREAD_B, Path::new("/w"));
    child["payload"]["parent_thread_id"] = json!(THREAD_A);
    assert!(summarize(&[child]).subagent);

    // An odd field type does not hide the rest of the line.
    let mut odd = meta(THREAD_C, Path::new("/w"));
    odd["payload"]["git"] = json!("not an object");
    odd["payload"]["model_provider"] = json!(7);
    let summary = summarize(&[odd]);
    assert_eq!(summary.thread_id.as_deref(), Some(THREAD_C));
    assert_eq!(summary.model_provider, None);
}

#[test]
fn the_session_index_keeps_the_latest_name() {
    let text = format!(
        "{}\n{}\nnot json\n{}\n{}\n",
        json!({"id":THREAD_A,"thread_name":"First name","updated_at":"x"}),
        json!({"id":THREAD_B,"thread_name":"Other","updated_at":"x"}),
        json!({"id":THREAD_A,"thread_name":"Second\nname","updated_at":"y"}),
        json!({"id":THREAD_B,"thread_name":"","updated_at":"y"}),
    );
    let parsed = index::parse(text.as_bytes(), false);
    assert_eq!(parsed.name(THREAD_A), Some("Second name"));
    assert_eq!(parsed.name(THREAD_B), None);
    // A cut read drops the first, partial row.
    let cut = index::parse(&text.as_bytes()[5..], true);
    assert_eq!(cut.name(THREAD_A), Some("Second name"));
    assert!(cut.truncated);
}

#[test]
fn discovery_covers_dated_archived_and_compressed_rollouts() {
    let (_dir, root) = temp();
    let home = root.join("codex");
    let work = root.join("work");
    let other = root.join("other");
    fs::create_dir(&work).unwrap();
    fs::create_dir(&other).unwrap();

    let a = rollout(&home, "2026/12/08", "2026-12-08T09-00-00", THREAD_A);
    write_lines(&a, &[meta(THREAD_A, &work), user_item("Prompt A")]);
    let b = rollout(&home, "2026/12/09", "2026-12-09T09-00-00", THREAD_B);
    write_lines(&b, &[meta(THREAD_B, &work), user_item("Prompt B")]);
    let elsewhere = rollout(&home, "2026/12/09", "2026-12-09T10-00-00", THREAD_C);
    write_lines(&elsewhere, &[meta(THREAD_C, &other), user_item("Prompt C")]);
    let mut sub_meta = meta(THREAD_D, &work);
    sub_meta["payload"]["source"] = json!({"subagent":"review"});
    let sub = rollout(&home, "2026/12/09", "2026-12-09T11-00-00", THREAD_D);
    write_lines(&sub, &[sub_meta, user_item("Subagent")]);
    let compressed = sessions_root(&home).join("2026/12/07").join(format!(
        "rollout-2026-12-07T09-00-00-{THREAD_C}_z.jsonl.zst"
    ));
    fs::create_dir_all(compressed.parent().unwrap()).unwrap();
    fs::write(&compressed, [0x28, 0xb5, 0x2f, 0xfd, 0, 0]).unwrap();
    let packed_thread = "01938a40-7c1d-7e2a-b1f0-3c5d9e8f7a67";
    let packed = sessions_root(&home).join("2026/12/06").join(format!(
        "rollout-2026-12-06T09-00-00-{packed_thread}.jsonl.zst"
    ));
    fs::create_dir_all(packed.parent().unwrap()).unwrap();
    fs::write(&packed, [0x28, 0xb5, 0x2f, 0xfd, 0, 0]).unwrap();
    let archived_thread = "01938a40-7c1d-7e2a-b1f0-3c5d9e8f7a65";
    let archived = archived_root(&home).join(format!(
        "rollout-2026-12-01T09-00-00-{archived_thread}.jsonl"
    ));
    write_lines(
        &archived,
        &[meta(archived_thread, &work), user_item("Archived prompt")],
    );
    // Not rollouts: a temp file and a symlink.
    fs::write(a.with_extension("jsonl.tmp"), "{}\n").unwrap();
    std::os::unix::fs::symlink(
        &b,
        sessions_root(&home).join("2026/12/09").join(format!(
            "rollout-2026-12-09T12-00-00-{}.jsonl",
            "01938a40-7c1d-7e2a-b1f0-3c5d9e8f7a66"
        )),
    )
    .unwrap();
    fs::write(
        session_index_path(&home),
        format!(
            "{}\n",
            json!({"id":THREAD_B,"thread_name":"Named thread","updated_at":"x"})
        ),
    )
    .unwrap();
    for (path, time) in [
        (&archived, 500),
        (&packed, 800),
        (&compressed, 900),
        (&a, 1_000),
        (&b, 2_000),
        (&elsewhere, 3_000),
        (&sub, 4_000),
    ] {
        set_mtime(path, time);
    }
    let limits = DiscoveryLimits::default();

    let listing = discover::list(&home, &Scope::Cwd(work.clone()), false, 10, limits).unwrap();
    let threads: Vec<_> = listing
        .sessions
        .iter()
        .map(|s| s.file.name.thread_id.as_str())
        .collect();
    assert_eq!(threads, [THREAD_B, THREAD_A]);
    assert_eq!(
        listing.sessions[0].title,
        Some(("Named thread".into(), CodexTitleSource::ThreadName))
    );
    assert_eq!(
        listing.sessions[1].title,
        Some(("Prompt A".into(), CodexTitleSource::FirstPrompt))
    );
    assert_eq!(listing.hidden_subagents, 1);
    assert_eq!(listing.unmatched_compressed, 1);
    assert_eq!(listing.skipped_symlinks, 1);

    let with_archive = discover::list(&home, &Scope::Cwd(work.clone()), true, 10, limits).unwrap();
    assert_eq!(with_archive.sessions.len(), 3);
    assert!(with_archive.sessions[2].file.archived);

    // The whole store: a compressed rollout is listed from its name alone,
    // and the older `_z` rewrite of THREAD_C is folded into its newer file.
    let all = discover::list(&home, &Scope::All, false, 10, limits).unwrap();
    let threads: Vec<_> = all
        .sessions
        .iter()
        .map(|s| s.file.name.thread_id.as_str())
        .collect();
    assert_eq!(threads, [THREAD_C, THREAD_B, THREAD_A, packed_thread]);
    assert!(!all.sessions[0].file.name.compressed);
    assert!(all.sessions[3].file.name.compressed);
    assert_eq!(all.sessions[3].title, None);

    let latest = discover::latest_for_cwd(&home, &work, false, limits)
        .unwrap()
        .unwrap();
    assert_eq!(latest.file.name.thread_id, THREAD_B);

    let found = discover::find_by_id(&home, THREAD_C, false, limits)
        .unwrap()
        .unwrap();
    assert_eq!(found.newest.path, elsewhere);
    assert_eq!(found.others.len(), 1);
    assert!(found.others[0].name.compressed);
    assert!(
        discover::find_by_id(&home, archived_thread, false, limits)
            .unwrap()
            .is_none()
    );
    let found = discover::find_by_id(&home, archived_thread, true, limits)
        .unwrap()
        .unwrap();
    assert!(found.newest.archived);

    let limited = discover::list(&home, &Scope::All, false, 1, limits).unwrap();
    assert_eq!(limited.sessions.len(), 1);
    assert!(limited.truncated && !limited.bounded);

    let empty = discover::list(&root.join("none"), &Scope::All, true, 10, limits).unwrap();
    assert!(empty.sessions.is_empty());
}

#[test]
fn compressed_rollouts_in_a_full_listing_use_the_index_title() {
    let (_dir, root) = temp();
    let home = root.join("codex");
    let path = sessions_root(&home)
        .join("2026/12/09")
        .join(format!("rollout-2026-12-09T09-00-00-{THREAD_A}.jsonl.zst"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, [0x28, 0xb5, 0x2f, 0xfd]).unwrap();
    fs::write(
        session_index_path(&home),
        format!(
            "{}\n",
            json!({"id":THREAD_A,"thread_name":"Packed","updated_at":"x"})
        ),
    )
    .unwrap();
    let listing =
        discover::list(&home, &Scope::All, false, 10, DiscoveryLimits::default()).unwrap();
    assert_eq!(listing.sessions.len(), 1);
    let row = &listing.sessions[0];
    assert!(row.file.name.compressed);
    assert_eq!(
        row.title,
        Some(("Packed".into(), CodexTitleSource::ThreadName))
    );
    assert_eq!(row.summary, summary::RolloutSummary::default());
}

#[test]
fn a_long_first_line_is_read_up_to_the_limit() {
    let (_dir, root) = temp();
    let home = root.join("codex");
    let path = rollout(&home, "2026/12/09", "2026-12-09T09-00-00", THREAD_A);
    let mut first = meta(THREAD_A, Path::new("/w/long"));
    first["payload"]["base_instructions"]["text"] = json!("x".repeat(300 * 1024));
    let filler: Vec<_> = (0..2_000)
        .map(|i| user_item(&format!("<environment_context>{i}")))
        .collect();
    let mut lines = vec![first];
    lines.extend(filler);
    write_lines(&path, &lines);
    let scanned = summary::summarize(&path).unwrap();
    assert!(scanned.summary.has_meta);
    assert_eq!(scanned.summary.cwd.as_deref(), Some("/w/long"));
    assert!(!scanned.stats.complete);
}

#[test]
fn a_prompt_after_long_developer_context_still_titles_the_thread() {
    let (_dir, root) = temp();
    let home = root.join("codex");
    let path = rollout(&home, "2026/12/09", "2026-12-09T09-00-00", THREAD_A);
    let developer = json!({"type":"response_item","payload":{"type":"message","role":"developer",
        "content":[{"type":"input_text","text":"d".repeat(120 * 1024)}]}});
    let mut lines = vec![
        meta(THREAD_A, Path::new("/w")),
        developer,
        user_item("<environment_context>x"),
        user_item("Late prompt"),
    ];
    lines.extend((0..3_000).map(|i| turn_context(&format!("gpt-{i}"))));
    write_lines(&path, &lines);
    let scanned = summary::summarize(&path).unwrap();
    assert!(!scanned.stats.complete);
    assert_eq!(scanned.summary.first_prompt.as_deref(), Some("Late prompt"));
    assert_eq!(scanned.summary.model.as_deref(), Some("gpt-2999"));
    let meta_only = summary::read_meta(&path).unwrap();
    assert_eq!(meta_only.cwd.as_deref(), Some("/w"));
    assert_eq!(meta_only.first_prompt, None);
}

#[test]
fn a_listed_thread_is_the_file_an_import_by_id_reads() {
    let (_dir, root) = temp();
    let home = root.join("codex");
    let work = root.join("work");
    fs::create_dir(&work).unwrap();
    let original = rollout(&home, "2026/12/09", "2026-12-09T09-00-00", THREAD_A);
    write_lines(&original, &[meta(THREAD_A, &work), user_item("hello")]);
    let rewrite = sessions_root(&home)
        .join("2026/12/09")
        .join(format!("rollout-2026-12-09T10-00-00-{THREAD_A}_r1.jsonl"));
    write_lines(&rewrite, &[meta(THREAD_A, &work), user_item("rewritten")]);
    // The original was touched after the rewrite was written.
    set_mtime(&rewrite, 1_000);
    set_mtime(&original, 2_000);
    let limits = DiscoveryLimits::default();
    let found = discover::find_by_id(&home, THREAD_A, false, limits)
        .unwrap()
        .unwrap();
    assert_eq!(found.newest.path, rewrite);
    for scope in [Scope::All, Scope::Cwd(work.clone())] {
        let listing = discover::list(&home, &scope, false, 10, limits).unwrap();
        assert_eq!(listing.sessions.len(), 1);
        let row = &listing.sessions[0];
        assert_eq!(row.file.path, found.newest.path);
        assert_eq!(
            row.title,
            Some(("rewritten".into(), CodexTitleSource::FirstPrompt))
        );
    }
}

#[test]
fn truncated_means_another_thread_would_have_been_listed() {
    let (_dir, root) = temp();
    let home = root.join("codex");
    let work = root.join("work");
    let other = root.join("other");
    fs::create_dir(&work).unwrap();
    fs::create_dir(&other).unwrap();
    let shown = rollout(&home, "2026/12/09", "2026-12-09T12-00-00", THREAD_A);
    write_lines(&shown, &[meta(THREAD_A, &work), user_item("shown")]);
    let mut sub_meta = meta(THREAD_B, &work);
    sub_meta["payload"]["source"] = json!({"subagent":"review"});
    let sub = rollout(&home, "2026/12/09", "2026-12-09T11-00-00", THREAD_B);
    write_lines(&sub, &[sub_meta, user_item("subagent")]);
    let elsewhere = rollout(&home, "2026/12/09", "2026-12-09T10-00-00", THREAD_C);
    write_lines(
        &elsewhere,
        &[meta(THREAD_C, &other), user_item("elsewhere")],
    );
    set_mtime(&shown, 3_000);
    set_mtime(&sub, 2_000);
    set_mtime(&elsewhere, 1_000);
    let limits = DiscoveryLimits::default();

    let listing = discover::list(&home, &Scope::Cwd(work.clone()), false, 1, limits).unwrap();
    assert_eq!(listing.sessions.len(), 1);
    assert!(!listing.truncated && !listing.bounded);
    // The whole store shows the other folder's thread, so there is more.
    let all = discover::list(&home, &Scope::All, false, 1, limits).unwrap();
    assert!(all.truncated);
    let all = discover::list(&home, &Scope::All, false, 2, limits).unwrap();
    assert_eq!(all.sessions.len(), 2);
    assert!(!all.truncated);

    let older = rollout(&home, "2026/12/08", "2026-12-08T09-00-00", THREAD_D);
    write_lines(&older, &[meta(THREAD_D, &work), user_item("older")]);
    set_mtime(&older, 500);
    let listing = discover::list(&home, &Scope::Cwd(work), false, 1, limits).unwrap();
    assert_eq!(listing.sessions.len(), 1);
    assert!(listing.truncated && !listing.bounded);
}

#[test]
fn first_line_reads_are_bounded_separately_from_scans() {
    let (_dir, root) = temp();
    let home = root.join("codex");
    let work = root.join("work");
    fs::create_dir(&work).unwrap();
    let older = rollout(&home, "2026/12/08", "2026-12-08T09-00-00", THREAD_A);
    write_lines(&older, &[meta(THREAD_A, &work), user_item("older")]);
    set_mtime(&older, 1_000);
    for (index, thread) in [THREAD_B, THREAD_C, THREAD_D].into_iter().enumerate() {
        let mut sub_meta = meta(thread, &work);
        sub_meta["payload"]["source"] = json!({"subagent":"review"});
        let path = rollout(
            &home,
            "2026/12/09",
            &format!("2026-12-09T1{index}-00-00"),
            thread,
        );
        write_lines(&path, &[sub_meta, user_item("subagent")]);
        set_mtime(&path, 2_000 + index as u64);
    }
    let bounded = DiscoveryLimits {
        max_first_lines: 3,
        ..DiscoveryLimits::default()
    };
    let listing = discover::list(&home, &Scope::Cwd(work.clone()), false, 10, bounded).unwrap();
    assert!(listing.sessions.is_empty());
    assert!(listing.bounded && !listing.truncated);
    assert_eq!(listing.hidden_subagents, 3);
    let enough = DiscoveryLimits {
        max_first_lines: 4,
        max_scans: 1,
        ..DiscoveryLimits::default()
    };
    let listing = discover::list(&home, &Scope::Cwd(work), false, 10, enough).unwrap();
    assert_eq!(listing.sessions.len(), 1);
    assert!(!listing.bounded);
}

#[test]
fn a_symlinked_sessions_root_is_followed_and_links_below_it_are_not() {
    let (_dir, root) = temp();
    let home = root.join("codex");
    let work = root.join("work");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir(&work).unwrap();
    // The user moved sessions/ to another disk and left a symlink.
    let disk = root.join("disk/sessions");
    let moved = disk
        .join("2026/12/09")
        .join(format!("rollout-2026-12-09T09-00-00-{THREAD_A}.jsonl"));
    write_lines(&moved, &[meta(THREAD_A, &work), user_item("moved")]);
    std::os::unix::fs::symlink(&disk, sessions_root(&home)).unwrap();
    // A dated directory linked in from elsewhere is not followed.
    let outside = root.join("outside/10");
    write_lines(
        &outside.join(format!("rollout-2026-12-10T09-00-00-{THREAD_B}.jsonl")),
        &[meta(THREAD_B, &work), user_item("outside")],
    );
    std::os::unix::fs::symlink(&outside, disk.join("2026/12/10")).unwrap();
    let limits = DiscoveryLimits::default();
    for scope in [Scope::Cwd(work.clone()), Scope::All] {
        let listing = discover::list(&home, &scope, false, 10, limits).unwrap();
        let threads: Vec<_> = listing
            .sessions
            .iter()
            .map(|s| s.file.name.thread_id.as_str())
            .collect();
        assert_eq!(threads, [THREAD_A], "{scope:?}");
        assert_eq!(listing.skipped_symlinks, 1);
    }
    assert!(
        discover::find_by_id(&home, THREAD_A, false, limits)
            .unwrap()
            .is_some()
    );
    assert!(
        discover::find_by_id(&home, THREAD_B, false, limits)
            .unwrap()
            .is_none()
    );
}
