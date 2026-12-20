//! 截屏：整个主屏。
//!
//! - 底层复用 Cua 的 `platform_macos::capture::screenshot_display_bytes_excluding_overlay`：
//!   ScreenCaptureKit 取主屏原生像素（Retina 屏是 2 倍），失败才退到 `screencapture`；返回 PNG。
//! - 这里把 PNG 解码、缩到帧宽（保持比例，不放大），再编 JPEG 交给会话。
//! - 坐标：CGEvent、CGDisplayBounds 都是「点」（左上角为原点）。帧是点的等比缩放图，
//!   所以核心的 `Mapping`（region 点 / 帧像素）直接换算出全局点，Retina 的倍数不用管。
//! - 多屏：先只做主屏（显示器编号固定 1，ScreenCaptureKit 的截屏也是主屏）。副屏上的窗口 AI 看不到。
//! - Private 模式（只给某个 App 的窗口）这一版不做：LING 用的是整屏 Drive。

use freefall_client_core::{
    backend::{Capture, Frame},
    privacy::{CapturePlan, WindowInfo},
    protocol::DisplayInfo,
};

pub const JPEG_QUALITY: u8 = 70;
/// 帧宽的范围（和 Linux 客户端同一档）
pub const MIN_WIDTH: u32 = 320;
pub const MAX_WIDTH: u32 = 7680;

/// 一块屏的几何（点）和像素倍数
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Geometry {
    pub width_pt: f64,
    pub height_pt: f64,
    pub scale: f64,
}

/// 缩到不超过 `max_w` 宽，保持比例，不放大，至少 1 像素
pub fn fit_size(src_w: u32, src_h: u32, max_w: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 { return (1, 1); }
    if src_w <= max_w { return (src_w, src_h); }
    let h = (src_h as f64 * max_w as f64 / src_w as f64).round() as u32;
    (max_w, h.max(1))
}

/// 一张 PNG → 缩小后的 JPEG：(字节, 宽, 高)
pub fn png_to_jpeg(png: &[u8], max_w: u32) -> Result<(Vec<u8>, u32, u32), String> {
    let img = image::load_from_memory_with_format(png, image::ImageFormat::Png).map_err(|e| format!("解不开截图：{e}"))?;
    rgba_to_jpeg(img, max_w)
}

/// 主屏现在的几何。像素倍数 = 显示模式的像素宽 / 点宽（Retina 为 2，缩放模式下可能是别的值）。
fn main_geometry() -> Geometry {
    use core_graphics::display::CGDisplay;
    let d = CGDisplay::main();
    let b = d.bounds();
    let scale = d
        .display_mode()
        .map(|m| m.pixel_width() as f64 / (m.width().max(1)) as f64)
        .filter(|s| *s >= 1.0)
        .unwrap_or(1.0);
    Geometry { width_pt: b.size.width, height_pt: b.size.height, scale }
}

pub struct MacCapture {
    frame_width: u32,
    geometry: Geometry,
}

impl MacCapture {
    pub fn new(frame_width: u32) -> MacCapture {
        MacCapture { frame_width: frame_width.clamp(MIN_WIDTH, MAX_WIDTH), geometry: main_geometry() }
    }
}

impl Capture for MacCapture {
    /// 每轮截屏前重读屏幕布局（换分辨率、接/拔显示器后点数会变）
    fn refresh(&mut self) { self.geometry = main_geometry(); }

