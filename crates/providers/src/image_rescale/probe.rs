//! Reads the format and size of an inline image from its header, without
//! decoding the image and without decoding its base64 beyond the few bytes
//! looked at.

use base64::Engine;

/// Most JPEG segments skipped before giving up on finding the frame header.
const MAX_JPEG_SEGMENTS: usize = 512;
/// Most PNG chunks skipped before giving up on finding the image data.
const MAX_PNG_CHUNKS: usize = 512;
/// Most fill bytes accepted before JPEG markers.
const MAX_JPEG_FILL: usize = 16;
/// Most WebP chunks looked at before giving up.
const MAX_WEBP_CHUNKS: usize = 64;
/// Most bytes the PNG decoder may use for metadata (a colour profile is
/// compressed in the file). A larger profile is dropped.
pub(super) const PNG_METADATA: u64 = 4 * 1024 * 1024;
/// Most bytes of decoding tables a lossless WebP can ask for per byte of
/// file: a table of 2 KB takes at least 10 bytes to describe.
const VP8L_TABLES: u64 = 256;
/// Longest accepted `data:<media type>;base64` prefix.
const MAX_META_LEN: usize = 256;

/// The formats that can be rescaled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// JPEG.
    Jpeg,
    /// PNG, not animated.
    Png,
    /// WebP, not animated.
    Webp,
}

/// What the header of an image says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageInfo {
    /// The format, from the bytes and not from the declared media type.
    pub format: Format,
    /// Width in pixels, as stored (before any EXIF rotation).
    pub width: u32,
    /// Height in pixels, as stored.
    pub height: u32,
    /// Channels of the decoded pixels, one byte each.
    pub(super) channels: u64,
    /// Most bytes per pixel the decoder holds while decoding at full size.
    pub(super) bytes_per_pixel: u64,
    /// Whether decoding keeps every coefficient of the image in memory, so
    /// that a reduced decode does not reduce it (JPEG in several scans).
    pub(super) whole_frame: bool,
    /// Most bytes the decoder needs whatever the pixels: tables, metadata.
    pub(super) extra: u64,
    /// Where the data of the first scan of a JPEG starts, 0 for the other
    /// formats. The decoder must agree, or it read other headers than these.
    pub(super) scan_start: usize,
}

impl ImageInfo {
    /// Pixels in the image.
    #[must_use]
    pub fn pixels(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    /// The longest side.
    #[must_use]
    pub fn longest_side(&self) -> u32 {
        self.width.max(self.height)
    }
}

/// The base64 payload of a `data:<media type>[;...];base64,<payload>` URI.
pub(super) fn base64_payload(url: &str) -> Option<&str> {
    if !url.get(..5)?.eq_ignore_ascii_case("data:") {
        return None;
    }
    let comma = url
        .as_bytes()
        .iter()
        .take(MAX_META_LEN)
        .position(|b| *b == b',')?;
    let is_base64 = url[..comma]
        .rsplit(';')
        .next()
        .is_some_and(|p| p.trim().eq_ignore_ascii_case("base64"));
    is_base64.then(|| &url[comma + 1..])
}

/// Read the header of the inline image `url`. `None` when it is not a
/// base64 `data:` URI, not a format that can be rescaled, animated, or
/// malformed.
#[must_use]
pub fn probe(url: &str) -> Option<ImageInfo> {
    let source = Source(base64_payload(url)?.as_bytes());
    let head: [u8; 12] = source.read(0)?;
    let info = if head.starts_with(b"\xff\xd8\xff") {
        probe_jpeg(&source)
    } else if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        probe_png(&source)
    } else if head.starts_with(b"RIFF") && &head[8..] == b"WEBP" {
        probe_webp(&source)
    } else {
        None
    }?;
    (info.width > 0 && info.height > 0).then_some(info)
}

/// Random access to the bytes behind a base64 payload.
struct Source<'a>(&'a [u8]);

