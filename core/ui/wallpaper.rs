//! The backdrop a card blurs (`backdrop-filter: blur(var(--theme-blur))`, both materials). The host is a
//! transparent child of the desktop: what lies under it is the wallpaper, which DWM composes and
//! the window cannot read. So the host reads the wallpaper itself — the file, its placement
//! (`WallpaperStyle`, `TileWallpaper`) and the desktop colour round it — lays it out on the
//! primary display as Windows does, and blurs a quarter-size copy once, on a worker. A card
//! draws its part of that copy under its own glass, so the blur costs nothing per frame and has
//! no limit on how many cards wear it. The page's `backdrop-filter` could only blur what the
//! page itself drew; this blurs the real wallpaper.

use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, Rgba, RgbaImage};

/// The copy is a quarter of the display's pixels on each side: the blur hides the difference.
pub const DOWNSCALE: f32 = 4.0;

/// The Liquid Glass texture matches the display's pixels 1:1 (capped at 1920x1080) so fine
/// wallpaper lines and edges stay razor-sharp under meniscus refraction and dispersion.
pub const GLASS_DOWNSCALE: f32 = 1.0;

/// GPU texture budget for the Liquid Glass wallpaper pyramid.
pub const GLASS_MAX_WIDTH: u32 = 1920;
pub const GLASS_MAX_HEIGHT: u32 = 1080;

/// Mip levels 0..5 stored for the GPU sampler (1, 1/2, 1/4, 1/8, 1/16 of the base).
pub const GLASS_MIP_LEVELS: usize = 5;

/// How Windows places the wallpaper (`HKCU\Control Panel\Desktop`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    Center,
    Tile,
    Stretch,
    Fit,
    Fill,
    Span,
}

impl Placement {
    /// `WallpaperStyle` and `TileWallpaper` as the registry stores them.
    pub fn from_registry(style: &str, tile: &str) -> Placement {
        match (style.trim(), tile.trim()) {
            (_, "1") => Placement::Tile,
            ("2", _) => Placement::Stretch,
            ("6", _) => Placement::Fit,
            ("10", _) => Placement::Fill,
            ("22", _) => Placement::Span,
            _ => Placement::Center,
        }
    }
}

/// What the desk's backdrop is made from.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    pub path: String,
    pub placement: Placement,
    /// The desktop colour round a centred or fitted picture.
    pub colour: [u8; 3],
}

/// Crisp half-resolution wallpaper mip pyramid + average perceptual luminance for the GPU
/// Liquid Glass shader (`r[shell.backdrop]`).
#[derive(Clone, Debug)]
pub struct GlassWallpaper {
    /// Base level (mip 0) dimensions in texels.
    pub width: u32,
    pub height: u32,
    /// Mip chain: `(width, height, straight_srgb_rgba8)` for levels `0..GLASS_MIP_LEVELS`.
    pub mips: Vec<(u32, u32, Vec<u8>)>,
    /// Average perceptual linear luminance of the wallpaper (`0.0` = black, `1.0` = white).
    pub avg_luma: f32,
    /// Monotonic generation stamped by the caller (`Host`) so the GPU uploader knows when to re-upload.
    pub generation: u64,
}

/// The wallpaper laid out on a `width` x `height` display, as Windows draws it.
pub fn lay_out(picture: &DynamicImage, placement: Placement, colour: [u8; 3], (width, height): (u32, u32)) -> RgbaImage {
    let mut out = RgbaImage::from_pixel(width, height, Rgba([colour[0], colour[1], colour[2], 255]));
    let (pw, ph) = picture.dimensions();
    if pw == 0 || ph == 0 || width == 0 || height == 0 {
        return out;
    }
    let place = |out: &mut RgbaImage, scaled: &RgbaImage, x: i64, y: i64| image::imageops::overlay(out, scaled, x, y);
    match placement {
        Placement::Stretch => return picture.resize_exact(width, height, FilterType::Triangle).to_rgba8(),
        Placement::Fill | Placement::Span => {
            let scaled = picture.resize_to_fill(width, height, FilterType::Triangle).to_rgba8();
            place(&mut out, &scaled, 0, 0);
        }
        Placement::Fit => {
            let scaled = picture.resize(width, height, FilterType::Triangle).to_rgba8();
            place(&mut out, &scaled, i64::from((width - scaled.width()) / 2), i64::from((height - scaled.height()) / 2));
        }
        Placement::Center => {
            let rgba = picture.to_rgba8();
            place(&mut out, &rgba, (i64::from(width) - i64::from(pw)) / 2, (i64::from(height) - i64::from(ph)) / 2);
        }
        Placement::Tile => {
            let rgba = picture.to_rgba8();
            for y in (0..height).step_by(ph as usize) {
                for x in (0..width).step_by(pw as usize) {
                    place(&mut out, &rgba, i64::from(x), i64::from(y));
                }
            }
        }
    }
    out
}

