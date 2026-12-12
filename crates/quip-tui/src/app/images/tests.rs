use super::*;
use crate::{
    app::tests::{attached, redraw},
    images::prepare,
    network::Update,
};
use quip_types::{
    ContentBlock, ConversationNode, Message, NodeId, NodePayload, Role, image::ImageDimensions,
};
use ratatui::{Terminal, backend::TestBackend};

/// A PNG of `width` x `height` pixels.
fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::new(width, height))
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
    bytes
}

fn source(bytes: &[u8], fill: char) -> BlobRef {
    BlobRef {
        sha256: fill.to_string().repeat(64),
        byte_length: bytes.len() as u64,
        media_type: "image/png".into(),
    }
}

/// A fullscreen chat on a kitty terminal holding a read of each image between two answers of
/// `filler` lines each, with each image's header size known.
fn chat(images: &[(BlobRef, ImageDimensions)], filler: usize) -> App {
    let mut app = history(images, filler);
    app.update(Update::ImageDimensions(
        images
            .iter()
            .map(|(source, size)| (source.sha256.clone(), Some(*size)))
            .collect(),
    ));
    app
}

/// [`chat`] before the image headers are read.
fn history(images: &[(BlobRef, ImageDimensions)], filler: usize) -> App {
    let mut app = attached();
    app.fullscreen = true;
    app.capabilities.images = Some(ImageProtocol::Kitty);
    let branch = app.branch.clone().unwrap();
    let filler = (filler > 0).then(|| {
        Message::text(
            Role::Assistant,
            (0..filler)
                .map(|line| format!("line {line}"))
                .collect::<Vec<_>>()
                .join("\n\n"),
        )
    });
    let mut messages: Vec<Message> = filler.iter().cloned().collect();
    for (index, (source, _)) in images.iter().enumerate() {
        let id = format!("call{index}");
        let mut call = Message::text(Role::Assistant, "");
        call.content = vec![ContentBlock::ToolCall {
            call_id: id.clone(),
            name: "read".into(),
            arguments: serde_json::json!({"path": format!("chart{index}.png")}),
            item: None,
        }];
        let mut result = Message::text(Role::Tool, "");
        result.content = vec![ContentBlock::Image {
            source: source.clone(),
        }];
        result.tool_call_id = Some(id);
        messages.push(call);
        messages.push(result);
    }
    messages.extend(filler);
    let nodes = messages
        .into_iter()
        .map(|message| ConversationNode {
            id: NodeId::new(),
            session_id: branch.session_id,
            branch_id: branch.id,
            parent: None,
            payload: NodePayload::Message(message),
            created_at: 1,
        })
        .collect();
    app.update(Update::History {
        branch,
        nodes,
        older: false,
        summaries: Vec::new(),
        names: Default::default(),
    });
    app
}

fn screen(terminal: &Terminal<TestBackend>) -> Vec<String> {
    let buffer = terminal.backend().buffer();
    buffer
        .content
        .chunks(usize::from(buffer.area.width))
        .map(|row| row.iter().map(|cell| cell.symbol()).collect())
        .collect()
}

/// The fetch the app asks the worker for, if any.
fn fetched(app: &mut App) -> Option<BlobRef> {
    let (tx, mut rx) = mpsc::channel(4);
    app.fetch_images(&tx);
    match rx.try_recv() {
        Ok(Action::FetchImage(source)) => Some(source),
        _ => None,
    }
}

const SIZE: ImageDimensions = ImageDimensions {
    width: 90,
    height: 45,
};

/// What a 90 x 45 image covers at a 9 x 18 cell: 60 columns and 15 rows.
const FIT: Fit = Fit {
    columns: 60,
    rows: 15,
};

/// Every block shown, tool output expanded.
fn expanded() -> quip_types::Appearance {
    quip_types::Appearance {
        expand_tool_output: true,
        ..quip_types::Appearance::full()
    }
}

/// The document row of the image's first row.
fn anchor(app: &App) -> usize {
    app.view
        .sources
        .iter()
        .position(|source| source.image.as_ref().is_some_and(|image| image.row == 0))
        .expect("an image row")
}

/// A chat whose image the client holds, scrolled to show the image's first row at the top of
/// the view from the next frame.
fn ready(fill: char) -> (App, BlobRef, Arc<Prepared>, Terminal<TestBackend>) {
    let bytes = png(90, 45);
    let image = source(&bytes, fill);
    let mut app = chat(&[(image.clone(), SIZE)], 40);
    let prepared = Arc::new(prepare("image/png", &bytes).unwrap());
    app.update(Update::ImageFetched(
        image.sha256.clone(),
        Some(Ok(prepared.clone())),
    ));
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    redraw(&mut app, &mut terminal);
    // The image starts below the view.
    assert!(app.take_image_commands().is_empty());
    app.scroll.scroll_to(anchor(&app), true);
    (app, image, prepared, terminal)
}

