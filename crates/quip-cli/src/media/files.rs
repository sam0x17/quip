//! Public handles are UUIDs in the current chat. Paths and backend IDs never
//! come from tool arguments. Publish only after a complete, validated download.
use super::{Job, Kind, MAX_FLAC, MAX_PNG, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{ImageFormat, ImageReader, Limits, codecs::jpeg::JpegEncoder};
use quip_types::{JobId, SessionId};
use rustix::fs::{Mode, OFlags};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{Cursor, ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const PRIVATE: &str = "Use an absolute, owner-only media directory on the daemon host.";
const BAD_FILE: &str = "Cannot read this chat's private media file.";
const INLINE: usize = 2 * 1024 * 1024;

pub(super) fn chat_directory(root: &Path, session: SessionId) -> Result<PathBuf> {
    if !root.is_absolute()
        || !root
            .to_str()
            .is_some_and(|s| !s.chars().any(char::is_control))
    {
        return Err(PRIVATE);
    }
    let directory = root.join(session.to_string());
    for path in [root, directory.as_path()] {
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => (),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
            _ => return Err(PRIVATE),
        }
        let info = path.symlink_metadata().map_err(|_| PRIVATE)?;
        if !info.is_dir()
            || info.uid() != rustix::process::geteuid().as_raw()
            || info.mode() & 0o077 != 0
        {
            return Err(PRIVATE);
        }
    }
    Ok(directory)
}

fn read(path: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(_) => return Err(BAD_FILE),
    };
    let info = file.metadata().map_err(|_| BAD_FILE)?;
    if !info.is_file()
        || info.uid() != rustix::process::geteuid().as_raw()
        || info.mode() & 0o077 != 0
        || info.len() > limit as u64
    {
        return Err(BAD_FILE);
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| BAD_FILE)?;
    if bytes.len() > limit {
        return Err(BAD_FILE);
    }
    Ok(Some(bytes))
}

fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = NamedTempFile::new_in(path.parent().expect("chat directory"))?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)?;
    Ok(())
}

pub(super) fn record(dir: &Path, id: JobId, job: &Job) -> Result<()> {
    let bytes = serde_json::to_vec(job).map_err(|_| "Cannot encode media job.")?;
    write(&dir.join(format!("{id}.json")), &bytes)
        .map_err(|_| "Job accepted but receipt could not be saved. Check the service before submitting again.")
}

pub(super) fn lookup(dir: &Path, id: JobId) -> Result<Job> {
    let bytes =
        read(&dir.join(format!("{id}.json")), 1024)?.ok_or("Unknown media job in this chat.")?;
    serde_json::from_slice(&bytes).map_err(|_| BAD_FILE)
}

fn path(dir: &Path, id: JobId, kind: Kind) -> PathBuf {
    let extension = match kind {
        Kind::Image => "png",
        Kind::Music => "flac",
    };
    dir.join(format!("{id}.{extension}"))
}

pub(super) fn cached(dir: &Path, id: JobId, kind: Kind) -> Result<Option<Vec<Value>>> {
    let file = path(dir, id, kind);
    let limit = match kind {
        Kind::Image => MAX_PNG,
        Kind::Music => MAX_FLAC,
    };
    read(&file, limit)?
        .map(|data| blocks(&file, kind, &data))
        .transpose()
}

pub(super) fn save(dir: &Path, id: JobId, kind: Kind, bytes: &[u8]) -> Result<Vec<Value>> {
    let file = path(dir, id, kind);
    let content = blocks(&file, kind, bytes)?;
    write(&file, bytes)
        .map_err(|_| "Cannot save media. Check the output directory and retry media_result.")?;
    Ok(content)
}

fn blocks(file: &Path, kind: Kind, bytes: &[u8]) -> Result<Vec<Value>> {
    let (description, attachment) = match kind {
        Kind::Image => {
            let (size, preview) = image_preview(bytes)?;
            (format!("PNG {size}"), Some(preview))
        }
        Kind::Music => {
            let seconds = flac_seconds(bytes)?;
            let audio = (bytes.len() <= INLINE).then(|| {
                json!({
                    "type":"audio","mimeType":"audio/flac","data":STANDARD.encode(bytes)
                })
            });
            (
                format!("ACE Music (https://acemusic.ai) FLAC {seconds:.1}s"),
                audio,
            )
        }
    };
    let text = format!(
        "{description} saved on the daemon host at {}",
        file.display()
    );
    let mut content = vec![json!({"type":"text","text":text})];
    content.extend(attachment);
    Ok(content)
}

