use super::*;
use ratatui::{
    backend::{Backend, CrosstermBackend},
    style::Style,
};

/// The text and target of each bare link in `text`.
fn found(text: &str) -> Vec<(&str, String)> {
    autolinks(text)
        .into_iter()
        .map(|link| (&text[link.range], link.target))
        .collect()
}

fn same(text: &str) -> Vec<(&str, String)> {
    vec![(text, text.to_owned())]
}

#[test]
fn targets_need_a_scheme_and_no_whitespace_or_controls() {
    for valid in [
        "https://example.com/a?b=c#d",
        "http://example.com",
        "mailto:someone@example.com",
        "file:///tmp/a%20b",
        "x-custom+1.2:anything",
        "HTTPS://EXAMPLE.COM",
    ] {
        assert!(valid_target(valid), "{valid}");
    }
    for invalid in [
        "",
        "example.com",
        "/tmp/file",
        "./relative",
        ":nothing",
        "1http://example.com",
        "-x:y",
        "+x:y",
        "ht tp://example.com",
        "https://example.com/a b",
        "https://example.com/\ta",
        "https://example.com/\n",
        "https://example.com/\x1b\\",
        "https://example.com/\x07",
        "https://example.com/\u{85}",
        "https://example.com/\u{a0}",
        "https://example.com/\u{2028}",
        "https://example.com/\u{feff}",
    ] {
        assert!(!valid_target(invalid), "{invalid:?}");
    }
    // At most 8192 bytes, the reference agent's limit.
    let longest = format!("https://example.com/{}", "a".repeat(MAX_TARGET - 20));
    assert_eq!(longest.len(), MAX_TARGET);
    assert!(valid_target(&longest));
    assert!(!valid_target(&format!("{longest}a")));
}

#[test]
fn a_link_is_its_text_between_osc_8_escapes() {
    assert_eq!(
        osc8_open("https://x.example"),
        "\x1b]8;;https://x.example\x1b\\"
    );
    assert_eq!(OSC8_CLOSE, "\x1b]8;;\x1b\\");
}

#[test]
fn bare_urls_link_less_their_trailing_punctuation() {
    assert_eq!(
        found("see https://example.com/a."),
        same("https://example.com/a")
    );
    assert_eq!(
        found("http://example.com, then"),
        same("http://example.com")
    );
    assert_eq!(
        found("ftp://files.example/x!?"),
        same("ftp://files.example/x")
    );
    assert_eq!(
        found("HTTPS://EXAMPLE.COM/A"),
        same("HTTPS://EXAMPLE.COM/A")
    );
    // Punctuation inside the URL stays.
    assert_eq!(
        found("https://example.com/a.b,c:d?e=f;g"),
        same("https://example.com/a.b,c:d?e=f;g")
    );
    // A URL ends at whitespace or `<`, and may start inside a word.
    assert_eq!(
        found("xhttps://example.com/a<b>"),
        same("https://example.com/a")
    );
    // A scheme alone, or one followed by punctuation, is not a link.
    assert_eq!(found("http:// and https://."), []);
    assert_eq!(found("https://-x.example"), same("https://-x.example"));
}

#[test]
fn parentheses_and_entities_end_urls_as_upstream() {
    // A balanced pair stays; a closing parenthesis without its opener goes, however many
    // trail.
    assert_eq!(
        found("(see https://example.com/a_(b)))."),
        same("https://example.com/a_(b)")
    );
    assert_eq!(
        found("(https://example.com/a)"),
        same("https://example.com/a")
    );
    // An opening parenthesis without its closer ends the URL.
    assert_eq!(
        found("https://example.com/a(b"),
        same("https://example.com/a")
    );
    // An entity that ends the text is not part of the URL; an `&` that starts no entity is.
    assert_eq!(
        found("https://example.com/?a=1&b=2"),
        same("https://example.com/?a=1&b=2")
    );
    assert_eq!(
        found("https://example.com/?a=1&amp;"),
        same("https://example.com/?a=1")
    );
}

