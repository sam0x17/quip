//! Inline images in tool results, drawn with the kitty graphics protocol or iTerm2's.
//!
//! The terminal shows a tool result's images when it has an image protocol and
//! `[ui.terminal] show_images` is on, whatever the expansion state, as the
//! reference agent does. The client reads each image's blob from the daemon and
//! makes it ready for the protocol: a PNG for kitty, which takes PNG only, and
//! the stored bytes for iTerm2. It keeps the images in a bounded cache
//! ([`cache`]). The transcript reserves the cells an image covers ([`fit_in`]),
//! and the terminal draws the image over them ([`kitty`], [`iterm2`]).

pub(crate) mod cache;
pub(crate) mod fit;
pub(crate) mod iterm2;
pub(crate) mod kitty;

use crate::terminal_caps::ImageProtocol;
use base64::Engine;
use quip_types::image::{ImageDimensions, read_image_dimensions};
use std::{io::Cursor, sync::Arc};

/// The most pixels an image may have to be drawn, so decoding one stays bounded.
pub(crate) const MAX_PIXELS: u64 = 40_000_000;

/// The pixel size of one terminal cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CellSize {
    pub(crate) width: u16,
    pub(crate) height: u16,
}

impl Default for CellSize {
    /// The reference agent's size until the terminal reports one.
    fn default() -> Self {
        Self {
            width: 9,
            height: 18,
        }
    }
}

impl CellSize {
    /// The cell size a terminal of `columns` x `rows` cells and `width` x `height` pixels has,
    /// or the default when it reports no pixels, as a multiplexer may.
    pub(crate) fn of_window(columns: u16, rows: u16, width: u16, height: u16) -> Self {
        if columns == 0 || rows == 0 || width < columns || height < rows {
            return Self::default();
        }
        Self {
            width: width / columns,
            height: height / rows,
        }
    }

    /// This terminal's cell size, from the window size the terminal reports.
    pub(crate) fn current() -> Self {
        crossterm::terminal::window_size()
            .map(|size| Self::of_window(size.columns, size.rows, size.width, size.height))
            .unwrap_or_default()
    }
}

/// The cells an image covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Fit {
    pub(crate) columns: u16,
    pub(crate) rows: u16,
}

/// The cells an image of `dimensions` covers when it may be `max_columns` wide and, with a
/// limit, `max_rows` tall, scaled to fit both (the reference agent's
/// `calculateImageCellSize`). `kitty` picks whichever of the two nearest cell counts distorts
/// the image less, since kitty stretches an image over the cells it is given.
pub(crate) fn fit(
    dimensions: ImageDimensions,
    max_columns: u16,
    max_rows: Option<u16>,
    cell: CellSize,
    kitty: bool,
) -> Fit {
    let max_width = f64::from(max_columns.max(1));
    let max_height = max_rows.map(|rows| f64::from(rows.max(1)));
    let (cell_width, cell_height) = (f64::from(cell.width), f64::from(cell.height));
    let image_width = f64::from(dimensions.width.max(1));
    let image_height = f64::from(dimensions.height.max(1));
    let width_scale = max_width * cell_width / image_width;
    let height_scale = max_height.map_or(width_scale, |rows| rows * cell_height / image_height);
    let scale = width_scale.min(height_scale);
    let mut columns = (image_width * scale / cell_width)
        .ceil()
        .clamp(1.0, max_width);
    let mut rows = (image_height * scale / cell_height).ceil().max(1.0);
    if let Some(max_height) = max_height {
        rows = rows.min(max_height);
    }
    if kitty {
        if width_scale <= height_scale {
            let ideal = columns * cell_width * image_height / (image_width * cell_height);
            rows = less_distorted(rows, ideal);
        } else {
            let ideal = rows * cell_height * image_width / (image_height * cell_width);
            columns = less_distorted(columns, ideal);
        }
    }
    Fit {
        columns: columns as u16,
        rows: rows.min(f64::from(u16::MAX)) as u16,
    }
}

/// `upper`, or one cell fewer when that is nearer `ideal` in ratio.
fn less_distorted(upper: f64, ideal: f64) -> f64 {
    if upper <= 1.0 {
        return upper;
    }
    let lower = upper - 1.0;
    let distortion = |count: f64| (count / ideal).max(ideal / count);
    if distortion(lower) < distortion(upper) {
        lower
    } else {
        upper
    }
}

