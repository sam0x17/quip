use super::*;
use quip_types::AutoBool;
use std::sync::atomic::{AtomicUsize, Ordering};

const NONE: TerminalCapabilities = TerminalCapabilities::new(None, false, false);
const KITTY: TerminalCapabilities =
    TerminalCapabilities::new(Some(ImageProtocol::Kitty), true, true);
const ITERM2: TerminalCapabilities =
    TerminalCapabilities::new(Some(ImageProtocol::Iterm2), true, true);
const LINKS: TerminalCapabilities = TerminalCapabilities::new(None, true, true);

fn outside_tmux() -> bool {
    panic!("tmux is asked only inside tmux")
}

fn detected(pairs: &[(&'static str, &str)]) -> TerminalCapabilities {
    detect(&Environment::of(pairs), outside_tmux)
}

#[test]
fn solid_glyphs_are_specific_to_apple_terminal_and_iterm() {
    fn solid(pairs: &[(&'static str, &str)]) -> bool {
        Detector::new(Environment::of(pairs), || None).continuous_meter
    }
    for program in ["Apple_Terminal", "iTerm.app", "ITERM2"] {
        assert!(solid(&[("TERM_PROGRAM", program)]));
    }
    assert!(solid(&[("ITERM_SESSION_ID", "session")]));
    assert!(!solid(&[]));
    assert!(!solid(&[("TERM", "xterm-256color")]));
    for hint in [
        ("TERM_PROGRAM", "ghostty"),
        ("TERM", "xterm-ghostty"),
        ("GHOSTTY_RESOURCES_DIR", "/example"),
        ("TERM_PROGRAM", "WezTerm"),
    ] {
        assert!(!solid(&[hint, ("ITERM_SESSION_ID", "stale")]));
    }
}

#[test]
fn terminals_are_recognized_from_their_environment() {
    let cases: &[(&[(&'static str, &str)], TerminalCapabilities)] = &[
        // An unknown terminal gets neither images nor links; 24-bit color
        // only from COLORTERM or a `-direct` TERM.
        (&[], NONE),
        (&[("TERM", "xterm-256color")], NONE),
        (
            &[("COLORTERM", "truecolor")],
            TerminalCapabilities::new(None, true, false),
        ),
        (
            &[("COLORTERM", "24BIT")],
            TerminalCapabilities::new(None, true, false),
        ),
        (
            &[("TERM", "xterm-direct")],
            TerminalCapabilities::new(None, true, false),
        ),
        // screen forwards no links and needs a `-direct` TERM for 24-bit
        // color, whatever COLORTERM says.
        (
            &[("TERM", "screen-256color"), ("COLORTERM", "truecolor")],
            NONE,
        ),
        (
            &[("TERM", "screen-direct"), ("KITTY_WINDOW_ID", "1")],
            TerminalCapabilities::new(None, true, false),
        ),
        // herdr comes before the outer terminal's leaked variables.
        (
            &[("TERM_PROGRAM", "herdr"), ("KITTY_WINDOW_ID", "1")],
            TerminalCapabilities::new(Some(ImageProtocol::Kitty), false, true),
        ),
        (
            &[("TERM_PROGRAM", "herdr"), ("COLORTERM", "truecolor")],
            KITTY,
        ),
        (&[("TERM_PROGRAM", "rex")], KITTY),
        (
            &[("TERM_PROGRAM", "orca"), ("ORCA_IMAGE_PROTOCOL", "kitty")],
            KITTY,
        ),
        // Orca without its advertisement, or with another spelling, is unknown.
        (&[("TERM_PROGRAM", "orca")], NONE),
        (
            &[("TERM_PROGRAM", "orca"), ("ORCA_IMAGE_PROTOCOL", "Kitty")],
            NONE,
        ),
        (&[("KITTY_WINDOW_ID", "1")], KITTY),
        (&[("TERM_PROGRAM", "kitty")], KITTY),
        (&[("TERM_PROGRAM", "ghostty")], KITTY),
        (&[("TERM", "xterm-ghostty")], KITTY),
        (&[("GHOSTTY_RESOURCES_DIR", "/Applications")], KITTY),
        (&[("WEZTERM_PANE", "0")], KITTY),
        (&[("TERM_PROGRAM", "WezTerm")], KITTY),
        (&[("TERM_PROGRAM", "WarpTerminal")], KITTY),
        (&[("WARP_SESSION_ID", "1")], KITTY),
        (&[("WARP_TERMINAL_SESSION_UUID", "u")], KITTY),
        (&[("ITERM_SESSION_ID", "w0t0p0")], ITERM2),
        (&[("TERM_PROGRAM", "iTerm.app")], ITERM2),
        (&[("WT_SESSION", "1")], LINKS),
        (&[("TERM_PROGRAM", "alacritty")], LINKS),
        (&[("TERM", "alacritty")], LINKS),
        (&[("ALACRITTY_WINDOW_ID", "1")], LINKS),
        (&[("TERM_PROGRAM", "vscode")], LINKS),
        (&[("TERM_PROGRAM", "zed")], LINKS),
        (
            &[("TERMINAL_EMULATOR", "JetBrains-JediTerm")],
            TerminalCapabilities::new(None, true, false),
        ),
        // A variable set to nothing counts as unset.
        (&[("KITTY_WINDOW_ID", ""), ("TMUX", "")], NONE),
    ];
    for (pairs, expected) in cases {
        assert_eq!(detected(pairs), *expected, "{pairs:?}");
    }
}

#[test]
fn inside_tmux_links_follow_what_tmux_forwards_and_images_are_off() {
    let tmux = |features: &'static str, pairs: &[(&'static str, &str)]| {
        let environment = Environment::of(pairs);
        resolve(&environment, &TerminalPreferences::default(), || {
            Some(features.to_owned())
        })
    };
    let inside = [
        ("TMUX", "/tmp/tmux-501/default,1,0"),
        ("KITTY_WINDOW_ID", "1"),
    ];
    assert_eq!(
        tmux("256,RGB,hyperlinks,title\n", &inside),
        TerminalCapabilities::new(None, false, true)
    );
    assert_eq!(
        tmux("256,RGB,title\n", &inside),
        TerminalCapabilities::new(None, false, false)
    );
    assert_eq!(
        tmux(
            "hyperlinks",
            &[("TERM", "tmux-256color"), ("COLORTERM", "truecolor")]
        ),
        LINKS
    );
    // A feature merely containing the word does not count.
    assert!(!tmux("hyperlinks-off", &inside).hyperlinks);
    // No answer from tmux means no links.
    let environment = Environment::of(&inside);
    assert!(!resolve(&environment, &TerminalPreferences::default(), || None).hyperlinks);
    assert!(forwards_hyperlinks(Some(" RGB , hyperlinks \n")));
    assert!(!forwards_hyperlinks(Some("")));
    assert!(!forwards_hyperlinks(None));
}

#[test]
fn environment_overrides_take_only_their_documented_values() {
    // Hyperlinks and 24-bit color take only `1` and `0`.
    assert!(detected(&[(HYPERLINKS_VAR, "1")]).hyperlinks);
    assert!(!detected(&[("KITTY_WINDOW_ID", "1"), (HYPERLINKS_VAR, "0")]).hyperlinks);
    for ignored in ["true", "yes", " 1", ""] {
        assert!(
            !detected(&[(HYPERLINKS_VAR, ignored)]).hyperlinks,
            "{ignored}"
        );
        assert!(
            !detected(&[(TRUE_COLOR_VAR, ignored)]).true_color,
            "{ignored}"
        );
    }
    assert!(detected(&[(TRUE_COLOR_VAR, "1")]).true_color);
    assert!(!detected(&[("KITTY_WINDOW_ID", "1"), (TRUE_COLOR_VAR, "0")]).true_color);
    // The image protocol ignores case, and `none` or `0` turns images off.
    for (value, expected) in [
        ("kitty", Some(ImageProtocol::Kitty)),
        ("KITTY", Some(ImageProtocol::Kitty)),
        ("iterm2", Some(ImageProtocol::Iterm2)),
    ] {
        assert_eq!(detected(&[(IMAGE_PROTOCOL_VAR, value)]).images, expected);
    }
    for off in ["none", "None", "0"] {
        let kitty = detected(&[("KITTY_WINDOW_ID", "1"), (IMAGE_PROTOCOL_VAR, off)]);
        assert_eq!(kitty, TerminalCapabilities::new(None, true, true), "{off}");
    }
    let kitty = detected(&[("KITTY_WINDOW_ID", "1"), (IMAGE_PROTOCOL_VAR, "sixel")]);
    assert_eq!(kitty, KITTY);

    // Inside tmux an override of links means tmux is not asked, and a named
    // protocol applies.
    let inside = Environment::of(&[
        ("TMUX", "/tmp/tmux"),
        (HYPERLINKS_VAR, "1"),
        (IMAGE_PROTOCOL_VAR, "kitty"),
    ]);
    assert_eq!(
        detect(&inside, outside_tmux),
        TerminalCapabilities::new(Some(ImageProtocol::Kitty), false, true)
    );
}

#[test]
fn settings_apply_over_detection_and_the_environment() {
    let preferences = |images, hyperlinks, true_color| TerminalPreferences {
        images,
        hyperlinks,
        true_color,
        ..TerminalPreferences::default()
    };
    let resolved = |pairs: &[(&'static str, &str)], preferences: &TerminalPreferences| {
        resolve(&Environment::of(pairs), preferences, || {
            panic!("tmux is asked only when nothing sets links")
        })
    };
    let auto = TerminalPreferences::default();
    assert_eq!(resolved(&[("KITTY_WINDOW_ID", "1")], &auto), KITTY);

    // A protocol named in the settings applies even inside tmux or screen.
    let kitty = preferences(ImageProtocolPreference::Kitty, AutoBool::On, AutoBool::Auto);
    assert_eq!(
        resolved(&[("TMUX", "/tmp/tmux")], &kitty),
        TerminalCapabilities::new(Some(ImageProtocol::Kitty), false, true)
    );
    assert_eq!(
        resolved(&[("TERM", "screen")], &kitty),
        TerminalCapabilities::new(Some(ImageProtocol::Kitty), false, true)
    );
    // Settings win over the environment overrides.
    let iterm2 = preferences(
        ImageProtocolPreference::Iterm2,
        AutoBool::Off,
        AutoBool::Off,
    );
    assert_eq!(
        resolved(
            &[
                ("KITTY_WINDOW_ID", "1"),
                (IMAGE_PROTOCOL_VAR, "kitty"),
                (HYPERLINKS_VAR, "1"),
                (TRUE_COLOR_VAR, "1"),
            ],
            &iterm2
        ),
        TerminalCapabilities::new(Some(ImageProtocol::Iterm2), false, false)
    );
    let off = preferences(ImageProtocolPreference::Off, AutoBool::Auto, AutoBool::On);
    assert_eq!(
        resolved(&[("KITTY_WINDOW_ID", "1")], &off),
        TerminalCapabilities::new(None, true, true)
    );
    assert_eq!(
        resolved(&[], &off),
        TerminalCapabilities::new(None, true, false)
    );
}

static ASKED: AtomicUsize = AtomicUsize::new(0);

fn counting_tmux() -> Option<String> {
    ASKED.fetch_add(1, Ordering::SeqCst);
    Some("RGB,hyperlinks".into())
}

#[test]
fn tmux_is_asked_at_most_once_and_only_when_links_need_its_answer() {
    let links_on = TerminalPreferences {
        hyperlinks: AutoBool::On,
        ..TerminalPreferences::default()
    };
    let auto = TerminalPreferences::default();
    let inside = Environment::of(&[("TMUX", "/tmp/tmux"), ("COLORTERM", "truecolor")]);
    let mut detector = Detector::new(inside, counting_tmux);
    // Resolving, as the theme does before the first frame, leaves tmux
    // alone, with links off until it has answered.
    assert_eq!(
        detector.resolve(&auto),
        TerminalCapabilities::new(None, true, false)
    );
    // A setting for links decides them without tmux.
    assert!(detector.resolve(&links_on).hyperlinks);
    assert!(detector.hyperlinks(&links_on));
    assert_eq!(ASKED.load(Ordering::SeqCst), 0);
    // Once links are needed with `auto`, tmux is asked, and only once.
    assert!(detector.hyperlinks(&auto));
    assert!(detector.hyperlinks(&auto));
    assert_eq!(ASKED.load(Ordering::SeqCst), 1);
    // Its answer then holds for every later resolve.
    assert_eq!(detector.resolve(&auto), LINKS);
    let off = TerminalPreferences {
        hyperlinks: AutoBool::Off,
        ..TerminalPreferences::default()
    };
    assert!(!detector.hyperlinks(&off));
    assert!(!detector.resolve(&off).hyperlinks);
    assert_eq!(ASKED.load(Ordering::SeqCst), 1);

    // Outside tmux it is never asked.
    let mut outside = Detector::new(Environment::of(&[("KITTY_WINDOW_ID", "1")]), || {
        panic!("tmux is asked only inside tmux")
    });
    assert_eq!(outside.resolve(&auto), KITTY);
    assert!(outside.hyperlinks(&auto));
}

#[test]
fn capabilities_name_their_image_protocol() {
    assert_eq!(NONE.images_name(), "none");
    assert_eq!(KITTY.images_name(), "kitty");
    assert_eq!(ITERM2.images_name(), "iterm2");
    assert_eq!(TerminalCapabilities::default(), NONE);
}
