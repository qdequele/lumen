//! The CPU work of rescaling one image: decode, resize, encode. Runs on the
//! blocking pool (see [`super::Rescaler`]).

use std::io::Cursor;

use base64::Engine;
use fast_image_resize::images::Image;
use fast_image_resize::{MulDiv, PixelType, ResizeOptions, Resizer};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{PngDecoder, PngEncoder};
use image::codecs::webp::WebPDecoder;
use image::metadata::Orientation;
use image::{ColorType, DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, Limits};
use tokio_util::sync::CancellationToken;
use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::JpegScale;

use super::probe::{base64_payload, Format, ImageInfo, PNG_METADATA};
use super::{Outcome, Rescaled};

/// JPEG quality of a rescaled image. High, because models read text in
/// photos and the size is already cut by the resize.
const JPEG_QUALITY: u8 = 90;

/// Most scans of a JPEG. Each one is a full pass over the image, so a small
/// file could otherwise ask for minutes of work; encoders write about ten.
const MAX_JPEG_SCANS: usize = 32;

/// The size an image of `width` x `height` gets with its longest side at
/// most `max_side`: unchanged when it already fits, never larger.
#[must_use]
pub fn fit(width: u32, height: u32, max_side: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= max_side {
        return (width, height);
    }
    let scale = |side: u32| {
        let (side, max, longest) = (u64::from(side), u64::from(max_side), u64::from(longest));
        let scaled = (side * max + longest / 2) / longest;
        // At most `max_side`, so it always fits.
        u32::try_from(scaled).unwrap_or(max_side).max(1)
    };
    (scale(width), scale(height))
}

/// The smallest reduced size the JPEG decoder can produce directly that is
/// still at least the target, or `None` to decode at full size.
fn jpeg_scale(info: &ImageInfo, max_side: u32) -> Option<JpegScale> {
    [JpegScale::Eighth, JpegScale::Quarter, JpegScale::Half]
        .into_iter()
        .find(|scale| info.longest_side() as usize / scale.denominator() >= max_side as usize)
}

/// Most bytes the JPEG decoder holds, its output included, when it decodes
/// `info` at `1 / ratio` of its size.
fn jpeg_decoding(info: &ImageInfo, ratio: u64) -> u64 {
    // It works on whole blocks, of at most 32 pixels a side.
    let (w, h) = (u64::from(info.width) + 32, u64::from(info.height) + 32);
    let frame = if ratio > 1 && !info.whole_frame {
        // Two bytes per sample in the planes, one in the pixels.
        w.div_ceil(ratio) * h.div_ceil(ratio) * info.channels * 3
    } else {
        w * h * info.bytes_per_pixel
    };
    // One row of blocks at full width, whatever the ratio: 32 lines of two
    // bytes per sample as decoded, as many upsampled, and a scratch buffer.
    frame + w * 32 * info.channels * 5
}

/// Most bytes decoding `info` down to `max_side` holds at one time, the
/// `encoded` bytes of the file included.
pub(super) fn memory_needed(info: &ImageInfo, encoded: u64, max_side: u32) -> u64 {
    let area = |w: u32, h: u32| u64::from(w) * u64::from(h);
    // The size decoded to.
    let ratio = match info.format {
        Format::Jpeg => jpeg_scale(info, max_side)
            .and_then(|scale| u32::try_from(scale.denominator()).ok())
            .unwrap_or(1),
        _ => 1,
    };
    let (w, h) = (info.width.div_ceil(ratio), info.height.div_ceil(ratio));
    let decoding = match info.format {
        Format::Jpeg => jpeg_decoding(info, u64::from(ratio)),
        _ => info.pixels().saturating_mul(info.bytes_per_pixel),
    };
    // Resizing goes one side at a time: the pixels, and those half done.
    let (to_w, to_h) = fit(info.width, info.height, max_side);
    let resizing = area(w, h)
        .saturating_add(area(to_w, h).max(area(w, to_h)))
        .saturating_mul(info.channels);
    // The target, its rotated copy, and the encoder's output.
    let target = area(to_w, to_h) * 4 * 3;
    decoding
        .max(resizing)
        .saturating_add(target)
        .saturating_add(encoded.saturating_mul(2))
        // JPEG metadata comes before the scan, and is joined in a new buffer
        // that grows by copying itself.
        .saturating_add(info.scan_start as u64 * 3)
        .saturating_add(info.extra)
}

/// 8-bit pixels: 1 (grey), 2 (grey, alpha), 3 (RGB) or 4 (RGBA) channels.
struct Pixels {
    width: u32,
    height: u32,
    channels: u8,
    data: Vec<u8>,
    icc: Option<Vec<u8>>,
    orientation: Orientation,
}

