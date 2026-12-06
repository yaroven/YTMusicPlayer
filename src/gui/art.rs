//! Album art from YouTube thumbnails, cropped to a square like YT Music.
//!
//! Thumbnails are 16:9 frames (`mqdefault` 320x180, `maxresdefault`
//! 1280x720) or 4:3 with letterbox bars (`sddefault` 640x480, `hqdefault`
//! 480x360); the square in the middle of the 16:9 picture is the album cover
//! for music tracks. Pixels are scaled down to what the UI shows, so memory
//! stays at a few KB per row.

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use image::{RgbaImage, imageops::FilterType};
use slint::{Image, Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArtSize {
    /// List rows and the player bar (rendered at 40-48 px).
    Thumb,
    /// The full-screen "now playing" view.
    Large,
    /// Album / playlist cards and page headers, by URL.
    Card,
    /// Artist pictures: like `Card`, cut to a circle (the software
    /// renderer doesn't clip images to rounded shapes).
    Round,
}

/// The big cover is decoded at the edge it is shown at (the window reports
/// it), at most a 1280 px square (6.5 MB decoded, the one large image that
/// lives). Before the window knows, [`large_edge`] guesses from its size.
pub const LARGE_MIN: u32 = 640;
pub const LARGE_MAX: u32 = 1280;
/// Smallest edge the big cover is decoded at (a tiny window).
pub const LARGE_FLOOR: u32 = 128;

/// Pixels the now-playing cover needs on a window of `width` x `height`
/// physical pixels: it fills about 45 % of the width side by side with the
/// queue, or 70 % of the height stacked, whichever is smaller — scaling a
/// sharp picture down a little beats showing its pixels (user's report
/// 2026-10-26 on a 2560 px screen).
pub fn large_edge(width: u32, height: u32) -> u32 {
    let wanted = (height as f32 * 0.7).min(width as f32 * 0.45) as u32;
    wanted.clamp(LARGE_MIN, LARGE_MAX) / 8 * 8
}

impl ArtSize {
    /// Output edge in pixels on a screen with `scale` physical pixels per
    /// logical one: the size it is shown at. The software renderer scales
    /// images by nearest neighbour (`image-rendering: smooth` is ignored,
    /// Slint 1.18), so a 2x picture on a 1x screen lost every other pixel —
    /// jagged covers (user's report, 2026-12-03, KDE at scale 1).
    pub fn pixels(self, scale: f32) -> u32 {
        let logical = match self {
            Self::Thumb => 48.0,
            Self::Large => return LARGE_MIN,
            // Shelf cards (150 px); list rows and headers show them smaller.
            Self::Card | Self::Round => 150.0,
        };
        (logical * scale.clamp(1.0, 4.0)).round() as u32
    }

    fn sources(self) -> &'static [&'static str] {
        match self {
            Self::Thumb => &["mqdefault"],
            // maxresdefault's square is 720 px (nothing to upscale); it and
            // sddefault are missing for some videos, hqdefault always exists.
            Self::Large => &["maxresdefault", "sddefault", "hqdefault"],
            Self::Card | Self::Round => &[],
        }
    }
}

/// Decoded pixels. Only art with see-through parts (round artist pictures,
/// the large cover's rounded corners) needs the alpha byte; without it a
/// cached image is a quarter smaller.
pub enum Pixels {
    Rgb(SharedPixelBuffer<Rgb8Pixel>),
    Rgba(SharedPixelBuffer<Rgba8Pixel>),
}

impl Pixels {
    pub fn image(self) -> Image {
        match self {
            Self::Rgb(buffer) => Image::from_rgb8(buffer),
            Self::Rgba(buffer) => Image::from_rgba8(buffer),
        }
    }

    #[cfg(test)]
    pub fn width(&self) -> u32 {
        match self {
            Self::Rgb(buffer) => buffer.width(),
            Self::Rgba(buffer) => buffer.width(),
        }
    }

    #[cfg(test)]
    pub fn height(&self) -> u32 {
        match self {
            Self::Rgb(buffer) => buffer.height(),
            Self::Rgba(buffer) => buffer.height(),
        }
    }