#[test]
fn a_kitty_terminal_shows_a_read_image_below_its_call() {
    let bytes = png(90, 45);
    let image = source(&bytes, 'a');
    let mut app = chat(&[(image.clone(), SIZE)], 0);
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    redraw(&mut app, &mut terminal);
    // Before the image is read its rows are kept, after a blank row, the first holding its
    // fallback line.
    let rows = screen(&terminal);
    let line = anchor(&app) - app.view.shown.start;
    assert!(
        rows[line].starts_with("[Image: [image/png] 90x45]"),
        "{rows:#?}"
    );
    assert!(rows[line - 1].trim().is_empty());
    assert!(
        rows[line + 1..line + 15]
            .iter()
            .all(|row| row.trim().is_empty())
    );
    assert!(app.take_image_commands().is_empty());
    assert!(!app.images_engaged());

    // The image is read once, and placed when it is ready.
    assert_eq!(fetched(&mut app), Some(image.clone()));
    assert_eq!(fetched(&mut app), None);
    let prepared = Arc::new(prepare("image/png", &bytes).unwrap());
    app.update(Update::ImageFetched(
        image.sha256.clone(),
        Some(Ok(prepared.clone())),
    ));
    assert_eq!(fetched(&mut app), None);
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal);
    assert!(rows[line].trim().is_empty(), "{}", rows[line]);
    let id = app.images.cache.get(&image.sha256).unwrap().0;
    assert_eq!(
        app.take_image_commands(),
        format!(
            "{}\x1b[{};1H\x1b_Ga=p,q=2,C=1,c=60,r=15,i={id}\x1b\\",
            kitty::transmit(id, &prepared.base64),
            line + 1
        )
    );
    assert!(app.images_engaged());
    // An unchanged frame sends nothing.
    redraw(&mut app, &mut terminal);
    assert!(app.take_image_commands().is_empty());
}

#[test]
fn a_scrolled_image_is_placed_again_cut_to_the_view() {
    let (mut app, image, _, mut terminal) = ready('b');
    redraw(&mut app, &mut terminal);
    let id = app.images.cache.get(&image.sha256).unwrap().0;
    assert!(app.take_image_commands().contains("a=t,f=100"));
    // Five of its rows above the view: 15 of its 45 pixel rows are cut off.
    let first = anchor(&app);
    app.scroll.scroll_to(first + 5, true);
    redraw(&mut app, &mut terminal);
    assert_eq!(
        app.take_image_commands(),
        format!(
            "{}\x1b[1;1H\x1b_Ga=p,q=2,C=1,c=60,i={id},y=15,h=30,r=10\x1b\\",
            kitty::DELETE_PLACEMENTS
        )
    );
    // Scrolled out of view: only the placement goes, and the terminal keeps the image.
    app.scroll.scroll_to(first + 20, true);
    redraw(&mut app, &mut terminal);
    assert_eq!(app.take_image_commands(), kitty::DELETE_PLACEMENTS);
    // Back in view with four rows above the bottom of the transcript: not sent again.
    let height = usize::from(app.view.area.height);
    app.scroll.scroll_to(first + 4 - height, true);
    redraw(&mut app, &mut terminal);
    assert_eq!(
        app.take_image_commands(),
        format!(
            "\x1b[{};1H\x1b_Ga=p,q=2,C=1,c=60,i={id},y=0,h=12,r=4\x1b\\",
            height - 3
        )
    );
}

#[test]
fn leaving_fullscreen_deletes_the_images_and_a_new_size_sends_them_again() {
    let (mut app, _, _, mut terminal) = ready('c');
    redraw(&mut app, &mut terminal);
    assert!(app.take_image_commands().contains("a=t,f=100"));
    app.before_terminal_stop();
    assert_eq!(app.take_image_commands(), kitty::DELETE_ALL);
    assert!(!app.images_engaged());
    redraw(&mut app, &mut terminal);
    assert!(app.take_image_commands().contains("a=t,f=100"));
    // A new size clears the screen, which may free the images: they are sent again, with no
    // placement left to delete.
    terminal.backend_mut().resize(90, 40);
    redraw(&mut app, &mut terminal);
    let commands = app.take_image_commands();
    assert!(!commands.contains("a=d"), "{commands:?}");
    assert!(commands.contains("a=t,f=100") && commands.contains("a=p,"));
}

#[test]
fn the_search_box_hides_an_image_it_overlaps_and_text_drawn_under_one_places_it_again() {
    let (mut app, _, _, mut terminal) = ready('d');
    // The image at the top of the view, under where the search box opens.
    redraw(&mut app, &mut terminal);
    assert!(app.take_image_commands().contains("a=p,"));
    app.search = Some(Default::default());
    redraw(&mut app, &mut terminal);
    assert_eq!(app.take_image_commands(), kitty::DELETE_PLACEMENTS);
    app.search = None;
    redraw(&mut app, &mut terminal);
    let commands = app.take_image_commands();
    assert!(commands.starts_with("\x1b[1;1H\x1b_Ga=p,"), "{commands:?}");
    // A flash over the image's cells is written under it, so the image goes on again after it.
    app.screen_flash(
        "Copied 1234 characters to the clipboard",
        std::time::Duration::from_secs(60),
    );
    redraw(&mut app, &mut terminal);
    let commands = app.take_image_commands();
    assert!(
        commands.starts_with(kitty::DELETE_PLACEMENTS),
        "{commands:?}"
    );
    assert!(commands.contains("a=p,"));
}