/// Rescale the inline image `url`, whose header said `info`, to `max_side`.
pub(super) fn rescale(
    url: &str,
    info: &ImageInfo,
    max_side: u32,
    max_alloc: u64,
    cancel: &CancellationToken,
) -> Result<Rescaled, Outcome> {
    let engine = base64::engine::general_purpose::STANDARD;
    let payload = base64_payload(url).ok_or(Outcome::Failed)?;
    let bytes = engine.decode(payload).map_err(|_| Outcome::Failed)?;
    let bytes_in = bytes.len();
    let check = || {
        if cancel.is_cancelled() {
            Err(Outcome::Cancelled)
        } else {
            Ok(())
        }
    };
    check()?;
    let pixels = match info.format {
        Format::Jpeg => decode_jpeg(&bytes, info, max_side, cancel),
        Format::Png => PngDecoder::with_limits(Cursor::new(bytes.as_slice()), png_limits(info))
            .ok()
            .and_then(|d| decode_with(d, info, max_alloc)),
        Format::Webp => WebPDecoder::new(Cursor::new(bytes.as_slice()))
            .ok()
            .and_then(|d| decode_with(d, info, max_alloc)),
    };
    drop(bytes);
    check()?;
    let pixels = pixels.ok_or(Outcome::Failed)?;
    let target = fit(info.width, info.height, max_side);
    let resized = resize(pixels, target).ok_or(Outcome::Failed)?;
    check()?;
    let (media_type, out) = encode(resized, info.format).ok_or(Outcome::Failed)?;

    let mut rescaled = String::with_capacity(32 + out.len().div_ceil(3) * 4);
    rescaled.push_str("data:");
    rescaled.push_str(media_type);
    rescaled.push_str(";base64,");
    engine.encode_string(&out, &mut rescaled);
    Ok(Rescaled {
        url: rescaled,
        bytes_in: bytes_in as u64,
        bytes_out: out.len() as u64,
    })
}

fn decode_jpeg(
    bytes: &[u8],
    info: &ImageInfo,
    max_side: u32,
    cancel: &CancellationToken,
) -> Option<Pixels> {
    // Strict: a truncated file would otherwise decode to a half-grey image,
    // which must not replace the original.
    let options = DecoderOptions::default()
        .set_strict_mode(true)
        .set_max_width(info.width as usize)
        .set_max_height(info.height as usize)
        .jpeg_set_max_scans(MAX_JPEG_SCANS);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    let cancel = cancel.clone();
    decoder.set_cancel(move || cancel.is_cancelled());
    decoder.decode_headers().ok()?;
    if decoder.dimensions() != Some((info.width as usize, info.height as usize)) {
        return None;
    }
    let scan_start = decoder.inner_reader().position().ok()?;
    if usize::try_from(scan_start).ok()? != info.scan_start {
        return None;
    }
    // Now, before the pixels are there too.
    let icc = decoder.icc_profile();
    let (channels, colorspace) = match decoder.input_colorspace()? {
        ColorSpace::Luma => (1, ColorSpace::Luma),
        // YCbCr and the CMYK family are converted.
        _ => (3, ColorSpace::RGB),
    };
    decoder.set_options(options.jpeg_set_out_colorspace(colorspace));
    let (data, (width, height)) = if let Some(scale) = jpeg_scale(info, max_side) {
        let size = decoder.scaled_dimensions(scale)?;
        let mut data = vec![0; decoder.scaled_output_buffer_size(scale)?];
        decoder.decode_scaled_into(scale, &mut data).ok()?;
        (data, size)
    } else {
        (
            decoder.decode().ok()?,
            (info.width as usize, info.height as usize),
        )
    };
    Some(Pixels {
        width: u32::try_from(width).ok()?,
        height: u32::try_from(height).ok()?,
        channels,
        data,
        icc,
        orientation: decoder
            .exif()
            .and_then(|exif| Orientation::from_exif_chunk(exif))
            .unwrap_or(Orientation::NoTransforms),
    })
}

/// Bounds what the PNG decoder allocates by itself: metadata and rows, not
/// the pixels.
fn png_limits(info: &ImageInfo) -> Limits {
    let mut limits = Limits::default();
    // The extra memory also counts our copy of the metadata.
    limits.max_alloc = Some(info.extra - PNG_METADATA);
    limits
}

