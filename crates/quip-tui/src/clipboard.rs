//! Clipboard input stays in the terminal client. No clipboard payload is written to disk.

use quip_types::{MAX_STORED_TEXT_BYTES, MAX_UPLOAD_IMAGE_BYTES, image_media_type};
use std::{ffi::OsStr, path::PathBuf, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

const MAX_PATHS: usize = 128;
const MAX_FILES_BYTES: usize = 512 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(PartialEq, Eq)]
pub(crate) enum Clipboard {
    Files(Vec<PathBuf>),
    Image(Vec<u8>),
    Text(String),
}

pub(crate) async fn read() -> Result<Clipboard, String> {
    #[cfg(target_os = "macos")]
    let read = macos("osascript".as_ref(), MAC_READ);
    #[cfg(not(target_os = "macos"))]
    let read = linux(
        std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var_os("XDG_SESSION_TYPE").as_deref() == Some("wayland".as_ref()),
        "wl-paste".as_ref(),
        "xclip".as_ref(),
    );
    timeout(READ_TIMEOUT, read)
        .await
        .map_err(|_| "Clipboard read timed out.".to_owned())?
}

/// A missing or unsuccessful helper can indicate an unavailable desktop backend.
/// Oversize output or a transport failure should be shown to the user.
async fn output(program: &OsStr, args: &[&str], limit: usize) -> Result<Option<Vec<u8>>, String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .env_clear();
    for key in [
        "PATH",
        "HOME",
        "TMPDIR",
        "LANG",
        "LC_ALL",
        "DISPLAY",
        "XAUTHORITY",
        "WAYLAND_DISPLAY",
        "XDG_RUNTIME_DIR",
        "WAYLAND_SOCKET",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Could not start clipboard helper: {error}")),
    };
    let mut data = Vec::new();
    child
        .stdout
        .take()
        .expect("piped stdout")
        .take(limit as u64 + 1)
        .read_to_end(&mut data)
        .await
        .map_err(|error| error.to_string())?;
    if data.len() > limit {
        return Err("Clipboard content exceeds the input size limit.".into());
    }
    let status = child.wait().await.map_err(|error| error.to_string())?;
    Ok(status.success().then_some(data))
}

fn files(paths: Vec<PathBuf>) -> Result<Clipboard, String> {
    if paths.is_empty() || paths.len() > MAX_PATHS {
        return Err(format!(
            "Expected between 1 and {MAX_PATHS} clipboard files."
        ));
    }
    if paths.iter().any(|path| {
        !path.is_absolute()
            || path
                .to_str()
                .is_none_or(|path| path.chars().any(char::is_control))
    }) {
        return Err(
            "Clipboard file paths must be absolute UTF-8 paths without control characters.".into(),
        );
    }
    Ok(Clipboard::Files(paths))
}

fn image(bytes: Vec<u8>) -> Result<Clipboard, String> {
    if bytes.len() > MAX_UPLOAD_IMAGE_BYTES || image_media_type(&bytes).is_none() {
        return Err("Expected a PNG, JPEG, GIF or WebP clipboard image up to 4 MiB.".into());
    }
    Ok(Clipboard::Image(bytes))
}

fn text(bytes: Vec<u8>) -> Result<Clipboard, String> {
    if bytes.len() > MAX_STORED_TEXT_BYTES {
        return Err("Clipboard text exceeds 4 MiB.".into());
    }
    String::from_utf8(bytes)
        .map(Clipboard::Text)
        .map_err(|_| "Clipboard text is not UTF-8.".into())
}