impl Source<'_> {
    /// Decoded length, at most two bytes more than the real one.
    fn len(&self) -> usize {
        self.0.len() / 4 * 3
    }

    /// The `N` (at most 32) decoded bytes at `offset`.
    fn read<const N: usize>(&self, offset: usize) -> Option<[u8; N]> {
        let start = offset / 3 * 4;
        let skip = offset % 3;
        let end = start
            .checked_add((skip + N).div_ceil(3) * 4)?
            .min(self.0.len());
        let mut buf = [0u8; 36];
        let n = base64::engine::general_purpose::STANDARD
            .decode_slice(self.0.get(start..end)?, &mut buf)
            .ok()?;
        buf[..n].get(skip..skip + N)?.try_into().ok()
    }
}

fn be16(b: &[u8]) -> u32 {
    b.iter().take(2).fold(0, |n, b| n << 8 | u32::from(*b))
}

fn be32(b: &[u8]) -> u32 {
    b.iter().take(4).fold(0, |n, b| n << 8 | u32::from(*b))
}

fn le(b: &[u8]) -> u32 {
    b.iter().rev().fold(0, |n, b| n << 8 | u32::from(*b))
}

fn probe_jpeg(source: &Source<'_>) -> Option<ImageInfo> {
    let mut at = 2usize;
    let mut fill = 0;
    let mut frame: Option<ImageInfo> = None;
    for _ in 0..MAX_JPEG_SEGMENTS {
        let [ff, marker, len @ ..]: [u8; 4] = source.read(at)?;
        if ff != 0xff {
            return None;
        }
        match marker {
            // Fill byte.
            0xff => {
                fill += 1;
                if fill > MAX_JPEG_FILL {
                    return None;
                }
                at += 1;
                continue;
            }
            // Baseline, extended and progressive frames with Huffman coding.
            0xc0..=0xc2 if frame.is_none() => {
                let [_precision, h0, h1, w0, w1, components]: [u8; 6] = source.read(at + 4)?;
                let components = u64::from(components);
                let progressive = marker == 0xc2;
                frame = Some(ImageInfo {
                    format: Format::Jpeg,
                    width: be16(&[w0, w1]),
                    height: be16(&[h0, h1]),
                    channels: components,
                    // One byte per sample in the planes and one in the
                    // pixels; a progressive frame also keeps two bytes of
                    // coefficient per sample.
                    bytes_per_pixel: components * if progressive { 4 } else { 2 },
                    whole_frame: progressive,
                    extra: 0,
                    scan_start: 0,
                });
            }
            // Start of scan, with its number of components.
            0xda => {
                let mut frame = frame?;
                let [in_scan]: [u8; 1] = source.read(at + 4)?;
                if !frame.whole_frame && u64::from(in_scan) < frame.channels {
                    // The components come one after the other: all are kept
                    // as coefficients of four bytes until the last scan.
                    frame.whole_frame = true;
                    frame.bytes_per_pixel = frame.channels * 6;
                }
                frame.scan_start = at + 2 + usize::try_from(be16(&len)).ok()?;
                return Some(frame);
            }
            // A second frame, the frame types no provider takes (lossless,
            // hierarchical, arithmetic), and the markers without a length,
            // which have no place before a scan.
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf | 0xd0..=0xd9 | 0x00 | 0x01 => {
                return None
            }
            _ => {}
        }
        let len = usize::try_from(be16(&len)).ok()?;
        if len < 2 {
            return None;
        }
        at = at.checked_add(2 + len)?;
    }
    None
}

