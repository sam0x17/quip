//! The kitty graphics protocol commands Quip sends. Every command asks the terminal not to
//! answer (`q=2`), and a placement leaves the cursor where it was (`C=1`).

use super::Fit;
use quip_types::image::ImageDimensions;
use std::fmt::Write as _;

/// The most base64 bytes one command carries; a larger image goes in several.
const CHUNK: usize = 4096;

/// Delete every image and free its data, as leaving fullscreen does.
pub(crate) const DELETE_ALL: &str = "\x1b_Ga=d,d=A,q=2\x1b\\";

/// Delete every placement on the screen, keeping the images' data for the next placements.
pub(crate) const DELETE_PLACEMENTS: &str = "\x1b_Ga=d,d=a,q=2\x1b\\";

/// Send a PNG under `id` without showing it (`a=t`).
pub(crate) fn transmit(id: u32, base64: &str) -> String {
    chunked(&format!("a=t,f=100,i={id},q=2"), base64)
}

/// Send a PNG under `id` and show it at the cursor over `fit`'s cells (`a=T`), the reference
/// agent's `encodeKitty`, which regular mode prints into the document.
pub(crate) fn display(id: u32, base64: &str, fit: Fit) -> String {
    chunked(
        &format!("a=T,f=100,q=2,C=1,c={},r={},i={id}", fit.columns, fit.rows),
        base64,
    )
}

/// `params` with `base64` in commands of at most [`CHUNK`] bytes each, all but the last marked
/// `m=1`.
fn chunked(params: &str, base64: &str) -> String {
    if base64.len() <= CHUNK {
        return format!("\x1b_G{params};{base64}\x1b\\");
    }
    let mut out = String::with_capacity(base64.len() + base64.len() / CHUNK * 16 + 64);
    // Base64 is ASCII, so every byte offset is a character boundary.
    let chunks: Vec<&str> = base64
        .as_bytes()
        .chunks(CHUNK)
        .map(|chunk| std::str::from_utf8(chunk).unwrap_or_default())
        .collect();
    let last = chunks.len() - 1;
    for (index, chunk) in chunks.into_iter().enumerate() {
        let _ = match index {
            0 => write!(out, "\x1b_G{params},m=1;{chunk}\x1b\\"),
            _ if index == last => write!(out, "\x1b_Gm=0;{chunk}\x1b\\"),
            _ => write!(out, "\x1b_Gm=1;{chunk}\x1b\\"),
        };
    }
    out
}

/// The part of an image's rows a placement shows: `hidden` rows are cut off its top and
/// `visible` rows follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Crop {
    pub(crate) hidden: u16,
    pub(crate) visible: u16,
}

/// Show image `id`, already sent, at the cursor over `fit`'s cells, or the part of them `crop`
/// keeps: the source rows of those cells, `y` and `h` in pixels of an image of `dimensions`,
/// over `visible` rows (the reference agent's `cropKittyImageLine`).
pub(crate) fn place(id: u32, fit: Fit, dimensions: ImageDimensions, crop: Crop) -> String {
    let rows = u32::from(fit.rows.max(1));
    let hidden = u32::from(crop.hidden.min(fit.rows.saturating_sub(1)));
    let visible = u32::from(crop.visible.max(1)).min(rows - hidden);
    if hidden == 0 && visible == rows {
        return format!(
            "\x1b_Ga=p,q=2,C=1,c={},r={},i={id}\x1b\\",
            fit.columns, fit.rows
        );
    }
    let height = u64::from(dimensions.height);
    let source_y = height * u64::from(hidden) / u64::from(rows);
    let source_end = (height * u64::from(hidden + visible)).div_ceil(u64::from(rows));
    let source_height = (source_end.min(height).saturating_sub(source_y)).max(1);
    format!(
        "\x1b_Ga=p,q=2,C=1,c={},i={id},y={source_y},h={source_height},r={visible}\x1b\\",
        fit.columns
    )
}

/// Delete image `id` with its data (`d=I`), as a cache eviction does.
pub(crate) fn delete(id: u32) -> String {
    format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIT: Fit = Fit {
        columns: 20,
        rows: 10,
    };
    const PIXELS: ImageDimensions = ImageDimensions {
        width: 180,
        height: 180,
    };

    #[test]
    fn a_small_image_goes_in_one_command() {
        assert_eq!(transmit(7, "QUJD"), "\x1b_Ga=t,f=100,i=7,q=2;QUJD\x1b\\");
        assert_eq!(
            display(7, "QUJD", FIT),
            "\x1b_Ga=T,f=100,q=2,C=1,c=20,r=10,i=7;QUJD\x1b\\"
        );
    }

    #[test]
    fn a_large_image_goes_in_chunks_of_4096_bytes() {
        let base64 = "A".repeat(CHUNK * 2 + 5);
        let sent = transmit(9, &base64);
        let commands: Vec<&str> = sent
            .split("\x1b\\")
            .filter(|part| !part.is_empty())
            .collect();
        assert_eq!(commands.len(), 3);
        assert_eq!(
            commands[0],
            format!("\x1b_Ga=t,f=100,i=9,q=2,m=1;{}", "A".repeat(CHUNK))
        );
        assert_eq!(commands[1], format!("\x1b_Gm=1;{}", "A".repeat(CHUNK)));
        assert_eq!(commands[2], "\x1b_Gm=0;AAAAA");
        // Exactly one chunk's worth is still one command.
        assert!(!transmit(9, &"A".repeat(CHUNK)).contains("m=1"));
        let shown = display(3, &"B".repeat(CHUNK + 1), FIT);
        assert!(shown.starts_with("\x1b_Ga=T,f=100,q=2,C=1,c=20,r=10,i=3,m=1;"));
        assert!(shown.ends_with("\x1b_Gm=0;B\x1b\\"));
    }

    #[test]
    fn placements_show_the_rows_in_view() {
        let whole = Crop {
            hidden: 0,
            visible: 10,
        };
        assert_eq!(
            place(5, FIT, PIXELS, whole),
            "\x1b_Ga=p,q=2,C=1,c=20,r=10,i=5\x1b\\"
        );
        // Cut off at the bottom of the view.
        let bottom = Crop {
            hidden: 0,
            visible: 4,
        };
        assert_eq!(
            place(5, FIT, PIXELS, bottom),
            "\x1b_Ga=p,q=2,C=1,c=20,i=5,y=0,h=72,r=4\x1b\\"
        );
        // Scrolled off the top: 3 of 10 rows hidden, so 54 of 180 pixels.
        let top = Crop {
            hidden: 3,
            visible: 7,
        };
        assert_eq!(
            place(5, FIT, PIXELS, top),
            "\x1b_Ga=p,q=2,C=1,c=20,i=5,y=54,h=126,r=7\x1b\\"
        );
        // Both, and a visible count past the image's end is cut to it.
        let middle = Crop {
            hidden: 8,
            visible: 9,
        };
        assert_eq!(
            place(5, FIT, PIXELS, middle),
            "\x1b_Ga=p,q=2,C=1,c=20,i=5,y=144,h=36,r=2\x1b\\"
        );
    }

    #[test]
    fn deletions_name_one_image_or_all() {
        assert_eq!(delete(12), "\x1b_Ga=d,d=I,i=12,q=2\x1b\\");
        assert_eq!(DELETE_ALL, "\x1b_Ga=d,d=A,q=2\x1b\\");
        assert_eq!(DELETE_PLACEMENTS, "\x1b_Ga=d,d=a,q=2\x1b\\");
    }
}
