use super::*;
mod viewer;
use crate::{
    app::tests::{attached, redraw},
    images::{
        cache::{MAX_IMAGES, MAX_TRANSMISSION_BYTES},
        prepare,
    },
    network::Update,
    terminal::{Inline, InlinePlan},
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
    let filler = (filler > 0).then(|| lines(filler));
    let mut messages: Vec<Message> = filler.iter().cloned().collect();
    for (index, (source, _)) in images.iter().enumerate() {
        messages.extend(read(index, source));
    }
    messages.extend(filler);
    let nodes = nodes(&app, messages);
    show(&mut app, nodes);
    app
}

/// An answer of `count` paragraphs of one line each.
fn lines(count: usize) -> Message {
    Message::text(
        Role::Assistant,
        (0..count)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n\n"),
    )
}

/// A read call, the `index`th of its chat, and its result: the image `source`.
fn read(index: usize, source: &BlobRef) -> [Message; 2] {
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
    [call, result]
}

/// `messages` as nodes of the attached chat's branch.
fn nodes(app: &App, messages: Vec<Message>) -> Vec<ConversationNode> {
    let branch = app.branch.as_ref().unwrap();
    messages
        .into_iter()
        .map(|message| ConversationNode {
            step_ms: None,
            id: NodeId::new(),
            session_id: branch.session_id,
            branch_id: branch.id,
            parent: None,
            payload: NodePayload::Message(message),
            created_at: 1,
        })
        .collect()
}

/// Show `nodes` as the attached chat's history.
fn show(app: &mut App, nodes: Vec<ConversationNode>) {
    let branch = app.branch.clone().unwrap();
    app.update(Update::History {
        branch,
        nodes,
        older: false,
        summaries: Vec::new(),
        names: Default::default(),
    });
}

fn screen(terminal: &Terminal<TestBackend>) -> Vec<String> {
    let buffer = terminal.backend().buffer();
    buffer
        .content
        .chunks(usize::from(buffer.area.width))
        .map(|row| row.iter().map(|cell| cell.symbol()).collect())
        .collect()
}

impl App {
    fn supply_picture(
        &mut self,
        key: String,
        protocol: ImageProtocol,
        result: Result<Arc<Prepared>, String>,
    ) {
        if let Some(read) = &self.images.fetching {
            self.update(Update::ImageFetched(
                key,
                protocol,
                result,
                Arc::downgrade(&read.scope),
            ));
        } else {
            // Viewer fixtures may start with an already primed cache.
            self.image_fetched(key, protocol, result);
        }
    }
}

/// The fetch the app asks the worker for, if any.
fn fetched(app: &mut App) -> Option<BlobRef> {
    fetched_for(app).map(|(source, _)| source)
}

