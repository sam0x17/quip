//! Local, text-only document attachments. Readers receive a bounded snapshot on
//! stdin. Neither the document name nor its contents are command arguments.
use quip_types::{MAX_PROMPT_IMAGE_BYTES, MAX_STORED_TEXT_BYTES};
use rustix::{
    fs::{Mode, OFlags, fcntl_setfl, open},
    process::{Pid, Signal, kill_process_group},
};
use std::{
    fs::File,
    io::{ErrorKind, Read, Write},
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_XML: usize = 16 * 1024 * 1024;
const INVALID: &str = "Cannot read this document. Check its format and password protection.";
const TOO_LARGE: &str = "Document text is too large. Paste a smaller section instead.";

struct Reader {
    program: &'static str,
    args: &'static [&'static str],
    unavailable: &'static str,
}

#[cfg(not(target_os = "macos"))]
const PDF: Reader = Reader {
    program: "/usr/bin/pdftotext",
    args: &["-q", "-enc", "UTF-8", "-nopgbrk", "-", "-"],
    unavailable: "PDF attachments require pdftotext from poppler-utils.",
};

#[cfg(target_os = "macos")]
const PDF: Reader = Reader {
    program: "/usr/bin/osascript",
    args: &[
        "-l",
        "JavaScript",
        "-e",
        r#"
function run() {
    ObjC.import("Foundation");
    ObjC.import("PDFKit");
    const data = $.NSFileHandle.fileHandleWithStandardInput.readDataToEndOfFile;
    const doc = $.PDFDocument.alloc.initWithData(data);
    if (!doc || doc.isLocked || !doc.allowsCopying) throw Error("Unreadable PDF");
    const output = $.NSFileHandle.fileHandleWithStandardOutput;
    for (let i = 0; i < doc.pageCount; i++) {
        const text = doc.pageAtIndex(i).string;
        if (text && text.length) {
            output.writeData(text.stringByAppendingString("\n").dataUsingEncoding($.NSUTF8StringEncoding));
        }
    }
}
"#,
    ],
    unavailable: "The system PDF reader is unavailable.",
};

// Only inflate the main document. No embedded objects, macros or relationships
// are opened, and no archive paths are written to disk.
#[cfg(target_os = "macos")]
const WORD: Reader = Reader {
    program: "/usr/bin/tar",
    args: &["-xOf", "-", "word/document.xml"],
    unavailable: "The system archive reader is unavailable.",
};

#[cfg(not(target_os = "macos"))]
const WORD: Reader = Reader {
    program: "/usr/bin/python3",
    args: &[
        "-I",
        "-B",
        "-S",
        "-c",
        r#"
import io, sys, zipfile
with zipfile.ZipFile(io.BytesIO(sys.stdin.buffer.read())) as doc:
    member = doc.getinfo("word/document.xml")
    if member.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED):
        raise ValueError("Unsupported compression")
    with doc.open(member) as stream:
        while chunk := stream.read(65536):
            sys.stdout.buffer.write(chunk)
"#,
    ],
    unavailable: "Word attachments require system Python 3.8 or later.",
};

pub(super) fn extract(path: &Path) -> Result<Option<String>, String> {
    let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
    let pdf = ext.eq_ignore_ascii_case("pdf");
    if !pdf && !ext.eq_ignore_ascii_case("docx") {
        return Ok(None);
    }
    if !path.is_absolute() {
        return Err("Expected an absolute document path.".into());
    }
    let flags =
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY;
    let file =
        File::from(open(path, flags, Mode::empty()).map_err(|_| "Cannot open this document.")?);
    let meta = file.metadata().map_err(|_| INVALID)?;
    if !meta.is_file() || meta.len() > MAX_PROMPT_IMAGE_BYTES as u64 {
        return Err("Attach a regular document file of at most 32 MiB.".into());
    }
    let mut bytes = Vec::new();
    file.take(meta.len() + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| INVALID)?;
    if bytes.len() as u64 != meta.len() {
        return Err("Document size changed while reading. Paste it again.".into());
    }
    let text = if pdf && bytes.starts_with(b"%PDF-") {
        PDF.read(&bytes, MAX_STORED_TEXT_BYTES, TIMEOUT)?
    } else if !pdf && bytes.starts_with(b"PK\x03\x04") {
        word_text(&WORD.read(&bytes, MAX_XML, TIMEOUT)?)?
    } else {
        return Err(INVALID.into());
    };
    if text.trim().is_empty() {
        return Err("No extractable text found. For a scan, run OCR first.".into());
    }
    if text.contains('\0') {
        return Err(INVALID.into());
    }
    Ok(Some(text))
}