/// The cells a tool result's image covers in a transcript `width` columns wide, at most
/// `width_cells` of them (`[ui.terminal] image_width_cells`) and two fewer than the width, and
/// at most as tall as it is wide in pixels, as the reference agent's image component sizes it
/// for `protocol`: only kitty's cell counts are chosen to distort the image less. An iTerm2
/// image is also at most [`iterm2::MAX_ROWS`] tall, as iTerm2 draws none taller.
pub(crate) fn fit_in(
    width: u16,
    width_cells: u16,
    dimensions: ImageDimensions,
    cell: CellSize,
    protocol: ImageProtocol,
) -> Fit {
    let columns = width.saturating_sub(2).min(width_cells).max(1);
    let rows = (u32::from(columns) * u32::from(cell.width)).div_ceil(u32::from(cell.height.max(1)));
    let mut rows = u16::try_from(rows).unwrap_or(u16::MAX).max(1);
    if protocol == ImageProtocol::Iterm2 {
        rows = rows.min(iterm2::MAX_ROWS);
    }
    fit(
        dimensions,
        columns,
        Some(rows),
        cell,
        protocol == ImageProtocol::Kitty,
    )
}

/// A tool-result image ready for the terminal, in base64 as the protocol sends it: a PNG for
/// kitty, the stored image for iTerm2.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Prepared {
    pub(crate) base64: Arc<str>,
    /// The image's dimensions: for kitty the PNG's, after any EXIF rotation, and for iTerm2
    /// those its header names.
    pub(crate) dimensions: ImageDimensions,
}

impl Prepared {
    /// What the terminal holds once it has decoded the image: four bytes a pixel.
    pub(crate) fn decoded_bytes(&self) -> u64 {
        u64::from(self.dimensions.width) * u64::from(self.dimensions.height) * 4
    }
}

/// Make a stored image of `media_type` ready for a terminal that speaks `protocol`. iTerm2
/// reads PNG, JPEG, GIF and WebP itself, so it gets the stored bytes, as the reference agent
/// sends them. For kitty a PNG is sent as it is; a JPEG, GIF (its first frame) or WebP is
/// decoded, turned upright as its EXIF orientation says, and encoded as a PNG. An image of
/// another type, one whose bytes are not of its type, one larger than [`MAX_PIXELS`] and one
/// that does not decode are refused with the reason.
pub(crate) fn prepare(
    media_type: &str,
    bytes: &[u8],
    protocol: ImageProtocol,
) -> Result<Prepared, String> {
    use image::ImageDecoder;
    let format = match media_type {
        "image/png" => image::ImageFormat::Png,
        "image/jpeg" => image::ImageFormat::Jpeg,
        "image/gif" => image::ImageFormat::Gif,
        "image/webp" => image::ImageFormat::WebP,
        other => return Err(format!("{other} images are not drawn")),
    };
    if quip_types::image_media_type(bytes) != Some(media_type) {
        return Err(format!("the stored bytes are not {media_type}"));
    }
    let dimensions = read_image_dimensions(Cursor::new(bytes))
        .ok_or_else(|| format!("the {media_type} header names no size"))?;
    check_pixels(dimensions)?;

    // Even the formats sent unchanged must have a decodable first frame before
    // the terminal can replace the fallback text. The worker runs this off the
    // UI thread, one image at a time. Allow up to four 16-bit channels per pixel.
    const MAX_DECODED_BYTES: u64 = MAX_PIXELS * 8;
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(dimensions.width);
    limits.max_image_height = Some(dimensions.height);
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(|error| error.to_string())?;
    if decoder.dimensions() != (dimensions.width, dimensions.height) {
        return Err("the image dimensions disagree with its header".into());
    }
    if decoder.total_bytes() > MAX_DECODED_BYTES {
        return Err("the image exceeds the decoding budget".into());
    }
    if protocol == ImageProtocol::Iterm2 || format == image::ImageFormat::Png {
        drop(image::DynamicImage::from_decoder(decoder).map_err(|error| error.to_string())?);
        return Ok(Prepared {
            base64: base64::engine::general_purpose::STANDARD
                .encode(bytes)
                .into(),
            dimensions,
        });
    }
    let png = transcode(decoder)?;
    let dimensions = read_image_dimensions(Cursor::new(&png))
        .ok_or_else(|| "the encoded PNG names no size".to_owned())?;
    Ok(Prepared {
        base64: base64::engine::general_purpose::STANDARD
            .encode(&png)
            .into(),
        dimensions,
    })
}

fn check_pixels(dimensions: ImageDimensions) -> Result<(), String> {
    let pixels = u64::from(dimensions.width) * u64::from(dimensions.height);
    if pixels > MAX_PIXELS {
        return Err(format!(
            "{}x{} is more than {} megapixels",
            dimensions.width,
            dimensions.height,
            MAX_PIXELS / 1_000_000
        ));
    }
    Ok(())
}

fn transcode(mut decoder: impl image::ImageDecoder) -> Result<Vec<u8>, String> {
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut decoded =
        image::DynamicImage::from_decoder(decoder).map_err(|error| error.to_string())?;
    decoded.apply_orientation(orientation);
    let mut png = Vec::new();
    decoded
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|error| error.to_string())?;
    Ok(png)
}

#[cfg(test)]
mod tests;
