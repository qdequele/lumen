use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::codecs::webp::WebPEncoder;
use image::{DynamicImage, GenericImageView, ImageEncoder, Rgb, RgbImage, Rgba, RgbaImage};

use super::*;
use std::time::Duration;

const PROGRESSIVE: &[u8] = include_bytes!("fixtures/progressive.jpg");
const LOSSY_WEBP: &[u8] = include_bytes!("fixtures/lossy.webp");

fn uri(bytes: &[u8]) -> String {
    format!(
        "data:application/octet-stream;base64,{}",
        STANDARD.encode(bytes)
    )
}

/// Left half red, right half blue.
fn halves(w: u32, h: u32) -> RgbImage {
    RgbImage::from_fn(w, h, |x, _| {
        if x < w / 2 {
            Rgb([255, 0, 0])
        } else {
            Rgb([0, 0, 255])
        }
    })
}

fn jpeg(image: &RgbImage, exif_orientation: Option<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut out, 90);
    if let Some(o) = exif_orientation {
        // A little-endian TIFF header with one entry: tag 0x0112, a short.
        let mut exif = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
        exif.extend([o, 0, 0, 0, 0, 0, 0, 0]);
        encoder.set_exif_metadata(exif).unwrap();
    }
    encoder
        .write_image(
            image.as_raw(),
            image.width(),
            image.height(),
            image::ExtendedColorType::Rgb8,
        )
        .unwrap();
    out
}

fn png(image: &DynamicImage) -> Vec<u8> {
    let mut out = Vec::new();
    image.write_with_encoder(PngEncoder::new(&mut out)).unwrap();
    out
}

fn webp(image: &DynamicImage) -> Vec<u8> {
    let mut out = Vec::new();
    image
        .write_with_encoder(WebPEncoder::new_lossless(&mut out))
        .unwrap();
    out
}

fn open(url: &str) -> (String, DynamicImage) {
    let (meta, payload) = url.split_once(',').unwrap();
    let image = image::load_from_memory(&STANDARD.decode(payload).unwrap()).unwrap();
    (meta.to_owned(), image)
}

// The signature that `ReadImage<String>` asks for.
#[allow(clippy::ptr_arg, clippy::unnecessary_wraps)]
fn itself(url: &String, _: ImageLocation) -> Option<&str> {
    Some(url)
}

async fn run(url: String, max_side: u32) -> Result<Rescaled, Outcome> {
    run_with(&Rescaler::default(), url, max_side).await
}

async fn run_with(rescaler: &Rescaler, url: String, max_side: u32) -> Result<Rescaled, Outcome> {
    let Some(info) = probe(&url) else {
        return Err(Outcome::Unsupported);
    };
    rescaler
        .rescale(
            &Arc::new(url),
            ((0, 0), itself),
            &info,
            max_side,
            Instant::now() + Duration::from_secs(60),
            &CancellationToken::new(),
        )
        .await
}

#[test]
fn fit_keeps_the_ratio_and_never_enlarges() {
    assert_eq!(fit(4032, 3024, 1568), (1568, 1176));
    assert_eq!(fit(3024, 4032, 1568), (1176, 1568));
    assert_eq!(fit(1568, 10, 1568), (1568, 10));
    assert_eq!(fit(100, 50, 1568), (100, 50));
    // A side never falls to zero.
    assert_eq!(fit(20_000, 3, 64), (64, 1));
}

#[test]
fn probe_reads_every_supported_header() {
    let rgb = DynamicImage::from(halves(300, 200));
    for (bytes, format, size) in [
        (jpeg(&halves(300, 200), None), Format::Jpeg, (300, 200)),
        (PROGRESSIVE.to_vec(), Format::Jpeg, (320, 240)),
        (png(&rgb), Format::Png, (300, 200)),
        (webp(&rgb), Format::Webp, (300, 200)),
        (LOSSY_WEBP.to_vec(), Format::Webp, (320, 240)),
    ] {
        let info = probe(&uri(&bytes)).unwrap();
        assert_eq!((info.format, (info.width, info.height)), (format, size));
    }
}

