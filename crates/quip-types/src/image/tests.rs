use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::io::Cursor;

fn read(bytes: &[u8]) -> Option<ImageDimensions> {
    read_image_dimensions(Cursor::new(bytes))
}

fn size(width: u32, height: u32) -> Option<ImageDimensions> {
    Some(ImageDimensions { width, height })
}

/// 7 x 3 images written by Pillow 12.0.0 and libwebp. Pillow read the same
/// size back from each one before it was recorded here. The middle column is
/// the offset just past the last byte of the stored width and height.
const REAL_7X3: [(&str, usize, &str); 7] = [
    (
        "png",
        24,
        "iVBORw0KGgoAAAANSUhEUgAAAAcAAAADCAIAAADQoYKSAAAAFElEQVR4nGM8IRfFgAGYMIVwigIAUXYBRm39+y0AAAAASUVORK5CYII=",
    ),
    (
        "gif",
        10,
        "R0lGODdhBwADAIEAAMwAM8wzM8wAZswzZiwAAAAABwADAAAIEQAHCBBIcACAAQEEJCQ4UGBAADs=",
    ),
    (
        "jpeg with EXIF orientation",
        203,
        "/9j/4AAQSkZJRgABAQAAAQABAAD/4QAiRXhpZgAATU0AKgAAAAgAAQESAAMAAAABAAYAAAAAAAD/2wBDAAYEBQYFBAYGBQYHBwYIChAKCgkJChQODwwQFxQYGBcUFhYaHSUfGhsjHBYWICwgIyYnKSopGR8tMC0oMCUoKSj/2wBDAQcHBwoIChMKChMoGhYaKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCj/wAARCAADAAcDASIAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9oADAMBAAIRAxEAPwDiqKKKZ+tn/9k=",
    ),
    (
        "progressive jpeg",
        167,
        "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAYEBQYFBAYGBQYHBwYIChAKCgkJChQODwwQFxQYGBcUFhYaHSUfGhsjHBYWICwgIyYnKSopGR8tMC0oMCUoKSj/2wBDAQcHBwoIChMKChMoGhYaKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCj/wgARCAADAAcDASIAAhEBAxEB/8QAFQABAQAAAAAAAAAAAAAAAAAAAAX/xAAVAQEBAAAAAAAAAAAAAAAAAAAABv/aAAwDAQACEAMQAAABiBW//8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQABBQJ//8QAFBEBAAAAAAAAAAAAAAAAAAAAAP/aAAgBAwEBPwF//8QAFBEBAAAAAAAAAAAAAAAAAAAAAP/aAAgBAgEBPwF//8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQAGPwJ//8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQABPyF//9oADAMBAAIAAwAAABD/AP/EABQRAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQMBAT8Qf//EABQRAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQIBAT8Qf//EABQQAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQEAAT8Qf//Z",
    ),
    (
        "lossy webp",
        30,
        "UklGRjQAAABXRUJQVlA4ICgAAABQAQCdASoHAAMAAUAmJaAABDOAAP7wmyP//ucD//ZwP/9nA/iQAAAA",
    ),
    (
        "lossless webp",
        25,
        "UklGRh4AAABXRUJQVlA4TBEAAAAvBoAAAAdQjyJXq/+BiOh/AAA=",
    ),
    (
        "extended webp with alpha",
        30,
        "UklGRlgAAABXRUJQVlA4WAoAAAAQAAAABgAAAgAAQUxQSAoAAAABB1DAiAhERP8DVlA4ICgAAABQAQCdASoHAAMAAUAmJaAABDOAAP7wmyP//ucD//ZwP/9nA/iQAAAA",
    ),
];

#[test]
fn real_encoder_output_reports_the_stored_dimensions_for_every_supported_format() {
    for (name, dimensions_end, encoded) in REAL_7X3 {
        let bytes = STANDARD.decode(encoded).unwrap();
        assert_eq!(read(&bytes), size(7, 3), "{name}");
        // A copy cut anywhere before the end of the size fields reports
        // nothing, and no prefix reports a different size.
        for cut in 0..bytes.len() {
            let expected = if cut < dimensions_end {
                None
            } else {
                size(7, 3)
            };
            assert_eq!(read(&bytes[..cut]), expected, "{name} cut at {cut}");
        }
    }
}