/// A Gaussian of standard deviation `sigma` pixels, as three box blurs (the CSS `blur()`
/// function's Gaussian, close enough at this size), on each channel.
pub fn blur(image: &RgbaImage, sigma: f32) -> RgbaImage {
    if sigma <= 0.0 {
        return image.clone();
    }
    // Box widths for three passes (Kovesi's "fast almost-Gaussian").
    let n = 3.0f32;
    let ideal = (12.0 * sigma * sigma / n + 1.0).sqrt();
    let mut lower = ideal.floor() as i32;
    if lower % 2 == 0 {
        lower -= 1;
    }
    let upper = lower + 2;
    let m = ((12.0 * sigma * sigma - n * (lower * lower) as f32 - 4.0 * n * lower as f32 - 3.0 * n) / (-4.0 * lower as f32 - 4.0)).round() as i32;
    let (w, h) = image.dimensions();
    let mut data: Vec<[f32; 4]> = image.pixels().map(|p| p.0.map(f32::from)).collect();
    for pass in 0..3 {
        let radius = ((if pass < m { lower } else { upper }) - 1).max(0) as usize / 2;
        data = box_pass(&data, w as usize, h as usize, radius, true);
        data = box_pass(&data, w as usize, h as usize, radius, false);
    }
    RgbaImage::from_fn(w, h, |x, y| Rgba(data[(y * w + x) as usize].map(|v| v.round().clamp(0.0, 255.0) as u8)))
}

/// One running-sum box blur along rows (`horizontal`) or columns, edges clamped.
fn box_pass(data: &[[f32; 4]], w: usize, h: usize, radius: usize, horizontal: bool) -> Vec<[f32; 4]> {
    if radius == 0 {
        return data.to_vec();
    }
    let mut out = vec![[0.0; 4]; data.len()];
    let (lines, len) = if horizontal { (h, w) } else { (w, h) };
    let at = |line: usize, i: usize| if horizontal { line * w + i } else { i * w + line };
    let span = (2 * radius + 1) as f32;
    for line in 0..lines {
        let mut sum = [0.0f32; 4];
        for i in 0..=2 * radius {
            let px = data[at(line, i.saturating_sub(radius).min(len - 1))];
            for c in 0..4 {
                sum[c] += px[c];
            }
        }
        for i in 0..len {
            out[at(line, i)] = sum.map(|v| v / span);
            let leaving = data[at(line, i.saturating_sub(radius))];
            let entering = data[at(line, (i + radius + 1).min(len - 1))];
            for c in 0..4 {
                sum[c] += entering[c] - leaving[c];
            }
        }
    }
    out
}

/// The blurred backdrop of a display `size` physical pixels large, at a quarter of it, with
/// `sigma` in physical pixels; `None` when the wallpaper cannot be read (a colour only, a
/// missing file): the cards then show their glass alone.
pub fn make(source: &Source, size: (u32, u32), sigma: f32) -> Option<RgbaImage> {
    let small = ((size.0 as f32 / DOWNSCALE).round().max(1.0) as u32, (size.1 as f32 / DOWNSCALE).round().max(1.0) as u32);
    let laid_out = if source.path.is_empty() {
        RgbaImage::from_pixel(small.0, small.1, Rgba([source.colour[0], source.colour[1], source.colour[2], 255]))
    } else {
        // Windows stores active wallpapers in extensionless `TranscodedWallpaper`, so guess
        // format from file magic bytes rather than relying on the filename extension.
        let picture = image::ImageReader::open(&source.path)
            .ok()?
            .with_guessed_format()
            .ok()?
            .decode()
            .ok()?;
        // For scale-to-display placements, lay out directly at `small` instead of allocating
        // a full-resolution intermediate RGBA buffer (~8-33 MB) only to quarter-downscale it.
        // `Center` and `Tile` depend on unscaled source pixels relative to display dimensions.
        match source.placement {
            Placement::Center | Placement::Tile => {
                let full = lay_out(&picture, source.placement, source.colour, size);
                image::imageops::resize(&full, small.0, small.1, FilterType::Triangle)
            }
            _ => lay_out(&picture, source.placement, source.colour, small),
        }
    };
    Some(blur(&laid_out, sigma / DOWNSCALE))
}