#[test]
fn www_addresses_link_to_http() {
    assert_eq!(
        found("visit www.example.com."),
        [("www.example.com", "http://www.example.com".to_owned())]
    );
    // Unlike a scheme, `www.` links only in lowercase.
    assert_eq!(found("WWW.example.com"), []);
    assert_eq!(
        found("x www.Example.com"),
        [("www.Example.com", "http://www.Example.com".to_owned())]
    );
    assert_eq!(found("www."), []);
    assert_eq!(
        found("awww.example.com"),
        [("www.example.com", "http://www.example.com".to_owned())]
    );
}

#[test]
fn cjk_punctuation_ends_a_url() {
    assert_eq!(
        found("看 https://example.com/路径，然后"),
        same("https://example.com/路径")
    );
    assert_eq!(
        found("（https://example.com）"),
        same("https://example.com")
    );
    assert_eq!(found("https://example.com。"), same("https://example.com"));
}

#[test]
fn email_addresses_link_to_mailto() {
    assert_eq!(
        found("write to a.b+c@example.co.uk."),
        [(
            "a.b+c@example.co.uk",
            "mailto:a.b+c@example.co.uk".to_owned()
        )]
    );
    assert_eq!(
        found("(x@y.example)"),
        [("x@y.example", "mailto:x@y.example".to_owned())]
    );
    // The last label ends at a letter or digit not followed by `-` or `_`.
    assert_eq!(found("a@b.c-d"), [("a@b.c-d", "mailto:a@b.c-d".to_owned())]);
    assert_eq!(found("a@b.c-"), []);
    assert_eq!(found("a@b.c_"), []);
    assert_eq!(found("a@b"), []);
    assert_eq!(found("@b.example"), []);
    // An address starts where the parser starts a token: after a character that cannot start
    // one, or at a character such as `!` that ends a text token, or just after it.
    assert_eq!(
        found("foo!a@b.example"),
        [("a@b.example", "mailto:a@b.example".to_owned())]
    );
    assert_eq!(
        found("a.b!c@d.example"),
        [("c@d.example", "mailto:c@d.example".to_owned())]
    );
    assert_eq!(
        found("éa@b.example"),
        [("a@b.example", "mailto:a@b.example".to_owned())]
    );
    assert_eq!(
        found("x_a@b.example"),
        [("x_a@b.example", "mailto:x_a@b.example".to_owned())]
    );
    assert_eq!(
        found("foo-a@b.example"),
        [("foo-a@b.example", "mailto:foo-a@b.example".to_owned())]
    );
    // Inside a word, an address may start where the parser stops for a URL.
    assert_eq!(
        found("x/httpa@b.example"),
        [("httpa@b.example", "mailto:httpa@b.example".to_owned())]
    );
    // An address inside a URL is part of the URL.
    assert_eq!(
        found("https://example.com/a@b.example"),
        same("https://example.com/a@b.example")
    );
    assert_eq!(
        found("https://a.example and b@c.example"),
        [
            ("https://a.example", "https://a.example".to_owned()),
            ("b@c.example", "mailto:b@c.example".to_owned()),
        ]
    );
}

#[test]
fn row_links_merge_adjacent_pieces_with_one_target() {
    let a: Arc<str> = Arc::from("https://a.example");
    let b: Arc<str> = Arc::from("https://b.example");
    let links = row_links([
        (3, None),
        (2, Some(&a)),
        (1, Some(&a)),
        (0, Some(&b)),
        (2, Some(&b)),
        (1, None),
        (1, Some(&a)),
    ])
    .unwrap();
    assert_eq!(
        links.as_ref(),
        [
            LinkSpan {
                start: 3,
                end: 6,
                target: a.clone(),
            },
            LinkSpan {
                start: 6,
                end: 8,
                target: b.clone(),
            },
            LinkSpan {
                start: 9,
                end: 10,
                target: a.clone(),
            },
        ]
    );
    assert_eq!(links[1].shifted(4).start, 10);
    assert_eq!(row_links([(3, None), (0, Some(&a))]), None);
}

