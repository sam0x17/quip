#![cfg(feature = "native")]

mod common;

use common::*;
use quip_tools::{Cancellation, ToolError};
use serde_json::json;
#[cfg(target_os = "linux")]
use std::{ffi::OsString, os::unix::ffi::OsStringExt};
use std::{fs, os::unix::fs::symlink};

fn write(fixture: &Fixture, path: &str, contents: impl AsRef<[u8]>) {
    let path = fixture.root.path().join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

#[tokio::test]
async fn hidden_unicode_and_ignored_files_match_the_existing_tool_contract() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.root.path().join(".git")).unwrap();
    write(&fixture, "nested folder/café notes.txt", "NEEDLE_417\n");
    write(&fixture, ".gitignore", "\u{feff}ignored.txt\r\n");
    write(&fixture, ".ignore", "ignored-too.txt\n");
    write(&fixture, "ignored.txt", "NEEDLE_417\n");
    write(&fixture, "ignored-too.txt", "NEEDLE_417\n");
    write(&fixture, ".hidden.txt", "NEEDLE_417\n");
    write(&fixture, ".git/private.txt", "NEEDLE_417\n");

    let found = fixture
        .call("find", json!({"pattern":"*.txt"}))
        .await
        .unwrap();
    assert_eq!(text(&found), ".hidden.txt\nnested folder/café notes.txt");
    let matches = fixture
        .call("grep", json!({"pattern":"NEEDLE_417", "literal":true}))
        .await
        .unwrap();
    assert_eq!(
        text(&matches),
        ".hidden.txt:1: NEEDLE_417\nnested folder/café notes.txt:1: NEEDLE_417"
    );
    assert!(!matches.is_error);
    assert!(
        text(
            &fixture
                .call("find", json!({"pattern":"*.absent"}))
                .await
                .unwrap()
        )
        .contains("No files found")
    );
    assert_eq!(
        text(
            &fixture
                .call("grep", json!({"pattern":"ABSENT_MARKER"}))
                .await
                .unwrap()
        ),
        "No matches found"
    );
}

#[tokio::test]
async fn find_and_grep_preserve_their_different_ignore_rules_outside_git() {
    let fixture = Fixture::new();
    write(&fixture, ".gitignore", "git-ignored.txt\n");
    write(&fixture, ".ignore", "always-ignored.txt\n");
    write(&fixture, "git-ignored.txt", "SEARCH_MARKER\n");
    write(&fixture, "always-ignored.txt", "SEARCH_MARKER\n");
    let found = fixture
        .call("find", json!({"pattern":"*.txt"}))
        .await
        .unwrap();
    assert_eq!(text(&found), "No files found matching pattern");
    let matches = fixture
        .call("grep", json!({"pattern":"SEARCH_MARKER"}))
        .await
        .unwrap();
    assert_eq!(text(&matches), "git-ignored.txt:1: SEARCH_MARKER");
}

#[tokio::test]
async fn nested_git_repository_stops_outer_gitignore_rules() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.root.path().join(".git")).unwrap();
    write(&fixture, ".gitignore", "*.txt\n");
    write(&fixture, "outer.txt", "MARKER\n");
    write(&fixture, "nested/inner.txt", "MARKER\n");
    fs::create_dir(fixture.root.path().join("nested/.git")).unwrap();
    let found = fixture
        .call("find", json!({"pattern":"*.txt"}))
        .await
        .unwrap();
    assert_eq!(text(&found), "nested/inner.txt");
    let matches = fixture
        .call("grep", json!({"pattern":"MARKER"}))
        .await
        .unwrap();
    assert_eq!(text(&matches), "nested/inner.txt:1: MARKER");
}

#[tokio::test]
async fn grep_globs_override_ignore_rules_and_content_case_does_not_change_glob_case() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.root.path().join(".git")).unwrap();
    write(&fixture, ".gitignore", "*.rs\n");
    write(&fixture, "restored.rs", "Needle + literal\n");
    write(&fixture, "upper.RS", "Needle + literal\n");
    write(&fixture, "other.txt", "Needle + literal\n");
    let matches = fixture
        .call(
            "grep",
            json!({"pattern":"needle +", "literal":true, "ignoreCase":true, "glob":"././*.rs"}),
        )
        .await
        .unwrap();
    assert_eq!(text(&matches), "restored.rs:1: Needle + literal");
    let excluded = fixture
        .call("grep", json!({"pattern":"Needle", "glob":"!*.txt"}))
        .await
        .unwrap();
    assert_eq!(text(&excluded), "upper.RS:1: Needle + literal");
}

