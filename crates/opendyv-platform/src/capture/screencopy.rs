use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use wayland_client::backend::WaylandError;
use wayland_client::protocol::{
    wl_buffer::WlBuffer,
    wl_output::WlOutput,
    wl_registry,
    wl_shm::{Format, WlShm},
    wl_shm_pool::WlShmPool,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{Event, Flags, ZwlrScreencopyFrameV1 as Frame},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1 as Manager,
};

use super::{CaptureBackend, CapturedFrame, H264ScreenCapturer, OpenedBackend};
use crate::display::poll_fd_io_cancellable;
use crate::{DisplayCoordinateSpace, GhostTarget, PlatformError, ghost::GhostPreview};

const TIMEOUT: Duration = Duration::from_secs(3);

fn failure(error: impl std::fmt::Display) -> PlatformError {
    PlatformError::Capture(format!("ghost screencopy: {error}"))
}

#[derive(Default)]
struct State {
    output_id: u32,
    shm: Option<WlShm>,
    output: Option<WlOutput>,
    manager: Option<Manager>,
    layout: Option<(Format, u32, u32, u32)>,
    inverted: bool,
    ready: bool,
    error: Option<&'static str>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global { name, interface, .. } => match interface.as_str() {
                "wl_output" if name == state.output_id => state.output = Some(registry.bind(name, 1, qh, ())),
                "wl_output" => state.error = Some("unexpected output"),
                "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
                "zwlr_screencopy_manager_v1" => state.manager = Some(registry.bind(name, 1, qh, ())),
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } if name == state.output_id => {
                state.error = Some("output removed")
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WlOutput);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: Manager);

impl Dispatch<Frame, ()> for State {
    fn event(state: &mut Self, _: &Frame, event: Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            Event::Buffer { format: WEnum::Value(format), width, height, stride } => {
                state.layout = Some((format, width, height, stride))
            }
            Event::Flags { flags: WEnum::Value(flags) } => state.inverted = flags.contains(Flags::YInvert),
            Event::Ready { .. } => state.ready = true,
            Event::Failed => state.error = Some("compositor rejected frame"),
            _ => state.error = Some("unsupported frame event"),
        }
    }
}

struct Screencopy {
    state: State,
    queue: EventQueue<State>,
    storage: File,
    size: (u32, u32),
    preview: GhostPreview,
    frames: u64,
}

pub(crate) fn open(
    target: &GhostTarget,
    max_width: u32,
    fps: u32,
    preview: GhostPreview,
) -> Result<H264ScreenCapturer, PlatformError> {
    let display = target.display().clone();
    let size = (display.width, display.height);
    let stream =
        crate::wayland_portal::connect_unix_stream_with_timeout(target.wayland_socket(), TIMEOUT).map_err(failure)?;
    let conn = Connection::from_socket(stream).map_err(failure)?;
    let queue = conn.new_event_queue::<State>();
    conn.display().get_registry(&queue.handle(), ());
    let mut backend = Screencopy {
        state: State { output_id: display.id, ..Default::default() },
        queue,
        storage: tempfile::tempfile_in(target.wayland_socket().parent().unwrap()).map_err(failure)?,
        size,
        preview,
        frames: 0,
    };
    backend
        .wait(None, Instant::now() + TIMEOUT, |s| s.shm.is_some() && s.manager.is_some() && s.output.is_some())
        .map_err(|err| failure(format!("need wl_shm, HEADLESS-1 and zwlr_screencopy_manager_v1 ({err})")))?;
    H264ScreenCapturer::from_opened(
        OpenedBackend {
            backend: Box::new(backend),
            display,
            coordinate_space: DisplayCoordinateSpace::Logical,
            initial_source_size: size,
        },
        max_width,
        fps,
    )
}