fn link(start: u16, end: u16, target: &str) -> LinkSpan {
    LinkSpan {
        start,
        end,
        target: Arc::from(target),
    }
}

fn wrapped(text: &str) -> String {
    format!("\x1b]8;;https://x.example\x1b\\{text}\x1b]8;;\x1b\\")
}

/// Find the link cells of `area` in `buffer`, let `overlay` draw, then wrap the runs.
fn wrap<'a>(
    buffer: &mut Buffer,
    area: Rect,
    rows: impl IntoIterator<Item = Option<&'a [LinkSpan]>>,
    overlay: impl FnOnce(&mut Buffer),
) {
    let cells = link_cells(buffer, area, rows);
    overlay(buffer);
    wrap_runs(buffer, &cells);
}

fn forced(width: u16) -> CellDiffOption {
    CellDiffOption::ForcedWidth(NonZeroU16::new(width).unwrap())
}

#[test]
fn a_run_of_link_cells_is_one_cell_with_its_width_forced() {
    let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 2));
    buffer.set_string(0, 0, "a界bcd", Style::default());
    buffer.set_string(0, 1, "efgh", Style::default());
    let links = [link(1, 5, "https://x.example")];
    wrap(
        &mut buffer,
        Rect::new(0, 0, 8, 2),
        [Some(links.as_slice()), None],
        |_| {},
    );
    assert_eq!(buffer[(0, 0)].symbol(), "a");
    assert_eq!(buffer[(0, 0)].diff_option, CellDiffOption::None);
    assert_eq!(buffer[(1, 0)].symbol(), wrapped("界bc"));
    assert_eq!(buffer[(1, 0)].diff_option, forced(4));
    // The cells the run covers are skipped.
    for x in 2..5 {
        assert_eq!(buffer[(x, 0)].diff_option, CellDiffOption::Skip, "{x}");
    }
    assert_eq!(buffer[(5, 0)].symbol(), "d");
    assert_eq!(buffer[(5, 0)].diff_option, CellDiffOption::None);
    assert!((0..8).all(|x| !buffer[(x, 1)].symbol().contains('\x1b')));

    // Two links side by side make two runs.
    let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 1));
    buffer.set_string(0, 0, "abcdef", Style::default());
    let links = [
        link(0, 2, "https://x.example"),
        link(2, 4, "https://y.example"),
    ];
    wrap(
        &mut buffer,
        Rect::new(0, 0, 8, 1),
        [Some(links.as_slice())],
        |_| {},
    );
    assert_eq!(buffer[(0, 0)].symbol(), wrapped("ab"));
    assert_eq!(
        buffer[(2, 0)].symbol(),
        "\x1b]8;;https://y.example\x1b\\cd\x1b]8;;\x1b\\"
    );
    assert_eq!(buffer[(2, 0)].diff_option, forced(2));
}

/// The escapes that reset the terminal's style and set `style`.
fn sgr(style: Style) -> String {
    let mut text = String::new();
    push_style(&mut text, style);
    text
}