// osascript provides access to AppKit's encoded pasteboard data, including Finder file
// selections. Write bytes directly to the pipe. JXA's normal result printer quotes strings
// and cannot carry arbitrary image bytes. Inputs are never interpolated into this script.
#[cfg(target_os = "macos")]
const MAC_READ: &str = r#"
ObjC.import("AppKit");
ObjC.import("ImageIO");
function readBoard(board, limit) {
    const revision = board.changeCount;
    const write = (tag, data) => {
        const stdout = $.NSFileHandle.fileHandleWithStandardOutput;
        if (revision !== board.changeCount) tag = "C";
        if (data && data.length > limit) tag = "L";
        stdout.writeData($(tag).dataUsingEncoding($.NSUTF8StringEncoding));
        if (data && tag !== "C" && tag !== "L") stdout.writeData(data);
    };
    if (board.types.containsObject("public.file-url")) {
        const items = board.pasteboardItems;
        if (items.count > 128) return write("L");
        const paths = [];
        for (let i = 0; i < items.count; i++) {
            const string = items.objectAtIndex(i).stringForType("public.file-url");
            if (string.isNil()) continue;
            if (string.length > 16384) return write("L");
            const url = $.NSURL.URLWithString(string);
            if (url.isNil() || !url.isFileURL) return write("U");
            const host = ObjC.unwrap(url.host);
            if (host && host.toLowerCase() !== "localhost") return write("U");
            paths.push(ObjC.unwrap(url.path));
        }
        if (paths.length) {
            return write("F", $(JSON.stringify(paths)).dataUsingEncoding($.NSUTF8StringEncoding));
        }
    }
    for (const type of ["public.png", "public.jpeg", "com.compuserve.gif", "org.webmproject.webp"]) {
        if (board.types.containsObject(type)) return write("I", board.dataForType(type));
    }
    if (board.types.containsObject("public.tiff")) {
        const tiff = board.dataForType("public.tiff");
        if (tiff.length > limit) return write("L");
        const source = $.CGImageSourceCreateWithData(tiff, null);
        if (!source || !$.CGImageSourceGetCount(source)) return write("U");
        const info = $.CGImageSourceCopyPropertiesAtIndex(source, 0, null);
        const props = ObjC.deepUnwrap(ObjC.castRefToObject(info));
        if (!props.PixelWidth || !props.PixelHeight || props.PixelWidth * props.PixelHeight > 16777216) {
            return write("L");
        }
        const rep = $.NSBitmapImageRep.imageRepWithData(tiff);
        if (rep.isNil()) return write("U");
        return write("I", rep.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $.NSDictionary.dictionary));
    }
    const plain = board.stringForType($.NSPasteboardTypeString);
    if (!plain.isNil()) {
        if (plain.length > limit) return write("L");
        return write("T", plain.dataUsingEncoding($.NSUTF8StringEncoding));
    }
    write("E");
}
function run(args) { readBoard($.NSPasteboard.generalPasteboard, Number(args[0])); }"#;

#[cfg(target_os = "macos")]
async fn macos(program: &OsStr, script: &str) -> Result<Clipboard, String> {
    let limit = MAX_UPLOAD_IMAGE_BYTES.max(MAX_STORED_TEXT_BYTES);
    let bytes = output(
        program,
        &["-l", "JavaScript", "-e", script, &limit.to_string()],
        limit + 1,
    )
    .await?
    .ok_or_else(|| "Could not read the macOS pasteboard.".to_owned())?;
    let Some((tag, payload)) = bytes.split_first() else {
        return Err("The macOS pasteboard returned no data.".into());
    };
    match tag {
        b'F' if payload.len() <= MAX_FILES_BYTES => files(
            serde_json::from_slice(payload)
                .map_err(|_| "Invalid file list on the macOS pasteboard.")?,
        ),
        b'I' => image(payload.to_vec()),
        b'T' => text(payload.to_vec()),
        b'C' => Err("The clipboard changed while reading it. Paste again.".into()),
        b'L' | b'F' => Err("Clipboard content exceeds the input size limit.".into()),
        _ => Err("The clipboard contains no supported files, image or text.".into()),
    }
}