fn image_preview(bytes: &[u8]) -> Result<(String, Value)> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(1536);
    limits.max_image_height = Some(1536);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(|_| "Expected a PNG image up to 1536 by 1536.")?;
    let size = format!("{}×{}", image.width(), image.height());
    if bytes.len() <= INLINE {
        return Ok((
            size,
            json!({"type":"image","mimeType":"image/png","data":STANDARD.encode(bytes)}),
        ));
    }
    // Keep the original on disk. Leave space for base64 and JSON in the
    // client's 4 MiB frame, including for high-entropy images.
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 90)
        .encode_image(
            &image
                .thumbnail(image.width().min(1024), image.height().min(1024))
                .to_rgb8(),
        )
        .map_err(|_| "Could not encode the image preview.")?;
    if jpeg.len() > INLINE {
        return Err("Image preview exceeds the size limit.");
    }
    Ok((
        size,
        json!({"type":"image","mimeType":"image/jpeg","data":STANDARD.encode(jpeg)}),
    ))
}

// Check STREAMINFO and the first frame sync. This is a transport sanity
// check. FLAC packs the sample count into 36 bits.
fn flac_seconds(bytes: &[u8]) -> Result<f64> {
    const INVALID: &str = "Expected a completed 48 kHz stereo FLAC from ACE Music.";
    if bytes.len() < 44
        || &bytes[..4] != b"fLaC"
        || bytes[4] & 127 != 0
        || bytes[5..8] != [0, 0, 34]
    {
        return Err(INVALID);
    }
    let packed = u64::from_be_bytes(bytes[18..26].try_into().map_err(|_| INVALID)?);
    let samples = packed & ((1 << 36) - 1);
    if packed >> 44 != 48000 || (packed >> 41) & 7 != 1 || samples == 0 {
        return Err(INVALID);
    }
    let mut rest = &bytes[4..];
    loop {
        let header = rest.get(..4).ok_or(INVALID)?;
        let len = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
        rest = rest.get(4 + len..).ok_or(INVALID)?;
        if header[0] & 128 != 0 {
            break;
        }
    }
    if rest.len() < 6 || rest[0] != 0xff || (rest[1] & 0xfe) != 0xf8 {
        return Err(INVALID);
    }
    Ok(samples as f64 / 48000.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn media_files_are_private_and_never_follow_existing_links() {
        let home = tempfile::tempdir().unwrap();
        let session = SessionId::new();
        let root = home.path().join("media");
        let dir = chat_directory(&root, session).unwrap();
        let id = JobId::new();
        let job = Job {
            kind: Kind::Image,
            port: 8188,
            remote: "sample".into(),
        };
        record(&dir, id, &job).unwrap();
        assert!(record(&dir, id, &job).is_err());
        assert_eq!(lookup(&dir, id).unwrap().remote, "sample");
        let file = path(&dir, id, Kind::Image);
        assert!(save(&dir, id, Kind::Image, b"not an image").is_err());
        assert!(!file.exists());
        symlink(dir.join(format!("{id}.json")), &file).unwrap();
        assert!(read(&file, 1024).is_err());
        assert!(write(&file, b"new").is_err());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(chat_directory(&root, session).is_err());
    }

    #[test]
    fn media_large_png_keeps_original_and_returns_a_bounded_jpeg() {
        let dir = tempfile::tempdir().unwrap();
        let id = JobId::new();
        let mut png = Cursor::new(Vec::new());
        // A deterministic noisy image is too large to send over MCP as PNG.
        let mut n = 42u32;
        let image = image::RgbImage::from_fn(896, 896, |_, _| {
            n ^= n << 13;
            n ^= n >> 17;
            n ^= n << 5;
            let [r, g, b, _] = n.to_le_bytes();
            image::Rgb([r, g, b])
        });
        image.write_to(&mut png, ImageFormat::Png).unwrap();
        let bytes = png.into_inner();
        assert!(bytes.len() > INLINE);
        let result = save(dir.path(), id, Kind::Image, &bytes).unwrap();
        assert_eq!(fs::read(path(dir.path(), id, Kind::Image)).unwrap(), bytes);
        assert_eq!(result[1]["mimeType"], "image/jpeg");
        let data = STANDARD
            .decode(result[1]["data"].as_str().unwrap())
            .unwrap();
        assert!(data.len() <= INLINE);
        let decoded = image::load_from_memory(&data).unwrap();
        assert_eq!(decoded.width(), 896);
    }

    #[test]
    fn media_long_music_is_out_of_band_and_incomplete_headers_are_rejected() {
        let mut flac = vec![0; INLINE + 1];
        flac[..8].copy_from_slice(b"fLaC\x80\0\0\x22");
        flac[18..26]
            .copy_from_slice(&((48000u64 << 44) | (1 << 41) | (23 << 36) | 96000).to_be_bytes());
        assert!(flac_seconds(&flac).is_err());
        flac[42..44].copy_from_slice(&[0xff, 0xf8]);
        assert!(flac_seconds(&flac[..44]).is_err());
        assert_eq!(flac_seconds(&flac).unwrap(), 2.0);
        let result = blocks(Path::new("song.flac"), Kind::Music, &flac).unwrap();
        assert_eq!(result.len(), 1);
        assert!(result[0]["text"].as_str().unwrap().contains("song.flac"));
    }
}