    /// Bytes a decoded image takes (3 or 4 per pixel).
    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        let pixels = (self.width() * self.height()) as usize;
        match self {
            Self::Rgb(_) => pixels * 3,
            Self::Rgba(_) => pixels * 4,
        }
    }

    /// The alpha of the top-left pixel (tests: corners and circles).
    #[cfg(test)]
    fn corner_alpha(&self) -> u8 {
        match self {
            Self::Rgb(_) => 255,
            Self::Rgba(buffer) => buffer.as_slice()[0].a,
        }
    }

    fn rgba_mut(&mut self) -> Option<&mut SharedPixelBuffer<Rgba8Pixel>> {
        match self {
            Self::Rgba(buffer) => Some(buffer),
            Self::Rgb(_) => None,
        }
    }
}

pub struct Art {
    pub pixels: Pixels,
    /// Average colour, for the now-playing background.
    pub tint: (u8, u8, u8),
    /// Large covers: a small blurred copy (32 px), made into the now-playing
    /// background by [`compose_backdrop`] (no blur filter in the renderer).
    pub backdrop: Option<image::RgbImage>,
}

/// The next song's big cover, downloaded ahead ([`fetch_ahead`]): the URL
/// it came from and its bytes (~100–250 KB, decoded only once it plays).
pub type Ahead = Arc<Mutex<Option<(String, Vec<u8>)>>>;

/// Where `size` art for `key` can come from, best first.
fn urls(key: &str, size: ArtSize, edge: u32, cover: Option<&str>) -> Vec<String> {
    match size {
        ArtSize::Card | ArtSize::Round => vec![card_url(key, edge)],
        _ => cover
            .map(|url| card_url(url, edge))
            .into_iter()
            .chain(
                size.sources()
                    .iter()
                    .map(|name| format!("https://i.ytimg.com/vi/{key}/{name}.jpg")),
            )
            .collect(),
    }
}

/// Art for `key`: a video id, or for [`ArtSize::Card`] the image URL;
/// `edge` px square. A large cover comes from the song's album art
/// (`cover`, square and sharp at any size) when the catalog has one, else
/// from the clip's frames; from `ahead` when it was downloaded already.
pub async fn fetch(
    http: &reqwest::Client,
    key: &str,
    size: ArtSize,
    edge: u32,
    cover: Option<&str>,
    ahead: &Ahead,
) -> Result<Art> {
    let mut last_err = None;
    for url in urls(key, size, edge, cover) {
        let kept = {
            let mut slot = ahead.lock().unwrap_or_else(|e| e.into_inner());
            match slot.take() {
                Some((u, bytes)) if u == url => Some(bytes),
                other => {
                    *slot = other;
                    None
                }
            }
        };
        let bytes = match kept {
            Some(bytes) => bytes,
            None => match download(http, &url).await {
                Ok(bytes) => bytes,
                Err(err) => {
                    last_err = Some(err);
                    continue;
                }
            },
        };
        return tokio::task::spawn_blocking(move || {
            // Only round artist pictures and the large cover need
            // the alpha byte (circle / rounded corners).
            let alpha = matches!(size, ArtSize::Round | ArtSize::Large);
            let exact = size == ArtSize::Large;
            let mut art = decode_square(&bytes, edge, alpha, exact)?;
            if size == ArtSize::Round {
                cut_circle(&mut art);
            }
            Ok(art)
        })
        .await?;
    }
    match last_err {
        Some(err) => Err(err).context("downloading thumbnail"),
        None => bail!("no thumbnail source"),
    }
}

/// Downloads the next song's big cover (as [`fetch`] would ask for it at
/// `edge` px) into `ahead`, replacing what was there.
pub async fn fetch_ahead(
    http: &reqwest::Client,
    key: &str,
    edge: u32,
    cover: Option<&str>,
    ahead: &Ahead,
) {
    for url in urls(key, ArtSize::Large, edge, cover) {
        if let Ok(bytes) = download(http, &url).await {
            *ahead.lock().unwrap_or_else(|e| e.into_inner()) = Some((url, bytes));
            return;
        }
    }
}