impl Reader {
    fn read(&self, input: &[u8], limit: usize, timeout: Duration) -> Result<String, String> {
        let mut child = Command::new(self.program)
            .args(self.args)
            .env_clear()
            .current_dir("/")
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| self.unavailable)?;
        match exchange(&mut child, input, limit, timeout) {
            Ok((status, bytes)) if status.success() => {
                String::from_utf8(bytes).map_err(|_| INVALID.into())
            }
            Ok(_) => Err(INVALID.into()),
            Err(error) => {
                // exchange only reaps the child on success, so the group is
                // still ours even if the reader exited just before the timeout.
                let _ = kill_process_group(Pid::from_child(&child), Signal::KILL);
                let _ = child.kill();
                let _ = child.wait();
                Err(error.into())
            }
        }
    }
}

// Neither a full pipe nor a child which closes stdout and hangs may strand
// the paste worker. Drain both directions on the same deadline.
fn exchange(
    child: &mut Child,
    mut input: &[u8],
    limit: usize,
    timeout: Duration,
) -> Result<(ExitStatus, Vec<u8>), &'static str> {
    let start = Instant::now();
    let mut output = Vec::new();
    let mut buffer = [0u8; 32768];
    let mut stdout = child.stdout.take().ok_or(INVALID)?;
    fcntl_setfl(&stdout, OFlags::NONBLOCK).map_err(|_| INVALID)?;
    fcntl_setfl(child.stdin.as_ref().ok_or(INVALID)?, OFlags::NONBLOCK).map_err(|_| INVALID)?;
    while start.elapsed() < timeout {
        let mut wrote = false;
        if let Some(stdin) = &mut child.stdin {
            if input.is_empty() {
                child.stdin = None;
            } else {
                match stdin.write(input) {
                    Ok(0) => return Err(INVALID),
                    Ok(n) => {
                        input = &input[n..];
                        wrote = true;
                    }
                    Err(e) if e.kind() == ErrorKind::BrokenPipe => child.stdin = None,
                    Err(e)
                        if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                    Err(_) => return Err(INVALID),
                }
            }
        }
        match stdout.read(&mut buffer) {
            Ok(0) => {
                if let Some(status) = child.try_wait().map_err(|_| INVALID)? {
                    return Ok((status, output));
                }
            }
            Ok(n) => {
                if output.len() + n > limit {
                    return Err(TOO_LARGE);
                }
                output.extend_from_slice(&buffer[..n]);
                continue;
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(_) => return Err(INVALID),
        }
        if !wrote {
            thread::sleep(Duration::from_millis(1));
        }
    }
    Err("Document extraction timed out.")
}