#[test]
fn a_run_keeps_the_styles_of_its_cells_and_ends_in_its_first() {
    use ratatui::style::{Color, Modifier};
    let blue = Style::new().fg(Color::Blue);
    let draw = |selected: std::ops::Range<u16>| {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 1));
        buffer.set_string(0, 0, "abcd", blue);
        let links = [link(0, 4, "https://x.example")];
        wrap(
            &mut buffer,
            Rect::new(0, 0, 6, 1),
            [Some(links.as_slice())],
            |buffer| {
                // A selection reverses some of the link.
                for x in selected {
                    buffer[(x, 0)].modifier.insert(Modifier::REVERSED);
                }
            },
        );
        buffer
    };
    let first = Cell::default().set_style(blue).style();
    let reversed = first.add_modifier(Modifier::REVERSED);
    // The style changes where the cells' styles do, and the run ends in its first cell's.
    let buffer = draw(1..3);
    assert_eq!(
        buffer[(0, 0)].symbol(),
        format!(
            "\x1b]8;;https://x.example\x1b\\a{}bc{}d\x1b]8;;\x1b\\",
            sgr(reversed),
            sgr(first)
        )
    );
    assert_eq!(buffer[(0, 0)].style(), first);
    // A run whose last cells differ from its first sets its first cell's style again after it.
    let buffer = draw(2..4);
    assert_eq!(
        buffer[(0, 0)].symbol(),
        format!(
            "\x1b]8;;https://x.example\x1b\\ab{}cd\x1b]8;;\x1b\\{}",
            sgr(reversed),
            sgr(first)
        )
    );
    // The style the backend sets before the run is that of its first cell.
    assert_eq!(draw(0..4)[(0, 0)].style(), reversed);
    assert_eq!(
        draw(0..4)[(0, 0)].symbol(),
        wrapped("abcd"),
        "one style throughout needs no change"
    );
}

#[test]
fn a_cell_an_overlay_drew_over_leaves_its_link() {
    let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 1));
    buffer.set_string(0, 0, "a界bcd", Style::default());
    let links = [link(1, 5, "https://x.example")];
    wrap(
        &mut buffer,
        Rect::new(0, 0, 8, 1),
        [Some(links.as_slice())],
        |buffer| {
            buffer[(3, 0)].set_symbol("x");
        },
    );
    assert_eq!(buffer[(1, 0)].symbol(), wrapped("界"));
    assert_eq!(buffer[(1, 0)].diff_option, forced(2));
    assert_eq!(buffer[(3, 0)].symbol(), "x");
    assert_eq!(buffer[(3, 0)].diff_option, CellDiffOption::None);
    assert_eq!(buffer[(4, 0)].symbol(), wrapped("c"));
    assert_eq!(buffer[(4, 0)].diff_option, forced(1));

    // So does one an overlay drew on afresh, even with the same text.
    let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 1));
    buffer.set_string(0, 0, "abc", Style::default());
    let links = [link(0, 3, "https://x.example")];
    wrap(
        &mut buffer,
        Rect::new(0, 0, 8, 1),
        [Some(links.as_slice())],
        |buffer| {
            buffer[(1, 0)].reset();
            buffer[(1, 0)].set_symbol("b");
        },
    );
    assert_eq!(buffer[(0, 0)].symbol(), wrapped("a"));
    assert_eq!(buffer[(1, 0)].symbol(), "b");
    assert_eq!(buffer[(1, 0)].diff_option, CellDiffOption::None);
    assert_eq!(buffer[(2, 0)].symbol(), wrapped("c"));
}

#[test]
fn links_stop_at_the_area_edge_and_skip_covered_cells() {
    let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 1));
    buffer.set_string(0, 0, "ab界cd", Style::default());
    // The link starts on the cell the wide character covers, and runs past the area.
    let links = [link(3, 9, "https://x.example")];
    wrap(
        &mut buffer,
        Rect::new(0, 0, 5, 1),
        [Some(links.as_slice())],
        |_| {},
    );
    assert_eq!(buffer[(2, 0)].symbol(), "界");
    assert_eq!(buffer[(3, 0)].symbol(), " ");
    assert_eq!(buffer[(4, 0)].symbol(), wrapped("c"));
    assert_eq!(buffer[(4, 0)].diff_option, forced(1));
    assert_eq!(buffer[(5, 0)].symbol(), "d");
}

/// What ratatui's crossterm backend writes to go from `previous` to `next`.
fn written(previous: &Buffer, next: &Buffer) -> String {
    let mut bytes = Vec::new();
    CrosstermBackend::new(&mut bytes)
        .draw(previous.diff(next).into_iter())
        .unwrap();
    String::from_utf8(bytes).unwrap()
}