async fn download(http: &reqwest::Client, url: &str) -> reqwest::Result<Vec<u8>> {
    let response = http.get(url).send().await?.error_for_status()?;
    Ok(response.bytes().await?.to_vec())
}

/// Google image URLs take a size suffix (`=s576`, `=w226-h226-l90-rj`);
/// asking for the card's size as JPEG (`-rj`) keeps downloads small and
/// decodable (they'd be WebP or PNG otherwise).
fn card_url(url: &str, edge: u32) -> String {
    match url.rsplit_once('=') {
        Some((base, _)) if url.contains("googleusercontent.com/") => {
            format!("{base}=w{edge}-h{edge}-l90-rj")
        }
        _ => url.to_owned(),
    }
}

/// The blurred backdrop: the cover shrunk to `BACKDROP_SAMPLE` px and
/// blurred here; [`compose_backdrop`] then bakes the whole now-playing
/// background into one opaque picture.
const BACKDROP_SAMPLE: u32 = 32;
const BACKDROP_BLUR: f32 = 3.0;
/// The composed backdrop has a pixel per 4x4 of the view's: stretched by
/// nearest neighbour, a blurred picture's neighbours differ by less than a
/// shade. (A 160 px square showed 16 px blocks on a 2560 px window, user's
/// report 2026-12-03.)
const BACKDROP_DIV: u32 = 4;
const BACKDROP_MAX: u32 = 960;
/// `Yt.bg` in ui.rs.
const BG: [f32; 3] = [3.0, 3.0, 3.0];

/// The now-playing background for a `width` x `height` px view, with
/// everything the markup used to layer over it already applied: the tint
/// gradient, the cover at 55 % and the darkening towards the bottom. The
/// software renderer drew those layers at 17.5 ms a frame at 2560x1400
/// (an opacity layer and a full-window alpha gradient); one opaque image
/// costs ~1 ms (`gui::tests::frame_cost`, 2026-12-06).
pub fn compose_backdrop(
    sample: &image::RgbImage,
    tint: (u8, u8, u8),
    width: u32,
    height: u32,
) -> SharedPixelBuffer<Rgb8Pixel> {
    let w = (width / BACKDROP_DIV).clamp(1, BACKDROP_MAX);
    let h = (height / BACKDROP_DIV).clamp(1, BACKDROP_MAX);
    // `image-fit: cover` of the square: scale to the longer side, centre.
    let side = w.max(h);
    let big = image::imageops::resize(sample, side, side, FilterType::CatmullRom);
    let (x0, y0) = ((side - w) / 2, (side - h) / 2);
    let tint = [f32::from(tint.0), f32::from(tint.1), f32::from(tint.2)];
    let mut out = SharedPixelBuffer::<Rgb8Pixel>::new(w, h);
    let pixels = out.make_mut_slice();
    for y in 0..h {
        let t = (y as f32 + 0.5) / h as f32;
        // `@linear-gradient(180deg, tint.mix(bg, 0.55) 0%, bg 85%)`
        let k = (t / 0.85).min(1.0);
        let grad: [f32; 3] =
            std::array::from_fn(|i| (tint[i] * 0.55 + BG[i] * 0.45) * (1.0 - k) + BG[i] * k);
        // `@linear-gradient(180deg, #00000059 0%, #000000b3 100%)`
        let keep = 1.0 - (89.0 + 90.0 * t) / 255.0;
        for x in 0..w {
            let p = big.get_pixel(x0 + x, y0 + y);
            let c = |i: usize| ((f32::from(p[i]) * 0.55 + grad[i] * 0.45) * keep).round() as u8;
            pixels[(y * w + x) as usize] = Rgb8Pixel::new(c(0), c(1), c(2));
        }
    }
    out
}