fn probe_png(source: &Source<'_>) -> Option<ImageInfo> {
    // Signature (8), then IHDR: length, name, width, height, depth, colour.
    let head: [u8; 18] = source.read(8)?;
    if &head[4..8] != b"IHDR" {
        return None;
    }
    let (depth, colour) = (head[16], head[17]);
    // Samples per pixel once a palette is expanded and `tRNS` applied.
    let samples = match colour {
        0 | 4 => 2,
        2 | 3 | 6 => 4,
        _ => return None,
    };
    // An `acTL` chunk before the image data marks an animated PNG.
    let mut at = 8usize;
    for _ in 0..MAX_PNG_CHUNKS {
        let chunk: [u8; 8] = source.read(at)?;
        match &chunk[4..] {
            b"acTL" => return None,
            b"IDAT" => {
                let width = be32(&head[8..12]);
                let row = u64::from(width) * samples * if depth == 16 { 2 } else { 1 };
                return Some(ImageInfo {
                    format: Format::Png,
                    width,
                    height: be32(&head[12..16]),
                    channels: samples,
                    // 16-bit samples are decoded, then copied to 8 bits.
                    bytes_per_pixel: samples * if depth == 16 { 3 } else { 1 },
                    whole_frame: true,
                    // The metadata and our copy of it, and a few rows.
                    extra: 2 * PNG_METADATA + 4 * row,
                    scan_start: 0,
                });
            }
            _ => {
                at = at
                    .checked_add(usize::try_from(be32(&chunk)).ok()?)?
                    .checked_add(12)?;
            }
        }
    }
    None
}

/// The size in the header of a lossy (`VP8 `) or lossless (`VP8L`) WebP
/// bitstream.
fn webp_frame(name: &[u8], data: &[u8]) -> Option<(u32, u32)> {
    match name {
        b"VP8 " if data[3..6] == [0x9d, 0x01, 0x2a] => {
            Some((le(&data[6..8]) & 0x3fff, le(&data[8..10]) & 0x3fff))
        }
        b"VP8L" if data[0] == 0x2f => {
            let bits = le(&data[1..5]);
            Some(((bits & 0x3fff) + 1, (bits >> 14 & 0x3fff) + 1))
        }
        _ => None,
    }
}

/// Walks the chunks, because the decoder trusts them: each must lie within
/// the file, and the one image must have the size of the canvas.
fn probe_webp(source: &Source<'_>) -> Option<ImageInfo> {
    // After `RIFF` size `WEBP`: name, size, payload, padded to even.
    let mut at = 12usize;
    let mut canvas = None;
    let mut frame = None;
    let mut extra = 0u64;
    let mut bytes_per_pixel = 8;
    let mut chunks = 0;
    loop {
        // The decoder has no such limit: what is not looked at is refused.
        chunks += 1;
        if chunks > MAX_WEBP_CHUNKS {
            return None;
        }
        let Some(header) = source.read::<8>(at) else {
            break;
        };
        let (name, size) = (&header[..4], le(&header[4..]));
        let start = at + 8;
        let end = start.checked_add(usize::try_from(size).ok()?)?;
        if end > source.len() {
            return None;
        }
        match name {
            b"VP8X" if at == 12 => {
                let data: [u8; 10] = source.read(start)?;
                // Bit 1 of the flags marks an animation.
                if data[0] & 0x02 != 0 {
                    return None;
                }
                canvas = Some((le(&data[4..7]) + 1, le(&data[7..10]) + 1));
            }
            b"VP8 " | b"VP8L" => {
                let data: [u8; 10] = source.read(start)?;
                if frame.is_some() {
                    return None;
                }
                frame = Some(webp_frame(name, &data)?);
                if name == b"VP8L" {
                    extra += u64::from(size) * VP8L_TABLES;
                }
                if canvas.is_none() {
                    // A simple file: nothing after the image is read.
                    canvas = frame;
                    break;
                }
            }
            b"ALPH" => {
                let [flags]: [u8; 1] = source.read(start)?;
                // The alpha plane is held next to the pixels; compressed, it
                // is a lossless image of its own.
                bytes_per_pixel = 12;
                if flags & 0x03 != 0 {
                    extra += u64::from(size) * VP8L_TABLES;
                }
            }
            b"ANIM" | b"ANMF" | b"VP8X" => return None,
            _ if canvas.is_none() => return None,
            _ => {}
        }
        at = end + end % 2;
    }
    let (width, height) = frame?;
    (canvas == frame).then_some(ImageInfo {
        format: Format::Webp,
        width,
        height,
        channels: 4,
        bytes_per_pixel,
        whole_frame: true,
        extra,
        scan_start: 0,
    })
}