fn decode_with<D: ImageDecoder>(
    mut decoder: D,
    info: &ImageInfo,
    max_alloc: u64,
) -> Option<Pixels> {
    if decoder.dimensions() != (info.width, info.height) {
        return None;
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(info.width);
    limits.max_image_height = Some(info.height);
    limits.max_alloc = Some(max_alloc);
    decoder.set_limits(limits).ok()?;
    let icc = decoder.icc_profile().ok().flatten();
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let image = DynamicImage::from_decoder(decoder).ok()?;
    let (channels, data) = match image.color() {
        ColorType::L8 | ColorType::L16 => (1, image.into_luma8().into_raw()),
        ColorType::La8 | ColorType::La16 => (2, image.into_luma_alpha8().into_raw()),
        ColorType::Rgb8 | ColorType::Rgb16 => (3, image.into_rgb8().into_raw()),
        _ => (4, image.into_rgba8().into_raw()),
    };
    Some(Pixels {
        width: info.width,
        height: info.height,
        channels,
        data,
        icc,
        orientation,
    })
}

fn resize(source: Pixels, (width, height): (u32, u32)) -> Option<Pixels> {
    let pixel_type = match source.channels {
        1 => PixelType::U8,
        2 => PixelType::U8x2,
        3 => PixelType::U8x3,
        _ => PixelType::U8x4,
    };
    let mut from = Image::from_vec_u8(source.width, source.height, source.data, pixel_type).ok()?;
    let mut to = Image::new(width, height, pixel_type);
    // Alpha is premultiplied around the resize, here and in place: the
    // resizer would copy the whole image to do it.
    let has_alpha = source.channels.is_multiple_of(2);
    let alpha = MulDiv::new();
    if has_alpha {
        alpha.multiply_alpha_inplace(&mut from).ok()?;
    }
    // Lanczos is the default.
    Resizer::new()
        .resize(&from, &mut to, &ResizeOptions::new().use_alpha(false))
        .ok()?;
    drop(from);
    if has_alpha {
        alpha.divide_alpha_inplace(&mut to).ok()?;
    }
    Some(Pixels {
        width,
        height,
        data: to.into_vec(),
        ..Pixels {
            data: Vec::new(),
            ..source
        }
    })
}

/// Rotate `pixels` as their EXIF orientation says.
fn oriented(pixels: Pixels) -> Option<Pixels> {
    if pixels.orientation == Orientation::NoTransforms {
        return Some(pixels);
    }
    let (w, h, data) = (pixels.width, pixels.height, pixels.data);
    let mut image = match pixels.channels {
        1 => image::GrayImage::from_raw(w, h, data).map(DynamicImage::from),
        2 => image::GrayAlphaImage::from_raw(w, h, data).map(DynamicImage::from),
        3 => image::RgbImage::from_raw(w, h, data).map(DynamicImage::from),
        _ => image::RgbaImage::from_raw(w, h, data).map(DynamicImage::from),
    }?;
    image.apply_orientation(pixels.orientation);
    Some(Pixels {
        width: image.width(),
        height: image.height(),
        channels: pixels.channels,
        data: image.into_bytes(),
        icc: pixels.icc,
        orientation: Orientation::NoTransforms,
    })
}

/// Encode `pixels`: JPEG stays JPEG, PNG stays PNG, WebP becomes JPEG or,
/// with an alpha channel, PNG.
fn encode(pixels: Pixels, from: Format) -> Option<(&'static str, Vec<u8>)> {
    let pixels = oriented(pixels)?;
    let (color, profile_space) = match pixels.channels {
        1 => (ExtendedColorType::L8, b"GRAY"),
        2 => (ExtendedColorType::La8, b"GRAY"),
        3 => (ExtendedColorType::Rgb8, b"RGB "),
        _ => (ExtendedColorType::Rgba8, b"RGB "),
    };
    // A profile made for other samples (CMYK) no longer describes these.
    let icc = pixels
        .icc
        .filter(|icc| icc.get(16..20) == Some(profile_space.as_slice()));
    let as_jpeg = from == Format::Jpeg || (from == Format::Webp && pixels.channels % 2 == 1);
    let mut out = Vec::new();
    let media_type = if as_jpeg {
        let mut encoder = JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY);
        if let Some(icc) = icc {
            encoder.set_icc_profile(icc).ok()?;
        }
        encoder
            .write_image(&pixels.data, pixels.width, pixels.height, color)
            .ok()?;
        "image/jpeg"
    } else {
        let mut encoder = PngEncoder::new(&mut out);
        if let Some(icc) = icc {
            encoder.set_icc_profile(icc).ok()?;
        }
        encoder
            .write_image(&pixels.data, pixels.width, pixels.height, color)
            .ok()?;
        "image/png"
    };
    Some((media_type, out))
}