#[test]
fn probe_refuses_what_cannot_be_rescaled() {
    let mut apng = png(&DynamicImage::from(halves(300, 200)));
    // An `acTL` chunk right after IHDR (8 + 25 bytes in).
    apng.splice(33..33, *b"\0\0\0\x08acTL\0\0\0\x01\0\0\0\0\0\0\0\0");
    let mut animated_webp = b"RIFF\x20\0\0\0WEBPVP8X\x0a\0\0\0\x02\0\0\0".to_vec();
    animated_webp.extend([99, 0, 0, 99, 0, 0, 0, 0, 0, 0]);
    for url in [
        "https://example.com/a.jpg".to_owned(),
        "data:image/png,plain".to_owned(),
        "data:image/png;base64,".to_owned(),
        "data:image/png;base64,!!!!".to_owned(),
        "d\u{e9}ta:image/png;base64,AAAA".to_owned(),
        String::new(),
        uri(b"GIF89a\x40\x01\x40\x01\0\0\0\0"),
        uri(b"%PDF-1.7 not an image at all"),
        uri(&apng),
        uri(&animated_webp),
    ] {
        assert_eq!(probe(&url), None, "{}", &url[..url.len().min(40)]);
    }
}

#[tokio::test]
async fn a_jpeg_is_rescaled_and_stays_a_jpeg() {
    // Each reduced decoding size, and full size.
    for max in [500, 250, 120, 70] {
        let out = run(uri(&jpeg(&halves(800, 600), None)), max).await.unwrap();
        let (meta, image) = open(&out.url);
        assert_eq!(meta, "data:image/jpeg;base64");
        assert_eq!(image.dimensions(), fit(800, 600, max));
        let (w, h) = image.dimensions();
        let left = image.get_pixel(w / 8, h / 2);
        let right = image.get_pixel(w - w / 8, h / 2);
        assert!(left[0] > 220 && left[2] < 40, "{left:?}");
        assert!(right[2] > 220 && right[0] < 40, "{right:?}");
        assert!(out.bytes_out < out.bytes_in);
    }
}

#[tokio::test]
async fn progressive_jpeg_grey_jpeg_and_lossy_webp_are_rescaled() {
    let out = run(uri(PROGRESSIVE), 100).await.unwrap();
    let (_, image) = open(&out.url);
    assert_eq!(image.dimensions(), (100, 75));
    let p = image.get_pixel(90, 5);
    assert!(p[0] > 200 && p[1] < 50, "{p:?}");

    let out = run(uri(LOSSY_WEBP), 100).await.unwrap();
    let (meta, image) = open(&out.url);
    assert_eq!(meta, "data:image/jpeg;base64");
    assert_eq!(image.dimensions(), (100, 75));

    let mut grey = Vec::new();
    JpegEncoder::new(&mut grey)
        .write_image(&vec![77; 400 * 300], 400, 300, image::ExtendedColorType::L8)
        .unwrap();
    let (_, image) = open(&run(uri(&grey), 100).await.unwrap().url);
    assert_eq!(image.color(), image::ColorType::L8);
}

#[tokio::test]
async fn exif_orientation_is_applied_to_the_pixels() {
    // Orientation 6: the viewer turns the stored image a quarter clockwise,
    // so the stored left (red) is shown on top.
    let out = run(uri(&jpeg(&halves(800, 400), Some(6))), 200)
        .await
        .unwrap();
    let (_, image) = open(&out.url);
    assert_eq!(image.dimensions(), (100, 200));
    let (top, bottom) = (image.get_pixel(50, 20), image.get_pixel(50, 180));
    assert!(top[0] > 220 && bottom[2] > 220, "{top:?} {bottom:?}");
    // The new file does not ask to be turned again.
    let bytes = STANDARD.decode(out.url.split_once(',').unwrap().1).unwrap();
    assert!(!bytes.windows(4).any(|w| w == b"Exif"));
}

