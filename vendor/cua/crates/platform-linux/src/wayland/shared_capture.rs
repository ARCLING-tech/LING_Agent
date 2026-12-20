// A LING desktop observation samples one frame from the authorized RemoteDesktop
// session. PipeWire owns the stream; no screenshot service or image file is used.
use super::portal_screencast::{run_frame_stream, Frame, FrameFlow, FrameSink, RawFormat, StreamOptions};
use anyhow::{Context, Result};
use image::{DynamicImage, ImageFormat, RgbaImage};
use std::io::Cursor;
use std::os::fd::OwnedFd;

pub(super) type Remote = (OwnedFd, u32);

#[derive(Default)]
struct OneFrame(Option<Vec<u8>>);

impl FrameSink for OneFrame {
    fn frame(&mut self, frame: Frame<'_>) -> Result<FrameFlow> {
        let mut rgba = Vec::new();
        frame.pack_rows(&mut rgba);
        let bgr = matches!(frame.format(), RawFormat::Bgrx | RawFormat::Bgra);
        for pixel in rgba.chunks_exact_mut(4) {
            if bgr { pixel.swap(0, 2); }
            pixel[3] = 255;
        }
        let image = RgbaImage::from_raw(frame.width(), frame.height(), rgba)
            .context("invalid PipeWire frame dimensions")?;
        let mut png = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(image).write_to(&mut png, ImageFormat::Png)?;
        self.0 = Some(png.into_inner());
        Ok(FrameFlow::Stop)
    }
}

pub(super) fn screenshot() -> Result<Vec<u8>> {
    if let Some(layout) = super::logical_desktop_layout()? {
        anyhow::ensure!(layout.frame.outputs.len() == 1,
            "single-monitor stream cannot represent this multi-monitor desktop");
    }
    let (fd, node) = super::libei::open_frame_remote()?;
    run_frame_stream(fd, node, StreamOptions::default(), OneFrame::default())?
        .0.context("the shared monitor did not deliver a frame")
}