/// How many mip levels a `width` x `height` texture validly has: `floor(log2(max(w, h))) + 1`,
/// so a DX12/Vulkan `mip_level_count` never exceeds what the API validates.
fn max_mips_for(width: u32, height: u32) -> usize {
    (32 - width.max(height).max(1).leading_zeros()) as usize
}

/// The crisp mip pyramid of a wallpaper: level 0 is the base image, each next level is a
/// clean 2x2 box average of the previous one plus one light 1px blur pass, so higher mips
/// give the Liquid Glass shader an ultra-smooth frosted blur with zero pixelation. The chain
/// never exceeds `max_mips_for`, so every level is a valid GPU mip.
pub fn build_mip_chain(base: &RgbaImage, levels: usize) -> Vec<(u32, u32, Vec<u8>)> {
    let levels = levels.max(1).min(max_mips_for(base.width(), base.height()));
    let mut mips = Vec::with_capacity(levels);
    mips.push((base.width(), base.height(), base.as_raw().clone()));
    for level in 1..levels {
        let (pw, ph, pdata) = &mips[level - 1];
        let (pw, ph) = (*pw, *ph);
        let (w, h) = ((pw / 2).max(1), (ph / 2).max(1));
        let mut data = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let mut sum = [0u32; 4];
                for dy in 0..2 {
                    for dx in 0..2 {
                        // Edges clamp when a dimension is odd.
                        let sx = (x * 2 + dx).min(pw - 1);
                        let sy = (y * 2 + dy).min(ph - 1);
                        let p = &pdata[((sy * pw + sx) * 4) as usize..][..4];
                        for c in 0..4 {
                            sum[c] += u32::from(p[c]);
                        }
                    }
                }
                let o = ((y * w + x) * 4) as usize;
                for c in 0..4 {
                    data[o + c] = ((sum[c] + 2) / 4) as u8;
                }
            }
        }
        let img = RgbaImage::from_raw(w, h, data).expect("mip buffer matches its dimensions");
        let img = blur(&img, 1.0);
        mips.push((w, h, img.into_raw()));
    }
    mips
}

