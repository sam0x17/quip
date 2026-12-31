//! The header and footer Q, extruded and turned about the vertical axis.

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use std::{
    array,
    f32::consts::TAU,
    sync::{LazyLock, OnceLock},
};

pub(super) const FRAME_COUNT: usize = 48;
// Front views of assets/quip-icon.svg. The middle run is the blue tail.
const FACE: [[&str; 3]; 5] = [
    ["  ⣠⣤⣤⣤⣤⣄⡀", "", ""],
    [" ⣾⣿⠋⠉⠉⠙⢿⣿⡄", "", ""],
    [" ⣿⣿  ", "⢤⣤⣌", "⠻⡇"],
    [" ⠻⢿⣷⣶⣶⣿", "⣿⣷⡀", ""],
    ["   ⠉⠉⠉⠉", "⠉⠛⠛⠂", ""],
];
const COMPACT_FACE: [[&str; 3]; 2] = [[" ▟▀▀▙", "", ""], [" ▜▄▄", "▚▖", ""]];

// At three rows, several cells straddle the violet ring and the blue tail.
// Keep both colors at dot resolution until the rotated view is encoded.
const FOOTER_FACE: [[u8; 18]; 12] = [
    *b"..................",
    *b".....VVVVVV.......",
    *b"...VVVVVVVVVV.....",
    *b"..VVVV....VVVV....",
    *b"..VVV......VVV....",
    *b"..VVV.......VV....",
    *b"..VVV...BBBB.V....",
    *b"..VVVV...BBBB.....",
    *b"..VVVVVVVVVBBB....",
    *b"....VVVVVVVBBB....",
    *b".....VVVVVVBBBB...",
    *b"..................",
];

#[derive(Clone, Copy)]
enum Cells {
    Braille,
    Quadrants,
}

const QUADRANTS: [char; 16] = [
    ' ', '▘', '▝', '▀', '▖', '▌', '▞', '▛', '▗', '▚', '▐', '▜', '▄', '▙', '▟', '█',
];

