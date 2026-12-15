use std::time::{Duration, Instant};

use bytes::Bytes;
use openh264::encoder::{Encoder, EncoderConfig, FrameRate};
use openh264::formats::{RgbaSliceU8, YUVBuffer};
use xcap::Monitor;

use crate::PlatformError;

#[derive(Debug, Clone)]
pub struct EncodedVideoFrame {
    pub annex_b: Bytes,
    pub width: u32,
    pub height: u32,
    pub is_keyframe: bool,
    pub captured_at: Instant,
    pub duration: Duration,
}

/// Cross-platform screen capturer + OpenH264 Annex-B encoder.
/// Uses `xcap` (PipeWire/XDG Portal & X11 on Linux, DXGI on Windows, CoreGraphics on macOS)
/// and encodes frames to H.264 Annex-B suitable for Skydive's `"screen"` WebRTC track.
pub struct H264ScreenCapturer {
    monitor: Monitor,
    encoder: Encoder,
    target_width: usize,
    target_height: usize,
    fps: u32,
    frame_index: u64,
    keyframe_interval: u64,
}

impl H264ScreenCapturer {
    pub fn open_primary(max_width: u32, fps: u32) -> Result<Self, PlatformError> {
        let monitors = Monitor::all().map_err(|e| PlatformError::Capture(e.to_string()))?;
        let origins: Vec<(i32, i32)> = monitors.iter().map(|m| (m.x().unwrap_or(-1), m.y().unwrap_or(-1))).collect();
        let distinct_origins = origins.iter().enumerate().all(|(i, left)| !origins[i + 1..].contains(left));
        let primary_idx = monitors
            .iter()
            .position(|m| m.is_primary().unwrap_or(false))
            .or_else(|| distinct_origins.then(|| origins.iter().position(|&pos| pos == (0, 0))).flatten())
            .unwrap_or(0);
        let monitor = monitors.into_iter().nth(primary_idx).ok_or(PlatformError::NoDisplay)?;
        Self::open_monitor(monitor, max_width, fps)
    }

    pub fn open_display(display: &crate::DisplayInfo, max_width: u32, fps: u32) -> Result<Self, PlatformError> {
        let monitor = Monitor::all()
            .map_err(|e| PlatformError::Capture(e.to_string()))?
            .into_iter()
            .find(|m| {
                m.id().ok() == Some(display.id)
                    && m.x().ok() == Some(display.x)
                    && m.y().ok() == Some(display.y)
                    && m.width().ok() == Some(display.width)
                    && m.height().ok() == Some(display.height)
            })
            .ok_or(PlatformError::NoDisplay)?;
        Self::open_monitor(monitor, max_width, fps)
    }

    fn open_monitor(monitor: Monitor, max_width: u32, fps: u32) -> Result<Self, PlatformError> {
        let src_w = monitor.width().unwrap_or(1280).max(16);
        let src_h = monitor.height().unwrap_or(720).max(16);

        let scale = if src_w > max_width && max_width >= 64 { max_width as f64 / src_w as f64 } else { 1.0 };
        // H.264 YUV420 requires even dimensions.
        let target_width = (((src_w as f64 * scale).round() as usize) & !1).max(16);
        let target_height = (((src_h as f64 * scale).round() as usize) & !1).max(16);

        let cfg = EncoderConfig::new().max_frame_rate(FrameRate::from_hz(fps.max(1) as f32)).skip_frames(false);
        let encoder = Encoder::with_api_config(openh264::OpenH264API::from_source(), cfg)
            .map_err(|e| PlatformError::Encode(e.to_string()))?;

        Ok(Self {
            monitor,
            encoder,
            target_width,
            target_height,
            fps: fps.max(1),
            frame_index: 0,
            keyframe_interval: (fps.max(1) * 2) as u64,
        })
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.target_width as u32, self.target_height as u32)
    }

    pub fn capture_and_encode(&mut self) -> Result<EncodedVideoFrame, PlatformError> {
        let captured_at = Instant::now();
        let img = self.monitor.capture_image().map_err(|e| PlatformError::Capture(e.to_string()))?;
        let src_w = img.width() as usize;
        let src_h = img.height() as usize;
        let raw = img.into_raw();

        let rgba = if src_w == self.target_width && src_h == self.target_height {
            raw
        } else {
            downscale_rgba_nearest(&raw, src_w, src_h, self.target_width, self.target_height)
        };

        let yuv = YUVBuffer::from_rgb_source(RgbaSliceU8::new(&rgba, (self.target_width, self.target_height)));

        let force_keyframe = self.frame_index.is_multiple_of(self.keyframe_interval);
        if force_keyframe {
            self.encoder.force_intra_frame();
        }
        let bitstream = self.encoder.encode(&yuv).map_err(|e| PlatformError::Encode(e.to_string()))?;

        let bytes = bitstream.to_vec();
        let is_keyframe =
            matches!(bitstream.frame_type(), openh264::encoder::FrameType::IDR | openh264::encoder::FrameType::I);
        self.frame_index += 1;

        Ok(EncodedVideoFrame {
            annex_b: Bytes::from(bytes),
            width: self.target_width as u32,
            height: self.target_height as u32,
            is_keyframe,
            captured_at,
            duration: Duration::from_secs_f64(1.0 / self.fps as f64),
        })
    }
}

fn downscale_rgba_nearest(src: &[u8], src_w: usize, src_h: usize, dst_w: usize, dst_h: usize) -> Vec<u8> {
    let mut dst = vec![0u8; dst_w * dst_h * 4];
    for y in 0..dst_h {
        let sy = (y * src_h) / dst_h;
        let src_row = sy * src_w * 4;
        let dst_row = y * dst_w * 4;
        for x in 0..dst_w {
            let sx = (x * src_w) / dst_w;
            let si = src_row + sx * 4;
            let di = dst_row + x * 4;
            dst[di..di + 4].copy_from_slice(&src[si..si + 4]);
        }
    }
    dst
}