fn png_header(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend_from_slice(&13_u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    // Bit depth, color type, compression, filter, interlace and an unchecked CRC.
    bytes.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    bytes
}

#[test]
fn png_requires_a_leading_ihdr_with_positive_31_bit_dimensions() {
    assert_eq!(read(&png_header(1920, 1080)), size(1920, 1080));
    assert_eq!(read(&png_header(1, 4000)), size(1, 4000));
    assert_eq!(read(&png_header(0, 1080)), None);
    assert_eq!(read(&png_header(1920, 0)), None);
    assert_eq!(read(&png_header(1 << 31, 1)), None);
    assert_eq!(read(&png_header(1920, 1080)[..23]), None);
    let mut wrong_chunk = png_header(1920, 1080);
    wrong_chunk[12..16].copy_from_slice(b"gAMA");
    assert_eq!(read(&wrong_chunk), None);
    let mut wrong_length = png_header(1920, 1080);
    wrong_length[8..12].copy_from_slice(&14_u32.to_be_bytes());
    assert_eq!(read(&wrong_length), None);
}

#[test]
fn gif_reports_its_logical_screen_and_rejects_empty_or_short_headers() {
    for signature in [b"GIF87a", b"GIF89a"] {
        let mut bytes = signature.to_vec();
        bytes.extend_from_slice(&640_u16.to_le_bytes());
        bytes.extend_from_slice(&480_u16.to_le_bytes());
        assert_eq!(read(&bytes), size(640, 480));
        assert_eq!(read(&bytes[..9]), None);
        bytes[6..8].copy_from_slice(&0_u16.to_le_bytes());
        assert_eq!(read(&bytes), None);
    }
    assert_eq!(read(b"GIF88a\x80\x02\xe0\x01"), None);
}

fn webp(chunk: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut bytes = b"RIFF\0\0\0\0WEBP".to_vec();
    bytes.extend_from_slice(chunk);
    bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

#[test]
fn webp_lossy_lossless_and_extended_headers_are_validated_before_use() {
    // Key frame tag, start code, 14-bit dimensions with scaling bits set.
    let lossy = [0x50, 0x01, 0x00, 0x9d, 0x01, 0x2a, 0x80, 0x47, 0x38, 0x44];
    assert_eq!(read(&webp(b"VP8 ", &lossy)), size(1920, 1080));
    let mut inter_frame = lossy;
    inter_frame[0] |= 1;
    assert_eq!(read(&webp(b"VP8 ", &inter_frame)), None);
    let mut bad_start = lossy;
    bad_start[5] = 0;
    assert_eq!(read(&webp(b"VP8 ", &bad_start)), None);

    let bits: u32 = (1920 - 1) | ((1080 - 1) << 14);
    let mut lossless = vec![0x2f];
    lossless.extend_from_slice(&bits.to_le_bytes());
    assert_eq!(read(&webp(b"VP8L", &lossless)), size(1920, 1080));
    lossless[0] = 0x2e;
    assert_eq!(read(&webp(b"VP8L", &lossless)), None);
    let mut version = vec![0x2f];
    version.extend_from_slice(&(bits | 1 << 29).to_le_bytes());
    assert_eq!(read(&webp(b"VP8L", &version)), None);

    let mut extended = vec![0x10, 0, 0, 0];
    extended.extend_from_slice(&(4000_u32 - 1).to_le_bytes()[..3]);
    extended.extend_from_slice(&(3000_u32 - 1).to_le_bytes()[..3]);
    assert_eq!(read(&webp(b"VP8X", &extended)), size(4000, 3000));
    assert_eq!(read(&webp(b"VP8X", &extended[..9])), None);
    assert_eq!(read(&webp(b"ALPH", &extended)), None);
}

fn segment(marker: u8, payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0xff, marker];
    bytes.extend_from_slice(&(payload.len() as u16 + 2).to_be_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

fn frame(marker: u8, width: u16, height: u16) -> Vec<u8> {
    let mut payload = vec![8];
    payload.extend_from_slice(&height.to_be_bytes());
    payload.extend_from_slice(&width.to_be_bytes());
    payload.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
    segment(marker, &payload)
}

#[test]
fn jpeg_skips_metadata_and_tables_to_the_first_frame_header() {
    // An EXIF segment whose embedded thumbnail contains its own frame header.
    let mut exif = b"Exif\0\0".to_vec();
    exif.extend_from_slice(&frame(0xc0, 160, 120));
    exif.resize(60_000, 0xff);
    let mut bytes = vec![0xff, 0xd8];
    bytes.extend_from_slice(&segment(0xe0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0"));
    bytes.extend_from_slice(&segment(0xe1, &exif));
    bytes.extend_from_slice(&segment(0xdb, &[0; 65]));
    bytes.extend_from_slice(&segment(0xc4, &[0; 30]));
    // Fill bytes before a marker are allowed.
    bytes.extend_from_slice(&[0xff, 0xff]);
    bytes.extend_from_slice(&frame(0xc2, 4032, 3024));
    bytes.extend_from_slice(&segment(0xda, &[0; 10]));
    assert_eq!(read(&bytes), size(4032, 3024));

    for marker in [0xc0, 0xc1, 0xc3, 0xc5, 0xc9, 0xcf] {
        let mut sof = vec![0xff, 0xd8];
        sof.extend_from_slice(&frame(marker, 640, 480));
        assert_eq!(read(&sof), size(640, 480), "SOF marker {marker:#x}");
    }
}

#[test]
fn malformed_jpeg_streams_report_no_dimensions() {
    let start = [0xff, 0xd8];
    let mut scan_first = start.to_vec();
    scan_first.extend_from_slice(&segment(0xda, &[0; 10]));
    scan_first.extend_from_slice(&frame(0xc0, 640, 480));
    let mut end_first = start.to_vec();
    end_first.extend_from_slice(&[0xff, 0xd9]);
    let mut deferred_height = start.to_vec();
    deferred_height.extend_from_slice(&frame(0xc0, 640, 0));
    let mut zero_width = start.to_vec();
    zero_width.extend_from_slice(&frame(0xc0, 0, 480));
    let mut short_length = start.to_vec();
    short_length.extend_from_slice(&[0xff, 0xe0, 0x00, 0x01]);
    let mut missing_marker = start.to_vec();
    missing_marker.extend_from_slice(&[0x00, 0xe0, 0x00, 0x04, 0, 0]);
    let mut truncated_segment = start.to_vec();
    truncated_segment.extend_from_slice(&segment(0xe1, &[0; 100])[..50]);
    let mut truncated_frame = start.to_vec();
    truncated_frame.extend_from_slice(&frame(0xc0, 640, 480)[..7]);
    let mut endless_fill = start.to_vec();
    endless_fill.extend(std::iter::repeat_n(0xff, 10_000));
    let mut endless_segments = start.to_vec();
    for _ in 0..2_000 {
        endless_segments.extend_from_slice(&segment(0xfe, b"comment"));
    }
    endless_segments.extend_from_slice(&frame(0xc0, 640, 480));
    for (name, bytes) in [
        ("scan before frame", scan_first),
        ("end before frame", end_first),
        ("height from DNL", deferred_height),
        ("zero width", zero_width),
        ("short segment length", short_length),
        ("missing marker prefix", missing_marker),
        ("truncated segment", truncated_segment),
        ("truncated frame", truncated_frame),
        ("unbounded fill bytes", endless_fill),
        ("unbounded segments", endless_segments),
    ] {
        assert_eq!(read(&bytes), None, "{name}");
    }
}

#[test]
fn unknown_or_empty_inputs_report_no_dimensions() {
    for bytes in [
        b"".as_slice(),
        b"\x89PN",
        b"BM\x36\x00\x0c\x00\x00\x00\x00\x00",
        b"RIFF\0\0\0\0WAVEfmt ",
        b"<svg width=\"10\" height=\"10\"/>",
    ] {
        assert_eq!(read(bytes), None);
    }
}