    fn displays(&self) -> Vec<DisplayInfo> {
        let g = self.geometry;
        vec![DisplayInfo { id: 1, width_pt: g.width_pt, height_pt: g.height_pt, scale: g.scale, origin: [0.0, 0.0] }]
    }

    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        (display == 1).then_some([0.0, 0.0, self.geometry.width_pt, self.geometry.height_pt])
    }

    /// Private 模式才用：这一版不做，整屏模式不会看到窗口表。
    fn windows(&self) -> Vec<WindowInfo> { Vec::new() }

    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        if display != 1 {
            return Err("bad_command: macOS 版 Computer Live 目前只截主屏（显示器 1）".into());
        }
        if plan.keep.is_some() {
            return Err("bad_command: macOS 版 Computer Live 还不支持只看某个 App 的 Private 模式".into());
        }
        // 顶部胶囊开着：自己截，把胶囊排除掉（AI 看到的屏幕里没有它）；没开就照旧用 Cua 的
        if let Some(frame) = without_capsule(self.frame_width) {
            let (jpeg, width, height) = frame?;
            return Ok(Frame { jpeg, width, height, owner: None });
        }
        let (png, _overlay) = platform_macos::capture::screenshot_display_bytes_excluding_overlay()
            .map_err(|e| format!("截屏失败：{e:#}（如果是权限问题：系统设置 → 隐私与安全性 → 屏幕录制，给运行 ling 的程序打开后完全退出重开）"))?;
        let (jpeg, width, height) = png_to_jpeg(&png, self.frame_width)?;
        Ok(Frame { jpeg, width, height, owner: None })
    }
}

/// 顶部胶囊窗口的标题（`ling capsule` 设的），截屏时按它排除
pub const CAPSULE_TITLE: &str = "LING Capsule";

/// 屏上有胶囊时：ScreenCaptureKit 截主屏，排除胶囊窗口，直接缩成 JPEG。没有胶囊返回 None
fn without_capsule(max_w: u32) -> Option<Result<(Vec<u8>, u32, u32), String>> {
    use core_graphics::display::CGMainDisplayID;
    use screencapturekit::prelude::{SCContentFilter, SCShareableContent, SCStreamConfiguration};
    use screencapturekit::screenshot_manager::{CGImageExt, SCScreenshotManager};
    let content = SCShareableContent::get().ok()?;
    let capsule: Vec<_> = content.windows().into_iter().filter(|w| w.title().as_deref() == Some(CAPSULE_TITLE)).collect();
    if capsule.is_empty() { return None; }
    Some((|| {
        // SAFETY: CGMainDisplayID 不带参数，只读 WindowServer 的状态
        let main = unsafe { CGMainDisplayID() };
        let display = content.displays().into_iter().find(|d| d.display_id() == main).ok_or("截屏失败：找不到主屏")?;
        let mut filter = SCContentFilter::create().with_display(&display).with_excluding_windows(&capsule.iter().collect::<Vec<_>>()).build();
        filter.set_include_menu_bar(true);
        let scale = f64::from(filter.point_pixel_scale()).max(1.0);
        let frame = display.frame();
        let (w, h) = ((frame.size.width * scale).round().max(1.0) as u32, (frame.size.height * scale).round().max(1.0) as u32);
        let config = SCStreamConfiguration::new().with_width(w).with_height(h).with_shows_cursor(false);
        let image = SCScreenshotManager::capture_image(&filter, &config).map_err(|e| format!("截屏失败：{e}"))?;
        let (iw, ih) = (image.width() as u32, image.height() as u32);
        let rgba = image.rgba_data().map_err(|e| format!("截屏失败：{e}"))?;
        let rgba = image::RgbaImage::from_raw(iw, ih, rgba).ok_or("截屏失败：像素数对不上")?;
        rgba_to_jpeg(image::DynamicImage::ImageRgba8(rgba), max_w)
    })())
}

