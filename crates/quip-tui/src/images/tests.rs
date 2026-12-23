use super::*;
use ImageProtocol::{Iterm2, Kitty};
use base64::Engine;

/// Sizes the reference agent 1.8.0's `calculateImageCellSize` gave for its image component on a
/// kitty terminal: image width and height, cell width and height, transcript width,
/// `image_width_cells`, then the columns and rows it chose.
const FIT_ORACLE: &str = include_str!("fit_oracle.json");

/// The same cases on an iTerm2 terminal, where the cell counts are not chosen to distort the
/// image less.
const ITERM2_FIT_ORACLE: &str = include_str!("fit_oracle_iterm2.json");

#[test]
fn images_are_sized_as_the_reference_agent_sizes_them() {
    for (oracle, protocol) in [(FIT_ORACLE, Kitty), (ITERM2_FIT_ORACLE, Iterm2)] {
        let cases: Vec<[u32; 8]> = serde_json::from_str(oracle).unwrap();
        assert_eq!(cases.len(), 160);
        for [
            width,
            height,
            cell_width,
            cell_height,
            columns,
            width_cells,
            want_columns,
            want_rows,
        ] in cases
        {
            let got = fit_in(
                columns as u16,
                width_cells as u16,
                ImageDimensions { width, height },
                CellSize {
                    width: cell_width as u16,
                    height: cell_height as u16,
                },
                protocol,
            );
            assert_eq!(
                (u32::from(got.columns), u32::from(got.rows)),
                (want_columns, want_rows),
                "{protocol:?}: {width}x{height} in {cell_width}x{cell_height} cells, \
                 {columns} wide, at most {width_cells}"
            );
        }
    }
}

#[test]
fn an_unlimited_height_follows_the_width() {
    let square = ImageDimensions {
        width: 90,
        height: 90,
    };
    assert_eq!(
        fit(square, 10, None, CellSize::default(), false),
        Fit {
            columns: 10,
            rows: 5
        }
    );
}

/// iTerm2 shrinks an image taller than 255 rows to that height, so no more rows are kept for one;
/// kitty's are not limited.
#[test]
fn an_iterm2_image_keeps_at_most_the_rows_iterm2_draws() {
    let square = ImageDimensions {
        width: 1000,
        height: 1000,
    };
    let cell = CellSize {
        width: 10,
        height: 10,
    };
    assert_eq!(
        fit_in(600, 400, square, cell, Iterm2),
        Fit {
            columns: 255,
            rows: 255
        }
    );
    assert_eq!(
        fit_in(600, 400, square, cell, Kitty),
        Fit {
            columns: 400,
            rows: 400
        }
    );
    // Below the limit both are as the reference agent sizes them.
    assert_eq!(
        fit_in(300, 200, square, cell, Iterm2),
        fit_in(300, 200, square, cell, Kitty)
    );
}

#[test]
fn the_window_size_gives_the_cell_size_or_the_default() {
    assert_eq!(
        CellSize::of_window(100, 50, 1000, 1100),
        CellSize {
            width: 10,
            height: 22
        }
    );
    assert_eq!(CellSize::of_window(100, 50, 0, 0), CellSize::default());
    assert_eq!(CellSize::of_window(0, 0, 10, 10), CellSize::default());
}

fn encoded(format: image::ImageFormat, width: u32, height: u32) -> Vec<u8> {
    let picture = image::RgbImage::from_fn(width, height, |x, y| {
        image::Rgb([(x * 40) as u8, (y * 40) as u8, 200])
    });
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgb8(picture)
        .write_to(&mut Cursor::new(&mut bytes), format)
        .unwrap();
    bytes
}

fn decoded(prepared: &Prepared) -> image::DynamicImage {
    let png = base64::engine::general_purpose::STANDARD
        .decode(prepared.base64.as_bytes())
        .unwrap();
    assert!(png.starts_with(b"\x89PNG"));
    image::load_from_memory_with_format(&png, image::ImageFormat::Png).unwrap()
}

#[test]
fn a_png_is_sent_as_it_is() {
    let png = encoded(image::ImageFormat::Png, 6, 3);
    let prepared = prepare("image/png", &png, Kitty).unwrap();
    assert_eq!(
        prepared.base64.as_ref(),
        base64::engine::general_purpose::STANDARD.encode(&png)
    );
    assert_eq!(
        prepared.dimensions,
        ImageDimensions {
            width: 6,
            height: 3
        }
    );
    assert_eq!(prepared.decoded_bytes(), 72);
}

#[test]
fn jpeg_gif_and_webp_images_become_pngs() {
    for (media_type, format) in [
        ("image/jpeg", image::ImageFormat::Jpeg),
        ("image/gif", image::ImageFormat::Gif),
        ("image/webp", image::ImageFormat::WebP),
    ] {
        let prepared = prepare(media_type, &encoded(format, 5, 4), Kitty).unwrap();
        assert_eq!(
            prepared.dimensions,
            ImageDimensions {
                width: 5,
                height: 4
            },
            "{media_type}"
        );
        let png = decoded(&prepared);
        assert_eq!((png.width(), png.height()), (5, 4), "{media_type}");
    }
}