#[cfg(any(not(target_os = "macos"), test))]
async fn linux(wayland: bool, wl_paste: &OsStr, xclip: &OsStr) -> Result<Clipboard, String> {
    let mut selection = None;
    if wayland && let Some(types) = output(wl_paste, &["--list-types"], 64 * 1024).await? {
        selection = Some((wl_paste, types, true));
    }
    let (program, types, wl) = match selection {
        Some(value) => value,
        None => {
            let targets = output(xclip, &["-selection", "clipboard", "-t", "TARGETS", "-o"], 64 * 1024)
                .await?.ok_or("No desktop clipboard available. Install wl-clipboard for Wayland or xclip for X11.")?;
            (xclip, targets, false)
        }
    };
    let types = std::str::from_utf8(&types).map_err(|_| "Invalid clipboard type list.")?;
    let preferred = [
        "text/uri-list",
        "x-special/gnome-copied-files",
        "image/png",
        "image/jpeg",
        "image/webp",
        "image/gif",
        "UTF8_STRING",
        "text/plain",
        "TEXT",
        "STRING",
    ];
    let mime = preferred
        .iter()
        .find_map(|preferred| {
            types
                .lines()
                .map(str::trim)
                .filter(|ty| ty.len() <= 256 && !ty.chars().any(char::is_control))
                .find(|ty| {
                    ty.split(';')
                        .next()
                        .is_some_and(|base| base.eq_ignore_ascii_case(preferred))
                })
        })
        .ok_or("The clipboard contains no supported files, image or text.")?;
    let kind = mime.split(';').next().unwrap_or(mime).to_ascii_lowercase();
    let file_list = matches!(
        kind.as_str(),
        "text/uri-list" | "x-special/gnome-copied-files"
    );
    let limit = if file_list {
        MAX_FILES_BYTES
    } else if kind.starts_with("image/") {
        MAX_UPLOAD_IMAGE_BYTES
    } else {
        MAX_STORED_TEXT_BYTES
    };
    let args: &[&str] = if wl {
        &["--no-newline", "--type", mime]
    } else {
        &["-selection", "clipboard", "-t", mime, "-o"]
    };
    let bytes = output(program, args, limit)
        .await?
        .ok_or("Clipboard selection is unavailable. Paste again.")?;
    if file_list {
        return uri_list(&bytes, kind == "x-special/gnome-copied-files");
    }
    if kind.starts_with("image/") {
        if image_media_type(&bytes) != Some(kind.as_str()) {
            return Err("Clipboard image bytes do not match the selected type.".into());
        }
        image(bytes)
    } else {
        text(bytes)
    }
}