fn rgba_to_jpeg(img: image::DynamicImage, max_w: u32) -> Result<(Vec<u8>, u32, u32), String> {
    use image::{ImageEncoder, codecs::jpeg::JpegEncoder, imageops::FilterType};
    let rgb = img.to_rgb8();
    let (w, h) = fit_size(rgb.width(), rgb.height(), max_w);
    let rgb = if (w, h) == (rgb.width(), rgb.height()) { rgb } else { image::imageops::resize(&rgb, w, h, FilterType::Triangle) };
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY)
        .write_image(rgb.as_raw(), w, h, image::ExtendedColorType::Rgb8)
        .map_err(|e| format!("编不了 JPEG：{e}"))?;
    Ok((out, w, h))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageEncoder, codecs::png::PngEncoder};

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut px = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                px.extend_from_slice(&[(x % 251) as u8, (y % 251) as u8, 128]);
            }
        }
        let mut out = Vec::new();
        PngEncoder::new(&mut out).write_image(&px, w, h, image::ExtendedColorType::Rgb8).unwrap();
        out
    }

    #[test]
    fn fit_keeps_the_ratio_and_never_enlarges() {
        assert_eq!(fit_size(3024, 1964, 1280), (1280, 831));
        assert_eq!(fit_size(1920, 1080, 960), (960, 540));
        assert_eq!(fit_size(800, 600, 1280), (800, 600));
        assert_eq!(fit_size(10_000, 1, 1280), (1280, 1));
        assert_eq!(fit_size(0, 0, 1280), (1, 1));
    }

    #[test]
    fn png_becomes_a_smaller_jpeg() {
        let (jpeg, w, h) = png_to_jpeg(&png(600, 300), 300).unwrap();
        assert_eq!((w, h), (300, 150));
        assert_eq!(&jpeg[..3], &[0xff, 0xd8, 0xff], "JPEG 文件头");
        let decoded = image::load_from_memory(&jpeg).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (300, 150));
        // 小图不放大
        let (_, w, h) = png_to_jpeg(&png(200, 100), 300).unwrap();
        assert_eq!((w, h), (200, 100));
        assert!(png_to_jpeg(b"not a png", 300).is_err());
    }

    #[test]
    fn retina_frames_map_back_to_points() {
        // 3024x1964 像素的 Retina 屏 = 1512x982 点；帧缩到 1280 宽。
        use freefall_client_core::plan::Mapping;
        let g = Geometry { width_pt: 1512.0, height_pt: 982.0, scale: 2.0 };
        let (fw, fh) = fit_size(3024, 1964, 1280);
        let m = Mapping { region: [0.0, 0.0, g.width_pt, g.height_pt], frame: [fw, fh] };
        let (x, y) = m.to_global(640, 415).unwrap();
        assert!((x - 756.9).abs() < 1.0 && (y - 490.9).abs() < 1.0, "屏中央应约在点 (756, 491)：{x} {y}");
        assert!(m.to_global(fw as i64, 0).is_err(), "帧外的点要拒绝");
    }

    #[test]
    fn only_the_main_display_is_offered() {
        let mut cap = MacCapture { frame_width: 1280, geometry: Geometry { width_pt: 1512.0, height_pt: 982.0, scale: 2.0 } };
        let d = cap.displays();
        assert_eq!(d.len(), 1);
        assert_eq!((d[0].id, d[0].origin), (1, [0.0, 0.0]));
        assert_eq!(cap.display_bounds(1), Some([0.0, 0.0, 1512.0, 982.0]));
        assert_eq!(cap.display_bounds(2), None);
        assert!(cap.windows().is_empty());
        let plan = CapturePlan { region: [0.0, 0.0, 1512.0, 982.0], keep: None, windows: None };
        assert!(cap.grab(2, &plan).unwrap_err().contains("主屏"));
        let private = CapturePlan { keep: Some(vec![[0.0, 0.0, 10.0, 10.0]]), ..plan };
        assert!(cap.grab(1, &private).unwrap_err().contains("Private"));
    }

    #[test]
    fn frame_width_is_clamped() {
        assert_eq!(MacCapture::new(10).frame_width, MIN_WIDTH);
        assert_eq!(MacCapture::new(1280).frame_width, 1280);
        assert_eq!(MacCapture::new(99_999).frame_width, MAX_WIDTH);
    }
}