/// Decodes a JPEG (or PNG), crops the centre square of its 16:9 picture area
/// and scales it to `edge` px. Only `exact` art (the big cover) is scaled
/// up: small pictures stay small and the renderer stretches them. With
/// `alpha` the pixels keep their alpha byte (round pictures, the large
/// cover's rounded corners); without it they are a quarter smaller in the
/// cache.
pub fn decode_square(jpeg: &[u8], edge: u32, alpha: bool, exact: bool) -> Result<Art> {
    let img = image::load_from_memory(jpeg)
        .context("decoding thumbnail")?
        .to_rgba8();
    let (w, h) = img.dimensions();
    // 4:3 thumbnails letterbox a 16:9 picture: skip the bars.
    let picture_h = if w * 3 == h * 4 { w * 9 / 16 } else { h };
    let side = picture_h.min(w);
    let x = (w - side) / 2;
    let y = (h - side) / 2;
    let square = image::imageops::crop_imm(&img, x, y, side, side).to_image();
    drop(img);
    let edge = if exact { edge } else { edge.min(side) };
    // Lanczos keeps the detail of a big cover being scaled down, Catmull-Rom
    // scales one up without blocks; rows are tiny and get the cheap filter.
    let filter = if edge >= 256 && side > edge {
        FilterType::Lanczos3
    } else if edge > side {
        FilterType::CatmullRom
    } else {
        FilterType::Triangle
    };
    let mut out = image::imageops::resize(&square, edge, edge, filter);
    let tint = average(&out);
    let backdrop = (edge >= 256).then(|| {
        let sample =
            image::imageops::resize(&out, BACKDROP_SAMPLE, BACKDROP_SAMPLE, FilterType::Triangle);
        let sample = image::DynamicImage::ImageRgba8(sample).to_rgb8();
        image::imageops::blur(&sample, BACKDROP_BLUR)
    });
    if alpha && edge >= 256 {
        round_corners(&mut out, edge / 40);
    }
    let pixels = if alpha {
        Pixels::Rgba(SharedPixelBuffer::clone_from_slice(
            out.as_raw(),
            edge,
            edge,
        ))
    } else {
        let rgb: Vec<u8> = out.pixels().flat_map(|p| [p[0], p[1], p[2]]).collect();
        Pixels::Rgb(SharedPixelBuffer::clone_from_slice(&rgb, edge, edge))
    };
    Ok(Art {
        pixels,
        tint,
        backdrop,
    })
}

/// Makes everything outside the inscribed circle transparent
/// (anti-aliased over one pixel).
fn cut_circle(art: &mut Art) {
    let Some(pixels) = art.pixels.rgba_mut() else {
        return;
    };
    let (w, h) = (pixels.width(), pixels.height());
    let r = w.min(h) as f32 / 2.0;
    let stride = w as usize;
    for (i, p) in pixels.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = ((i % stride) as f32 + 0.5, (i / stride) as f32 + 0.5);
        let d = ((x - r).powi(2) + (y - r).powi(2)).sqrt();
        let coverage = (r - d + 0.5).clamp(0.0, 1.0);
        if coverage < 1.0 {
            p.a = (f32::from(p.a) * coverage) as u8;
        }
    }
}

fn average(img: &RgbaImage) -> (u8, u8, u8) {
    let (mut r, mut g, mut b) = (0u64, 0u64, 0u64);
    for p in img.pixels() {
        r += u64::from(p[0]);
        g += u64::from(p[1]);
        b += u64::from(p[2]);
    }
    let n = u64::from(img.width() * img.height()).max(1);
    ((r / n) as u8, (g / n) as u8, (b / n) as u8)
}

