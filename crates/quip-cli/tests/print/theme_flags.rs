//! `--theme`, `--use-theme` and `--no-themes`: Pi's error for a
//! `--use-theme` without a theme name stops before anything starts.

use super::*;

const NO_NAME: &str = "Error: --use-theme requires a theme name\n";

#[test]
fn a_use_theme_without_a_theme_name_stops_with_pi_text_without_a_daemon() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path().join("missing-state");
    let config = directory.path().join("missing-config");
    let thinking = "Warning: Invalid thinking level \"bogus\". Valid values: off, minimal, low, medium, high, xhigh, max\n";
    for (flags, expected) in [
        (&["--use-theme"][..], NO_NAME.to_owned()),
        // Print mode ignores the flags but not their errors, as in Pi.
        (&["--print", "--use-theme", "", "hello"], NO_NAME.to_owned()),
        (
            &["--use-theme", "dark", "resume", "--use-theme"],
            NO_NAME.to_owned(),
        ),
        // A following flag is not the name, and the diagnostics keep Pi's form.
        (
            &["--thinking", "bogus", "--use-theme", "--no-themes"],
            format!("{thinking}{NO_NAME}"),
        ),
    ] {
        let output = ProcessCommand::new(env!("CARGO_BIN_EXE_quip"))
            .env_remove("HOME")
            .stdin(Stdio::null())
            .arg("--state-dir")
            .arg(&state)
            .arg("--config-dir")
            .arg(&config)
            .args(flags)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{flags:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(String::from_utf8(output.stderr).unwrap(), expected);
    }
    assert!(!state.exists() && !config.exists());
}