// Read the conventional WordprocessingML body without resolving any XML
// resources. Preserve spaces across runs, omit formatting and field instructions.
fn word_text(mut xml: &str) -> Result<String, &'static str> {
    let mut stack: Vec<&str> = Vec::new();
    let mut seen_root = false;
    let mut text = String::new();
    xml = xml.trim_start_matches('\u{feff}');
    while let Some((content, tail)) = xml.split_once('<') {
        let in_body = stack.get(1) == Some(&"w:body");
        if in_body && stack.last() == Some(&"w:t") {
            append_text(&mut text, content)?;
        } else if stack.is_empty() && !content.trim().is_empty() {
            return Err(INVALID);
        }
        if let Some(comment) = tail.strip_prefix("!--") {
            (_, xml) = comment.split_once("-->").ok_or(INVALID)?;
            continue;
        }
        if tail.starts_with("?xml ") && !seen_root {
            (_, xml) = tail.split_once("?>").ok_or(INVALID)?;
            continue;
        }
        if tail.starts_with(['!', '?']) {
            return Err(INVALID);
        }
        // A '>' inside an attribute value does not end a tag.
        let mut quote = None;
        let end = tail
            .find(|ch| match quote {
                Some(q) => {
                    if q == ch {
                        quote = None;
                    }
                    false
                }
                None if matches!(ch, '\'' | '"') => {
                    quote = Some(ch);
                    false
                }
                None => ch == '>',
            })
            .ok_or(INVALID)?;
        let tag = tail[..end].trim_end();
        if tag.contains('<') {
            return Err(INVALID);
        }
        xml = &tail[end + 1..];
        if let Some(name) = tag.strip_prefix('/') {
            if stack.pop() != Some(name) {
                return Err(INVALID);
            }
            if in_body && name == "w:p" {
                text.push('\n');
            }
        } else {
            let name = tag
                .trim_end_matches('/')
                .split_whitespace()
                .next()
                .ok_or(INVALID)?;
            if stack.is_empty() {
                if seen_root || name != "w:document" {
                    return Err(INVALID);
                }
                seen_root = true;
            }
            if in_body && stack.last() == Some(&"w:r") {
                match name {
                    "w:tab" => text.push('\t'),
                    "w:br" | "w:cr" => text.push('\n'),
                    _ => {}
                }
            }
            if !tag.ends_with('/') {
                if stack.len() >= 256 {
                    return Err(INVALID);
                }
                stack.push(name);
            }
        }
        if text.len() > MAX_STORED_TEXT_BYTES {
            return Err(TOO_LARGE);
        }
    }
    if !stack.is_empty() || !seen_root || !xml.trim().is_empty() {
        return Err(INVALID);
    }
    Ok(text)
}

