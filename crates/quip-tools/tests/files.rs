#![cfg(feature = "native")]

mod common;
use common::*;
use quip_tools::{Cancellation, ToolError, real_path, write_target};
use quip_types::{ContentBlock, DiffStat};
use serde_json::json;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
};

#[tokio::test]
async fn all_seven_tools_are_discoverable_and_unknown_input_is_rejected() {
    let fixture = Fixture::new();
    let definitions = fixture.tools.definitions();
    let names: Vec<_> = definitions.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(
        names,
        ["read", "write", "edit", "bash", "grep", "find", "ls"]
    );
    assert!(definitions.iter().all(
        |tool| !tool.description.is_empty() && tool.parameters["additionalProperties"] == false
    ));
    assert!(fixture.call("unknown", json!({})).await.is_err());
    assert!(fixture.call("read", json!({})).await.is_err());
    assert!(
        fixture
            .call(
                "write",
                json!({"path":"unexpected","content":"text","typo":1})
            )
            .await
            .is_err()
    );
    assert!(!fixture.root.path().join("unexpected").exists());
}

#[tokio::test]
async fn write_refusals_precede_directory_creation_or_replacement() {
    let mut fixture = Fixture::new();
    fixture.context.limits.max_file_bytes = 4;
    let kept = fixture.root.path().join("kept");
    fs::write(&kept, "old").unwrap();
    symlink("missing", fixture.root.path().join("broken")).unwrap();
    for (input, reason) in [
        (json!({"path":"new/child"}), "schema"),
        (json!({"path":"new/child","content":"large"}), "limit"),
        (json!({"path":"kept","content":"large"}), "limit"),
        (json!({"path":".","content":"data"}), "regular file"),
        (json!({"path":"broken","content":"data"}), "No write"),
    ] {
        let result = fixture.call("write", input).await;
        assert!(
            matches!(result,Err(ToolError::Refused(ref note)) if note.contains(reason) && note.contains("No write was started")),
            "{result:?}"
        );
    }
    assert_eq!(fs::read_to_string(kept).unwrap(), "old");
    assert!(!fixture.root.path().join("new").exists());
    assert!(!fixture.root.path().join("missing").exists());
}

#[tokio::test]
async fn unicode_spaced_paths_and_line_ranges_preserve_bytes() {
    let fixture = Fixture::new();
    let name = "nested folder/café notes.txt";
    let original = "first line\nπ and café NEEDLE_417\nlast line\n";
    fixture
        .call("write", json!({"path":name,"content":original}))
        .await
        .unwrap();
    assert_eq!(
        fs::read(fixture.root.path().join(name)).unwrap(),
        original.as_bytes()
    );
    let read = fixture.call("read", json!({"path":name})).await.unwrap();
    assert_eq!(text(&read), original);
    assert!(read.full_output.is_none());
    let ranged = fixture
        .call("read", json!({"path":name,"offset":2,"limit":1}))
        .await
        .unwrap();
    assert_eq!(text(&ranged), "π and café NEEDLE_417\n");
    fixture
        .call(
            "edit",
            json!({"path":name,"edits":[{"oldText":"NEEDLE_417","newText":"EDITED_829"}]}),
        )
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(fixture.root.path().join(name)).unwrap(),
        original.replace("NEEDLE_417", "EDITED_829")
    );
}

#[tokio::test]
async fn batch_edits_match_the_original_and_preserve_executable_mode() {
    let fixture = Fixture::new();
    let path = fixture.root.path().join("script");
    fs::write(&path, "alpha beta gamma\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o751)).unwrap();
    fixture.call("edit", json!({"path":"script","edits":[{"oldText":"alpha","newText":"beta"},{"oldText":"beta","newText":"alpha"}]})).await.unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "beta alpha gamma\n");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o751
    );
    assert!(fs::read_dir(fixture.root.path()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".strapon-write-")
    }));
}

#[tokio::test]
async fn every_invalid_edit_leaves_the_original_unchanged() {
    let fixture = Fixture::new();
    let original = "alpha beta alpha\n";
    let path = fixture.root.path().join("unchanged");
    fs::write(&path, original).unwrap();
    for edits in [
        json!([]),
        json!([{"oldText":"missing","newText":"changed"}]),
        json!([{"oldText":"alpha","newText":"changed"}]),
        json!([{"oldText":"alpha beta","newText":"changed"},{"oldText":"beta alpha","newText":"other"}]),
        json!([{"oldText":"","newText":"changed"}]),
        json!([{"oldText":"beta","newText":"beta"}]),
        json!([{"oldText":"beta","newText":"changed"},{"oldText":"missing","newText":"other"}]),
    ] {
        assert!(
            fixture
                .call("edit", json!({"path":"unchanged","edits":edits}))
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }
    fs::write(&path, "aaa").unwrap();
    assert!(
        fixture
            .call(
                "edit",
                json!({"path":"unchanged","edits":[{"oldText":"aa","newText":"b"}]})
            )
            .await
            .is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), b"aaa");
}

