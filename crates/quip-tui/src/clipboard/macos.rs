//! Access AppKit in a short-lived Quip process. A pasteboard owner can stall while
//! supplying its data, so the terminal supervises the whole read, including TIFF decode.

use super::{Clipboard, MAX_FILES_BYTES, MAX_PATHS, files, image, output, text};
use ::image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, codecs::png::PngEncoder,
};
use objc2_app_kit::NSPasteboard;
use objc2_foundation::{NSString, NSURL};
use quip_types::{MAX_STORED_TEXT_BYTES, MAX_UPLOAD_IMAGE_BYTES};
use std::{
    io::{Cursor, Write},
    path::Path,
};

pub(super) async fn read_from(executable: &Path) -> Result<Clipboard, String> {
    let limit = MAX_UPLOAD_IMAGE_BYTES.max(MAX_STORED_TEXT_BYTES);
    let bytes = output(executable.as_os_str(), &["__clipboard-read"], limit + 1)
        .await?
        .ok_or("Could not read the macOS pasteboard.")?;
    let (tag, payload) = bytes
        .split_first()
        .ok_or("The macOS pasteboard returned no data.")?;
    match tag {
        b'F' if payload.len() <= MAX_FILES_BYTES => files(
            serde_json::from_slice(payload)
                .map_err(|_| "Invalid file list on the macOS pasteboard.")?,
        ),
        b'I' => image(payload.to_vec()),
        b'T' => text(payload.to_vec()),
        b'E' => Err(String::from_utf8_lossy(payload).into_owned()),
        _ => Err("Invalid response from the macOS pasteboard reader.".into()),
    }
}

/// Private CLI worker. The ordinary TUI passes no name and reads the general
/// pasteboard. A supervisor can select a private named pasteboard for tests.
#[doc(hidden)]
pub fn write_macos_clipboard(name: Option<&str>) -> std::io::Result<()> {
    let board = match name {
        Some(name) => NSPasteboard::pasteboardWithName(&NSString::from_str(name)),
        None => NSPasteboard::generalPasteboard(),
    };
    let mut out = std::io::stdout().lock();
    let (tag, bytes) = match read_board(&board) {
        Ok(Clipboard::Files(paths)) => (b'F', serde_json::to_vec(&paths)?),
        Ok(Clipboard::Image(image)) => (b'I', image),
        Ok(Clipboard::Text(text)) => (b'T', text.into_bytes()),
        Err(message) => (b'E', message.into_bytes()),
    };
    out.write_all(&[tag])?;
    out.write_all(&bytes)
}

fn read_board(board: &NSPasteboard) -> Result<Clipboard, String> {
    let change = board.changeCount();
    let available = board.types().ok_or("The clipboard contains no data.")?;
    let has = |ty| available.containsObject(&NSString::from_str(ty));
    let formats = [
        "public.png",
        "public.jpeg",
        "com.compuserve.gif",
        "org.webmproject.webp",
        "public.tiff",
    ];
    let result = if has("public.file-url") {
        let items = board
            .pasteboardItems()
            .ok_or("The clipboard file list is unavailable.")?;
        if items.len() > MAX_PATHS {
            return Err("Too many clipboard files.".into());
        }
        let mut paths = Vec::new();
        let mut bytes = 0;
        let ty = NSString::from_str("public.file-url");
        for index in 0..items.len() {
            let item = items.objectAtIndex(index);
            let Some(value) = item.stringForType(&ty) else {
                continue;
            };
            if value.len() > 16 * 1024 {
                return Err("Clipboard file URL is too long.".into());
            }
            let url = NSURL::URLWithString(&value).ok_or("Invalid clipboard file URL.")?;
            if !url.isFileURL()
                || url.host().is_some_and(|host| {
                    !host.is_empty() && !host.to_string().eq_ignore_ascii_case("localhost")
                })
            {
                return Err("Expected a local clipboard file URL.".into());
            }
            let path = url.path().ok_or("Invalid clipboard file path.")?;
            bytes += path.len();
            if bytes > MAX_FILES_BYTES {
                return Err("Clipboard file list exceeds the input limit.".into());
            }
            paths.push(path.to_string().into());
        }
        files(paths)?
    } else if let Some(format) = formats.into_iter().find(|ty| has(ty)) {
        let data = board
            .dataForType(&NSString::from_str(format))
            .ok_or("Clipboard image is unavailable.")?;
        if data.len() > MAX_UPLOAD_IMAGE_BYTES {
            return Err("Clipboard image exceeds 4 MiB.".into());
        }
        if format == "public.tiff" {
            image(tiff_to_png(&data.to_vec())?)?
        } else {
            image(data.to_vec())?
        }
    } else {
        let plain = board
            .stringForType(&NSString::from_str("public.utf8-plain-text"))
            .ok_or("The clipboard contains no supported files, image or text.")?;
        if plain.len() > MAX_STORED_TEXT_BYTES {
            return Err("Clipboard text exceeds 4 MiB.".into());
        }
        Clipboard::Text(plain.to_string())
    };
    if board.changeCount() != change {
        return Err("The clipboard changed while reading it. Paste again.".into());
    }
    Ok(result)
}