impl Screencopy {
    fn wait(
        &mut self,
        cancel: Option<&AtomicBool>,
        deadline: Instant,
        done: impl Fn(&State) -> bool,
    ) -> Result<(), PlatformError> {
        loop {
            if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err(failure("cancelled"));
            }
            if Instant::now() >= deadline {
                return Err(failure("timed out"));
            }
            self.queue.dispatch_pending(&mut self.state).map_err(failure)?;
            if let Some(err) = self.state.error {
                return Err(failure(err));
            }
            if done(&self.state) {
                return Ok(());
            }
            let Some(guard) = self.queue.prepare_read() else { continue };
            let fd = guard.connection_fd().as_raw_fd();
            match self.queue.flush() {
                Ok(()) => {}
                Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                    poll_fd_io_cancellable(fd, libc::POLLOUT, deadline, cancel).map_err(failure)?;
                    continue;
                }
                Err(err) => return Err(failure(err)),
            }
            poll_fd_io_cancellable(fd, libc::POLLIN, deadline, cancel).map_err(failure)?;
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => return Err(failure(err)),
            }
        }
    }

    fn copy(&mut self, cancel: Option<&AtomicBool>) -> Result<CapturedFrame, PlatformError> {
        let deadline = Instant::now() + TIMEOUT;
        self.state.ready = false;
        self.state.layout = None;
        self.state.inverted = false;
        let qh = self.queue.handle();
        let frame =
            self.state.manager.as_ref().unwrap().capture_output(1, self.state.output.as_ref().unwrap(), &qh, ());
        self.wait(cancel, deadline, |s| s.layout.is_some())?;
        let (format, width, height, stride) = self.state.layout.unwrap();
        if self.size != (width, height) || stride < width * 4 || stride > width * 4 + 4096 {
            return Err(failure("invalid stride or changed output dimensions"));
        }
        let swap = match format {
            Format::Xrgb8888 | Format::Argb8888 => true,
            Format::Xbgr8888 | Format::Abgr8888 => false,
            _ => return Err(failure(format!("unsupported pixel format {format:?}"))),
        };
        let bytes = stride
            .checked_mul(height)
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| failure("invalid buffer size"))?;
        self.storage.set_len(bytes as u64).map_err(failure)?;
        let pool = self.state.shm.as_ref().unwrap().create_pool(self.storage.as_fd(), bytes, &qh, ());
        let buffer = pool.create_buffer(0, width as i32, height as i32, stride as i32, format, &qh, ());
        pool.destroy();
        frame.copy(&buffer);
        self.wait(cancel, deadline, |s| s.ready)?;
        frame.destroy();
        buffer.destroy();
        let rgba = read_rgba(&self.storage, width, height, stride, swap, self.state.inverted)?;
        self.preview.publish(width, height, &rgba);
        self.frames += 1;
        Ok(CapturedFrame { width: width as usize, height: height as usize, rgba, updated_display: None, generation: 0 })
    }
}

impl CaptureBackend for Screencopy {
    fn backend_name(&self) -> &'static str {
        "wlr-screencopy"
    }
    fn capture_rgba(&mut self, cancel: Option<&AtomicBool>) -> Result<CapturedFrame, PlatformError> {
        if self.state.error.is_some() {
            return Err(failure("capture stopped"));
        }
        let result = self.copy(cancel);
        if result.is_err() {
            self.stop();
        }
        result
    }
    fn stop(&mut self) {
        self.state.error = Some("capture stopped");
    }
    fn source_frames_received(&self) -> Option<u64> {
        Some(self.frames)
    }
}

fn read_rgba(
    storage: &File,
    width: u32,
    height: u32,
    stride: u32,
    swap: bool,
    inverted: bool,
) -> Result<Vec<u8>, PlatformError> {
    let mut rgba = vec![0; (width * height * 4) as usize];
    for (y, row) in rgba.chunks_exact_mut(width as usize * 4).enumerate() {
        let source = if inverted { height as usize - 1 - y } else { y };
        storage.read_exact_at(row, source as u64 * u64::from(stride)).map_err(failure)?;
        for pixel in row.as_chunks_mut::<4>().0 {
            if cfg!(target_endian = "big") {
                pixel.reverse();
            }
            if swap {
                pixel.swap(0, 2);
            }
            pixel[3] = 255;
        }
    }

    Ok(rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_respects_byte_order_padding_and_inverted_rows() {
        let file = tempfile::tempfile().unwrap();
        for (i, value) in [0x00112233_u32, 0, 0xff445566].iter().enumerate() {
            file.write_all_at(&value.to_ne_bytes(), 4 * i as u64).unwrap();
        }
        assert_eq!(read_rgba(&file, 1, 2, 8, true, true).unwrap(), [0x44, 0x55, 0x66, 255, 0x11, 0x22, 0x33, 255]);
        assert_eq!(read_rgba(&file, 1, 2, 8, false, false).unwrap(), [0x33, 0x22, 0x11, 255, 0x66, 0x55, 0x44, 255]);
    }
}