async fn refused_edit(original: &str, edits: serde_json::Value) -> String {
    refused_edit_at("sensitive-filename", original, edits).await
}

async fn refused_edit_at(name: &str, original: &str, edits: serde_json::Value) -> String {
    let fixture = Fixture::new();
    let path = fixture.root.path().join(name);
    fs::write(&path, original).unwrap();
    let result = fixture
        .call("edit", json!({"path":name,"edits":edits}))
        .await;
    assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
    let Err(ToolError::Refused(message)) = result else {
        panic!("expected a preflight refusal")
    };
    assert!(
        message.ends_with(quip_types::EDIT_RETRY_GUIDANCE),
        "{message}"
    );
    assert!(!message.contains(name));
    assert!(!message.contains("private_"));
    assert!(message.len() < 600);
    message
}

#[tokio::test]
async fn edit_points_to_the_first_failed_item_and_current_lines_without_echoing_text() {
    let original = "\u{feff}one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nprivate_header\r\n\tprivate_body\r\nend\r\n";
    let message = refused_edit(
        original,
        json!([
            {"oldText":"one","newText":"first\nextra"},
            {"oldText":"two","newText":"second"},
            {"oldText":"three","newText":"third"},
            {"oldText":"private_header\n    private_body\nend\n","newText":"private_new"},
            {"oldText":"also missing","newText":"last"}
        ]),
    )
    .await;
    for detail in [
        "Edit 4 of 5",
        "edits[3].oldText",
        "file line 7",
        "oldText line 2",
        "indentation differs",
        "character 1",
        "file has a tab, oldText a space",
        "offset=3 limit=9",
    ] {
        assert!(message.contains(detail), "{message}");
    }
    assert!(!message.contains("edits[4]"));
    let message = refused_edit(
        original,
        json!([
            {"oldText":"missing","newText":"first"},
            {"oldText":"one","newText":"second"}
        ]),
    )
    .await;
    assert!(message.contains("Edit 1 of 2"), "{message}");
    assert!(!message.contains("edits[1]"));
}

#[tokio::test]
async fn edit_distinguishes_changed_lines_spacing_and_a_missing_final_newline() {
    for (old, expected) in [
        ("private_start\nvalue = 10\nprivate_end", "text differs"),
        (
            "private_start\nvalue=20\nprivate_end",
            "spaces or tabs differ",
        ),
        ("private_end\n", "missing final newline"),
    ] {
        let message = refused_edit(
            "private_start\nvalue = 20\nprivate_end",
            json!([
                {"oldText":old,"newText":"private_new"}
            ]),
        )
        .await;
        assert!(message.contains(expected), "{message}");
        assert!(message.contains("offset=1 limit=9"));
    }
}

#[tokio::test]
async fn edit_identifies_ambiguity_and_overlap_in_original_coordinates() {
    let message = refused_edit(
        "first\r\nprivate_target\r\nx\r\nprivate_target\r\nprivate_target",
        json!([
            {"oldText":"private_target","newText":"new"}
        ]),
    )
    .await;
    assert!(message.contains("lines 2 and 4"), "{message}");
    let message = refused_edit("ééé", json!([{"oldText":"éé","newText":"x"}])).await;
    assert!(message.contains("both start on line 1"), "{message}");
    let message = refused_edit(
        "alpha beta gamma delta",
        json!([
            {"oldText":"beta gamma","newText":"a"},
            {"oldText":"delta","newText":"b"},
            {"oldText":"alpha beta","newText":"c"}
        ]),
    )
    .await;
    assert!(
        message.contains("overlap") && message.contains("edits[0]") && message.contains("edits[2]"),
        "{message}"
    );
    assert!(!message.contains("edits[1]"));
}

#[tokio::test]
async fn edit_never_uses_previous_replacements_as_input_or_treats_a_retry_as_success() {
    let message = refused_edit(
        "original\n",
        json!([
            {"oldText":"original","newText":"private_generated\r\n"},
            {"oldText":"private_generated\n","newText":"private_final"}
        ]),
    )
    .await;
    assert!(
        message.contains("edits[1].oldText") && message.contains("edits[0].newText"),
        "{message}"
    );
    let message = refused_edit(
        "header\r\nprivate_final\r\n",
        json!([
            {"oldText":"missing","newText":"private_final\n"}
        ]),
    )
    .await;
    assert!(
        message.contains("newText already occurs once at line 2"),
        "{message}"
    );
    let message = refused_edit(
        "private_final\nprivate_header\ncurrent",
        json!([{"oldText":"private_header\nstale","newText":"private_final"}]),
    )
    .await;
    assert!(message.contains("file line 3"), "{message}");
    assert!(!message.contains("already occurs"));
}

