//! Image rescaling never holds more memory than it reserves (ADR 031,
//! section 7), for ordinary images and for files made to break it. Alone in
//! its binary: it counts every allocation of the process.

// Test pictures and small files: values wrap or are known to fit.
#![allow(clippy::cast_possible_truncation)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{DynamicImage, ImageEncoder, ImageFormat};
use lumen_providers::image_rescale::{
    probe, ImageLocation, Outcome, RescaleLimits, Rescaled, Rescaler,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

struct Counting;

static LIVE: AtomicU64 = AtomicU64::new(0);
static PEAK: AtomicU64 = AtomicU64::new(0);

// SAFETY: every call is passed on to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size() as u64, Relaxed) + layout.size() as u64;
        PEAK.fetch_max(live, Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as u64, Relaxed);
        System.dealloc(at, layout);
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

// The signature that `ReadImage<String>` asks for.
#[allow(clippy::ptr_arg, clippy::unnecessary_wraps)]
fn itself(url: &String, _: ImageLocation) -> Option<&str> {
    Some(url)
}

/// Rescale `bytes` and check its peak. Small fixed costs (tasks, tables) are
/// covered by the least an image reserves, here a margin.
async fn check(name: &str, bytes: &[u8], max_side: u32) -> Result<Rescaled, Outcome> {
    let url = Arc::new(format!("data:;base64,{}", STANDARD.encode(bytes)));
    let info = probe(&url).unwrap_or_else(|| panic!("{name}: not probed"));
    let rescaler = Rescaler::new(RescaleLimits {
        max_pixels: u64::MAX,
        max_memory_bytes: 1 << 40,
        ..RescaleLimits::default()
    });
    let reserved = Rescaler::memory_needed(&url, &info, max_side);
    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    let result = rescaler
        .rescale(
            &url,
            ((0, 0), itself),
            &info,
            max_side,
            Instant::now() + Duration::from_secs(120),
            &CancellationToken::new(),
        )
        .await;
    let peak = PEAK.load(Relaxed) - before;
    println!("{name}: peak {peak}, reserved {reserved}");
    assert!(
        peak <= reserved + 512 * 1024,
        "{name}: peak {peak} over the reserved {reserved}"
    );
    result
}

fn encoded(image: &DynamicImage, format: ImageFormat) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, format).unwrap();
    out.into_inner()
}

/// Detailed enough that files are not tiny.
fn picture(width: u32, height: u32) -> DynamicImage {
    image::RgbaImage::from_fn(width, height, |x, y| {
        let noise = x.wrapping_mul(7919).wrapping_add(y.wrapping_mul(104_729)) % 61;
        image::Rgba([
            (x / 8 + noise) as u8,
            (y / 8) as u8,
            (noise * 4) as u8,
            200 + (noise % 56) as u8,
        ])
    })
    .into()
}

/// The header of a JPEG in `scans` of one component each, then nothing.
fn sequential_jpeg(width: u16, height: u16) -> Vec<u8> {
    let real = {
        let mut out = Vec::new();
        let small = picture(64, 64).into_rgb8();
        JpegEncoder::new(&mut out).encode_image(&small).unwrap();
        out
    };
    // Its tables, with another size and a first scan of one component.
    let frame = real.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
    let scan = real.windows(2).position(|w| w == [0xff, 0xda]).unwrap();
    let mut out = real[..scan].to_vec();
    out[frame + 5..frame + 7].copy_from_slice(&height.to_be_bytes());
    out[frame + 7..frame + 9].copy_from_slice(&width.to_be_bytes());
    out.extend([0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0]);
    out.extend([0x55; 400]);
    out
}

/// A JPEG whose header says `width` x `height`, with the data of a small one.
/// `sampling` is that of the first component, the others having 1x1.
fn truncated_jpeg(width: u16, height: u16, sampling: u8) -> Vec<u8> {
    let mut out = Vec::new();
    let small = picture(64, 64).into_rgb8();
    JpegEncoder::new(&mut out).encode_image(&small).unwrap();
    let frame = out.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
    out[frame + 5..frame + 7].copy_from_slice(&height.to_be_bytes());
    out[frame + 7..frame + 9].copy_from_slice(&width.to_be_bytes());
    out[frame + 11] = sampling;
    out
}

/// Bits written from the lowest, as in a WebP lossless stream.
#[derive(Default)]
struct Bits(Vec<u8>, u32);

impl Bits {
    fn put(&mut self, value: u32, count: u32) {
        for i in 0..count {
            if self.1.is_multiple_of(8) {
                self.0.push(0);
            }
            *self.0.last_mut().unwrap() |= ((value >> i & 1) as u8) << (self.1 % 8);
            self.1 += 1;
        }
    }

    /// A code with one symbol.
    fn single(&mut self, symbol: u32) {
        self.put(0b101, 3);
        self.put(symbol, 8);
    }