impl Cells {
    fn masks(self) -> &'static [[u8; 2]] {
        match self {
            Self::Braille => &[[1, 8], [2, 16], [4, 32], [64, 128]],
            Self::Quadrants => &[[1, 2], [4, 8]],
        }
    }

    fn dots(self, glyph: char) -> u8 {
        match self {
            Self::Braille => (glyph as u32 - 0x2800) as u8,
            Self::Quadrants => QUADRANTS.iter().position(|&ch| ch == glyph).unwrap() as u8,
        }
    }

    fn glyph(self, dots: u8) -> char {
        match self {
            Self::Braille => char::from_u32(0x2800 + u32::from(dots)).unwrap(),
            Self::Quadrants => QUADRANTS[usize::from(dots)],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ink {
    Empty,
    Violet,
    Blue,
    VioletWall,
    BlueWall,
    VioletRim,
    BlueRim,
}

type Frame<const R: usize> = [Vec<(Ink, String)>; R];

// A new chat rests on the front view. Project only the angles the
// terminal actually displays and reuse their runs on subsequent turns.
struct Rotation<const W: usize, const H: usize, const R: usize> {
    face: [[Ink; W]; H],
    cells: Cells,
    axis: f32,
    half_depth: f32,
    frames: [OnceLock<Frame<R>>; FRAME_COUNT],
}

// The axes bisect the visible dots of each front view.
static FRAMES: LazyLock<Rotation<26, 20, 5>> =
    LazyLock::new(|| prepare(FACE, Cells::Braille, 11.5, 2.5));
static COMPACT_FRAMES: LazyLock<Rotation<14, 4, 2>> =
    LazyLock::new(|| prepare(COMPACT_FACE, Cells::Quadrants, 6.5, 1.5));
static FOOTER_FRAMES: LazyLock<Rotation<18, 12, 3>> = LazyLock::new(|| {
    let face = FOOTER_FACE.map(|row| {
        row.map(|dot| match dot {
            b'V' => Ink::Violet,
            b'B' => Ink::Blue,
            _ => Ink::Empty,
        })
    });
    Rotation::new(face, Cells::Braille, 8.5, 1.7)
});

fn prepare<const W: usize, const H: usize, const R: usize>(
    front: [[&str; 3]; R],
    cells: Cells,
    axis: f32,
    half_depth: f32,
) -> Rotation<W, H, R> {
    let mut face = [[Ink::Empty; W]; H];
    let masks = cells.masks();
    for (row, runs) in front.into_iter().enumerate() {
        let glyphs = runs
            .into_iter()
            .zip([Ink::Violet, Ink::Blue, Ink::Violet])
            .flat_map(|(text, ink)| text.chars().map(move |ch| (ch, ink)));
        for (column, (glyph, ink)) in glyphs.enumerate().filter(|(_, (ch, _))| *ch != ' ') {
            let dots = cells.dots(glyph);
            for (dy, masks_y) in masks.iter().enumerate() {
                for (dx, &mask) in masks_y.iter().enumerate() {
                    if dots & mask != 0 {
                        face[masks.len() * row + dy][2 * column + dx] = ink;
                    }
                }
            }
        }
    }
    Rotation::new(face, cells, axis, half_depth)
}

impl<const W: usize, const H: usize, const R: usize> Rotation<W, H, R> {
    fn new(face: [[Ink; W]; H], cells: Cells, axis: f32, half_depth: f32) -> Self {
        Self {
            face,
            cells,
            axis,
            half_depth,
            frames: [const { OnceLock::new() }; FRAME_COUNT],
        }
    }

    fn frame(&self, step: usize) -> &Frame<R> {
        let step = step % FRAME_COUNT;
        self.frames[step].get_or_init(|| self.rotate(step))
    }

    fn rotate(&self, step: usize) -> Frame<R> {
        let angle = TAU * step as f32 / FRAME_COUNT as f32;
        let image = project(&self.face, angle, self.axis, self.half_depth);
        array::from_fn(|row| {
            let mut runs: Vec<(Ink, String)> = Vec::new();
            for column in 0..W / 2 {
                let (ink, glyph) = encode_cell(&image, column, row, self.cells);
                if let Some((last, text)) = runs.last_mut()
                    && *last == ink
                {
                    text.push(glyph);
                } else {
                    runs.push((ink, glyph.to_string()));
                }
            }
            runs
        })
    }
}

fn project<const W: usize, const H: usize>(
    face: &[[Ink; W]; H],
    angle: f32,
    axis: f32,
    half_depth: f32,
) -> [[Ink; W]; H] {
    let (sin, cos) = angle.sin_cos();
    let near_z = half_depth.copysign(cos);
    let screen_x = |x: f32, z: f32| axis + (x - axis) * cos + z * sin;
    let mut image = [[Ink::Empty; W]; H];

    for (strip, output) in face.iter().zip(&mut image) {
        // Paint the farthest columns first so the near wall can cover the
        // opposite lip of the counter as the ring turns edge-on.
        for index in 0..W {
            let x = if sin >= 0.0 { W - 1 - index } else { index };
            let material = strip[x];
            if material == Ink::Empty {
                continue;
            }
            let left = x as f32;
            let right = left + 1.0;
            let (edge, neighbor) = if sin >= 0.0 {
                (left, x.checked_sub(1).and_then(|i| strip.get(i)))
            } else {
                (right, strip.get(x + 1))
            };
            if neighbor.is_none_or(|&ink| ink == Ink::Empty) {
                let (wall, rim) = if material == Ink::Blue {
                    (Ink::BlueWall, Ink::BlueRim)
                } else {
                    (Ink::VioletWall, Ink::VioletRim)
                };
                let a = screen_x(edge, -half_depth);
                let b = screen_x(edge, half_depth);
                paint(output, a, b, wall);
                let lit_edge = a.min(b);
                paint(output, lit_edge, lit_edge + (b - a).abs() * 0.2, rim);
            }
            paint(
                output,
                screen_x(left, near_z),
                screen_x(right, near_z),
                material,
            );
        }
    }
    image
}

fn paint(row: &mut [Ink], a: f32, b: f32, ink: Ink) {
    let start = (a.min(b).round() as usize).min(row.len());
    let end = (a.max(b).round() as usize).min(row.len());
    row[start..end].fill(ink);
}

fn encode_cell<const W: usize, const H: usize>(
    image: &[[Ink; W]; H],
    x: usize,
    y: usize,
    cells: Cells,
) -> (Ink, char) {
    let mut dots = 0;
    let mut counts = [0_u8; 7];
    let mut above_tail = false;
    let masks = cells.masks();
    for (dy, masks_y) in masks.iter().enumerate() {
        let dot_y = masks.len() * y + dy;
        for (dx, &mask) in masks_y.iter().enumerate() {
            let ink = image[dot_y][2 * x + dx];
            if ink != Ink::Empty {
                dots |= mask;
                counts[ink as usize] += 1;
                above_tail |= dot_y < H / 2;
            }
        }
    }
    if dots == 0 {
        return (Ink::Empty, ' ');
    }
    // The SVG's blue tail starts halfway down. A terminal cell can include
    // both the tip of the violet shoulder and dots on the tail below it.
    let violet = [Ink::VioletWall, Ink::VioletRim, Ink::Violet];
    let blue = [Ink::BlueWall, Ink::BlueRim, Ink::Blue];
    let weight = |inks: &[Ink; 3]| inks.iter().map(|&ink| counts[ink as usize]).sum::<u8>();
    let material = if !above_tail && weight(&blue) > weight(&violet) {
        blue
    } else {
        violet
    };
    let ink = material
        .into_iter()
        .max_by_key(|&ink| counts[ink as usize])
        .unwrap();
    (ink, cells.glyph(dots))
}

fn wall(style: Style) -> Style {
    let style = style.remove_modifier(Modifier::BOLD);
    if let Some(Color::Rgb(r, g, b)) = style.fg {
        let shade = |v: u8| (u16::from(v) * 3 / 4) as u8;
        style.fg(Color::Rgb(shade(r), shade(g), shade(b)))
    } else {
        style.add_modifier(Modifier::DIM)
    }
}

fn rim(style: Style) -> Style {
    if let Some(Color::Rgb(r, g, b)) = style.fg {
        let light = |v: u8| v + (255 - v) / 8;
        style.fg(Color::Rgb(light(r), light(g), light(b)))
    } else {
        style
    }
}

pub(super) fn render_frame(step: usize, violet: Style, blue: Style) -> [Line<'static>; 5] {
    styled(FRAMES.frame(step), violet, blue)
}

pub(super) fn render_compact_frame(step: usize, violet: Style, blue: Style) -> [Line<'static>; 2] {
    styled(COMPACT_FRAMES.frame(step), violet, blue)
}

pub(super) fn render_footer_frame(step: usize, violet: Style, blue: Style) -> [Line<'static>; 3] {
    styled(FOOTER_FRAMES.frame(step), violet, blue)
}

fn styled<const R: usize>(
    frame: &'static Frame<R>,
    violet: Style,
    blue: Style,
) -> [Line<'static>; R] {
    let styles = [
        Style::new(),
        violet,
        blue,
        wall(violet),
        wall(blue),
        rim(violet),
        rim(blue),
    ];
    array::from_fn(|row| {
        Line::from_iter(
            frame[row]
                .iter()
                .map(|(ink, text)| Span::styled(text.as_str(), styles[*ink as usize])),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_a_chat_projects_only_the_visible_angle() {
        let rotation = prepare::<26, 20, 5>(FACE, Cells::Braille, 11.5, 2.5);
        let count = || rotation.frames.iter().filter(|f| f.get().is_some()).count();
        assert_eq!(count(), 0);
        let front = rotation.frame(0);
        assert_eq!(count(), 1);
        assert!(std::ptr::eq(front, rotation.frame(FRAME_COUNT)));
        assert_eq!(count(), 1);
        let side = rotation.frame(FRAME_COUNT / 4);
        assert!(side != front);
        assert_eq!(count(), 2);
    }

    #[test]
    fn the_violet_shoulder_stays_violet_at_every_size() {
        fn check<const W: usize, const H: usize, const R: usize>(frames: &Rotation<W, H, R>) {
            let cells = frames.cells;
            let masks = cells.masks();
            for step in 0..FRAME_COUNT {
                let frame = frames.frame(step);
                for (y, runs) in frame.iter().enumerate() {
                    let shoulder = masks
                        .iter()
                        .enumerate()
                        .take_while(|(dy, _)| y * masks.len() + dy < R * masks.len() / 2)
                        .fold(0, |bits, (_, [left, right])| bits | left | right);
                    for (ink, text) in runs {
                        if matches!(ink, Ink::Blue | Ink::BlueWall | Ink::BlueRim) {
                            assert!(
                                text.chars().all(|ch| cells.dots(ch) & shoulder == 0),
                                "blue dot on the shoulder in frame {step}, row {y}: {text}"
                            );
                        }
                    }
                }
            }
            assert!(
                frames
                    .frame(0)
                    .iter()
                    .flatten()
                    .any(|(ink, _)| *ink == Ink::Blue)
            );
        }
        check(&FRAMES);
        check(&COMPACT_FRAMES);
        check(&FOOTER_FRAMES);
    }

    #[test]
    fn block_marks_keep_their_shape_and_turn_the_blue_tail_to_the_left() {
        // Only the two-row header uses quadrants, on every terminal.
        let violet = Style::new().fg(Color::Magenta);
        let blue = Style::new().fg(Color::Blue);
        let frame = |step| render_compact_frame(step, violet, blue);
        let text = |step| frame(step).map(|line| line.to_string());
        let side = "  ▐█   ";
        for step in 0..FRAME_COUNT {
            for row in frame(step) {
                assert_eq!(row.width(), 7);
                let line = row.to_string();
                assert!(!line.trim().is_empty(), "empty row at step {step}");
                assert!(line.chars().all(|ch| QUADRANTS.contains(&ch)), "{line}");
            }
        }
        assert_eq!(text(0), [" ▟▀▀▙  ", " ▜▄▄▚▖ "]);
        assert_eq!(text(FRAME_COUNT / 4), [side; 2]);
        assert_eq!(frame(FRAME_COUNT), frame(0));
        let bottom = |step| {
            frame(step)[1]
                .spans
                .iter()
                .filter_map(|span| span.style.fg)
                .collect::<Vec<_>>()
        };
        assert_eq!(bottom(0), [Color::Magenta, Color::Blue]);
        assert_eq!(bottom(FRAME_COUNT / 2), [Color::Blue, Color::Magenta]);
    }

    #[test]
    fn footer_turns_inside_the_same_nine_columns() {
        let frame = |step| {
            render_footer_frame(
                step,
                Style::new().fg(Color::Magenta),
                Style::new().fg(Color::Blue),
            )
        };
        for step in 0..FRAME_COUNT {
            assert!(frame(step).iter().all(|row| row.width() == 9));
        }
        assert_eq!(frame(FRAME_COUNT), frame(0));
        let text = |step| frame(step).map(|line| line.to_string());
        assert_eq!(text(0), [" ⣠⣴⠶⠶⣦⣄  ", " ⣿⣇ ⢤⣬⡻  ", " ⠉⠻⠿⠿⠿⠿⠄ "]);
        assert_eq!(
            text(FRAME_COUNT / 4),
            ["   ⢰⣶    ", "   ⢸⣿    ", "   ⠸⠿    "]
        );
    }
}