#[tokio::test]
async fn edit_locates_a_changed_character_in_the_second_item_without_revealing_text() {
    let original = format!(
        "private_start\n{}private_header\n\tlet α = private_current;\nprivate_footer\n",
        "\n".repeat(131)
    );
    let message = refused_edit(
        &original,
        json!([
            {"oldText":"private_start","newText":"first"},
            {"oldText":"private_header\n\tlet α = private_wrong;\nprivate_footer","newText":"second"}
        ]),
    )
    .await;
    for detail in [
        "Edit 2 of 2",
        "file line 134, oldText line 2, character 18",
        "text differs",
        "offset=130 limit=9",
        "Retry all needed edits",
    ] {
        assert!(message.contains(detail), "{message}");
    }
}

#[tokio::test]
async fn edit_suggests_checking_for_a_missing_patch_hunk_when_source_does_not_match() {
    let original = "--- a/private_path\n+++ b/private_path\n@@ -1,2 +1,2 @@\n private_first\n-private_second\n+private_third\n";
    let edits = json!([
        {"oldText":"private_first","newText":"first"},
        {"oldText":"private_second","newText":"second"},
        {"oldText":"private_third","newText":"third"},
        {"oldText":"fn private_missing() {\n    private_call();\n}","newText":"private_new"},
        {"oldText":"a","newText":"b"},
        {"oldText":"c","newText":"d"},
        {"oldText":"e","newText":"f"},
        {"oldText":"g","newText":"h"}
    ]);
    for name in ["sensitive-filename.patch", "sensitive-filename.DIFF"] {
        let message = refused_edit_at(name, original, edits.clone()).await;
        for detail in [
            "Edit 4 of 8",
            "edits[3].oldText",
            "Read the patch",
            "leading +, - or space",
            "source context may be absent",
            "insert a new hunk at a unique anchor",
        ] {
            assert!(message.contains(detail), "{message}");
        }
        assert!(!message.contains("offset="));
    }
    let ordinary = refused_edit(original, edits).await;
    assert!(ordinary.contains("rg or the grep tool") && !ordinary.contains("hunk"));
}

#[tokio::test]
async fn edit_only_locates_unprefixed_source_in_an_unambiguous_patch_hunk() {
    let hunk = "@@ -2 +2,3 @@\r\n private_first\r\n+    private_second\r\n+private_third\r\n";
    let edits = json!([
        {"oldText":"private_first\n    private_second\nprivate_third\n","newText":"private_new"}
    ]);
    let name = "sensitive-filename.patch";
    let message = refused_edit_at(name, hunk, edits.clone()).await;
    assert!(message.contains("patch line 2"), "{message}");
    let without_newline = refused_edit_at(
        name,
        hunk,
        json!([
            {"oldText":"private_first\n    private_second\nprivate_third","newText":"private_new"}
        ]),
    )
    .await;
    assert!(
        without_newline.contains("patch line 2"),
        "{without_newline}"
    );
    assert!(message.contains("leading +, - or space"));
    assert!(message.contains("offset=1 limit=9"));
    for original in [
        hunk.repeat(2),
        hunk.lines().skip(1).collect::<Vec<_>>().join("\n"),
    ] {
        let message = refused_edit_at(name, &original, edits.clone()).await;
        assert!(!message.contains("offset="), "{message}");
    }
}

#[tokio::test]
async fn edit_recognizes_a_later_edit_target_inside_a_larger_replacement() {
    let message = refused_edit(
        "one\ntwo\n",
        json!([
            {"oldText":"one","newText":"first\r\nprivate_generated\r\nlast"},
            {"oldText":"private_generated\n","newText":"private_final"}
        ]),
    )
    .await;
    assert!(message.contains("occurs in edits[0].newText"), "{message}");
    assert!(message.contains("Combine dependent changes"));
}

#[tokio::test]
async fn edit_skips_unreliable_or_unbounded_location_guesses() {
    for (original, old) in [
        ("if x\nelse\n", "if x\nthen"),
        ("private_header\nx\nprivate_header\ny", "private_header\nz"),
        (
            "private_header\na\nb\nprivate_end",
            "private_header\ny\nprivate_end",
        ),
        ("private_header\nx\ny", "private_header\nchanged\nother"),
        ("one\rprivate_header\rx", "private_header\ny"),
        ("private_new\nprivate_new", "private_missing"),
    ] {
        let message =
            refused_edit(original, json!([{"oldText":old,"newText":"private_new"}])).await;
        assert!(
            message.contains("grep") && !message.contains("offset="),
            "{message}"
        );
    }
    let huge = "x".repeat(1024 * 1024);
    for (original, old) in [
        (format!("private_header\n{huge}"), "private_header\ny"),
        ("small".into(), huge.as_str()),
    ] {
        let message = refused_edit(&original, json!([{"oldText":old,"newText":""}])).await;
        assert!(!message.contains("offset="), "{message}");
    }
}