fn tiff_to_png(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Tiff);
    let mut limits = Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let decoder = reader
        .into_decoder()
        .map_err(|_| "Cannot read the clipboard TIFF.")?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > 16_777_216 || decoder.total_bytes() > 64 * 1024 * 1024
    {
        return Err("Clipboard TIFF exceeds the decoded image limit.".into());
    }
    let pixels =
        DynamicImage::from_decoder(decoder).map_err(|_| "Cannot decode the clipboard TIFF.")?;
    // A slice writer refuses output beyond the wire limit while the encoder is running.
    let mut encoded = vec![0; MAX_UPLOAD_IMAGE_BYTES];
    let mut cursor = Cursor::new(&mut encoded[..]);
    pixels
        .write_with_encoder(PngEncoder::new(&mut cursor))
        .map_err(|_| "Cannot encode clipboard TIFF as a PNG within 4 MiB.")?;
    let size = cursor.position() as usize;
    encoded.truncate(size);
    Ok(encoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_foundation::NSData;

    #[test]
    fn native_appkit_reads_file_image_text_and_tiff_from_a_private_board() {
        // AppKit returns a null private board without a login session.
        // An SSH connection alone says nothing about the desktop. Only
        // skip if loginwindow owns the console and there is no GUI domain
        // for this user. Unexpected lookup failures must surface.
        use std::os::unix::fs::MetadataExt;
        if std::fs::metadata("/dev/console").unwrap().uid() == 0 {
            let uid = rustix::process::getuid().as_raw();
            let domain = std::process::Command::new("/bin/launchctl")
                .args(["print", &format!("gui/{uid}")])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            // launchctl exits 125 for a missing GUI domain on a headless Mac.
            if domain.code() == Some(125) {
                eprintln!(
                    "Skipping private pasteboard test without a macOS window server session."
                );
                return;
            }
        }
        let board = NSPasteboard::pasteboardWithUniqueName();
        let ty = |name| NSString::from_str(name);
        let set = |format, bytes: &[u8]| {
            board.clearContents();
            assert!(board.setData_forType(Some(&NSData::with_bytes(bytes)), &ty(format)));
        };
        let png = b"\x89PNG\r\n\x1a\nfixture";
        let file = "file:///tmp/review%20%CF%80";
        set("public.file-url", file.as_bytes());
        assert!(board.setData_forType(Some(&NSData::with_bytes(png)), &ty("public.png")));
        assert!(
            matches!(read_board(&board).unwrap(), Clipboard::Files(paths) if paths == [Path::new("/tmp/review π")])
        );
        set("public.file-url", b"file://other/tmp/test");
        assert!(read_board(&board).is_err());
        set("public.png", png);
        assert!(matches!(read_board(&board).unwrap(), Clipboard::Image(bytes) if bytes == png));
        board.clearContents();
        assert!(board.setString_forType(&ty("hello π\n"), &ty("public.utf8-plain-text")));
        assert!(
            matches!(read_board(&board).unwrap(), Clipboard::Text(text) if text == "hello π\n")
        );
        let mut tiff = Cursor::new(Vec::new());
        let rgb = ::image::RgbImage::from_pixel(2, 1, ::image::Rgb([1, 2, 3]));
        rgb.write_to(&mut tiff, ImageFormat::Tiff).unwrap();
        set("public.tiff", &tiff.into_inner());
        let Clipboard::Image(bytes) = read_board(&board).unwrap() else {
            panic!("expected PNG")
        };
        let decoded = ::image::load_from_memory_with_format(&bytes, ImageFormat::Png).unwrap();
        assert_eq!(decoded.to_rgb8(), rgb);
        set("public.png", &vec![0; MAX_UPLOAD_IMAGE_BYTES + 1]);
        assert!(read_board(&board).is_err());
        board.clearContents();
    }
}