    /// The shortest description of a code with a 2 KB table: lengths 1 to 9,
    /// and 10 twice.
    fn large_table(&mut self) {
        self.put(0, 1);
        self.put(14 - 4, 4);
        // Lengths of the codes of the lengths 17, 18, 0, 1, 2, 3, 4, 5, 16,
        // 6, 7, 8, 9 and 10: six of 3 bits, four of 4.
        for length in [0, 0, 0, 4, 4, 4, 4, 3, 0, 3, 3, 3, 3, 3] {
            self.put(length, 3);
        }
        // Eleven lengths follow.
        self.put(1, 1);
        self.put(1, 3);
        self.put(11 - 2, 4);
        // Codes 000 to 101 for 5 to 10, 1100 to 1111 for 1 to 4, high bit
        // first.
        for (code, bits) in [
            (0b1100u32, 4u32),
            (0b1101, 4),
            (0b1110, 4),
            (0b1111, 4),
            (0b000, 3),
            (0b001, 3),
            (0b010, 3),
            (0b011, 3),
            (0b100, 3),
            (0b101, 3),
            (0b101, 3),
        ] {
            self.put(code.reverse_bits() >> (32 - bits), bits);
        }
    }
}

/// A lossless WebP that asks for `groups` (a multiple of 256) sets of tables.
fn webp_of_tables(groups: u32) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.put(0x2f, 8);
    bits.put(1999, 14);
    bits.put(1999, 14);
    bits.put(0, 4);
    // No transform, no colour cache; several sets, one per 512 pixels.
    bits.put(0b100, 3);
    bits.put(7, 3);
    // Which set each block uses: always the last.
    bits.put(0, 1);
    bits.single(255);
    bits.single(groups / 256 - 1);
    for _ in 0..3 {
        bits.single(0);
    }
    for _ in 0..groups * 5 {
        bits.large_table();
    }
    let mut data = bits.0;
    data.resize(data.len().next_multiple_of(2) + 64, 0);
    let mut out = b"RIFF".to_vec();
    out.extend((data.len() as u32 + 12).to_le_bytes());
    out.extend(b"WEBPVP8L");
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(data);
    out
}

#[tokio::test]
async fn the_peak_stays_within_what_is_reserved() {
    let rgba = picture(1000, 750);
    let rgb = DynamicImage::from(rgba.to_rgb8());
    for (name, image) in [
        ("rgb", rgb.clone()),
        ("rgba", rgba.clone()),
        ("grey", rgb.to_luma8().into()),
        ("grey alpha", rgba.to_luma_alpha8().into()),
        ("rgba 16", rgba.to_rgba16().into()),
    ] {
        let png = encoded(&image, ImageFormat::Png);
        // Just under the size, where the resize needs the most, and well
        // under.
        for max_side in [990, 350] {
            check(&format!("png {name} {max_side}"), &png, max_side)
                .await
                .unwrap();
        }
    }
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 95)
        .encode_image(&rgb.to_rgb8())
        .unwrap();
    for max_side in [990, 450, 220, 100] {
        check(&format!("jpeg {max_side}"), &jpeg, max_side)
            .await
            .unwrap();
    }
    for (name, image) in [("rgb", &rgb), ("rgba", &rgba)] {
        let webp = encoded(image, ImageFormat::WebP);
        check(&format!("webp {name}"), &webp, 990).await.unwrap();
    }

    // A colour profile of 64 MB in a file of a few hundred KB.
    let mut bomb = Vec::new();
    let mut encoder = PngEncoder::new(&mut bomb);
    encoder.set_icc_profile(vec![0; 64 << 20]).unwrap();
    encoder
        .write_image(&vec![0; 300 * 300], 300, 300, image::ExtendedColorType::L8)
        .unwrap();
    assert!(bomb.len() < 1 << 20);
    // Rescaled or not, it stays within.
    let _ = check("png profile bomb", &bomb, 100).await;

    // A small JPEG with 7 MB of colour profile, which is kept.
    let mut profile = vec![0; 7 << 20];
    profile[16..20].copy_from_slice(b"RGB ");
    let mut heavy = Vec::new();
    let mut encoder = JpegEncoder::new(&mut heavy);
    encoder.set_icc_profile(profile).unwrap();
    encoder.encode_image(&picture(128, 128).to_rgb8()).unwrap();
    assert!(heavy.len() > 7 << 20);
    check("jpeg profile", &heavy, 64).await.unwrap();

    // Every coefficient of a 12 megapixel frame, from a file of 1 KB.
    let jpeg = sequential_jpeg(4000, 3000);
    assert!(jpeg.len() < 2000);
    let result = check("jpeg, one scan per component", &jpeg, 500).await;
    assert_eq!(result, Err(Outcome::Failed));

    // The planes, pixels and working rows of a reduced decode, for a large
    // frame and for one that is all width.
    for (width, height) in [(8000, 6000), (60_001, 1)] {
        for sampling in [0x11, 0x21, 0x22, 0x44] {
            let name = format!("jpeg {width}x{height}, sampling {sampling:x}, truncated");
            let jpeg = truncated_jpeg(width, height, sampling);
            let result = check(&name, &jpeg, 64).await;
            assert_eq!(result, Err(Outcome::Failed));
        }
    }

    let tables = webp_of_tables(4096);
    let _ = check("webp tables", &tables, 500).await;
    assert!(
        PEAK.load(Relaxed) > 40 << 20,
        "the file no longer makes the decoder build its tables"
    );
}