#[tokio::test]
async fn bom_and_untouched_mixed_line_endings_survive_edit() {
    let fixture = Fixture::new();
    let path = fixture.root.path().join("mixed");
    fs::write(&path, "\u{feff}one\r\ntwo\r\nkeep\nlast\r").unwrap();
    fixture
        .call(
            "edit",
            json!({"path":"mixed","edits":[{"oldText":"one\ntwo","newText":"first\nsecond"}]}),
        )
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "\u{feff}first\r\nsecond\r\nkeep\nlast\r"
    );
}

#[tokio::test]
async fn truncated_output_is_durable_and_retrievable_by_line_or_byte() {
    let mut fixture = Fixture::new();
    fixture.context.limits.max_inline_bytes = 128;
    fixture.context.limits.max_inline_lines = 2;
    let original = (1..=100)
        .map(|line| format!("line {line:03}\n"))
        .collect::<String>();
    fs::write(fixture.root.path().join("long"), &original).unwrap();
    let result = fixture.call("read", json!({"path":"long"})).await.unwrap();
    assert_eq!(text(&result), "line 001\nline 002\n");
    assert_eq!(result.structured_content["next_offset"], 3);
    let reference = result.full_output.as_ref().unwrap();
    assert_eq!(fixture.artifacts.bytes(reference), original.as_bytes());
    assert!(result.content.iter().any(
        |block| matches!(block, ContentBlock::Resource { source, .. } if source == reference)
    ));
    let continued = fixture
        .call("read", json!({"blob":reference,"offset":3,"limit":1}))
        .await
        .unwrap();
    assert_eq!(text(&continued), "line 003\n");
    let bytes = fixture
        .call(
            "read",
            json!({"blob":reference,"byte_offset":9,"byte_limit":8}),
        )
        .await
        .unwrap();
    assert_eq!(text(&bytes), "line 002");
}

#[tokio::test]
async fn long_single_line_uses_byte_ranges_without_losing_raw_data() {
    let mut fixture = Fixture::new();
    fixture.context.limits.max_inline_bytes = 128;
    let original = "abcdefgh".repeat(3000);
    fs::write(fixture.root.path().join("giant"), &original).unwrap();
    let result = fixture.call("read", json!({"path":"giant"})).await.unwrap();
    assert_eq!(text(&result), original[..128]);
    assert_eq!(result.structured_content["next_offset"], 1);
    let reference = result.full_output.unwrap();
    assert_eq!(fixture.artifacts.bytes(&reference), original.as_bytes());
    let continued = fixture
        .call(
            "read",
            json!({"blob":reference,"byte_offset":131,"byte_limit":64}),
        )
        .await
        .unwrap();
    assert_eq!(text(&continued), original[131..195]);
}

#[tokio::test]
async fn valid_utf8_window_and_stream_boundaries_do_not_invent_invalid_bytes() {
    let mut fixture = Fixture::new();
    fixture.context.limits.max_inline_bytes = 128;
    let original = format!("{}終tail", "a".repeat(127));
    fs::write(fixture.root.path().join("head"), &original).unwrap();
    let result = fixture.call("read", json!({"path":"head"})).await.unwrap();
    assert_eq!(text(&result), "a".repeat(127));
    assert_eq!(result.structured_content["invalid_utf8"], false);
    assert_eq!(
        fixture
            .artifacts
            .bytes(result.full_output.as_ref().unwrap()),
        original.as_bytes()
    );

    fixture.context.limits.max_inline_bytes = 20_000;
    let original = format!("{}終tail", "a".repeat(16_383));
    fs::write(fixture.root.path().join("chunks"), &original).unwrap();
    let result = fixture
        .call("read", json!({"path":"chunks"}))
        .await
        .unwrap();
    assert_eq!(text(&result), original);
    assert_eq!(result.structured_content["invalid_utf8"], false);
    assert!(result.full_output.is_none());
}