/// A JPEG whose EXIF says it is stored turned a quarter clockwise.
fn rotated_jpeg() -> Vec<u8> {
    let jpeg = encoded(image::ImageFormat::Jpeg, 8, 2);
    // APP1 with a little-endian TIFF header and one IFD entry: Orientation (0x0112) = 6.
    let tiff: Vec<u8> = [
        b"II*\0".as_slice(),
        &8u32.to_le_bytes(),
        &1u16.to_le_bytes(),
        &0x0112u16.to_le_bytes(),
        &3u16.to_le_bytes(),
        &1u32.to_le_bytes(),
        &6u16.to_le_bytes(),
        &[0, 0],
        &0u32.to_le_bytes(),
    ]
    .concat();
    let payload = [b"Exif\0\0".as_slice(), &tiff].concat();
    let mut out = vec![0xff, 0xd8, 0xff, 0xe1];
    out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(&payload);
    out.extend_from_slice(&jpeg[2..]);
    out
}

#[test]
fn an_exif_orientation_turns_the_image_upright() {
    let prepared = prepare("image/jpeg", &rotated_jpeg(), Kitty).unwrap();
    assert_eq!(
        prepared.dimensions,
        ImageDimensions {
            width: 2,
            height: 8
        }
    );
    let png = decoded(&prepared);
    assert_eq!((png.width(), png.height()), (2, 8));
}

#[test]
fn images_that_cannot_be_drawn_are_refused_with_the_reason() {
    let png = encoded(image::ImageFormat::Png, 2, 2);
    assert_eq!(
        prepare("image/svg+xml", b"<svg/>", Kitty).unwrap_err(),
        "image/svg+xml images are not drawn"
    );
    assert_eq!(
        prepare("image/jpeg", &png, Kitty).unwrap_err(),
        "the stored bytes are not image/jpeg"
    );
    // A header naming 8000 x 6000 pixels is refused before anything is decoded.
    let mut large = png.clone();
    large[16..20].copy_from_slice(&8000u32.to_be_bytes());
    large[20..24].copy_from_slice(&6000u32.to_be_bytes());
    assert_eq!(
        prepare("image/png", &large, Kitty).unwrap_err(),
        "8000x6000 is more than 40 megapixels"
    );
}

#[test]
fn valid_image_headers_without_decodable_pixels_keep_the_fallback_on_both_terminals() {
    let png = encoded(image::ImageFormat::Png, 4, 4);
    let gif = encoded(image::ImageFormat::Gif, 4, 4);
    let data = png.windows(4).position(|chunk| chunk == b"IDAT").unwrap();
    for (media_type, incomplete) in [
        ("image/png", &png[..24]),
        ("image/png", &png[..data + 5]),
        ("image/gif", &gif[..20]),
    ] {
        assert_eq!(
            read_image_dimensions(Cursor::new(incomplete)),
            Some(ImageDimensions {
                width: 4,
                height: 4,
            })
        );
        assert_eq!(quip_types::image_media_type(incomplete), Some(media_type));
        for protocol in [Kitty, Iterm2] {
            assert!(
                prepare(media_type, incomplete, protocol).is_err(),
                "{media_type} on {protocol:?} accepted {} bytes",
                incomplete.len()
            );
        }
    }
}

/// iTerm2 reads PNG, JPEG, GIF and WebP itself, so it is sent the stored bytes, sized by their
/// header, as the reference agent sends them; the type and size checks still apply.
#[test]
fn iterm2_is_sent_the_stored_image() {
    for (media_type, bytes) in [
        ("image/png", encoded(image::ImageFormat::Png, 6, 3)),
        ("image/jpeg", encoded(image::ImageFormat::Jpeg, 6, 3)),
        ("image/gif", encoded(image::ImageFormat::Gif, 6, 3)),
        ("image/webp", encoded(image::ImageFormat::WebP, 6, 3)),
    ] {
        let prepared = prepare(media_type, &bytes, Iterm2).unwrap();
        assert_eq!(
            prepared.base64.as_ref(),
            base64::engine::general_purpose::STANDARD.encode(&bytes),
            "{media_type}"
        );
        assert_eq!(
            prepared.dimensions,
            ImageDimensions {
                width: 6,
                height: 3
            },
            "{media_type}"
        );
    }
    // The header's size, before the EXIF rotation iTerm2 applies itself.
    let rotated = rotated_jpeg();
    let prepared = prepare("image/jpeg", &rotated, Iterm2).unwrap();
    assert_eq!(
        prepared.dimensions,
        ImageDimensions {
            width: 8,
            height: 2
        }
    );
    let png = encoded(image::ImageFormat::Png, 2, 2);
    assert_eq!(
        prepare("image/svg+xml", b"<svg/>", Iterm2).unwrap_err(),
        "image/svg+xml images are not drawn"
    );
    assert_eq!(
        prepare("image/jpeg", &png, Iterm2).unwrap_err(),
        "the stored bytes are not image/jpeg"
    );
    let mut large = png.clone();
    large[16..20].copy_from_slice(&8000u32.to_be_bytes());
    large[20..24].copy_from_slice(&6000u32.to_be_bytes());
    assert_eq!(
        prepare("image/png", &large, Iterm2).unwrap_err(),
        "8000x6000 is more than 40 megapixels"
    );
}