/// Average perceptual linear luminance (`0.0` black .. `1.0` white) of an image, with the
/// standard sRGB -> linear curve and the Rec. 709 coefficients. Sampled on a stride so even
/// a full-resolution wallpaper costs a bounded number of texels.
pub fn average_luminance(image: &RgbaImage) -> f32 {
    let (w, h) = image.dimensions();
    if w == 0 || h == 0 {
        return 0.0;
    }
    let step = (w.max(h) / 64).max(1);
    let lin = |v: u8| {
        let c = f32::from(v) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    let mut sum = 0.0f32;
    let mut count = 0u32;
    let mut y = 0;
    while y < h {
        let mut x = 0;
        while x < w {
            let p = image.get_pixel(x, y).0;
            sum += 0.2126 * lin(p[0]) + 0.7152 * lin(p[1]) + 0.0722 * lin(p[2]);
            count += 1;
            x += step;
        }
        y += step;
    }
    if count == 0 {
        0.0
    } else {
        (sum / count as f32).clamp(0.0, 1.0)
    }
}

/// The crisp half-resolution Liquid Glass wallpaper for a display `size` physical pixels
/// large, stamped with the caller's `generation`; `None` when the wallpaper file cannot be
/// read (same contract as [`make`]). Unlike `make`, nothing is Gaussian-blurred here: the
/// GPU samples the mip chain, so the base level stays pixel-crisp.
pub fn make_glass(source: &Source, size: (u32, u32), generation: u64) -> Option<GlassWallpaper> {
    let (mut tw, mut th) = (
        (size.0 as f32 / GLASS_DOWNSCALE).round().max(1.0) as u32,
        (size.1 as f32 / GLASS_DOWNSCALE).round().max(1.0) as u32,
    );
    // Proportionally clamp to the GPU texture budget, preserving aspect ratio.
    if tw > GLASS_MAX_WIDTH || th > GLASS_MAX_HEIGHT {
        let scale = (GLASS_MAX_WIDTH as f32 / tw as f32).min(GLASS_MAX_HEIGHT as f32 / th as f32);
        tw = ((tw as f32 * scale).round().max(1.0) as u32).min(GLASS_MAX_WIDTH);
        th = ((th as f32 * scale).round().max(1.0) as u32).min(GLASS_MAX_HEIGHT);
    }
    let base = if source.path.is_empty() {
        RgbaImage::from_pixel(tw, th, Rgba([source.colour[0], source.colour[1], source.colour[2], 255]))
    } else {
        // Same magic-byte decoding as `make`: Windows' extensionless `TranscodedWallpaper`
        // and Android's custom/cached wallpaper both decode by content, not filename.
        let picture = image::ImageReader::open(&source.path)
            .ok()?
            .with_guessed_format()
            .ok()?
            .decode()
            .ok()?;
        // For scale-to-display placements, lay out directly at `(tw, th)` instead of
        // allocating a full-resolution intermediate only to downscale it. `Center` and
        // `Tile` depend on unscaled source pixels relative to display dimensions.
        match source.placement {
            Placement::Center | Placement::Tile => {
                let full = lay_out(&picture, source.placement, source.colour, size);
                image::imageops::resize(&full, tw, th, FilterType::Triangle)
            }
            _ => lay_out(&picture, source.placement, source.colour, (tw, th)),
        }
    };
    let mips = build_mip_chain(&base, GLASS_MIP_LEVELS);
    // Average luminance on the smallest mip: fast and just as accurate.
    let (lw, lh, ldata) = mips.last().expect("the mip chain always has a base level");
    let smallest = RgbaImage::from_raw(*lw, *lh, ldata.clone()).expect("mip buffer matches its dimensions");
    let avg_luma = average_luminance(&smallest);
    Some(GlassWallpaper { width: tw, height: th, mips, avg_luma, generation })
}

/// Windows' current wallpaper and how it is placed.
#[cfg(windows)]
pub fn current() -> Source {
    use windows::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETDESKWALLPAPER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS};
    let mut buffer = [0u16; 1024];
    let path = unsafe {
        SystemParametersInfoW(SPI_GETDESKWALLPAPER, buffer.len() as u32, Some(buffer.as_mut_ptr().cast()), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))
    }
    .map(|_| String::from_utf16_lossy(&buffer[..buffer.iter().position(|c| *c == 0).unwrap_or(0)]))
    .unwrap_or_default();
    let style = registry_string(r"Control Panel\Desktop", "WallpaperStyle").unwrap_or_default();
    let tile = registry_string(r"Control Panel\Desktop", "TileWallpaper").unwrap_or_default();
    let colour = registry_string(r"Control Panel\Colors", "Background")
        .and_then(|text| {
            let parts: Vec<u8> = text.split_whitespace().filter_map(|p| p.parse().ok()).collect();
            (parts.len() == 3).then(|| [parts[0], parts[1], parts[2]])
        })
        .unwrap_or([0, 0, 0]);
    Source { path, placement: Placement::from_registry(&style, &tile), colour }
}

#[cfg(not(windows))]
pub fn current() -> Source {
    // 1. User-selected custom wallpaper in `filesDir/custom_wallpaper.png`.
    let custom = unidtk_api::paths::data_dir().join("custom_wallpaper.png");
    if custom.is_file() {
        return Source {
            path: custom.to_string_lossy().into_owned(),
            placement: Placement::Fill,
            colour: [16, 18, 24],
        };
    }
    // 2. Ask Kotlin bridge for live system wallpaper bytes and cache to disk for blur decoding.
    if let Some(bridge) = unidtk_api::android_bridge::platform() {
        if let Some(bytes) = bridge.get_wallpaper_bytes() {
            if !bytes.is_empty() {
                let cached = unidtk_api::paths::cache_dir().join("android_wallpaper.png");
                if std::fs::write(&cached, &bytes).is_ok() {
                    return Source {
                        path: cached.to_string_lossy().into_owned(),
                        placement: Placement::Fill,
                        colour: [16, 18, 24],
                    };
                }
            }
        }
    }
    Source {
        path: String::new(),
        placement: Placement::Fill,
        colour: [18, 22, 30],
    }
}