#[tokio::test]
async fn binary_raw_bytes_and_image_content_are_preserved() {
    let fixture = Fixture::new();
    let binary = b"a\0\xffb\n";
    fs::write(fixture.root.path().join("binary"), binary).unwrap();
    let result = fixture
        .call("read", json!({"path":"binary"}))
        .await
        .unwrap();
    assert_eq!(result.structured_content["invalid_utf8"], true);
    assert_eq!(
        fixture
            .artifacts
            .bytes(result.full_output.as_ref().unwrap()),
        binary
    );
    assert!(
        fixture
            .call(
                "edit",
                json!({"path":"binary","edits":[{"oldText":"a","newText":"c"}]})
            )
            .await
            .is_err()
    );
    assert_eq!(
        fs::read(fixture.root.path().join("binary")).unwrap(),
        binary
    );

    // Valid 7 x 3 PNG, also used by the image dimension tests.
    let png = b"\x89PNG\x0d\x0a\x1a\x0a\0\0\0\x0dIHDR\0\0\0\x07\0\0\0\x03\x08\x02\0\0\0\xd0\xa1\x82\x92\0\0\0\x14IDATx\x9cc<!\x17\xc5\x80\x01\x980\x85p\x8a\x02\0Qv\x01Fm\xfd\xfb-\0\0\0\0IEND\xaeB`\x82";
    fs::write(fixture.root.path().join("pixel.png"), png).unwrap();
    let result = fixture
        .call("read", json!({"path":"pixel.png"}))
        .await
        .unwrap();
    let ContentBlock::Image { source } = &result.content[0] else {
        panic!("expected image")
    };
    assert_eq!(source.media_type, "image/png");
    assert_eq!(fixture.artifacts.bytes(source), png);
}

#[tokio::test]
async fn cancellation_missing_paths_and_invalid_ranges_do_not_modify_files() {
    let fixture = Fixture::new();
    let cancellation = Cancellation::new();
    cancellation.cancel();
    let result = fixture
        .tools
        .execute(
            "write",
            json!({"path":"absent","content":"must not appear"}),
            &fixture.context,
            cancellation,
        )
        .await;
    assert!(matches!(result, Err(ToolError::Cancelled)));
    assert!(!fixture.root.path().join("absent").exists());
    assert!(
        fixture
            .call("read", json!({"path":"missing"}))
            .await
            .is_err()
    );
    assert!(fixture.call("read", json!({"path":"."})).await.is_err());
    fs::write(fixture.root.path().join("short"), "one\ntwo\n").unwrap();
    for arguments in [
        json!({"path":"short","offset":0}),
        json!({"path":"short","limit":0}),
        json!({"path":"short","offset":8}),
        json!({"path":"short","byte_offset":100}),
        json!({"path":"short","offset":1,"byte_offset":0}),
    ] {
        assert!(fixture.call("read", arguments).await.is_err());
    }
}