fn append_text(text: &mut String, mut content: &str) -> Result<(), &'static str> {
    while let Some((literal, escaped)) = content.split_once('&') {
        if text.len() + literal.len() > MAX_STORED_TEXT_BYTES {
            return Err(TOO_LARGE);
        }
        text.push_str(literal);
        let (entity, rest) = escaped.split_once(';').ok_or(INVALID)?;
        let ch = match entity {
            "lt" => '<',
            "gt" => '>',
            "amp" => '&',
            "apos" => '\'',
            "quot" => '"',
            _ => {
                let code = if let Some(hex) = entity.strip_prefix("#x") {
                    u32::from_str_radix(hex, 16)
                } else {
                    entity.strip_prefix('#').ok_or(INVALID)?.parse()
                };
                char::from_u32(code.map_err(|_| INVALID)?).ok_or(INVALID)?
            }
        };
        text.push(ch);
        content = rest;
    }
    if text.len() + content.len() > MAX_STORED_TEXT_BYTES {
        return Err(TOO_LARGE);
    }
    text.push_str(content);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn leaves_other_paths_alone_and_refuses_unsafe_documents() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(extract(&dir.path().join("absent.txt")).unwrap(), None);
        let file = dir.path().join("bad.Pdf");
        fs::write(&file, b"This is not a PDF").unwrap();
        assert!(extract(&file).is_err());
        let link = dir.path().join("link.pdf");
        symlink("/dev/null", &link).unwrap();
        assert_eq!(extract(&link).unwrap_err(), "Cannot open this document.");
        let folder = dir.path().join("folder.docx");
        fs::create_dir(&folder).unwrap();
        assert!(extract(&folder).is_err());
        File::create(&file)
            .unwrap()
            .set_len(MAX_PROMPT_IMAGE_BYTES as u64 + 1)
            .unwrap();
        assert!(extract(&file).unwrap_err().contains("32 MiB"));
    }

    #[test]
    fn joins_word_runs_and_preserves_layout_without_field_instructions() {
        let xml = r#"<?xml version="1.0"?><w:document>
            <w:body><w:p><w:r><w:instrText>ignored</w:instrText>
            <w:t xml:space="preserve" custom="1 > 0">A &amp; </w:t></w:r><w:r>
            <w:t>&lt;B&gt; &#x1F389;</w:t><w:tab/><w:t>&#67;</w:t>
            <w:br/><w:t>next line</w:t></w:r></w:p></w:body></w:document>"#;
        assert_eq!(word_text(xml).unwrap(), "A & <B> 🎉\tC\nnext line\n");
    }

    #[test]
    fn refuses_declarations_unknown_entities_truncation_and_excess_text() {
        let doc = |text: &str| {
            format!("<w:document><w:body><w:r><w:t>{text}</w:t></w:r></w:body></w:document>")
        };
        assert!(word_text(&format!("<!DOCTYPE doc>{}", doc("ok"))).is_err());
        assert!(word_text(&doc("&other;")).is_err());
        assert!(word_text(&doc("broken").replace("</w:r>", "")).is_err());
        assert_eq!(
            word_text(&doc(&"a".repeat(MAX_STORED_TEXT_BYTES + 1))),
            Err(TOO_LARGE)
        );
    }

    #[test]
    fn child_io_is_bounded_in_both_directions() {
        let cat = Reader {
            program: "/bin/cat",
            args: &[],
            unavailable: "missing cat",
        };
        let input = "x".repeat(256 * 1024);
        assert_eq!(
            cat.read(input.as_bytes(), input.len(), TIMEOUT).unwrap(),
            input
        );
        assert_eq!(
            cat.read(input.as_bytes(), 100, TIMEOUT).unwrap_err(),
            TOO_LARGE
        );
        let sleep = Reader {
            program: "/bin/sleep",
            args: &["10"],
            unavailable: "missing sleep",
        };
        assert!(
            sleep
                .read(input.as_bytes(), 1, Duration::from_millis(30))
                .unwrap_err()
                .contains("timed out")
        );
    }

    #[test]
    fn extracts_only_the_main_body_from_a_deflated_word_archive() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        if !Path::new(WORD.program).is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("$(example) 'test'.DOCX");
        // A ZIP containing word/document.xml and one unrelated member.
        let bytes = STANDARD.decode(concat!(
            "UEsDBBQAAAAIAGR+j10gup8DgwAAAKIAAAARAAAAd29yZC9kb2N1bWVudC54bWxFzrENwjAQBdBVrBSUuYiCwgTXrGFsk0Ty",
            "+aw7Rw4j0LACKzICciho3pe+9KU/Vu3JrRhSURvGJLpeurmUrAHEzQGt9JRD2jDeidEW6YknqMQ+M7kgsqQJIxyH4QRol9SZ",
            "seob+UfL3OBGMdcQI6mDxXxWn/frOUJrm7ybd39L+L8yX1BLAwQUAAAACABkfo9dbUSe9w4AAAAMAAAABwAAAGlnbm9yZWTLy",
            "y9RKMlIVUjKT6kEAFBLAQIUAxQAAAAIAGR+j10gup8DgwAAAKIAAAARAAAAAAAAAAAAAACAAQAAAAB3b3JkL2RvY3VtZW50Ln",
            "htbFBLAQIUAxQAAAAIAGR+j11tRJ73DgAAAAwAAAAHAAAAAAAAAAAAAACAAbIAAABpZ25vcmVkUEsFBgAAAAACAAIAdAAAAOUAAAAAAA==",
        )).unwrap();
        fs::write(&file, bytes).unwrap();
        assert_eq!(extract(&file).unwrap().unwrap(), "Hello & 🎉\n");
    }

    #[test]
    fn reads_a_pdf_text_layer_and_refuses_blank_pages() {
        if !Path::new(PDF.program).is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("example.PDF");
        for phrase in ["Hello", ""] {
            let stream = format!("BT /F1 18 Tf 36 100 Td ({phrase}) Tj ET\n");
            let mut pdf = String::from("%PDF-1.4\n");
            let mut xref = String::from("xref\n0 6\n0000000000 65535 f \n");
            for (i, object) in [
                "<< /Type /Catalog /Pages 2 0 R >>",
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>",
                "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
                &format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
            ].iter().enumerate() {
                xref.push_str(&format!("{:010} 00000 n \n", pdf.len()));
                pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
            }
            pdf.push_str(&format!(
                "{xref}trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
                pdf.len()
            ));
            fs::write(&file, pdf).unwrap();
            if phrase.is_empty() {
                assert!(extract(&file).is_err());
            } else {
                assert_eq!(extract(&file).unwrap().unwrap().trim(), phrase);
            }
        }
    }
}