#[cfg(windows)]
fn registry_string(key: &str, value: &str) -> Option<String> {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
    let mut buffer = [0u16; 512];
    let mut size = (buffer.len() * 2) as u32;
    let status = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(value), RRF_RT_REG_SZ, None, Some(buffer.as_mut_ptr().cast()), Some(&mut size))
    };
    status.is_ok().then(|| String::from_utf16_lossy(&buffer[..(size as usize / 2).saturating_sub(1)]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_registry_names_its_placements() {
        assert_eq!(Placement::from_registry("10", "0"), Placement::Fill);
        assert_eq!(Placement::from_registry("6", "0"), Placement::Fit);
        assert_eq!(Placement::from_registry("0", "1"), Placement::Tile);
        assert_eq!(Placement::from_registry("22", "0"), Placement::Span);
        assert_eq!(Placement::from_registry("", ""), Placement::Center);
    }

    #[test]
    fn a_fitted_picture_is_centred_on_the_desktop_colour() {
        let picture = DynamicImage::ImageRgba8(RgbaImage::from_pixel(40, 10, Rgba([255, 0, 0, 255])));
        let out = lay_out(&picture, Placement::Fit, [0, 0, 255], (40, 40));
        assert_eq!(out.get_pixel(20, 20).0, [255, 0, 0, 255]);
        assert_eq!(out.get_pixel(20, 2).0, [0, 0, 255, 255], "the band above is the desktop colour");
    }

    #[test]
    fn a_blur_keeps_a_flat_colour_and_spreads_an_edge() {
        let flat = RgbaImage::from_pixel(16, 16, Rgba([10, 20, 30, 255]));
        assert_eq!(blur(&flat, 3.0).get_pixel(8, 8).0, [10, 20, 30, 255]);
        let edge = RgbaImage::from_fn(32, 4, |x, _| if x < 16 { Rgba([0, 0, 0, 255]) } else { Rgba([255, 255, 255, 255]) });
        let soft = blur(&edge, 3.0);
        let middle = soft.get_pixel(16, 2).0[0];
        assert!(middle > 60 && middle < 200, "{middle}");
        assert_eq!(soft.get_pixel(0, 2).0[0], 0);
    }

    #[test]
    fn extensionless_transcoded_wallpaper_png_decodes_and_blurs() {
        let path = std::env::temp_dir().join(format!("unidtk-wallpaper-test-{}", std::process::id()));
        let img = RgbaImage::from_fn(32, 32, |x, _| if x < 16 { Rgba([20, 40, 220, 255]) } else { Rgba([240, 200, 30, 255]) });
        let mut bytes = std::io::Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img).write_to(&mut bytes, image::ImageFormat::Png).unwrap();
        std::fs::write(&path, bytes.into_inner()).unwrap();
        let source = Source { path: path.to_string_lossy().into_owned(), placement: Placement::Fill, colour: [0, 0, 0] };
        let made = make(&source, (64, 64), 16.0);
        let _ = std::fs::remove_file(&path);
        let made = made.expect("extensionless PNG wallpaper must decode via magic bytes");
        assert_eq!(made.dimensions(), (16, 16));
        assert_eq!(made.get_pixel(8, 8).0[3], 255);
    }

    #[test]
    fn glass_mip_chain_halves_dimensions_and_respects_max_levels() {
        let base = RgbaImage::from_pixel(16, 16, Rgba([80, 120, 160, 255]));
        let mips = build_mip_chain(&base, GLASS_MIP_LEVELS);
        assert_eq!(mips.len(), 5);
        assert_eq!((mips[0].0, mips[0].1), (16, 16));
        assert_eq!((mips[1].0, mips[1].1), (8, 8));
        assert_eq!((mips[2].0, mips[2].1), (4, 4));
        assert_eq!((mips[3].0, mips[3].1), (2, 2));
        assert_eq!((mips[4].0, mips[4].1), (1, 1));
        for (w, h, data) in &mips {
            assert_eq!(data.len(), (w * h * 4) as usize);
        }
        // A flat colour survives the box average and the light blur untouched.
        assert_eq!(mips[3].2[0..4], [80, 120, 160, 255]);

        // A 2x2 base allows only floor(log2(2)) + 1 = 2 levels, never more.
        let tiny = RgbaImage::from_pixel(2, 2, Rgba([255, 255, 255, 255]));
        let mips = build_mip_chain(&tiny, GLASS_MIP_LEVELS);
        assert_eq!(mips.len(), 2);
        assert_eq!((mips[1].0, mips[1].1), (1, 1));

        // A 1x1 base has exactly one valid level.
        let unit = RgbaImage::from_pixel(1, 1, Rgba([0, 0, 0, 255]));
        assert_eq!(build_mip_chain(&unit, GLASS_MIP_LEVELS).len(), 1);

        // Requesting zero levels still yields the base level.
        assert_eq!(build_mip_chain(&base, 0).len(), 1);
    }

    #[test]
    fn average_luminance_distinguishes_black_midgray_and_white() {
        let black = RgbaImage::from_pixel(8, 8, Rgba([0, 0, 0, 255]));
        let gray = RgbaImage::from_pixel(8, 8, Rgba([128, 128, 128, 255]));
        let white = RgbaImage::from_pixel(8, 8, Rgba([255, 255, 255, 255]));
        let (b, g, w) = (average_luminance(&black), average_luminance(&gray), average_luminance(&white));
        assert_eq!(b, 0.0);
        assert!((w - 1.0).abs() < 1e-6, "{w}");
        // sRGB 128 -> linear ~0.2158; equal channels keep the coefficients summing to 1.
        assert!((g - 0.2158).abs() < 0.001, "{g}");
        assert!(b < g && g < w);
    }

    #[test]
    fn make_glass_handles_solid_color_and_extensionless_png() {
        // Solid desktop colour: half resolution, within the GPU budget.
        let source = Source { path: String::new(), placement: Placement::Fill, colour: [255, 255, 255] };
        let glass = make_glass(&source, (3840, 2160), 7).expect("a solid colour always builds");
        assert_eq!((glass.width, glass.height), (1920, 1080));
        assert_eq!(glass.generation, 7);
        assert_eq!((glass.mips[0].0, glass.mips[0].1), (1920, 1080));
        assert!((glass.avg_luma - 1.0).abs() < 1e-6, "{}", glass.avg_luma);

        // Over-budget displays clamp proportionally, preserving aspect ratio.
        let glass = make_glass(&source, (7680, 4320), 8).expect("a solid colour always builds");
        assert_eq!((glass.width, glass.height), (1920, 1080));

        // Extensionless PNG decodes via magic bytes, like Windows' TranscodedWallpaper.
        let path = std::env::temp_dir().join(format!("unidtk-glass-wallpaper-test-{}", std::process::id()));
        let img = RgbaImage::from_fn(32, 32, |x, _| if x < 16 { Rgba([20, 40, 220, 255]) } else { Rgba([240, 200, 30, 255]) });
        let mut bytes = std::io::Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img).write_to(&mut bytes, image::ImageFormat::Png).unwrap();
        std::fs::write(&path, bytes.into_inner()).unwrap();
        let source = Source { path: path.to_string_lossy().into_owned(), placement: Placement::Fill, colour: [0, 0, 0] };
        let glass = make_glass(&source, (64, 64), 42);
        let _ = std::fs::remove_file(&path);
        let glass = glass.expect("extensionless PNG wallpaper must decode via magic bytes");
        assert_eq!((glass.width, glass.height), (64, 64));
        assert_eq!(glass.generation, 42);
        assert!(!glass.mips.is_empty());
        assert!(glass.avg_luma > 0.0 && glass.avg_luma < 1.0);

        // A missing file yields None, the same contract as `make`.
        let missing = std::env::temp_dir().join("unidtk-glass-definitely-missing.png");
        let source = Source { path: missing.to_string_lossy().into_owned(), placement: Placement::Fill, colour: [0, 0, 0] };
        assert!(make_glass(&source, (64, 64), 0).is_none());
    }
}