#[tokio::test]
async fn transparency_is_kept_and_does_not_bleed() {
    // Opaque red on the left; on the right, fully transparent green.
    let image = RgbaImage::from_fn(400, 400, |x, _| {
        if x < 200 {
            Rgba([255, 0, 0, 255])
        } else {
            Rgba([0, 255, 0, 0])
        }
    });
    for bytes in [png(&image.clone().into()), webp(&image.clone().into())] {
        let (meta, out) = open(&run(uri(&bytes), 101).await.unwrap().url);
        assert_eq!(meta, "data:image/png;base64");
        let out = out.to_rgba8();
        assert_eq!(out.get_pixel(90, 50)[3], 0);
        for p in out.pixels().filter(|p| p[3] > 0) {
            assert!(p[1] < 8, "green leaked: {p:?}");
        }
    }
}

#[tokio::test]
async fn a_16_bit_png_is_rescaled() {
    let image = DynamicImage::from(halves(400, 200)).into_rgb16();
    let (_, out) = open(&run(uri(&png(&image.into())), 100).await.unwrap().url);
    assert_eq!(out.dimensions(), (100, 50));
    assert_eq!(out.color(), image::ColorType::Rgb8);
}

#[tokio::test]
async fn an_image_within_the_limit_is_left_alone() {
    let url = uri(&jpeg(&halves(300, 200), None));
    assert_eq!(run(url, 300).await, Err(Outcome::WithinLimit));
}

#[tokio::test]
async fn broken_images_fail_without_a_result() {
    let whole = jpeg(&halves(800, 600), None);
    let truncated = uri(&whole[..whole.len() / 2]);
    assert_eq!(run(truncated, 100).await, Err(Outcome::Failed));
    let whole = png(&halves(800, 600).into());
    let truncated = uri(&whole[..whole.len() / 2]);
    assert_eq!(run(truncated, 100).await, Err(Outcome::Failed));
    let mut bad_base64 = uri(&jpeg(&halves(800, 600), None));
    bad_base64.push('!');
    assert_eq!(run(bad_base64, 100).await, Err(Outcome::Failed));
}

/// A PNG that says it is `w` x `h` and holds almost nothing.
fn lying_png(w: u32, h: u32) -> String {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    bytes.extend(w.to_be_bytes());
    bytes.extend(h.to_be_bytes());
    bytes.extend(b"\x08\x06\0\0\0\0\0\0\0\0\0\0\x04IDAT\0\0\0\0\0\0\0\0");
    uri(&bytes)
}