#[test]
fn the_terminal_gets_each_run_whole_where_it_stands() {
    let area = Rect::new(0, 0, 8, 1);
    let previous = Buffer::empty(area);
    let mut next = previous.clone();
    next.set_string(0, 0, "a界bc d", Style::default());
    let links = [link(1, 5, "https://x.example")];
    let draw = |buffer: &mut Buffer, overlay: &dyn Fn(&mut Buffer)| {
        wrap(buffer, area, [Some(links.as_slice())], overlay);
    };
    draw(&mut next, &|_| {});
    let output = written(&previous, &next);
    // The run is written once, and the cursor is moved past the cells it covers before the next
    // cell, since the escapes leave the backend unsure where the cursor is.
    let run = output.find(&wrapped("界bc")).expect(&output);
    assert!(output[run..].contains("\x1b[1;7Hd"), "{output:?}");
    assert_eq!(output.matches("\x1b]8;;https").count(), 1);

    // A frame that changes nothing writes nothing; one that restyles a cell of the run writes the
    // whole run again.
    let mut same = Buffer::empty(area);
    same.set_string(0, 0, "a界bc d", Style::default());
    draw(&mut same, &|_| {});
    assert!(next.diff(&same).is_empty());
    let mut selected = Buffer::empty(area);
    selected.set_string(0, 0, "a界bc d", Style::default());
    draw(&mut selected, &|buffer| {
        buffer[(4, 0)]
            .modifier
            .insert(ratatui::style::Modifier::REVERSED);
    });
    let output = written(&next, &selected);
    assert!(
        output.contains("\x1b]8;;https://x.example\x1b\\界b"),
        "{output:?}"
    );
    assert!(output.contains("c\x1b]8;;\x1b\\"), "{output:?}");

    // Once the link is gone, every cell it covered is written again without it.
    let mut plain = Buffer::empty(area);
    plain.set_string(0, 0, "a界bc d", Style::default());
    let output = written(&next, &plain);
    assert!(!output.contains("\x1b]8"), "{output:?}");
    assert!(output.contains('界') && output.contains('b') && output.contains('c'));
}

#[test]
fn a_long_target_is_written_once_per_row() {
    // An 8,000-byte target whose text fills 41 rows of 200 columns.
    let target = format!("https://x.example/{}", "a".repeat(8000 - 18));
    let area = Rect::new(0, 0, 200, 41);
    let mut buffer = Buffer::empty(area);
    for y in 0..41 {
        buffer.set_string(0, y, "a".repeat(200), Style::default());
    }
    let links = [link(0, 200, &target)];
    wrap(
        &mut buffer,
        area,
        std::iter::repeat_n(Some(links.as_slice()), 41),
        |_| {},
    );
    let output = written(&Buffer::empty(area), &buffer);
    assert_eq!(output.matches(&*target).count(), 41);
    assert!(output.len() < 41 * (8000 + 200 + 64), "{}", output.len());
}