#[tokio::test]
async fn find_globs_preserve_smart_case_anchoring_and_literal_root_characters() {
    let fixture = Fixture::new();
    let root = "root [literal]*";
    for name in ["src/a.rs", "src/deep/b.rs", "pkg/src/c.rs", "UPPER.RS"] {
        write(&fixture, &format!("{root}/{name}"), "text\n");
    }
    let found = fixture
        .call("find", json!({"path":root,"pattern":"*.rs"}))
        .await
        .unwrap();
    assert!(text(&found).contains("UPPER.RS"));
    let upper = fixture
        .call("find", json!({"path":root,"pattern":"*.RS"}))
        .await
        .unwrap();
    assert_eq!(text(&upper), "UPPER.RS");
    let anchored = fixture
        .call("find", json!({"path":root,"pattern":"././src/*.rs"}))
        .await
        .unwrap();
    assert_eq!(text(&anchored), "src/a.rs");
    let recursive = fixture
        .call("find", json!({"path":root,"pattern":"**/src/*.rs"}))
        .await
        .unwrap();
    assert_eq!(text(&recursive), "pkg/src/c.rs\nsrc/a.rs");
}

#[tokio::test]
async fn match_limits_require_an_extra_match_and_retain_the_last_trailing_context() {
    let fixture = Fixture::new();
    write(
        &fixture,
        "context.txt",
        "before\nhit hit\nhit\nafter\nfar hit\n",
    );
    let limited = fixture
        .call("grep", json!({"pattern":"hit","context":2,"limit":1}))
        .await
        .unwrap();
    let result = text(&limited);
    assert!(result.starts_with("context.txt-1- before\ncontext.txt:2: hit hit\ncontext.txt-3- hit\ncontext.txt-4- after"), "{result}");
    assert!(!result.contains("far hit"));
    assert_eq!(limited.structured_content["matches"], 1);
    assert_eq!(limited.structured_content["match_limit_reached"], true);
    write(&fixture, "context.txt", "before\nhit hit\nafter\n");
    let exact = fixture
        .call("grep", json!({"pattern":"hit","context":1,"limit":1}))
        .await
        .unwrap();
    assert_eq!(
        text(&exact),
        "context.txt-1- before\ncontext.txt:2: hit hit\ncontext.txt-3- after"
    );
    assert_eq!(exact.structured_content["match_limit_reached"], false);
    let found = fixture
        .call("find", json!({"pattern":"*.txt","limit":1}))
        .await
        .unwrap();
    assert_eq!(found.structured_content["result_limit_reached"], false);
    write(&fixture, "second.txt", "text");
    let found = fixture
        .call("find", json!({"pattern":"*.txt","limit":1}))
        .await
        .unwrap();
    assert_eq!(found.structured_content["result_limit_reached"], true);
}

#[tokio::test]
async fn ls_sorts_hidden_entries_and_directory_links_without_recursing() {
    let fixture = Fixture::new();
    write(&fixture, "z.txt", "text");
    write(&fixture, "Alpha.txt", "text");
    write(&fixture, ".hidden", "text");
    fs::create_dir(fixture.root.path().join("folder")).unwrap();
    symlink("folder", fixture.root.path().join("link")).unwrap();
    symlink("missing", fixture.root.path().join("broken")).unwrap();
    symlink("..", fixture.root.path().join("folder/loop")).unwrap();
    let listing = fixture.call("ls", json!({})).await.unwrap();
    assert_eq!(text(&listing), ".hidden\nAlpha.txt\nfolder/\nlink/\nz.txt");
    let found = fixture.call("find", json!({"pattern":"*"})).await.unwrap();
    assert!(text(&found).contains("folder/loop"));
    assert!(!text(&found).contains("folder/loop/folder"));
    let exact = fixture.call("ls", json!({"limit":5})).await.unwrap();
    assert_eq!(exact.structured_content["entry_limit_reached"], false);
    let limited = fixture.call("ls", json!({"limit":1})).await.unwrap();
    assert_eq!(limited.structured_content["entry_limit_reached"], true);
}