#[tokio::test]
async fn oversized_dimensions_are_refused_from_the_header() {
    assert_eq!(
        run(lying_png(60_000, 60_000), 1000).await,
        Err(Outcome::OverLimit)
    );
    assert_eq!(
        run(lying_png(u32::MAX, u32::MAX), 1000).await,
        Err(Outcome::OverLimit)
    );
    // Few enough pixels, too much memory.
    let small = Rescaler::new(RescaleLimits {
        max_memory_bytes: 1024 * 1024,
        ..RescaleLimits::default()
    });
    assert_eq!(
        run_with(&small, lying_png(2000, 2000), 1000).await,
        Err(Outcome::OverLimit)
    );
    // The memory budget is whole again after a refusal or a failure.
    let rescaler = Rescaler::default();
    assert_eq!(
        run_with(&rescaler, lying_png(2000, 2000), 1000).await,
        Err(Outcome::Failed)
    );
    assert_eq!(rescaler.memory.used(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_full_budget_ends_in_busy_and_a_cancelled_wait_ends_at_once() {
    let rescaler = Rescaler::default();
    let total = rescaler.limits().max_memory_bytes;
    let all = rescaler.memory.reserve(total).await.unwrap();
    let url = Arc::new(uri(&jpeg(&halves(800, 600), None)));
    let info = probe(&url).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let busy = rescaler
        .rescale(
            &url,
            ((0, 0), itself),
            &info,
            100,
            deadline,
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(busy, Err(Outcome::Busy));

    let cancel = CancellationToken::new();
    let started = Instant::now();
    let deadline = started + Duration::from_secs(10);
    let waiting = rescaler.rescale(&url, ((0, 0), itself), &info, 100, deadline, &cancel);
    let (out, ()) = tokio::join!(waiting, async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
    });
    assert_eq!(out, Err(Outcome::Cancelled));
    assert!(started.elapsed() < Duration::from_secs(1));
    drop(all);
}

#[tokio::test(start_paused = true)]
async fn new_limits_keep_counting_the_memory_in_use() {
    const MIB: u64 = 1024 * 1024;
    let with_memory = |max_memory_bytes| RescaleLimits {
        max_memory_bytes,
        ..RescaleLimits::default()
    };
    let soon = Duration::from_millis(10);
    let old = Rescaler {
        limits: with_memory(100 * MIB),
        memory: Arc::new(Budget::with_at_once(100 * MIB, 2)),
    };
    let held = old.memory.reserve(100 * MIB).await.unwrap();

    // Cut: nothing starts until the old work leaves room under the new size.
    let cut = old.with_limits(with_memory(50 * MIB));
    assert_eq!(cut.limits().max_memory_bytes, 50 * MIB);
    assert_eq!(cut.memory.used(), 100 * MIB);
    let waiting = cut.memory.reserve(50 * MIB);
    assert!(tokio::time::timeout(soon, waiting).await.is_err());
    // A request that started before the reload is under the new size too.
    assert!(old.memory.reserve(100 * MIB).await.is_none());

    // Raised: only the difference is free, and a waiting image gets it.
    let (raised, ()) = tokio::join!(cut.memory.reserve(50 * MIB), async {
        tokio::time::sleep(soon).await;
        let _ = cut.with_limits(with_memory(150 * MIB));
    });
    assert!(raised.is_some());
    assert_eq!(cut.memory.used(), 150 * MIB);

    // Two at a time, however much memory a reload adds.
    let more = cut.with_limits(with_memory(1000 * MIB));
    let waiting = more.memory.reserve(MIB);
    assert!(tokio::time::timeout(soon, waiting).await.is_err());
    drop((held, raised));
    assert_eq!(cut.memory.used(), 0);
}

/// Once a cut has returned, nothing starts that does not fit under it: a
/// reservation that succeeds is one the cut already saw.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cut_never_falls_between_the_check_and_the_reservation() {
    for _ in 0..20_000 {
        let budget = Arc::new(Budget::with_at_once(100, 2));
        let start = Arc::new(std::sync::Barrier::new(2));
        let reserving = tokio::spawn({
            let (budget, start) = (Arc::clone(&budget), Arc::clone(&start));
            async move {
                start.wait();
                budget.reserve(100).await
            }
        });
        start.wait();
        budget.resize(50);
        let seen = budget.used();
        let reserved = reserving.await.unwrap();
        assert_eq!(seen, if reserved.is_some() { 100 } else { 0 });
    }
}

#[test]
fn a_cancelled_decode_stops() {
    let url = uri(&jpeg(&halves(800, 600), None));
    let info = probe(&url).unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert_eq!(
        decode::rescale(&url, &info, 100, u64::MAX, &cancel),
        Err(Outcome::Cancelled)
    );
}

#[test]
fn a_decoder_panic_is_contained_and_marked() {
    assert!(!is_decoding());
    assert_eq!(contained(is_decoding), Some(true));
    assert!(!is_decoding());
    assert!(panic_contained());
    assert!(!is_decoding());
}

/// Damaged files must fail or give an image, and never panic past the
/// decoder. A fixed pseudo-random sequence, so a failure repeats.
#[test]
fn damaged_files_never_escape() {
    let rgb = halves(320, 240);
    let files = [
        jpeg(&rgb, Some(3)),
        PROGRESSIVE.to_vec(),
        png(&rgb.clone().into()),
        webp(&rgb.into()),
        LOSSY_WEBP.to_vec(),
    ];
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        usize::try_from(state >> 33).unwrap()
    };
    let mut handled = 0;
    for file in &files {
        for _ in 0..60 {
            let mut bytes = file.clone();
            for _ in 0..=next() % 6 {
                let at = next() % bytes.len();
                bytes[at] = next().to_le_bytes()[0];
            }
            let url = uri(&bytes);
            let Some(info) = probe(&url).filter(|i| i.pixels() < 1_000_000) else {
                continue;
            };
            let result =
                contained(|| decode::rescale(&url, &info, 64, 1 << 26, &CancellationToken::new()));
            if let Some(Ok(out)) = result {
                open(&out.url);
            }
            handled += 1;
        }
    }
    assert!(handled > 100, "{handled}");
}

#[test]
fn debug_output_never_holds_the_image() {
    let rescaled = Rescaled {
        url: "data:image/png;base64,SECRET".into(),
        bytes_in: 2,
        bytes_out: 1,
    };
    assert!(!format!("{rescaled:?}").contains("SECRET"));
}

/// A WebP file of these chunks.
fn riff(chunks: &[(&[u8; 4], u32, &[u8])]) -> String {
    let mut body = b"WEBP".to_vec();
    for (name, size, data) in chunks {
        body.extend(*name);
        body.extend(size.to_le_bytes());
        body.extend(*data);
    }
    let mut file = b"RIFF".to_vec();
    file.extend(u32::try_from(body.len()).unwrap().to_le_bytes());
    file.extend(body);
    uri(&file)
}

#[test]
fn probe_refuses_a_webp_the_decoder_would_trust_too_much() {
    // LOSSY_WEBP is one `VP8 ` chunk of 320x240.
    let frame = &LOSSY_WEBP[20..];
    let size = u32::try_from(frame.len()).unwrap();
    let canvas = |w: u8| [0, 0, 0, 0, w, 1, 0, 239, 0, 0];
    let good = canvas(63);
    let whole: &[(&[u8; 4], u32, &[u8])] = &[(b"VP8X", 10, &good), (b"VP8 ", size, frame)];
    let info = probe(&riff(whole)).unwrap();
    assert_eq!((info.width, info.height), (320, 240));
    // A canvas of another size than the image in it.
    let other = canvas(62);
    assert_eq!(
        probe(&riff(&[(b"VP8X", 10, &other), (b"VP8 ", size, frame)])),
        None
    );
    // A chunk that claims more than the file holds, and a second image.
    for more in [
        (b"ICCP", u32::MAX - 1, &b"abcd"[..]),
        (b"VP8 ", size, frame),
    ] {
        let chunks = [whole[0], whole[1], more];
        assert_eq!(probe(&riff(&chunks)), None);
    }
    // More chunks than are looked at, with a false one behind them.
    let mut chunks = whole.to_vec();
    chunks.extend([(b"junk", 0, &b""[..]); 62]);
    chunks.push((b"ICCP", u32::MAX - 1, b"abcd"));
    assert_eq!(probe(&riff(&chunks)), None);
}

/// A marker without a length is where two readers of the headers can part.
#[test]
fn probe_refuses_a_jpeg_with_a_lone_marker_before_the_scan() {
    let good = jpeg(&halves(300, 200), None);
    assert!(probe(&uri(&good)).is_some());
    for marker in [0x01, 0xd0, 0xd7, 0xd8] {
        let mut bytes = good.clone();
        bytes.splice(2..2, [0xff, marker]);
        assert_eq!(probe(&uri(&bytes)), None, "{marker:x}");
    }
}

#[tokio::test]
async fn work_that_misses_its_deadline_is_busy() {
    let url = Arc::new(uri(&png(&halves(3000, 2000).into())));
    let info = probe(&url).unwrap();
    let rescaler = Rescaler::default();
    let out = rescaler
        .rescale(
            &url,
            ((0, 0), itself),
            &info,
            1000,
            Instant::now() + Duration::from_millis(5),
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(out, Err(Outcome::Busy));
}