#[tokio::test]
async fn writing_through_existing_symlink_preserves_link_and_target_permissions() {
    let fixture = Fixture::new();
    let target = fixture.root.path().join("target");
    let link = fixture.root.path().join("link");
    fs::write(&target, "old").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
    symlink(&target, &link).unwrap();
    fixture
        .call("write", json!({"path":"link","content":"new"}))
        .await
        .unwrap();
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), "new");
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o640
    );
    let dangling = fixture.root.path().join("dangling");
    symlink(fixture.root.path().join("does-not-exist"), &dangling).unwrap();
    assert!(
        fixture
            .call("write", json!({"path":"dangling","content":"new"}))
            .await
            .is_err()
    );
    assert!(
        fs::symlink_metadata(dangling)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[tokio::test]
async fn fifo_and_symlink_to_fifo_are_rejected_without_blocking_or_replacement() {
    use std::os::unix::fs::FileTypeExt;
    let fixture = Fixture::new();
    let target = fixture.root.path().join("fifo");
    let link = fixture.root.path().join("fifo-link");
    assert!(
        std::process::Command::new("/usr/bin/mkfifo")
            .arg(&target)
            .status()
            .unwrap()
            .success()
    );
    symlink(&target, &link).unwrap();
    for path in ["fifo", "fifo-link"] {
        assert!(fixture.call("read", json!({"path":path})).await.is_err());
        assert!(
            fixture
                .call("write", json!({"path":path,"content":"must not replace"}))
                .await
                .is_err()
        );
        assert!(
            fixture
                .call(
                    "edit",
                    json!({"path":path,"edits":[{"oldText":"old","newText":"new"}]})
                )
                .await
                .is_err()
        );
    }
    assert!(fs::symlink_metadata(&target).unwrap().file_type().is_fifo());
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[tokio::test]
async fn expired_mutation_deadline_prevents_file_or_directory_changes() {
    let mut fixture = Fixture::new();
    fixture.context.limits.max_execution_time = std::time::Duration::from_nanos(1);
    assert!(
        fixture
            .call(
                "write",
                json!({"path":"new/tree/file","content":"must not appear"})
            )
            .await
            .is_err()
    );
    assert!(!fixture.root.path().join("new").exists());
    let path = fixture.root.path().join("unchanged");
    fs::write(&path, "before").unwrap();
    assert!(
        fixture
            .call(
                "edit",
                json!({"path":"unchanged","edits":[{"oldText":"before","newText":"after"}]})
            )
            .await
            .is_err()
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "before");
}

#[tokio::test]
async fn oversized_image_reads_explain_the_limit_and_allow_byte_ranges() {
    let fixture = Fixture::new();
    let path = fixture.root.path().join("chart.png");
    fs::write(&path, b"\x89PNG\r\n\x1a\n").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(quip_types::MAX_UPLOAD_IMAGE_BYTES as u64 + 1)
        .unwrap();
    let result = fixture.call("read", json!({"path":"chart.png"})).await;
    assert!(matches!(result, Err(ToolError::Invalid(note))
        if note.contains("preview limit") && note.contains("byte_offset")));
    let range = fixture
        .call(
            "read",
            json!({"path":"chart.png","byte_offset":1,"byte_limit":3}),
        )
        .await
        .unwrap();
    assert_eq!(text(&range), "PNG");
}

#[tokio::test]
async fn growing_image_still_obeys_the_smaller_artifact_limit() {
    use quip_tools::ArtifactSink;
    use quip_types::BlobRef;
    use std::{
        io::{Read, Write},
        path::PathBuf,
        sync::Arc,
    };
    struct GrowingSink {
        path: PathBuf,
        inner: Arc<MemoryArtifacts>,
    }
    impl ArtifactSink for GrowingSink {
        fn store(
            &self,
            media_type: &str,
            reader: &mut dyn Read,
            max_bytes: u64,
        ) -> Result<BlobRef, ToolError> {
            fs::OpenOptions::new()
                .append(true)
                .open(&self.path)?
                .write_all(&[1; 256])?;
            self.inner.store(media_type, reader, max_bytes)
        }
        fn open(&self, reference: &BlobRef) -> Result<Box<dyn Read + Send>, ToolError> {
            self.inner.open(reference)
        }
    }
    let mut fixture = Fixture::new();
    fixture.context.limits.max_inline_bytes = 128;
    fixture.context.limits.max_artifact_bytes = 128;
    fixture.context.limits.max_file_bytes = 1024;
    let path = fixture.root.path().join("growing.png");
    fs::write(&path, b"\x89PNG\r\n\x1a\ninitial bytes").unwrap();
    fixture.context.artifacts = Arc::new(GrowingSink {
        path,
        inner: fixture.artifacts.clone(),
    });
    assert!(
        fixture
            .call("read", json!({"path":"growing.png"}))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn edit_retains_a_usable_patch_without_putting_it_in_the_model_text() {
    let fixture = Fixture::new();
    let path = fixture.root.path().join("example.txt");
    fs::write(&path, "first\nbefore\nlast\n").unwrap();
    let result = fixture
        .call(
            "edit",
            json!({"path":"example.txt","edits":[{"oldText":"before","newText":"after"}]}),
        )
        .await
        .unwrap();
    let patch = result.structured_content["patch"].as_str().unwrap();
    assert!(patch.contains("-before\n+after\n"));
    assert_eq!(result.structured_content["first_changed_line"], 2);
    assert!(!text(&result).contains("-before"));
    let patch_path = fixture.root.path().join("change.patch");
    fs::write(&patch_path, patch).unwrap();
    let check = std::process::Command::new("git")
        .args(["apply", "--check", "--reverse"])
        .arg(&patch_path)
        .current_dir(fixture.root.path())
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
}

#[tokio::test]
async fn oversized_edit_patch_fails_before_replacing_the_source() {
    let mut fixture = Fixture::new();
    fixture.context.limits.max_inline_bytes = 128;
    fixture.context.limits.max_artifact_bytes = 128;
    let path = fixture.root.path().join("source");
    let original = "old line\n".repeat(100);
    fs::write(&path, &original).unwrap();
    assert!(fixture.call("edit", json!({"path":"source","edits":[{"oldText":original,"newText":"new line\n".repeat(100)}]})).await.is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), original);
}

#[tokio::test]
async fn legacy_and_string_encoded_edit_arguments_preserve_baseline_workflows() {
    let fixture = Fixture::new();
    let path = fixture.root.path().join("compat");
    for arguments in [
        json!({"path":"compat","oldText":"before","newText":"after"}),
        json!({"path":"compat","edits":{"oldText":"before","newText":"after"}}),
        json!({"path":"compat","edits":"[{\"oldText\":\"before\",\"newText\":\"after\"}]"}),
    ] {
        fs::write(&path, "before").unwrap();
        fixture.call("edit", arguments).await.unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "after");
    }
}

#[tokio::test]
async fn edit_display_counts_the_whole_patch_when_its_text_is_cut() {
    let mut fixture = Fixture::new();
    fixture.context.limits.max_inline_lines = 5;
    let original = (1..=200)
        .map(|line| format!("line {line:03}\n"))
        .collect::<String>();
    fs::write(fixture.root.path().join("long.txt"), &original).unwrap();
    let result = fixture
        .call(
            "edit",
            json!({"path":"long.txt","edits":[
                {"oldText":"line 010\n","newText":"changed 010\n"},
                {"oldText":"line 100\nline 101\n","newText":"a\nb\nc\nd\ne\n"},
                {"oldText":"line 190\n","newText":""}
            ]}),
        )
        .await
        .unwrap();
    let details = &result.structured_content;
    assert_eq!(details["display_truncated"], true);
    // 200 lines, one removed and three more added; still ending in a break.
    assert_eq!(
        details["display"],
        json!({"added": 6, "removed": 4, "hunks": 3, "file_lines": 202, "final_newline": true})
    );
    let full = fixture
        .artifacts
        .bytes(result.full_output.as_ref().unwrap());
    let full = String::from_utf8(full).unwrap();
    assert_eq!(
        DiffStat::of_patch(&full),
        DiffStat {
            added: 6,
            removed: 4,
            hunks: 3
        }
    );
    let shown = DiffStat::of_patch(details["patch"].as_str().unwrap());
    assert!(shown.added + shown.removed < 10, "{shown:?}");
}

/// The file facts count lines as `str::lines` does, after the edit and its
/// line-ending normalization, so a client can number the patch.
#[tokio::test]
async fn edit_display_records_the_files_lines_and_final_break() {
    let fixture = Fixture::new();
    for (original, edit, lines, final_newline) in [
        ("a\nb\nc\n", ("b\n", "x\ny\n"), 4, true),
        ("a\r\nb\r\nc", ("c", "d"), 3, false),
        ("a\nb", ("b", "b\n"), 2, true),
        ("only\n", ("only\n", ""), 0, false),
    ] {
        fs::write(fixture.root.path().join("facts.txt"), original).unwrap();
        let result = fixture
            .call(
                "edit",
                json!({"path":"facts.txt","edits":[{"oldText":edit.0,"newText":edit.1}]}),
            )
            .await
            .unwrap();
        let display = &result.structured_content["display"];
        assert_eq!(display["file_lines"], lines, "{original:?}");
        assert_eq!(display["final_newline"], final_newline, "{original:?}");
    }
}

#[tokio::test]
async fn write_display_records_whether_it_created_the_file_and_its_lines() {
    let fixture = Fixture::new();
    let display = |result: &quip_tools::ToolResult| result.structured_content["display"].clone();
    let created = fixture
        .call(
            "write",
            json!({"path":"nested/new.txt","content":"one\ntwo\nthree\n"}),
        )
        .await
        .unwrap();
    assert_eq!(
        display(&created),
        json!({
            "lines": 3, "created": true, "added": 3, "removed": 0, "hunks": 1,
            "file_lines": 3, "final_newline": true,
        })
    );
    let patch = created.structured_content["patch"].as_str().unwrap();
    assert!(
        patch.starts_with("--- /dev/null\n+++ b/nested/new.txt\n"),
        "{patch}"
    );
    assert!(patch.contains("+one\n+two\n+three\n"), "{patch}");
    let replaced = fixture
        .call(
            "write",
            json!({"path":"nested/new.txt","content":"one\ntwo"}),
        )
        .await
        .unwrap();
    assert_eq!(
        display(&replaced),
        json!({
            "lines": 2, "created": false, "added": 1, "removed": 2, "hunks": 1,
            "file_lines": 2, "final_newline": false,
        })
    );
    symlink("nested/new.txt", fixture.root.path().join("link.txt")).unwrap();
    let linked = fixture
        .call("write", json!({"path":"link.txt","content":""}))
        .await
        .unwrap();
    assert_eq!(
        display(&linked),
        json!({
            "lines": 0, "created": false, "added": 0, "removed": 2, "hunks": 1,
            "file_lines": 0, "final_newline": false,
        })
    );
    let patch = replaced.structured_content["patch"].as_str().unwrap();
    assert!(patch.contains("-two\n-three\n+two\n"), "{patch}");
    assert!(!text(&replaced).contains("three"));
    assert_eq!(
        replaced.structured_content["artifact_version"]["content_changed"],
        true
    );
}

#[tokio::test]
async fn a_write_preview_is_bounded_and_never_expands_the_model_receipt() {
    let mut fixture = Fixture::new();
    fixture.context.limits.max_inline_bytes = 128;
    fixture.context.limits.max_artifact_bytes = 128;
    let path = fixture.root.path().join("long.txt");
    fs::write(&path, "original\n").unwrap();
    let content = "🦀\n".repeat(200);
    let result = fixture
        .call("write", json!({"path":"long.txt","content":content}))
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), content);
    assert_eq!(result.structured_content["display_truncated"], true);
    assert_eq!(result.structured_content["display"]["added"], 200);
    assert_eq!(result.structured_content["display"]["removed"], 1);
    let patch = result.structured_content["patch"].as_str().unwrap();
    assert!(
        patch.len() <= 128 && patch.contains("-original\n"),
        "{patch}"
    );
    assert_eq!(result.content.len(), 1);
    assert_eq!(text(&result), "Wrote 1000 bytes to long.txt.");
    assert!(result.full_output.is_none());
}