#[tokio::test]
async fn binary_files_are_skipped_and_invalid_utf8_results_keep_raw_bytes() {
    let fixture = Fixture::new();
    write(&fixture, "binary.dat", b"MATCH\nmore\0bytes\n");
    write(&fixture, "invalid.txt", b"MATCH \xff\n");
    let matched = fixture
        .call("grep", json!({"pattern":"MATCH"}))
        .await
        .unwrap();
    assert!(!text(&matched).contains("binary.dat"));
    assert!(text(&matched).contains("invalid.txt:1: MATCH"));
    assert_eq!(matched.structured_content["binary_files_skipped"], 1);
    let reference = matched
        .full_output
        .as_ref()
        .expect("lossy display must preserve source bytes");
    assert_eq!(
        fixture.artifacts.bytes(reference),
        b"invalid.txt:1: MATCH \xff"
    );
}

#[tokio::test]
async fn truncated_search_output_is_retrievable_without_losing_tail_results() {
    let mut fixture = Fixture::new();
    fixture.context.limits.max_inline_bytes = 128;
    for index in 0..30 {
        write(
            &fixture,
            &format!("file-{index:02}.txt"),
            format!("needle value {index:02}\n"),
        );
    }
    let result = fixture
        .call("grep", json!({"pattern":"needle"}))
        .await
        .unwrap();
    assert_eq!(result.structured_content["display_truncated"], true);
    let full = fixture
        .artifacts
        .bytes(result.full_output.as_ref().unwrap());
    assert!(full.ends_with(b"file-29.txt:1: needle value 29"));
    assert_eq!(result.structured_content["matches"], 30);
    assert!(text(&result).len() <= 128);
}

