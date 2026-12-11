//! Image sizes read from stored file headers, shared by token estimates and
//! clients that show an image's dimensions without decoding it.

use std::io::{BufReader, Read, Seek};

/// The stored width and height of an image in pixels, both at least one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageDimensions {
    pub width: u32,
    pub height: u32,
}

/// Read the stored pixel dimensions from a PNG, JPEG, GIF or WebP header
/// without decoding the image. Returns `None` for other formats and for
/// truncated or inconsistent headers. EXIF orientation is ignored, as in Pi's
/// image fallback text; the vision-token estimates in `quip-models` are
/// symmetric in width and height.
pub fn read_image_dimensions<R: Read + Seek>(reader: R) -> Option<ImageDimensions> {
    let mut reader = BufReader::with_capacity(4_096, reader);
    let mut header = [0_u8; 30];
    let length = fill(&mut reader, &mut header)?;
    let header = &header[..length];
    if header.starts_with(b"\x89PNG\r\n\x1a\n") {
        png(header)
    } else if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") {
        gif(header)
    } else if header.starts_with(b"RIFF") && header.get(8..12) == Some(b"WEBP") {
        webp(header)
    } else if header.starts_with(&[0xff, 0xd8]) {
        jpeg(&mut reader, header)
    } else {
        None
    }
}

/// Read until the buffer is full or the input ends.
fn fill(reader: &mut impl Read, buffer: &mut [u8]) -> Option<usize> {
    let mut length = 0;
    while length < buffer.len() {
        match reader.read(&mut buffer[length..]) {
            Ok(0) => break,
            Ok(count) => length += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(length)
}

fn dimensions(width: u32, height: u32) -> Option<ImageDimensions> {
    (width > 0 && height > 0).then_some(ImageDimensions { width, height })
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn le16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn le24(bytes: &[u8], at: usize) -> Option<u32> {
    let value = bytes.get(at..at + 3)?;
    Some(u32::from(value[0]) | u32::from(value[1]) << 8 | u32::from(value[2]) << 16)
}

/// The first chunk must be a 13-byte IHDR with 31-bit dimensions.
fn png(header: &[u8]) -> Option<ImageDimensions> {
    if be32(header, 8)? != 13 || header.get(12..16)? != b"IHDR" {
        return None;
    }
    let (width, height) = (be32(header, 16)?, be32(header, 20)?);
    if width > i32::MAX as u32 || height > i32::MAX as u32 {
        return None;
    }
    dimensions(width, height)
}

/// The logical screen size, which Pillow reports as the image size.
fn gif(header: &[u8]) -> Option<ImageDimensions> {
    dimensions(u32::from(le16(header, 6)?), u32::from(le16(header, 8)?))
}

fn webp(header: &[u8]) -> Option<ImageDimensions> {
    let chunk = header.get(12..16)?;
    let payload = header.get(20..)?;
    match chunk {
        // Lossy: a key frame tag, start code, then two 14-bit dimensions.
        b"VP8 " => {
            if payload.first()? & 1 != 0 || payload.get(3..6)? != [0x9d, 0x01, 0x2a] {
                return None;
            }
            dimensions(
                u32::from(le16(payload, 6)? & 0x3fff),
                u32::from(le16(payload, 8)? & 0x3fff),
            )
        }
        // Lossless: signature byte, then 14-bit width-1 and height-1 and a
        // three-bit version that must be zero.
        b"VP8L" => {
            if *payload.first()? != 0x2f {
                return None;
            }
            let bits = u32::from_le_bytes(payload.get(1..5)?.try_into().ok()?);
            if bits >> 29 != 0 {
                return None;
            }
            dimensions((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1)
        }
        // Extended: flags, reserved bytes, then 24-bit canvas width-1 and height-1.
        b"VP8X" => dimensions(le24(payload, 4)? + 1, le24(payload, 7)? + 1),
        _ => None,
    }
}

/// Walk marker segments to the first start-of-frame. Skipped payloads, such
/// as EXIF data and its embedded thumbnail, are never interpreted.
fn jpeg<R: Read + Seek>(reader: &mut BufReader<R>, header: &[u8]) -> Option<ImageDimensions> {
    const MAX_SEGMENTS: usize = 1_024;
    const MAX_FILL_BYTES: usize = 4_096;
    // Restart parsing just after the start-of-image marker.
    reader
        .seek_relative(2 - i64::try_from(header.len()).ok()?)
        .ok()?;
    let byte = |reader: &mut BufReader<R>| {
        let mut value = [0_u8; 1];
        (fill(reader, &mut value)? == 1).then_some(value[0])
    };
    let mut fill_bytes = 0;
    for _ in 0..MAX_SEGMENTS {
        if byte(reader)? != 0xff {
            return None;
        }
        let mut marker = byte(reader)?;
        while marker == 0xff {
            fill_bytes += 1;
            if fill_bytes > MAX_FILL_BYTES {
                return None;
            }
            marker = byte(reader)?;
        }
        match marker {
            // Standalone markers carry no length.
            0x01 | 0xd0..=0xd7 => continue,
            // A scan, end of image or second start before any frame header.
            0xd8 | 0xd9 | 0xda | 0x00 => return None,
            _ => {}
        }
        let mut length = [0_u8; 2];
        if fill(reader, &mut length)? != 2 {
            return None;
        }
        let length = u16::from_be_bytes(length);
        if length < 2 {
            return None;
        }
        // SOF0-SOF15, excluding DHT (C4), JPG (C8) and DAC (CC).
        if matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
            let mut frame = [0_u8; 5];
            if length < 7 || fill(reader, &mut frame)? != 5 {
                return None;
            }
            // Precision, then height and width. Height zero defers the line
            // count to a later DNL marker, which needs the scan data.
            let height = u16::from_be_bytes([frame[1], frame[2]]);
            let width = u16::from_be_bytes([frame[3], frame[4]]);
            return dimensions(u32::from(width), u32::from(height));
        }
        reader.seek_relative(i64::from(length) - 2).ok()?;
    }
    None
}

#[cfg(test)]
mod tests;