#[tokio::test]
async fn unchanged_or_binary_writes_preserve_the_receipt_without_a_misleading_patch() {
    let fixture = Fixture::new();
    let path = fixture.root.path().join("data");
    for (previous, changed) in [
        (b"abc".as_slice(), false),
        (b"\0bc".as_slice(), true),
        (b"\xff".as_slice(), true),
    ] {
        fs::write(&path, previous).unwrap();
        let result = fixture
            .call("write", json!({"path":"data","content":"abc"}))
            .await
            .unwrap();
        let details = result.structured_content;
        assert_eq!(details["display"], json!({"lines": 1, "created": false}));
        assert!(details["patch"].is_null());
        assert_eq!(details["artifact_version"]["content_changed"], changed);
    }
}

#[tokio::test]
async fn read_display_counts_the_lines_the_model_received() {
    let mut fixture = Fixture::new();
    let original = (1..=100)
        .map(|line| format!("line {line:03}\n"))
        .collect::<String>();
    fs::write(fixture.root.path().join("long"), &original).unwrap();
    let range = fixture
        .call("read", json!({"path":"long","offset":11,"limit":30}))
        .await
        .unwrap();
    assert_eq!(range.structured_content["display"], json!({"lines": 30}));
    fs::write(fixture.root.path().join("short"), "a\nb").unwrap();
    let unterminated = fixture.call("read", json!({"path":"short"})).await.unwrap();
    assert_eq!(
        unterminated.structured_content["display"],
        json!({"lines": 2})
    );
    fixture.context.limits.max_inline_lines = 2;
    let cut = fixture.call("read", json!({"path":"long"})).await.unwrap();
    assert_eq!(cut.structured_content["display"], json!({"lines": 2}));
    assert_eq!(cut.structured_content["next_offset"], 3);
    let bytes = fixture
        .call("read", json!({"path":"long","byte_limit":4}))
        .await
        .unwrap();
    assert!(bytes.structured_content.get("display").is_none());
}