#[tokio::test]
async fn resource_limits_report_incomplete_search_instead_of_false_no_match_success() {
    let mut fixture = Fixture::new();
    write(&fixture, "large.txt", "x".repeat(256));
    fixture.context.limits.max_search_bytes = 16;
    let result = fixture
        .call("grep", json!({"pattern":"not present"}))
        .await
        .unwrap();
    assert!(result.is_error);
    assert_eq!(result.structured_content["incomplete"], true);
    assert!(text(&result).contains("Search incomplete"));
    assert!(!text(&result).contains("No matches found"));

    fixture.context.limits.max_search_bytes = 1024;
    fixture.context.limits.max_search_entries = 1;
    write(&fixture, "second.txt", "text");
    let result = fixture.call("find", json!({"pattern":"*"})).await.unwrap();
    assert_eq!(result.structured_content["incomplete"], true);
    assert!(
        result.structured_content["incomplete_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "entry_limit")
    );
}

#[tokio::test]
async fn oversized_lines_do_not_hide_the_later_line_number_or_allocate_without_limit() {
    let mut fixture = Fixture::new();
    fixture.context.limits.max_line_bytes = 32;
    write(
        &fixture,
        "long.txt",
        format!("{}\nMATCH\n", "x".repeat(100_000)),
    );
    let result = fixture
        .call("grep", json!({"pattern":"MATCH"}))
        .await
        .unwrap();
    assert!(text(&result).starts_with("long.txt:2: MATCH"));
    assert_eq!(result.structured_content["incomplete"], true);
    assert!(
        result.structured_content["incomplete_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "line_byte_limit")
    );
}

#[tokio::test]
async fn explicit_files_missing_paths_invalid_patterns_and_cancellation_are_checked() {
    let fixture = Fixture::new();
    write(&fixture, ".gitignore", "target.txt\n");
    write(&fixture, "target.txt", "MATCH\n");
    symlink("target.txt", fixture.root.path().join("link.txt")).unwrap();
    let matched = fixture
        .call("grep", json!({"path":"link.txt","pattern":"MATCH"}))
        .await
        .unwrap();
    assert_eq!(text(&matched), "link.txt:1: MATCH");
    assert!(
        fixture
            .call("grep", json!({"path":"missing","pattern":"MATCH"}))
            .await
            .is_err()
    );
    assert!(
        fixture
            .call("find", json!({"path":"target.txt","pattern":"*"}))
            .await
            .is_err()
    );
    assert!(fixture.call("grep", json!({"pattern":"["})).await.is_err());
    assert!(fixture.call("find", json!({"pattern":"["})).await.is_err());
    let cancellation = Cancellation::new();
    cancellation.cancel();
    assert!(matches!(
        fixture
            .tools
            .execute(
                "find",
                json!({"pattern":"*"}),
                &fixture.context,
                cancellation
            )
            .await,
        Err(ToolError::Cancelled)
    ));
}

#[tokio::test]
async fn ignored_entries_and_ignore_file_contents_cannot_bypass_resource_limits() {
    let mut fixture = Fixture::new();
    write(&fixture, ".ignore", "*\n");
    for index in 0..40 {
        write(&fixture, &format!("ignored-{index}.txt"), "text");
    }
    fixture.context.limits.max_search_entries = 8;
    let result = fixture.call("find", json!({"pattern":"*"})).await.unwrap();
    assert_eq!(result.structured_content["entries_scanned"], 8);
    assert_eq!(result.structured_content["incomplete"], true);

    fixture.context.limits.max_search_entries = 100;
    fixture.context.limits.max_line_bytes = 32;
    write(&fixture, ".ignore", "x".repeat(33));
    assert!(
        fixture
            .call("find", json!({"pattern":"*"}))
            .await
            .unwrap_err()
            .to_string()
            .contains("configuration line exceeds")
    );
    fs::remove_file(fixture.root.path().join(".ignore")).unwrap();
    assert!(
        std::process::Command::new("/usr/bin/mkfifo")
            .arg(fixture.root.path().join(".ignore"))
            .status()
            .unwrap()
            .success()
    );
    assert!(
        fixture
            .call("find", json!({"pattern":"*"}))
            .await
            .unwrap_err()
            .to_string()
            .contains("regular file")
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn non_utf8_filenames_remain_distinct_and_retrievable_in_all_search_tools() {
    let fixture = Fixture::new();
    let name = OsString::from_vec(b"raw-\xff.txt".to_vec());
    fs::write(fixture.root.path().join(&name), b"MATCH\n").unwrap();
    for (tool, arguments, expected) in [
        ("find", json!({"pattern":"*.txt"}), b"raw-\xff.txt".to_vec()),
        ("ls", json!({}), b"raw-\xff.txt".to_vec()),
        (
            "grep",
            json!({"pattern":"MATCH"}),
            b"raw-\xff.txt:1: MATCH".to_vec(),
        ),
    ] {
        let result = fixture.call(tool, arguments).await.unwrap();
        assert_eq!(
            fixture
                .artifacts
                .bytes(result.full_output.as_ref().unwrap()),
            expected,
            "{tool}"
        );
    }
}

#[tokio::test]
async fn global_excludes_use_the_snapshot_and_accept_quoted_paths_with_spaces() {
    let mut fixture = Fixture::new();
    fixture
        .context
        .environment
        .push(("GIT_CONFIG_NOSYSTEM".into(), "1".into()));
    fs::create_dir(fixture.root.path().join(".git")).unwrap();
    write(&fixture, ".config/git/ignore", "default.txt\n");
    write(&fixture, "default.txt", "MATCH\n");
    write(&fixture, "custom.txt", "MATCH\n");
    let result = fixture
        .call("grep", json!({"pattern":"MATCH","glob":"*.txt"}))
        .await
        .unwrap();
    // A positive explicit glob overrides even global excludes.
    assert!(text(&result).contains("default.txt:1:"));
    let result = fixture
        .call("grep", json!({"pattern":"MATCH"}))
        .await
        .unwrap();
    assert_eq!(text(&result), "custom.txt:1: MATCH");
    write(
        &fixture,
        ".gitconfig",
        "[core]\n  excludesFile = \"~/global rules\"\n",
    );
    write(&fixture, "global rules", "custom.txt\n");
    let result = fixture
        .call("grep", json!({"pattern":"MATCH"}))
        .await
        .unwrap();
    assert_eq!(text(&result), "default.txt:1: MATCH");
    write(&fixture, ".gitconfig", "[core]\nexcludesFile = \"\"\n");
    let result = fixture
        .call("grep", json!({"pattern":"MATCH"}))
        .await
        .unwrap();
    assert_eq!(text(&result), "custom.txt:1: MATCH\ndefault.txt:1: MATCH");
    fixture
        .context
        .environment
        .push(("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()));
    let result = fixture
        .call("grep", json!({"pattern":"MATCH"}))
        .await
        .unwrap();
    assert_eq!(text(&result), "custom.txt:1: MATCH");
}

#[tokio::test]
async fn outside_find_git_rules_cross_nested_repositories_but_symlink_roots_use_real_ancestors() {
    let fixture = Fixture::new();
    write(&fixture, ".gitignore", "*.txt\n");
    write(&fixture, "nested/inner.txt", "MATCH\n");
    fs::create_dir(fixture.root.path().join("nested/.git")).unwrap();
    let result = fixture
        .call("find", json!({"pattern":"*.txt"}))
        .await
        .unwrap();
    assert_eq!(text(&result), "No files found matching pattern");

    write(&fixture, "repo/.gitignore", "hidden.rs\n");
    fs::create_dir(fixture.root.path().join("repo/.git")).unwrap();
    write(&fixture, "repo/sub/hidden.rs", "MATCH\n");
    write(&fixture, "repo/sub/visible.rs", "MATCH\n");
    symlink("repo/sub", fixture.root.path().join("root-link")).unwrap();
    let result = fixture
        .call("find", json!({"path":"root-link","pattern":"*.rs"}))
        .await
        .unwrap();
    assert_eq!(text(&result), "visible.rs");
    let absolute = format!("{}/*.rs", fixture.context.cwd.join("root-link").display());
    let result = fixture
        .call("find", json!({"path":"root-link","pattern":absolute}))
        .await
        .unwrap();
    assert_eq!(text(&result), "visible.rs");
    let result = fixture
        .call("grep", json!({"path":"root-link","pattern":"MATCH"}))
        .await
        .unwrap();
    assert_eq!(text(&result), "visible.rs:1: MATCH");
}

#[tokio::test]
async fn search_display_lines_count_results_without_context_or_notices() {
    let fixture = Fixture::new();
    write(&fixture, "a.txt", "before\nNEEDLE one\nafter\nNEEDLE two\n");
    write(&fixture, "b.txt", "NEEDLE three\n");
    write(&fixture, "dir/c.md", "nothing\n");
    let lines = |result: &quip_tools::ToolResult| result.structured_content["display"].clone();
    let grep = fixture
        .call("grep", json!({"pattern":"NEEDLE","context":1}))
        .await
        .unwrap();
    assert!(text(&grep).contains("a.txt-1- before"));
    assert_eq!(lines(&grep), json!({"lines": 3}));
    let limited = fixture
        .call("grep", json!({"pattern":"NEEDLE","limit":1}))
        .await
        .unwrap();
    assert!(text(&limited).contains("limit reached"));
    assert_eq!(lines(&limited), json!({"lines": 1}));
    let none = fixture
        .call("grep", json!({"pattern":"ABSENT"}))
        .await
        .unwrap();
    assert_eq!(text(&none), "No matches found");
    assert_eq!(lines(&none), json!({"lines": 0}));
    let found = fixture
        .call("find", json!({"pattern":"*.txt"}))
        .await
        .unwrap();
    assert_eq!(lines(&found), json!({"lines": 2}));
    let listed = fixture.call("ls", json!({})).await.unwrap();
    assert_eq!(text(&listed), "a.txt\nb.txt\ndir/");
    assert_eq!(lines(&listed), json!({"lines": 3}));
    fs::create_dir(fixture.root.path().join("empty")).unwrap();
    let empty = fixture.call("ls", json!({"path":"empty"})).await.unwrap();
    assert_eq!(text(&empty), "(empty directory)");
    assert_eq!(lines(&empty), json!({"lines": 0}));
}