#[test]
fn long_runs_are_scanned_once() {
    // A run that an address could start anywhere in, with no domain after its `@`: every start
    // in it reaches the same `@`, which is measured once, so this takes no noticeable time.
    let text = format!("{}@", "a/".repeat(200_000));
    let started = std::time::Instant::now();
    assert_eq!(found(&text), []);
    let text = format!("{}@b.example", "a".repeat(200_000));
    assert_eq!(found(&text).len(), 1);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[test]
fn a_domain_with_many_labels_is_scanned_once() {
    // Each count of labels the address could end after needs the labels before it to end in a
    // letter or digit. Those are found once, so tens of thousands of labels take no noticeable
    // time.
    let labels = 60_000;
    let address = format!("a@b{}", ".c".repeat(labels));
    let text = format!("{address}{}", ".-".repeat(labels));
    let started = std::time::Instant::now();
    assert_eq!(
        found(&text),
        [(address.as_str(), format!("mailto:{address}"))]
    );
    let text = format!("a@b{}", ".c-".repeat(labels));
    assert_eq!(found(&text), []);
    let text = format!("a@b.c.c-{}", ".c".repeat(labels));
    assert_eq!(found(&text), [("a@b.c", "mailto:a@b.c".to_owned())]);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[test]
fn tool_paths_link_to_file_urls_as_upstream_makes_them() {
    let target = |path: &str| file_target(path, Some("/work/proj"), Some("/Users/me"));
    for (path, url) in [
        ("src/main.rs", "file:///work/proj/src/main.rs"),
        ("./a/../b/", "file:///work/proj/b"),
        (".", "file:///work/proj"),
        ("~", "file:///Users/me"),
        ("~/x/y", "file:///Users/me/x/y"),
        ("~user/x", "file:///work/proj/%7Euser/x"),
        ("../../../../..", "file:///"),
        (
            "/tmp/a b/é界~[x]",
            "file:///tmp/a%20b/%C3%A9%E7%95%8C%7E%5Bx%5D",
        ),
        ("/tmp/!$&'()*+,-.:;=@_", "file:///tmp/!$&'()*+,-.:;=@_"),
        (
            "/tmp/?#%\\\"<>`{}|^",
            "file:///tmp/%3F%23%25%5C%22%3C%3E%60%7B%7D%7C%5E",
        ),
        ("a\tb", "file:///work/proj/a%09b"),
        ("/a//b/./c/", "file:///a/b/c"),
        ("file:///tmp/a%20b", "file:///tmp/a%20b"),
        ("file://localhost/tmp/x", "file:///tmp/x"),
        ("file:///a/b?q#f", "file:///a/b"),
        ("file:///a/../b", "file:///b"),
        ("FILE://x/y", "file:///work/proj/FILE:/x/y"),
    ] {
        assert_eq!(target(path).as_deref(), Some(url), "{path:?}");
    }
    // A URL for another host, or one that does not decode, has no path here.
    for path in [
        "file://host/x",
        "file:///a/%2F",
        "file:///%E9",
        "file:///%zz",
    ] {
        assert_eq!(target(path), None, "{path:?}");
    }
    // Without a cwd or home to resolve against, a path that needs one links nowhere.
    assert_eq!(file_target("src", None, None), None);
    assert_eq!(file_target("src", Some("relative"), None), None);
    assert_eq!(file_target("~/x", Some("/w"), None), None);
    assert_eq!(
        file_target("/abs", None, None).as_deref(),
        Some("file:///abs")
    );
    // A URL over the limit is no target.
    let long = format!("/{}", "x".repeat(MAX_TARGET));
    assert_eq!(file_target(&long, None, None), None);
}

#[test]
fn a_column_finds_the_link_whose_text_takes_it() {
    let links = [
        link(2, 5, "https://a.example"),
        link(5, 6, "https://b.example"),
    ];
    assert_eq!(at(&links, 1), None);
    assert_eq!(
        at(&links, 2).map(|link| &*link.target),
        Some("https://a.example")
    );
    assert_eq!(
        at(&links, 4).map(|link| &*link.target),
        Some("https://a.example")
    );
    assert_eq!(
        at(&links, 5).map(|link| &*link.target),
        Some("https://b.example")
    );
    assert_eq!(at(&links, 6), None);
}

#[tokio::test]
async fn a_link_opens_as_the_only_argument_of_its_opener() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let record = dir.path().join("record");
    let opener = dir.path().join("opener");
    std::fs::write(
        &opener,
        format!(
            "#!/bin/sh\nprintf '%s|%s|%s' \"$#\" \"$1\" \"$(pwd)\" > '{}'\n",
            record.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&opener, std::fs::Permissions::from_mode(0o755)).unwrap();
    let target = "https://e.example/a b;$(touch x)&c'd";
    open_target(opener.to_str().unwrap(), target).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(&record).unwrap(),
        format!("1|{target}|/")
    );

    // A failure says why, for the flash.
    assert_eq!(
        open_target("false", target).await,
        Err("false exited with status 1".to_owned())
    );
    let missing = dir.path().join("missing");
    assert_eq!(
        open_target(missing.to_str().unwrap(), target).await,
        Err(format!("{} was not found", missing.display()))
    );
}