/// A write's target is the file it changes, with every symlink followed,
/// also for a file or directories it creates.
#[tokio::test]
async fn a_write_target_follows_symlinks_and_places_what_the_write_creates() {
    let fixture = Fixture::new();
    let cwd = &fixture.context.cwd;
    let elsewhere = tempfile::tempdir().unwrap();
    let real = fs::canonicalize(elsewhere.path()).unwrap();
    fs::write(real.join("settings.toml"), "old").unwrap();
    symlink(elsewhere.path(), cwd.join("linked")).unwrap();
    symlink(real.join("settings.toml"), cwd.join("settings-link.toml")).unwrap();
    symlink(real.join("missing"), cwd.join("dangling")).unwrap();
    let target = |path: &str| write_target(&fixture.context, path).unwrap();
    assert_eq!(target("linked/settings.toml"), real.join("settings.toml"));
    assert_eq!(target("@linked/settings.toml"), real.join("settings.toml"));
    assert_eq!(target("settings-link.toml"), real.join("settings.toml"));
    assert_eq!(target("linked/new/dir/file"), real.join("new/dir/file"));
    assert_eq!(target("linked/new/../x"), real.join("x"));
    assert_eq!(target("new/../linked/./x"), real.join("x"));
    // `..` leaves the directory a symlink leads to, as the system does.
    assert_eq!(
        target("linked/../sibling"),
        real.parent().unwrap().join("sibling")
    );
    assert_eq!(target("~/linked/settings.toml"), real.join("settings.toml"));
    assert_eq!(
        target(&format!("{}/settings.toml", elsewhere.path().display())),
        real.join("settings.toml")
    );
    // A write through a dangling symlink fails, so it changes nothing there.
    assert_eq!(target("dangling/file"), cwd.join("dangling/file"));
    assert!(
        fixture
            .call("write", json!({"path":"dangling/file","content":"new"}))
            .await
            .is_err()
    );
    assert!(!real.join("missing").exists());
    assert!(write_target(&fixture.context, "").is_err());
    // What the tools then change is that target.
    fixture
        .call("write", json!({"path":"linked/new/../x","content":"new"}))
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(real.join("x")).unwrap(), "new");
    assert_eq!(real_path(&cwd.join("new/../linked")), real);
}