/// Makes corner pixels transparent (anti-aliased by coverage).
fn round_corners(img: &mut RgbaImage, radius: u32) {
    if radius == 0 {
        return;
    }
    let (w, h) = img.dimensions();
    let r = radius as f32;
    for cy in 0..radius {
        for cx in 0..radius {
            // Distance from the corner circle's centre to this pixel centre.
            let dx = r - (cx as f32 + 0.5);
            let dy = r - (cy as f32 + 0.5);
            let coverage = (r - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0);
            if coverage >= 1.0 {
                continue;
            }
            for (x, y) in [
                (cx, cy),
                (w - 1 - cx, cy),
                (cx, h - 1 - cy),
                (w - 1 - cx, h - 1 - cy),
            ] {
                let p = img.get_pixel_mut(x, y);
                p[3] = (f32::from(p[3]) * coverage) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg(w: u32, h: u32) -> Vec<u8> {
        // Black bars top/bottom, white picture in the middle 16:9 area.
        let mut img = image::RgbImage::new(w, h);
        let picture_h = w * 9 / 16;
        let top = (h - picture_h) / 2;
        for y in top..top + picture_h {
            for x in 0..w {
                img.put_pixel(x, y, image::Rgb([255, 255, 255]));
            }
        }
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Jpeg).unwrap();
        out.into_inner()
    }

    #[test]
    fn google_image_urls_ask_for_jpeg_at_card_size() {
        assert_eq!(
            card_url("https://yt3.googleusercontent.com/abc=s576", 160),
            "https://yt3.googleusercontent.com/abc=w160-h160-l90-rj"
        );
        let ytimg = "https://i.ytimg.com/vi/x/hqdefault.jpg";
        assert_eq!(card_url(ytimg, 160), ytimg);
    }

    #[test]
    fn letterboxed_thumbnail_crops_to_picture() {
        let art = decode_square(&jpeg(480, 360), 96, false, false).unwrap();
        assert_eq!((art.pixels.width(), art.pixels.height()), (96, 96));
        // No black bars made it into the crop.
        assert!(art.tint.0 > 230, "tint {:?}", art.tint);
    }

    /// The now-playing cover comes from the biggest thumbnail there is.
    #[test]
    fn the_big_cover_starts_from_maxresdefault() {
        assert_eq!(ArtSize::Large.sources()[0], "maxresdefault");
        let edge = ArtSize::Large.pixels(1.0);
        let art = decode_square(&jpeg(1280, 720), edge, true, true).unwrap();
        assert_eq!((art.pixels.width(), art.pixels.height()), (edge, edge));
        assert_eq!(art.pixels.bytes(), (edge * edge * 4) as usize);
    }

    /// The big cover is decoded at the size it is shown (the renderer would
    /// stretch it by nearest neighbour), scaled up if need be; other art
    /// never is.
    #[test]
    fn the_big_cover_follows_the_window() {
        assert_eq!(large_edge(2560, 1440), 1008, "70 % of the height, in 8s");
        assert_eq!(
            large_edge(1040, 660),
            LARGE_MIN,
            "never below maxresdefault"
        );
        assert_eq!(large_edge(5120, 2880), LARGE_MAX, "capped");
        let art = decode_square(&jpeg(1280, 720), 1100, true, true).unwrap();
        assert_eq!(art.pixels.width(), 1100, "720 px square scaled up");
        let backdrop = compose_backdrop(&art.backdrop.unwrap(), art.tint, 2560, 1310);
        assert_eq!((backdrop.width(), backdrop.height()), (640, 327));
        let card = decode_square(&jpeg(320, 180), 480, false, false).unwrap();
        assert_eq!(card.pixels.width(), 180, "not upscaled");
    }

    /// Row and card art is decoded at the size it's shown on this screen.
    #[test]
    fn small_art_follows_the_screen_scale() {
        assert_eq!(ArtSize::Thumb.pixels(1.0), 48);
        assert_eq!(ArtSize::Thumb.pixels(2.0), 96);
        assert_eq!(ArtSize::Card.pixels(1.25), 188);
    }

    #[test]
    fn wide_thumbnail_is_square_and_rounded_when_large() {
        let art = decode_square(&jpeg(1280, 720), 480, true, true).unwrap();
        assert_eq!(art.pixels.width(), 480);
        assert!(
            art.pixels.corner_alpha() < 128,
            "corner should be transparent"
        );
        assert_eq!(art.pixels.bytes(), 480 * 480 * 4, "large covers keep alpha");

        // Row and card art has no see-through parts: a quarter smaller.
        let thumb = decode_square(&jpeg(640, 360), 96, false, false).unwrap();
        assert_eq!((thumb.pixels.width(), thumb.pixels.height()), (96, 96));
        assert_eq!(thumb.pixels.bytes(), 96 * 96 * 3);
    }
}