#[test]
fn images_stay_lines_without_kitty_or_with_show_images_off() {
    let bytes = png(90, 45);
    let image = source(&bytes, 'e');
    for kitty in [false, true] {
        let mut app = chat(&[(image.clone(), SIZE)], 0);
        if kitty {
            app.preferences.ui.terminal.show_images = false;
        } else {
            app.capabilities.images = Some(ImageProtocol::Iterm2);
        }
        app.apply_appearance(expanded());
        let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
        redraw(&mut app, &mut terminal);
        let rows = screen(&terminal);
        assert!(
            rows.iter()
                .any(|row| row.starts_with(" [Image: [image/png] 90x45]")),
            "{rows:#?}"
        );
        assert!(app.view.sources.iter().all(|source| source.image.is_none()));
        assert_eq!(fetched(&mut app), None);
        assert!(app.take_image_commands().is_empty());
    }
}

#[test]
fn an_expanded_result_leaves_out_the_lines_of_images_it_shows() {
    let bytes = png(90, 45);
    let image = source(&bytes, 'f');
    let mut app = chat(&[(image.clone(), SIZE)], 0);
    app.apply_appearance(expanded());
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal);
    // The box shows no line for it; the line below the box is the image's.
    assert!(
        !rows.iter().any(|row| row.starts_with(" [Image:")),
        "{rows:#?}"
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row.starts_with("[Image: [image/png] 90x45]"))
            .count(),
        1
    );
}

#[test]
fn an_image_that_cannot_be_drawn_is_its_fallback_line_and_is_not_read_again() {
    let bytes = png(90, 45);
    let image = source(&bytes, 'g');
    let mut app = chat(&[(image.clone(), SIZE)], 0);
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    redraw(&mut app, &mut terminal);
    assert_eq!(fetched(&mut app), Some(image.clone()));
    // A lost connection lets it be asked for again.
    app.update(Update::ImageFetched(image.sha256.clone(), None));
    assert_eq!(fetched(&mut app), Some(image.clone()));
    app.update(Update::ImageFetched(
        image.sha256.clone(),
        Some(Err("the stored bytes are not image/png".into())),
    ));
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal);
    assert!(
        rows.iter()
            .any(|row| row.starts_with("[Image: [image/png] 90x45]")),
        "{rows:#?}"
    );
    // The line alone: no rows are kept for the image.
    assert!(app.view.sources.iter().all(|source| source.image.is_none()));
    assert_eq!(fetched(&mut app), None);
    assert!(app.take_image_commands().is_empty());
}

#[test]
fn an_image_whose_size_is_unknown_is_read_then_laid_out() {
    let bytes = png(90, 45);
    let image = source(&bytes, 'h');
    let mut app = history(&[(image.clone(), SIZE)], 0);
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    redraw(&mut app, &mut terminal);
    // One row, its fallback line, until the image is read.
    let rows: Vec<_> = app
        .view
        .sources
        .iter()
        .filter_map(|source| source.image.clone())
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].row, rows[0].fit), (0, None));
    assert_eq!(fetched(&mut app), Some(image.clone()));
    app.update(Update::ImageFetched(
        image.sha256.clone(),
        Some(Ok(Arc::new(prepare("image/png", &bytes).unwrap()))),
    ));
    redraw(&mut app, &mut terminal);
    let rows: Vec<_> = app
        .view
        .sources
        .iter()
        .filter_map(|source| source.image.clone())
        .collect();
    assert_eq!(rows.len(), 15);
    assert!(rows.iter().all(|row| row.fit == Some(FIT)));
    let commands = app.take_image_commands();
    assert!(commands.contains("a=t,f=100") && commands.contains("c=60,r=15"));
}

#[test]
fn turning_images_off_or_a_new_cell_size_lays_the_transcript_out_again() {
    let bytes = png(90, 45);
    let image = source(&bytes, 'i');
    let mut app = chat(&[(image.clone(), SIZE)], 0);
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    let image_rows = |app: &App| {
        app.view
            .sources
            .iter()
            .filter(|source| source.image.is_some())
            .count()
    };
    redraw(&mut app, &mut terminal);
    assert_eq!(image_rows(&app), 15);
    app.preferences.ui.terminal.show_images = false;
    redraw(&mut app, &mut terminal);
    assert_eq!(image_rows(&app), 0);
    app.preferences.ui.terminal.show_images = true;
    redraw(&mut app, &mut terminal);
    assert_eq!(image_rows(&app), 15);
    // Square cells: the image keeps its 60 columns and needs 30 rows.
    app.images.cell = CellSize {
        width: 9,
        height: 9,
    };
    redraw(&mut app, &mut terminal);
    assert_eq!(image_rows(&app), 30);
}