#[cfg(any(not(target_os = "macos"), test))]
fn uri_list(bytes: &[u8], gnome: bool) -> Result<Clipboard, String> {
    let mut lines = std::str::from_utf8(bytes)
        .map_err(|_| "Invalid clipboard URI list.")?
        .lines();
    if gnome && !matches!(lines.next(), Some("copy" | "cut")) {
        return Err("Invalid GNOME clipboard file list.".into());
    }
    let mut paths = Vec::new();
    for line in lines.filter(|line| !line.is_empty() && !line.starts_with('#')) {
        let path = line
            .strip_prefix("file:")
            .ok_or("Expected local file URLs.")?;
        let path = if let Some(authority) = path.strip_prefix("//") {
            let slash = authority.find('/').ok_or("Invalid clipboard file URL.")?;
            if slash != 0 && !authority[..slash].eq_ignore_ascii_case("localhost") {
                return Err("Expected a local clipboard file URL.".into());
            }
            &authority[slash..]
        } else {
            path
        };
        if path.contains(['?', '#']) {
            return Err("Invalid clipboard file URL.".into());
        }
        let mut bytes = path.bytes();
        let mut decoded = Vec::with_capacity(path.len());
        while let Some(byte) = bytes.next() {
            if byte == b'%' {
                let mut digit = || {
                    bytes
                        .next()
                        .and_then(|b| char::from(b).to_digit(16))
                        .ok_or("Invalid URL escape.")
                };
                decoded.push((digit()? * 16 + digit()?) as u8);
            } else {
                decoded.push(byte);
            }
        }
        if paths.len() >= MAX_PATHS {
            return Err("Too many clipboard files.".into());
        }
        paths.push(
            String::from_utf8(decoded)
                .map_err(|_| "Clipboard file paths must be UTF-8.")?
                .into(),
        );
    }
    files(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};

    fn helper(path: &Path, body: &str) {
        fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn uri_lists_preserve_paths_and_reject_remote_or_ambiguous_entries() {
        let value = uri_list(b"copy\r\nfile:///tmp/hello%20world.txt\r\n# note\r\nfile://localhost/tmp/%E2%98%83.png\r\n", true).unwrap();
        assert!(
            matches!(value, Clipboard::Files(paths) if paths == [Path::new("/tmp/hello world.txt"), Path::new("/tmp/☃.png")])
        );
        assert!(uri_list(b"cut\nfile:/tmp/x\n", true).is_ok());
        for bad in [
            "file://remote/tmp/x",
            "file:relative",
            "file:///tmp/x?",
            "file:///tmp/%0a",
            "file:///tmp/%",
            "file:///tmp/%gg",
            "file:///tmp/%ff",
            "file:///tmp/a\nhttps://example.org/file",
        ] {
            assert!(uri_list(bad.as_bytes(), false).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn wayland_file_selection_precedes_images_and_text() {
        let dir = tempfile::tempdir().unwrap();
        let helper_path = dir.path().join("wl-paste");
        helper(
            &helper_path,
            r#"case "$*" in
            --list-types) printf 'text/plain\nimage/png\ntext/uri-list\n' ;;
            '--no-newline --type text/uri-list') printf 'file:///tmp/one%%20two\nfile:///tmp/03\n' ;;
            *) exit 9 ;;
        esac"#,
        );
        let result = linux(true, helper_path.as_os_str(), "missing".as_ref())
            .await
            .unwrap();
        assert!(
            matches!(result, Clipboard::Files(paths) if paths == [Path::new("/tmp/one two"), Path::new("/tmp/03")])
        );
        helper(&helper_path, "exit 0");
        assert!(
            linux(true, helper_path.as_os_str(), "missing".as_ref())
                .await
                .err()
                .unwrap()
                .contains("no supported")
        );
    }

    #[tokio::test]
    async fn x11_fallback_checks_the_image_bytes_and_keeps_text_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let xclip = dir.path().join("xclip");
        let unavailable = dir.path().join("no-wayland");
        let run = || linux(true, unavailable.as_os_str(), xclip.as_os_str());
        helper(
            &xclip,
            r#"case "$*" in
            '-selection clipboard -t TARGETS -o') printf 'UTF8_STRING\nimage/png\n' ;;
            '-selection clipboard -t image/png -o') printf '\211PNG\r\n\032\n123' ;;
            *) exit 9 ;;
        esac"#,
        );
        assert!(
            matches!(run().await.unwrap(), Clipboard::Image(data) if data == b"\x89PNG\r\n\x1a\n123")
        );
        helper(
            &xclip,
            r#"case "$*" in
            '-selection clipboard -t TARGETS -o') printf 'UTF8_STRING\n' ;;
            '-selection clipboard -t UTF8_STRING -o') printf 'hello\n\tworld\n' ;;
            *) exit 9 ;;
        esac"#,
        );
        assert!(matches!(run().await.unwrap(), Clipboard::Text(s) if s == "hello\n\tworld\n"));
        helper(
            &xclip,
            r#"case "$*" in
            *TARGETS*) echo image/png ;; *) printf GIF87a ;; esac"#,
        );
        assert!(run().await.is_err());
    }

    #[tokio::test]
    async fn command_output_is_bounded_while_the_helper_is_still_running() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oversize");
        helper(&path, "printf 123456; exec /bin/sleep 30");
        let result = timeout(Duration::from_secs(2), output(path.as_os_str(), &[], 3))
            .await
            .expect("read must stop at limit before waiting on helper exit");
        assert!(result.is_err());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn appkit_reads_only_a_disposable_named_pasteboard() {
        // This entry point never references the general clipboard.
        let script = MAC_READ[..MAC_READ.find("function run(args)").unwrap()].to_owned();
        let fixture = |setup: &str| {
            format!(
                r#"{script}
        function run(args) {{
            const board = $.NSPasteboard.pasteboardWithUniqueName;
            try {{ {setup} readBoard(board, Number(args[0])); }} finally {{ board.releaseGlobally; }}
        }}"#
            )
        };
        let osascript = "/usr/bin/osascript".as_ref();
        let result = macos(osascript, &fixture(r#"board.writeObjects($.NSArray.arrayWithObject($.NSURL.fileURLWithPath("/tmp/π file")).arrayByAddingObject($.NSURL.fileURLWithPath("/tmp/bar")));"#)).await.unwrap();
        assert!(
            matches!(result, Clipboard::Files(paths) if paths == [Path::new("/tmp/π file"), Path::new("/tmp/bar")])
        );
        let setup = r#"board.setDataForType($.NSData.alloc.initWithBase64EncodedStringOptions("iVBORw0KGgo=", 0), "public.png");"#;
        assert!(
            matches!(macos(osascript, &fixture(setup)).await.unwrap(), Clipboard::Image(bytes) if bytes == b"\x89PNG\r\n\x1a\n")
        );
        let setup = r#"board.setStringForType("hi\n✓\n", $.NSPasteboardTypeString);"#;
        assert!(
            matches!(macos(osascript, &fixture(setup)).await.unwrap(), Clipboard::Text(text) if text == "hi\n✓\n")
        );
    }
}
