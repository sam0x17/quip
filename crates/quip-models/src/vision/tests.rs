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

pub(crate) fn png_header(width: u32, height: u32) -> Vec<u8> {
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

fn tokens(profile: ImageTokenProfile, width: u32, height: u32) -> u64 {
    profile.image_tokens(size(width, height))
}

#[test]
fn hand_computed_qwen4_counts_include_both_vision_delimiters() {
    use ImageTokenProfile::*;
    // 1920 x 1080 needs no downscale. 1080 / 32 = 33.75 rounds to 34 and
    // 1920 / 32 = 60, so the grid is 34 x 60 = 2,040 merged patches. llama.cpp
    // allows 2,166,784 pixels and 1088 x 1920 = 2,088,960 fits.
    for profile in [Qwen4Omlx, Qwen4LlamaCpp, Qwen4Conservative] {
        assert_eq!(tokens(profile, 1920, 1080), 2_042);
    }
    // A 1 x 1 image is far below 65,536 pixels: beta = 256, and each edge
    // becomes ceil(256 / 32) * 32 = 256, so 8 x 8 = 64 patches. llama.cpp
    // first aligns both edges to 32, then beta = sqrt(8192) = 90.5 gives
    // ceil(90.5 / 32) = 3 per edge, 9 patches.
    assert_eq!(tokens(Qwen4Omlx, 1, 1), 66);
    assert_eq!(tokens(Qwen4LlamaCpp, 1, 1), 11);
    // 4000 x 3000: oMLX thumbnails to 2048 x 1536 = 64 x 48 = 3,072 patches.
    // The model processor alone keeps 4000 x 3008, below its 16.7M-pixel cap,
    // for 125 x 94 = 11,750. llama.cpp scales by beta = sqrt(12e6 / 2,166,784)
    // = 2.3533 to floor(53.1) x floor(39.8) = 53 x 39 = 2,067.
    assert_eq!(tokens(Qwen4Omlx, 4000, 3000), 3_074);
    assert_eq!(tokens(Qwen4LlamaCpp, 4000, 3000), 2_069);
    assert_eq!(tokens(Qwen4Conservative, 4000, 3000), 11_752);
    // 1040 / 32 = 32.5 rounds half to even, giving 32 x 32 rather than 33 x 33.
    assert_eq!(tokens(Qwen4Omlx, 1040, 1040), 1_026);
    assert_eq!(tokens(Qwen4LlamaCpp, 1040, 1040), 1_026);
    // An extreme 1 x 4000 strip: oMLX thumbnails it to 1 x 2048. The rounded
    // area is zero, so beta = sqrt(65,536 / 2048) = 5.657 and the edges become
    // 363 x 1 patches.
    assert_eq!(tokens(Qwen4Omlx, 1, 4000), 365);
    // 4000 x 20 becomes 2048 x 10. Pillow's exact size gives 115 patches;
    // the draft-decoding allowance charges 2048 x 8, which gives 128.
    assert_eq!(tokens(Qwen4Omlx, 4000, 20), 130);
    // 2048 x 2048 is exactly 46 x 46 merged patches in llama.cpp after its
    // single-precision rescale.
    assert_eq!(tokens(Qwen4LlamaCpp, 2048, 2048), 2_118);
}

/// Merged patches computed independently by the transformers `smart_resize`
/// and Pillow `thumbnail` code run in Python, and by llama.cpp's
/// `calc_size_preserved_ratio` compiled from C++. Columns: width, height,
/// oMLX, model processor without downscaling, llama.cpp.
const ORACLE: [(u32, u32, u64, u64, u64); 35] = [
    (1, 1, 64, 64, 9),
    (16, 16, 64, 64, 9),
    (31, 17, 66, 66, 12),
    (32, 32, 64, 64, 9),
    (48, 48, 64, 64, 9),
    (100, 50, 72, 72, 8),
    (256, 256, 64, 64, 64),
    (255, 257, 64, 64, 64),
    (800, 600, 475, 475, 475),
    (1040, 1040, 1024, 1024, 1024),
    (1280, 720, 880, 880, 880),
    (1366, 768, 1032, 1032, 1032),
    (1440, 900, 1260, 1260, 1260),
    (1920, 1080, 2040, 2040, 2040),
    (2560, 1440, 2304, 3600, 2074),
    (2880, 1800, 2560, 5040, 2088),
    (3024, 1964, 2688, 5734, 2109),
    (3456, 2234, 2624, 7560, 2052),
    (3840, 2160, 2304, 8160, 2074),
    (5120, 2880, 2304, 14400, 2074),
    (4000, 3000, 3072, 11750, 2067),
    (4032, 3024, 3072, 11844, 2067),
    (6000, 4000, 2752, 16224, 2072),
    (8192, 8192, 4096, 16384, 2116),
    (2048, 2048, 4096, 4096, 2116),
    (2049, 2049, 4096, 4096, 2116),
    (2048, 1536, 3072, 3072, 2067),
    (2047, 1, 362, 362, 64),
    (3000, 15, 128, 114, 94),
    (4000, 20, 128, 125, 125),
    (20, 4000, 128, 125, 125),
    (1, 4000, 363, 506, 125),
    (1920, 10, 111, 111, 60),
    (10000, 50, 128, 624, 624),
    (8193, 101, 64, 768, 768),
];

#[test]
fn backend_formulas_match_independent_reference_implementations() {
    for (width, height, omlx, processor, llama) in ORACLE {
        let (w, h) = (u64::from(width), u64::from(height));
        assert_eq!(omlx_patches(w, h), omlx, "oMLX {width}x{height}");
        assert_eq!(
            processor_patches(w, h),
            processor,
            "processor {width}x{height}"
        );
        assert_eq!(llama_cpp_patches(w, h), llama, "llama.cpp {width}x{height}");
        assert_eq!(
            tokens(ImageTokenProfile::Qwen4Conservative, width, height),
            omlx.max(processor).max(llama) + VISION_DELIMITER_TOKENS
        );
        // Every estimate is symmetric, so EXIF rotation cannot change it.
        for profile in [
            ImageTokenProfile::Qwen4Omlx,
            ImageTokenProfile::Qwen4LlamaCpp,
            ImageTokenProfile::Qwen4Conservative,
        ] {
            assert_eq!(
                tokens(profile, width, height),
                tokens(profile, height, width)
            );
        }
    }
}

#[test]
fn pillow_thumbnail_sizes_follow_its_aspect_rounding() {
    assert_eq!(pillow_thumbnail(4000, 3000, 2048), (2048, 1536));
    assert_eq!(pillow_thumbnail(3000, 4000, 2048), (1536, 2048));
    assert_eq!(pillow_thumbnail(4000, 20, 2048), (2048, 10));
    assert_eq!(pillow_thumbnail(1, 4000, 2048), (1, 2048));
    assert_eq!(pillow_thumbnail(8193, 101, 2048), (2048, 25));
    assert_eq!(pillow_thumbnail(2048, 100, 2048), (2048, 100));
}

#[test]
fn unreadable_images_use_each_backends_per_image_maximum() {
    assert_eq!(ImageTokenProfile::Qwen4Omlx.unknown_image_tokens(), 4_098);
    assert_eq!(
        ImageTokenProfile::Qwen4LlamaCpp.unknown_image_tokens(),
        2_118
    );
    assert_eq!(
        ImageTokenProfile::Qwen4Conservative.unknown_image_tokens(),
        16_386
    );
    assert_eq!(
        ImageTokenProfile::default(),
        ImageTokenProfile::Qwen4Conservative
    );
    // A sweep of sizes up to 200:1 never exceeds the unknown-size charge.
    let sides = [
        1_u32, 7, 15, 16, 31, 33, 100, 255, 1000, 1039, 1041, 2047, 2048, 2049, 3000, 4095, 4097,
        8191, 10_000, 30_000, 65_535,
    ];
    for &width in &sides {
        for &height in &sides {
            if width.max(height) > 200 * width.min(height) {
                continue;
            }
            for profile in [
                ImageTokenProfile::Qwen4Omlx,
                ImageTokenProfile::Qwen4LlamaCpp,
                ImageTokenProfile::Qwen4Conservative,
            ] {
                assert!(
                    tokens(profile, width, height) <= profile.unknown_image_tokens(),
                    "{profile:?} {width}x{height}"
                );
            }
        }
    }
}

/// The claude-api skill's `resized_size`, run in Python 3 with its own
/// examples and a few more, gives these sizes.
#[test]
fn claude_resizes_to_the_largest_fit_of_both_limits() {
    let standard = |w, h| resized_size(w, h, ANTHROPIC_STANDARD_EDGE, ANTHROPIC_STANDARD_TOKENS);
    let high = |w, h| resized_size(w, h, ANTHROPIC_HIGH_RES_EDGE, ANTHROPIC_HIGH_RES_TOKENS);
    // The skill's two examples: the token limit decides, not the edge.
    assert_eq!(standard(1920, 1080), (1456, 819));
    assert_eq!(standard(1075, 1520), (924, 1307));
    // Within both limits: unchanged.
    assert_eq!(standard(800, 600), (800, 600));
    assert_eq!(high(1920, 1080), (1920, 1080));
    assert_eq!(standard(1, 1), (1, 1));
    // An extreme aspect keeps at least one pixel on the short side.
    assert_eq!(standard(100_000, 1), (1568, 1));
    assert_eq!(standard(1, 100_000), (1, 1568));
    assert_eq!(high(100_000, 1), (2576, 1));
    // Large photos.
    assert_eq!(standard(4_000, 3_000), (1270, 952));
    assert_eq!(high(4_000, 3_000), (2212, 1659));
    assert_eq!(standard(10_000, 10_000), (1092, 1092));
    assert_eq!(high(10_000, 10_000), (1932, 1932));
    assert_eq!(standard(7_000, 2_100), (1568, 470));
    assert_eq!(high(7_000, 2_100), (2576, 773));
}

#[test]
fn claude_tokens_tile_the_resized_image_without_delimiters() {
    use ImageTokenProfile::*;
    // 1920 x 1080 on the standard tier fits as 1456 x 819: 52 x 30 tiles.
    assert_eq!(tokens(AnthropicStandard, 1920, 1080), 52 * 30);
    // The high-res tier takes it whole: ceil(1920 / 28) = 69, ceil(1080 / 28)
    // = 39.
    assert_eq!(tokens(AnthropicHighRes, 1920, 1080), 69 * 39);
    // 1075 x 1520 becomes 924 x 1307: 33 x 47 tiles.
    assert_eq!(tokens(AnthropicStandard, 1075, 1520), 33 * 47);
    // Small images cost one token per started tile.
    assert_eq!(tokens(AnthropicHighRes, 1, 1), 1);
    assert_eq!(tokens(AnthropicStandard, 29, 28), 2);
    // Unknown dimensions charge the tier's limit.
    assert_eq!(AnthropicHighRes.unknown_image_tokens(), 4_784);
    assert_eq!(AnthropicStandard.unknown_image_tokens(), 1_568);
    // The Python port's counts for large images, each within its tier.
    for (width, height, standard, high) in [
        (4_000, 3_000, 1_564, 4_740),
        (10_000, 10_000, 1_521, 4_761),
        (3_000, 50, 56, 184),
        (7_000, 2_100, 952, 2_576),
    ] {
        assert_eq!(
            tokens(AnthropicStandard, width, height),
            standard,
            "{width}x{height}"
        );
        assert_eq!(
            tokens(AnthropicHighRes, width, height),
            high,
            "{width}x{height}"
        );
    }
}

#[test]
fn external_tiers_choose_their_profiles() {
    use quip_types::ImageTier;
    assert_eq!(
        ImageTokenProfile::for_image_tier(ImageTier::AnthropicHighRes),
        Some(ImageTokenProfile::AnthropicHighRes)
    );
    assert_eq!(
        ImageTokenProfile::for_image_tier(ImageTier::AnthropicStandard),
        Some(ImageTokenProfile::AnthropicStandard)
    );
    assert_eq!(
        ImageTokenProfile::for_image_tier(ImageTier::OpenAi),
        Some(ImageTokenProfile::OpenAiResponses)
    );
    use quip_external_config::claude::models::ImageTier as Claude;
    assert_eq!(
        claude_image_tier(Claude::HighRes),
        ImageTier::AnthropicHighRes
    );
    assert_eq!(
        claude_image_tier(Claude::Standard),
        ImageTier::AnthropicStandard
    );
    assert_eq!(
        serde_json::to_value([
            ImageTier::AnthropicHighRes,
            ImageTier::AnthropicStandard,
            ImageTier::OpenAi
        ])
        .unwrap(),
        serde_json::json!(["anthropic_high_res", "anthropic_standard", "openai"])
    );
}

#[test]
fn openai_images_are_charged_per_patch_after_the_high_detail_fit() {
    let profile = ImageTokenProfile::OpenAiResponses;
    let tokens = |width, height| profile.image_tokens(Some(ImageDimensions { width, height }));
    // Within both limits: one token per started 32 x 32 patch.
    assert_eq!(tokens(32, 32), 1);
    assert_eq!(tokens(33, 32), 2);
    assert_eq!(tokens(1_024, 1_024), 1_024);
    assert_eq!(tokens(1, 1), 1);
    // 1600 x 1600 is 2,500 patches exactly.
    assert_eq!(openai_size(1_600, 1_600), (1_600, 1_600));
    assert_eq!(tokens(1_600, 1_600), 2_500);
    // Over the patch budget: scaled by area, the grid rounded down.
    assert_eq!(openai_size(2_048, 2_048), (1_600, 1_600));
    let (width, height) = openai_size(2_048, 1_536);
    assert!((1_820..=1_824).contains(&width) && (1_364..=1_368).contains(&height));
    assert!(tokens(2_048, 1_536) <= OPENAI_MAX_PATCHES);
    assert_eq!(tokens(1_920, 1_080), 60 * 34);
    // Over the edge first: fit 2048 px, then the budget.
    assert_eq!(openai_size(8_000, 1_000), (2_048, 256));
    assert_eq!(tokens(8_000, 1_000), 512);
    assert_eq!(tokens(6_000, 6_000), 2_500);
    assert_eq!(openai_size(4_096, 32), (2_048, 16));
    assert_eq!(tokens(4_096, 32), 64);
    assert_eq!(profile.unknown_image_tokens(), OPENAI_MAX_PATCHES);
    assert_eq!(tokens(0, 0), 1);
}

/// Codex 0.175's original detail fits 6000 px and 10,000 patches, the
/// cases of its own `image_tests.rs` among them.
#[test]
fn openai_images_at_original_detail_fit_the_larger_limits() {
    let profile = ImageTokenProfile::OpenAiOriginal;
    let tokens = |width, height| profile.image_tokens(Some(ImageDimensions { width, height }));
    let fit = |width, height| openai_size_within(width, height, OPENAI_ORIGINAL_DETAIL);
    // Within high detail's limits and original detail's alike.
    assert_eq!(fit(1_600, 1_600), (1_600, 1_600));
    assert_eq!(fit(2_048, 2_048), (2_048, 2_048));
    assert_eq!(tokens(2_048, 2_048), 4_096);
    // 3200 x 3200 is 10,000 patches exactly.
    assert_eq!(fit(3_200, 3_200), (3_200, 3_200));
    assert_eq!(fit(4_000, 4_000), (3_200, 3_200));
    // Codex's case: over the edge, then within the budget.
    assert_eq!(fit(6_401, 100), (6_000, 94));
    assert_eq!(fit(3_000, 40), (3_000, 40));
    assert_eq!(openai_size(3_000, 40), (2_048, 27));
    assert_eq!(profile.unknown_image_tokens(), 10_000);
    assert_eq!(
        openai_size_within(2_048, 1_536, OPENAI_HIGH_DETAIL),
        openai_size(2_048, 1_536)
    );
}