/// The fetch the app asks the worker for, if any, with the protocol it is for.
fn fetched_for(app: &mut App) -> Option<(BlobRef, ImageProtocol)> {
    let (tx, mut rx) = mpsc::channel(4);
    app.fetch_images(&tx);
    match rx.try_recv() {
        Ok(Action::FetchImage(source, protocol, _)) => Some((source, protocol)),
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
pub(in crate::app) fn ready(fill: char) -> (App, BlobRef, Arc<Prepared>, Terminal<TestBackend>) {
    ready_for(fill, ImageProtocol::Kitty)
}

fn ready_for(
    fill: char,
    protocol: ImageProtocol,
) -> (App, BlobRef, Arc<Prepared>, Terminal<TestBackend>) {
    let bytes = png(90, 45);
    let image = source(&bytes, fill);
    let mut app = chat(&[(image.clone(), SIZE)], 40);
    app.capabilities.images = Some(protocol);
    let prepared = Arc::new(prepare("image/png", &bytes, protocol).unwrap());
    app.supply_picture(image.sha256.clone(), protocol, Ok(prepared.clone()));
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
    let prepared = Arc::new(prepare("image/png", &bytes, ImageProtocol::Kitty).unwrap());
    app.supply_picture(
        image.sha256.clone(),
        ImageProtocol::Kitty,
        Ok(prepared.clone()),
    );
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
            app.capabilities.images = None;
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
    // Nothing else is asked for while the read is out.
    assert_eq!(fetched(&mut app), None);
    app.supply_picture(
        image.sha256.clone(),
        ImageProtocol::Kitty,
        Err("the stored bytes are not image/png".into()),
    );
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
    app.supply_picture(
        image.sha256.clone(),
        ImageProtocol::Kitty,
        Ok(Arc::new(
            prepare("image/png", &bytes, ImageProtocol::Kitty).unwrap(),
        )),
    );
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

/// A regular-layout chat on a kitty terminal showing `nodes`, with the size of `image` known.
fn regular(nodes: impl FnOnce(&App) -> Vec<ConversationNode>, image: &BlobRef) -> App {
    let mut app = attached();
    app.capabilities.images = Some(ImageProtocol::Kitty);
    app.fullscreen = false;
    let nodes = nodes(&app);
    show(&mut app, nodes);
    app.update(Update::ImageDimensions(vec![(
        image.sha256.clone(),
        Some(SIZE),
    )]));
    app
}

/// Draw a regular-layout frame of `app` on an 80 x 40 terminal that last showed what `inline`
/// holds, as the client does: how the terminal was updated, the rows and their images.
fn draw_regular(
    app: &mut App,
    inline: &mut Inline,
) -> (InlinePlan, Vec<Line<'static>>, Vec<Option<RowImage>>) {
    draw_regular_into(app, inline, &mut Vec::new())
}

/// [`draw_regular`], writing the update to `output`.
fn draw_regular_into(
    app: &mut App,
    inline: &mut Inline,
    output: &mut Vec<u8>,
) -> (InlinePlan, Vec<Line<'static>>, Vec<Option<RowImage>>) {
    let (lines, links, images) = app.inline_frame(80, 40);
    let length = lines.len();
    let plan = inline
        .draw_linked(output, 80, 40, lines.clone(), links, images.clone())
        .unwrap();
    app.inline_drawn(80, length - inline.on_screen());
    (plan, lines, images)
}

/// The image rows of the document: an image the regular layout does not hold is one row, its
/// fallback line, and takes no size.
fn image_rows(app: &App) -> Vec<ImageRow> {
    app.view
        .sources
        .iter()
        .filter_map(|source| source.image.clone())
        .collect()
}

/// The regular layout keeps an image to its fallback line until the client holds it. Read
/// while that line is on the screen, the image takes its rows there and is printed over them
/// by rewriting the screen from the image down; the cache dropping it later leaves it printed
/// under the same ID.
#[test]
fn the_regular_layout_prints_an_image_read_while_its_line_is_on_the_screen() {
    let bytes = png(90, 45);
    let image = source(&bytes, 'j');
    let mut app = regular(|app| nodes(app, read(0, &image).into()), &image);
    let mut inline = Inline::default();
    let (_, lines, images) = draw_regular(&mut app, &mut inline);
    let first = anchor(&app);
    assert_eq!(lines[first].to_string(), "[Image: [image/png] 90x45]");
    assert!(images.iter().all(Option::is_none));
    let rows = image_rows(&app);
    assert_eq!((rows.len(), rows[0].fit), (1, None));
    assert_eq!(fetched(&mut app), Some(image.clone()));
    app.supply_picture(
        image.sha256.clone(),
        ImageProtocol::Kitty,
        Ok(Arc::new(
            prepare("image/png", &bytes, ImageProtocol::Kitty).unwrap(),
        )),
    );
    let (plan, lines, images) = draw_regular(&mut app, &mut inline);
    assert!(matches!(plan, InlinePlan::From { .. }), "{plan:?}");
    assert_eq!(image_rows(&app).len(), 15);
    assert_eq!(lines[first].width(), 0);
    assert!(
        lines[first + 1..first + 15]
            .iter()
            .all(|line| line.width() == 0)
    );
    assert_eq!(images.len(), first + 1);
    let shown = images[first].clone().unwrap();
    assert_eq!(shown.fit, FIT);
    // The cache drops it among sixteen newer images; the printed image keeps its data.
    for fill in 0..16u8 {
        let key = format!("{fill:064}");
        let other = Arc::new(prepare("image/png", &png(2, 2), ImageProtocol::Kitty).unwrap());
        app.images.cache.insert(key.as_str().into(), other);
    }
    app.images.cache.trim(|_| false);
    assert!(!app.images.cache.contains(&image.sha256));
    let (plan, _, images) = draw_regular(&mut app, &mut inline);
    assert_eq!(plan, InlinePlan::Unchanged);
    assert_eq!(images[first], Some(shown.clone()));
    assert!(Arc::ptr_eq(
        &images[first].as_ref().unwrap().image,
        &shown.image
    ));
}

/// A chat opened in the regular layout with an image above the screen, which the client does
/// not read, shows that image as its fallback line alone, not above rows that would stay blank
/// in scrollback.
#[test]
fn a_chat_opened_in_the_regular_layout_keeps_an_image_above_the_screen_to_its_line() {
    let bytes = png(90, 45);
    let image = source(&bytes, 'k');
    let mut app = regular(
        |app| {
            let mut messages = Vec::from(read(0, &image));
            messages.push(lines(30));
            nodes(app, messages)
        },
        &image,
    );
    let mut inline = Inline::default();
    draw_regular(&mut app, &mut inline);
    let (_, lines, images) = draw_regular(&mut app, &mut inline);
    let first = anchor(&app);
    assert!(first < app.view.shown.start, "{first} {:?}", app.view.shown);
    assert_eq!(lines[first].to_string(), "[Image: [image/png] 90x45]");
    let rows = image_rows(&app);
    assert_eq!((rows.len(), rows[0].fit), (1, None));
    // The answer follows after one blank row.
    assert!(lines[first + 1].to_string().trim().is_empty());
    assert_eq!(lines[first + 2].to_string().trim(), "line 0");
    assert!(images.iter().all(Option::is_none));
    assert_eq!(fetched(&mut app), None);
}

/// An image whose read finishes after output pushed its line off the screen takes its rows
/// and is printed over them when the chat is printed again for the rows that changed above
/// the screen.
#[test]
fn the_regular_layout_prints_an_image_read_after_its_line_left_the_screen() {
    let bytes = png(90, 45);
    let image = source(&bytes, 'l');
    let mut shown = Vec::new();
    let mut app = regular(
        |app| {
            shown = nodes(app, read(0, &image).into());
            shown.clone()
        },
        &image,
    );
    let mut inline = Inline::default();
    draw_regular(&mut app, &mut inline);
    let first = anchor(&app);
    assert!(app.view.shown.contains(&first));
    assert_eq!(fetched(&mut app), Some(image.clone()));
    // The answer pushes the image's line into scrollback before the read finishes.
    shown.extend(nodes(&app, vec![lines(30)]));
    show(&mut app, shown);
    let (plan, _, _) = draw_regular(&mut app, &mut inline);
    assert!(matches!(plan, InlinePlan::From { .. }), "{plan:?}");
    assert!(first < app.view.shown.start);
    app.supply_picture(
        image.sha256.clone(),
        ImageProtocol::Kitty,
        Ok(Arc::new(
            prepare("image/png", &bytes, ImageProtocol::Kitty).unwrap(),
        )),
    );
    let (plan, lines, images) = draw_regular(&mut app, &mut inline);
    assert_eq!(plan, InlinePlan::Full);
    assert_eq!(images[first].as_ref().map(|image| image.fit), Some(FIT));
    assert!(
        lines[first..first + 15]
            .iter()
            .all(|line| line.width() == 0)
    );
}

/// An image printed once is shown again lower down from the data the first holds, without
/// reading it again.
#[test]
fn the_regular_layout_shows_a_printed_image_again_without_reading_it() {
    let bytes = png(90, 45);
    let image = source(&bytes, 'm');
    let mut shown = Vec::new();
    let mut app = regular(
        |app| {
            shown = nodes(app, read(0, &image).into());
            shown.clone()
        },
        &image,
    );
    let mut inline = Inline::default();
    draw_regular(&mut app, &mut inline);
    assert_eq!(fetched(&mut app), Some(image.clone()));
    app.supply_picture(
        image.sha256.clone(),
        ImageProtocol::Kitty,
        Ok(Arc::new(
            prepare("image/png", &bytes, ImageProtocol::Kitty).unwrap(),
        )),
    );
    let (_, _, images) = draw_regular(&mut app, &mut inline);
    let first = images.iter().flatten().next().unwrap().clone();
    // The cache drops it, then a second read of the same image arrives.
    for fill in 0..17u8 {
        let key = format!("{fill:064}");
        let other = Arc::new(prepare("image/png", &png(2, 2), ImageProtocol::Kitty).unwrap());
        app.images.cache.insert(key.as_str().into(), other);
    }
    app.images.cache.trim(|_| false);
    assert!(!app.images.cache.contains(&image.sha256));
    shown.extend(nodes(&app, read(1, &image).into()));
    show(&mut app, shown);
    let (_, _, images) = draw_regular(&mut app, &mut inline);
    assert_eq!(fetched(&mut app), None);
    let printed: Vec<_> = images.iter().flatten().collect();
    assert_eq!(printed.len(), 2);
    assert_eq!(*printed[0], first);
    assert_ne!(printed[1].id, first.id);
    assert!(Arc::ptr_eq(&printed[1].image, &first.image));
}

/// The rows an exit from fullscreen leaves in the terminal print the images the client holds,
/// as the reference agent's do.
#[test]
fn the_rows_left_at_exit_print_the_images_the_client_holds() {
    let (mut app, image, _, mut terminal) = ready('m');
    redraw(&mut app, &mut terminal);
    assert!(app.take_image_commands().contains("a=p,"));
    app.release_images();
    assert_eq!(app.take_image_commands(), kitty::DELETE_ALL);
    let mut lines = app.exit_document(80, 40);
    let images = app.inline_images(&mut lines);
    let first = anchor(&app);
    let shown = images[first].as_ref().expect("the image");
    assert_eq!(shown.fit, FIT);
    assert_eq!(
        shown.image.base64,
        app.images.cache.get(&image.sha256).unwrap().1.base64
    );
    assert_eq!(lines[first].width(), 0);
}

/// Images of `dimensions` under hashes of their own, each made ready as `base64` bytes of data.
fn fakes(
    count: usize,
    dimensions: ImageDimensions,
    base64: usize,
) -> Vec<(BlobRef, ImageDimensions, Arc<Prepared>)> {
    let data: Arc<str> = "A".repeat(base64).into();
    (0..count)
        .map(|index| {
            let source = BlobRef {
                sha256: format!("{index:064}"),
                byte_length: 100,
                media_type: "image/png".into(),
            };
            let prepared = Arc::new(Prepared {
                base64: data.clone(),
                dimensions,
            });
            (source, dimensions, prepared)
        })
        .collect()
}

/// In fullscreen the client reads the images within a screen of the view once each, and keeps
/// them while the view stays, however many there are and however large: the cache's bounds
/// apply to the images the view does not want, so it does not drop the nearest image to make
/// room for the next one and read it again in turn.
#[test]
fn images_read_for_the_view_are_read_once_while_it_stays() {
    let wide = ImageDimensions {
        width: 2000,
        height: 100,
    };
    // 32 MB decoded, in four rows.
    let large = ImageDimensions {
        width: 8000,
        height: 1000,
    };
    let half = (MAX_TRANSMISSION_BYTES / 2) as usize;
    // The images, and how many the cache keeps once the view leaves them.
    let cases = [
        // More images than the cache keeps out of view.
        (fakes(MAX_IMAGES + 2, wide, 4), MAX_IMAGES),
        // More data than it keeps: 36 MiB.
        (fakes(3, wide, half - half / 4), 2),
        // More decoded pixels than it keeps: 96 MB.
        (fakes(3, large, 4), 2),
        // One image larger decoded than the bound alone: 72 MB.
        (
            fakes(
                1,
                ImageDimensions {
                    width: 6000,
                    height: 3000,
                },
                4,
            ),
            0,
        ),
    ];
    for (images, kept) in cases {
        let sources: Vec<_> = images
            .iter()
            .map(|(source, size, _)| (source.clone(), *size))
            .collect();
        let mut app = chat(&sources, 60);
        let mut terminal = Terminal::new(TestBackend::new(80, 120)).unwrap();
        redraw(&mut app, &mut terminal);
        app.scroll.scroll_to(0, true);
        redraw(&mut app, &mut terminal);
        // Every image is below the view, within a screen of it.
        let shown = app.view.shown.clone();
        let anchors: Vec<usize> = app
            .view
            .sources
            .iter()
            .enumerate()
            .filter(|(_, source)| source.image.as_ref().is_some_and(|image| image.row == 0))
            .map(|(row, _)| row)
            .collect();
        assert_eq!(anchors.len(), images.len());
        assert!(
            anchors
                .iter()
                .all(|&row| row >= shown.end && row < shown.end + shown.len()),
            "{anchors:?} {shown:?}"
        );
        let mut reads = Vec::new();
        for _ in 0..3 * images.len() {
            let Some(source) = fetched(&mut app) else {
                break;
            };
            let (_, _, prepared) = images
                .iter()
                .find(|(image, _, _)| *image == source)
                .unwrap();
            reads.push(source.sha256.clone());
            app.supply_picture(source.sha256, ImageProtocol::Kitty, Ok(prepared.clone()));
            redraw(&mut app, &mut terminal);
        }
        assert_eq!(reads.len(), images.len(), "{reads:?}");
        assert_eq!(
            reads.iter().collect::<HashSet<_>>().len(),
            images.len(),
            "{reads:?}"
        );
        assert_eq!(fetched(&mut app), None);
        // A short window at the end of the chat no longer wants them, and the cache drops
        // them to its bounds.
        terminal.backend_mut().resize(80, 20);
        redraw(&mut app, &mut terminal);
        let end = app.view.sources.len();
        app.scroll.scroll_to(end, true);
        redraw(&mut app, &mut terminal);
        let view = app.view.shown.clone();
        assert!(
            anchors.iter().all(|&row| row + view.len() < view.start),
            "{anchors:?} {view:?}"
        );
        assert_eq!(app.images.cache.len(), kept);
    }
}

/// The rows an exit from fullscreen leaves keep an image to its fallback line when the client
/// does not hold it, though fullscreen kept rows for it: those rows are printed once.
#[test]
fn the_rows_left_at_exit_keep_an_image_the_client_does_not_hold_to_its_line() {
    let bytes = png(90, 45);
    let (held, unread) = (source(&bytes, 'p'), source(&bytes, 'q'));
    let mut app = chat(&[(held.clone(), SIZE), (unread.clone(), SIZE)], 0);
    app.supply_picture(
        held.sha256.clone(),
        ImageProtocol::Kitty,
        Ok(Arc::new(
            prepare("image/png", &bytes, ImageProtocol::Kitty).unwrap(),
        )),
    );
    let mut terminal = Terminal::new(TestBackend::new(80, 60)).unwrap();
    redraw(&mut app, &mut terminal);
    assert_eq!(image_rows(&app).len(), 30);
    app.release_images();
    let mut lines = app.exit_document(80, 60);
    let images = app.inline_images(&mut lines);
    let rows = image_rows(&app);
    assert_eq!(rows.len(), 16);
    let last = rows.last().unwrap();
    assert_eq!((&*last.source, last.row, last.fit), (&unread, 0, None));
    let first = anchor(&app);
    assert_eq!(images[first].as_ref().map(|image| image.fit), Some(FIT));
    assert_eq!(images.iter().flatten().count(), 1);
    let line = app
        .view
        .sources
        .iter()
        .position(|source| {
            source
                .image
                .as_ref()
                .is_some_and(|image| *image.source == unread)
        })
        .unwrap();
    assert_eq!(lines[line].to_string(), "[Image: [image/png] 90x45]");
}

/// A 37 x 91 image, which iTerm2 draws 25 columns wide at a 9 x 18 cell and kitty 24, as the
/// reference agent sizes them: only kitty's cell counts are chosen to distort it less.
const NARROW: ImageDimensions = ImageDimensions {
    width: 37,
    height: 91,
};

/// The regular layout on an iTerm2 terminal reads an image for iTerm2 and prints the stored
/// bytes over the rows it keeps, as the reference agent prints them: the rows first, then the
/// image from the cursor moved up to their first row.
#[test]
fn the_regular_layout_prints_iterm2_images() {
    let bytes = png(37, 91);
    let image = source(&bytes, 'r');
    let mut app = regular(|app| nodes(app, read(0, &image).into()), &image);
    app.capabilities.images = Some(ImageProtocol::Iterm2);
    app.update(Update::ImageDimensions(vec![(
        image.sha256.clone(),
        Some(NARROW),
    )]));
    let mut inline = Inline::default();
    let (_, lines, images) = draw_regular(&mut app, &mut inline);
    let first = anchor(&app);
    assert_eq!(lines[first].to_string(), "[Image: [image/png] 37x91]");
    assert!(images.iter().all(Option::is_none));
    assert_eq!(
        fetched_for(&mut app),
        Some((image.clone(), ImageProtocol::Iterm2))
    );
    let prepared = Arc::new(prepare("image/png", &bytes, ImageProtocol::Iterm2).unwrap());
    app.supply_picture(
        image.sha256.clone(),
        ImageProtocol::Iterm2,
        Ok(prepared.clone()),
    );
    let mut output = Vec::new();
    let (_, lines, images) = draw_regular_into(&mut app, &mut inline, &mut output);
    let shown = images[first].clone().expect("the image");
    assert_eq!(shown.protocol, ImageProtocol::Iterm2);
    assert_eq!(
        shown.fit,
        Fit {
            columns: 25,
            rows: 30
        }
    );
    assert!(Arc::ptr_eq(&shown.image, &prepared));
    assert!(
        lines[first..first + 30]
            .iter()
            .all(|line| line.width() == 0)
    );
    let output = String::from_utf8(output).unwrap();
    let command = crate::images::iterm2::display(&prepared.base64, shown.fit);
    assert!(
        command.starts_with(&format!(
            "\x1b]1337;File=inline=1;size={};width=25;height=30:",
            bytes.len()
        )),
        "{command:?}"
    );
    assert!(
        output.contains(&format!("\x1b[29A{command}\r\n")),
        "{output:?}"
    );
    assert!(!output.contains("\x1b_G"), "{output:?}");
    // The next frame leaves the printed image alone.
    let (plan, _, _) = draw_regular(&mut app, &mut inline);
    assert_eq!(plan, InlinePlan::Unchanged);
}

#[test]
fn fullscreen_draws_iterm2_images_and_the_exit_prints_them() {
    let bytes = png(90, 45);
    let image = source(&bytes, 's');
    let mut app = chat(&[(image.clone(), SIZE)], 0);
    app.capabilities.images = Some(ImageProtocol::Iterm2);
    app.apply_appearance(expanded());
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    redraw(&mut app, &mut terminal);
    let row = anchor(&app) - app.view.shown.start;
    assert!(screen(&terminal)[row].starts_with("[Image: [image/png] 90x45]"));
    assert_eq!(image_rows(&app).len(), usize::from(FIT.rows));
    assert!(app.take_image_commands().is_empty());
    assert_eq!(
        fetched_for(&mut app),
        Some((image.clone(), ImageProtocol::Iterm2))
    );
    let prepared = Arc::new(prepare("image/png", &bytes, ImageProtocol::Iterm2).unwrap());
    app.supply_picture(
        image.sha256.clone(),
        ImageProtocol::Iterm2,
        Ok(prepared.clone()),
    );
    redraw(&mut app, &mut terminal);
    let command = iterm2::display(&prepared.base64, FIT);
    assert_eq!(
        app.take_image_commands(),
        format!("\x1b[{};1H{command}", row + 1)
    );
    assert!(app.images_engaged());
    redraw(&mut app, &mut terminal);
    assert_eq!(fetched(&mut app), None);
    assert!(app.take_image_commands().is_empty());
    app.before_terminal_stop();
    assert!(!app.images_engaged());
    assert!(app.take_image_commands().is_empty());
    // The rows an exit leaves print it.
    let mut lines = app.exit_document(80, 40);
    let images = app.inline_images(&mut lines);
    let first = anchor(&app);
    let shown = images[first].as_ref().expect("the image");
    assert_eq!((shown.protocol, shown.fit), (ImageProtocol::Iterm2, FIT));
    assert!(Arc::ptr_eq(&shown.image, &prepared));
    assert_eq!(lines[first].width(), 0);
}

/// iTerm2 places whole images. A partial view must fit them inside the visible rows.
#[test]
fn fullscreen_iterm2_preserves_the_dock_and_clears_vacated_cells() {
    use ratatui::{backend::Backend, buffer::Cell};

    let (mut app, _, prepared, mut terminal) = ready_for('i', ImageProtocol::Iterm2);
    redraw(&mut app, &mut terminal);
    let whole = iterm2::display(&prepared.base64, FIT);
    assert_eq!(app.take_image_commands(), format!("\x1b[1;1H{whole}"));

    // Simulate two cells of the image, which the terminal writes independently
    // of ratatui. An unchanged frame must leave both in place.
    let mut pixel = Cell::default();
    pixel.set_symbol("#");
    terminal
        .backend_mut()
        .draw([(0, 0, &pixel), (50, 0, &pixel)].into_iter())
        .unwrap();
    redraw(&mut app, &mut terminal);
    assert!(app.take_image_commands().is_empty());
    let top = |terminal: &Terminal<TestBackend>, x: u16| {
        terminal.backend().buffer()[(x, 0)].symbol() == "#"
    };
    assert!(top(&terminal, 0) && top(&terminal, 50));

    // Ten of fifteen rows fit. Its first cell remains and its 51st clears
    // even though both frames had a blank cell beneath the image there.
    let first = anchor(&app);
    app.scroll.scroll_to(first + 5, true);
    redraw(&mut app, &mut terminal);
    let fit = Fit {
        columns: 40,
        rows: 10,
    };
    assert_eq!(
        app.take_image_commands(),
        format!("\x1b[1;1H{}", iterm2::display(&prepared.base64, fit))
    );
    assert!(top(&terminal, 0) && !top(&terminal, 50));
    assert_eq!(app.images.placed[0].fit, fit);

    // Only four rows of the image are visible above the composer.
    let height = usize::from(app.view.area.height);
    app.scroll.scroll_to(first + 4 - height, true);
    redraw(&mut app, &mut terminal);
    let placement = &app.images.placed[0];
    assert_eq!(placement.fit.rows, 4);
    assert_eq!(placement.fit.columns, 16);
    assert_eq!(placement.y + placement.fit.rows, app.view.area.bottom());
    assert!(app.take_image_commands().contains("width=16;height=4:"));
    assert!(!top(&terminal, 0));
}

#[test]
fn adjacent_iterm2_previews_draw_once_each_in_separate_rows() {
    use crate::terminal::model::Screen;

    let wide = png(90, 45);
    let tall = png(37, 91);
    let left = source(&wide, 'a');
    let right = source(&tall, 'b');
    let mut app = chat(&[(left.clone(), SIZE), (right.clone(), NARROW)], 0);
    app.capabilities.images = Some(ImageProtocol::Iterm2);
    let mut terminal = Terminal::new(TestBackend::new(80, 80)).unwrap();
    let mut screen = Screen::new(80, 80);
    redraw(&mut app, &mut terminal);
    for (image, bytes) in [(left, wide), (right, tall)] {
        app.supply_picture(
            image.sha256,
            ImageProtocol::Iterm2,
            Ok(Arc::new(
                prepare("image/png", &bytes, ImageProtocol::Iterm2).unwrap(),
            )),
        );
        redraw(&mut app, &mut terminal);
        let commands = app.take_image_commands();
        assert_eq!(commands.matches("]1337;").count(), 1);
        screen.feed(commands.as_bytes());
    }
    let placed = screen.cell_images();
    assert_eq!(placed.len(), 2);
    assert_eq!((placed[0].columns, placed[0].rows), (60, 15));
    assert_eq!((placed[1].columns, placed[1].rows), (25, 30));
    assert!(placed[0].row + 15 < placed[1].row);
    assert!(placed[1].row + 30 <= usize::from(app.view.area.bottom()));
    redraw(&mut app, &mut terminal);
    assert!(app.take_image_commands().is_empty());
}

#[test]
fn iterm2_repaints_after_search_resize_or_protocol_change() {
    let (mut app, image, _, mut terminal) = ready_for('j', ImageProtocol::Iterm2);
    redraw(&mut app, &mut terminal);
    let whole = app.take_image_commands();
    assert!(whole.contains("]1337;"));
    app.search = Some(Default::default());
    redraw(&mut app, &mut terminal);
    assert!(app.take_image_commands().is_empty());
    assert!(!app.images_engaged());
    app.search = None;
    redraw(&mut app, &mut terminal);
    assert_eq!(app.take_image_commands(), whole);
    // A height-only resize keeps the width and the transcript wrapping.
    terminal.backend_mut().resize(80, 42);
    redraw(&mut app, &mut terminal);
    assert_eq!(app.take_image_commands(), whole);
    app.preferences.ui.terminal.show_images = false;
    redraw(&mut app, &mut terminal);
    assert!(!app.images_engaged());
    assert!(app.take_image_commands().is_empty());
    assert_eq!(fetched(&mut app), None);
    app.preferences.ui.terminal.show_images = true;
    app.scroll.scroll_to(0, true);
    redraw(&mut app, &mut terminal);
    app.scroll.scroll_to(anchor(&app), true);
    redraw(&mut app, &mut terminal);
    assert_eq!(app.take_image_commands(), whole);

    app.capabilities.images = Some(ImageProtocol::Kitty);
    redraw(&mut app, &mut terminal);
    assert!(!app.images_engaged());
    assert!(app.take_image_commands().is_empty());
    assert_eq!(fetched_for(&mut app), Some((image, ImageProtocol::Kitty)));
}

/// A fullscreen chat on an iTerm2 terminal reads images within a screen of the view
/// and keeps them while the view wants them.
#[test]
fn fullscreen_reads_iterm2_images_near_the_view() {
    let bytes = png(90, 45);
    let (near, far) = (source(&bytes, 'v'), source(&bytes, 'w'));
    let mut app = chat(&[(near.clone(), SIZE)], 0);
    app.capabilities.images = Some(ImageProtocol::Iterm2);
    // A long answer, then a second read far below the view.
    let mut shown = nodes(&app, read(0, &near).into());
    shown.extend(nodes(&app, vec![lines(200)]));
    shown.extend(nodes(&app, read(1, &far).into()));
    show(&mut app, shown);
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    redraw(&mut app, &mut terminal);
    app.scroll.scroll_to(0, true);
    redraw(&mut app, &mut terminal);
    assert_eq!(fetched(&mut app), Some(near.clone()));
    app.supply_picture(
        near.sha256.clone(),
        ImageProtocol::Iterm2,
        Ok(Arc::new(
            prepare("image/png", &bytes, ImageProtocol::Iterm2).unwrap(),
        )),
    );
    redraw(&mut app, &mut terminal);
    // The far image is not near the view.
    assert_eq!(fetched(&mut app), None);
    assert!(app.images.cache.contains(&near.sha256));
}

/// When `[ui.terminal]` names another protocol, the images made ready for the old one are
/// forgotten: the regular layout prints their fallback lines again, reads them again for the
/// new protocol, drops a read for the old one that arrives late, and prints them for the new.
#[test]
fn a_new_image_protocol_reads_the_images_again_for_it() {
    let bytes = png(90, 45);
    let image = source(&bytes, 't');
    let mut app = regular(|app| nodes(app, read(0, &image).into()), &image);
    let mut inline = Inline::default();
    draw_regular(&mut app, &mut inline);
    assert_eq!(
        fetched_for(&mut app),
        Some((image.clone(), ImageProtocol::Kitty))
    );
    let kitty = Arc::new(prepare("image/png", &bytes, ImageProtocol::Kitty).unwrap());
    app.supply_picture(
        image.sha256.clone(),
        ImageProtocol::Kitty,
        Ok(kitty.clone()),
    );
    let (_, _, images) = draw_regular(&mut app, &mut inline);
    let first = anchor(&app);
    assert_eq!(
        images[first].as_ref().map(|image| image.protocol),
        Some(ImageProtocol::Kitty)
    );

    app.capabilities.images = Some(ImageProtocol::Iterm2);
    let (_, lines, images) = draw_regular(&mut app, &mut inline);
    assert!(images.iter().all(Option::is_none));
    assert_eq!(lines[first].to_string(), "[Image: [image/png] 90x45]");
    assert_eq!(image_rows(&app).len(), 1);
    assert_eq!(
        fetched_for(&mut app),
        Some((image.clone(), ImageProtocol::Iterm2))
    );
    // A kitty read that arrives now is dropped, and the iTerm2 read is still awaited.
    app.supply_picture(image.sha256.clone(), ImageProtocol::Kitty, Ok(kitty));
    assert!(!app.images.cache.contains(&image.sha256));
    assert_eq!(fetched(&mut app), None);
    let iterm2 = Arc::new(prepare("image/png", &bytes, ImageProtocol::Iterm2).unwrap());
    app.supply_picture(
        image.sha256.clone(),
        ImageProtocol::Iterm2,
        Ok(iterm2.clone()),
    );
    let (_, _, images) = draw_regular(&mut app, &mut inline);
    let shown = images[first].as_ref().expect("the image");
    assert_eq!(shown.protocol, ImageProtocol::Iterm2);
    assert!(Arc::ptr_eq(&shown.image, &iterm2));
}

/// Changing protocols deletes kitty's uploads before a fresh read for iTerm2.
#[test]
fn leaving_kitty_for_iterm2_in_fullscreen_deletes_its_images() {
    let (mut app, _, _, mut terminal) = ready('u');
    app.apply_appearance(expanded());
    redraw(&mut app, &mut terminal);
    assert!(app.take_image_commands().contains("a=p,"));
    app.capabilities.images = Some(ImageProtocol::Iterm2);
    let first = anchor(&app);
    app.scroll.scroll_to(first - 5, true);
    redraw(&mut app, &mut terminal);
    assert_eq!(app.take_image_commands(), kitty::DELETE_ALL);
    assert!(!app.images_engaged());
    assert_eq!(image_rows(&app).len(), usize::from(FIT.rows));
    let rows = screen(&terminal);
    assert!(
        rows.iter()
            .any(|row| row.starts_with("[Image: [image/png] 90x45]")),
        "{rows:#?}"
    );
    assert!(matches!(
        fetched_for(&mut app),
        Some((_, ImageProtocol::Iterm2))
    ));
}
