//! The default colour camera, open only for the lifetime of a preview.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Imaging::BitmapSize;
use windows::Media::Capture::Frames::{MediaFrameReader, MediaFrameReaderStartStatus, MediaFrameSourceKind};
use windows::Media::Capture::{
    MediaCapture, MediaCaptureInitializationSettings, MediaCaptureMemoryPreference, MediaCaptureSharingMode,
    MediaStreamType, StreamingCaptureMode,
};
use windows::Media::MediaProperties::MediaEncodingSubtypes;
use windows::Storage::Streams::Buffer;
use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG};
use windows::Win32::System::WinRT::IBufferByteAccess;
use windows::core::{Interface, Result};

pub struct Frame {
    pub width: u32,
    pub height: u32,
    buffer: Buffer,
    access: IBufferByteAccess,
}

impl Frame {
    fn new(width: u32, height: u32) -> Result<Self> {
        let buffer = Buffer::Create(width * height * 4)?;
        Ok(Self { width, height, access: buffer.cast()?, buffer })
    }

    pub fn pixels(&self) -> Result<&[u8]> {
        let len = self.buffer.Length()?;
        if len != self.width * self.height * 4 { return Err(E_INVALIDARG.into()); }
        // This private buffer is written synchronously only on the UI thread, between borrows.
        let ptr = unsafe { self.access.Buffer()? };
        if ptr.is_null() { return Err(E_FAIL.into()); }
        Ok(unsafe { std::slice::from_raw_parts(ptr, len as usize) })
    }
}

struct Camera(MediaCapture);

impl Drop for Camera {
    fn drop(&mut self) {
        let _ = self.0.Close();
    }
}

pub struct Stream {
    reader: MediaFrameReader,
    token: i64,
    ready: Arc<AtomicBool>,
    _camera: Camera,
    frame: Frame,
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.reader.RemoveFrameArrived(self.token);
        let _ = self.reader.Close();
    }
}

// Keep the source aspect ratio, but don't copy a full HD frame for a small tab.
fn preview_size(w: u32, h: u32) -> Result<BitmapSize> {
    if w < 2 || h < 2 { return Err(E_INVALIDARG.into()); }
    let longest = w.max(h);
    let even = |n| ((u64::from(n) * u64::from(longest.min(480)) / u64::from(longest)) as u32 & !1).max(2);
    Ok(BitmapSize { Width: even(w), Height: even(h) })
}

// Initialize on the UI apartment for the Windows consent dialog. Never wait on it.
pub async fn start(tx: crate::events::EventSender) -> Result<Stream> {
    let settings = MediaCaptureInitializationSettings::new()?;
    settings.SetStreamingCaptureMode(StreamingCaptureMode::Video)?;
    settings.SetSharingMode(MediaCaptureSharingMode::SharedReadOnly)?;
    settings.SetMemoryPreference(MediaCaptureMemoryPreference::Cpu)?;
    let camera = Camera(MediaCapture::new()?);
    camera.0.InitializeWithSettingsAsync(&settings)?.await?;
    let source = camera.0.FrameSources()?.into_iter().filter_map(|pair| {
        let source = pair.Value().ok()?;
        let info = source.Info().ok()?;
        if info.SourceKind().ok()? != MediaFrameSourceKind::Color { return None; }
        let rank = match info.MediaStreamType().ok()? {
            MediaStreamType::VideoPreview => 0,
            MediaStreamType::VideoRecord => 1,
            _ => return None,
        };
        Some((rank, source))
    }).min_by_key(|(rank, _)| *rank).ok_or(E_FAIL)?.1;
    let format = source.CurrentFormat()?.VideoFormat()?;
    let size = preview_size(format.Width()?, format.Height()?)?;
    let frame = Frame::new(size.Width, size.Height)?;
    let reader = camera.0.CreateFrameReaderWithSubtypeAndSizeAsync(&source, &MediaEncodingSubtypes::Bgra8()?, size)?.await?;
    let ready = Arc::new(AtomicBool::new(false));
    let flag = ready.clone();
    let clock = Instant::now();
    let due = std::sync::Mutex::new(Duration::ZERO);
    let token = reader.FrameArrived(&TypedEventHandler::new(move |_, _| {
        // Leave at most one wakeup pending. The UI always takes the newest frame.
        let Ok(mut next) = due.try_lock() else { return Ok(()) };
        if !flag.load(Ordering::Relaxed) && frame_due(&mut next, clock.elapsed()) {
            flag.store(true, Ordering::Relaxed);
            tx.send(crate::events::AppEvent::MirrorFrame);
        }
        Ok(())
    }))?;
    let stream = Stream { reader, token, ready, _camera: camera, frame };
    if stream.reader.StartAsync()?.await? != MediaFrameReaderStartStatus::Success {
        return Err(E_FAIL.into());
    }
    Ok(stream)
}

fn acquired_frame<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        // windows-rs maps a successful null reference to an error with S_OK.
        Err(error) if error.code() == windows::Win32::Foundation::S_OK => Ok(None),
        other => other.map(Some),
    }
}

fn frame_due(due: &mut Duration, now: Duration) -> bool {
    const INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 30);
    // Follow the cadence through small timing variations, never catch up after a stall.
    if now + Duration::from_millis(3) < *due { return false; }
    if now > *due + Duration::from_millis(8) { *due = now; }
    *due += INTERVAL;
    true
}

impl Stream {
    fn next(&mut self) -> Result<Option<&Frame>> {
        if !self.ready.swap(false, Ordering::Relaxed) { return Ok(None); }
        let Some(reference) = acquired_frame(self.reader.TryAcquireLatestFrame())? else { return Ok(None) };
        let result = self.copy(&reference);
        let _ = reference.Close();
        result?;
        Ok(Some(&self.frame))
    }

    fn copy(&mut self, reference: &windows::Media::Capture::Frames::MediaFrameReference) -> Result<()> {
        let bitmap = reference.VideoMediaFrame()?.SoftwareBitmap()?;
        let result = bitmap.CopyToBuffer(&self.frame.buffer);
        let _ = bitmap.Close();
        result
    }
}

enum State {
    Opening(Pin<Box<dyn Future<Output = Result<Stream>>>>),
    Running(Stream),
}

pub struct Preview {
    state: State,
    last: Instant,
}

impl Preview {
    pub fn new(start: impl Future<Output = Result<Stream>> + 'static) -> Self {
        Self { state: State::Opening(Box::pin(start)), last: Instant::now() }
    }

    pub fn has_frame(&self) -> bool {
        matches!(&self.state, State::Running(s) if s.ready.load(Ordering::Relaxed))
    }

    pub fn next(&mut self) -> Result<Option<&Frame>> {
        if self.last.elapsed() > Duration::from_secs(10) { return Err(E_FAIL.into()); }
        if let State::Opening(future) = &mut self.state {
            let Poll::Ready(stream) = future.as_mut().poll(&mut Context::from_waker(Waker::noop())) else { return Ok(None) };
            self.state = State::Running(stream?);
            self.last = Instant::now();
        }
        let State::Running(stream) = &mut self.state else { return Ok(None) };
        let frame = stream.next()?;
        if frame.is_some() { self.last = Instant::now(); }
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_uses_the_windows_buffer_without_a_second_pixel_copy() -> Result<()> {
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        {
            let frame = Frame::new(2, 2)?;
            let ptr = unsafe { frame.access.Buffer()? };
            assert!(!ptr.is_null());
            unsafe { ptr.write_bytes(42, 16) };
            frame.buffer.SetLength(16)?;
            let bytes = frame.pixels()?;
            assert_eq!(bytes, &[42; 16]);
            assert_eq!(bytes.as_ptr(), ptr.cast_const());
            frame.buffer.SetLength(12)?;
            assert!(frame.pixels().is_err());
        }
        unsafe { CoUninitialize() };
        Ok(())
    }

    #[test]
    fn limit_fast_cameras_without_halving_a_jittery_30_fps_stream() {
        for fps in [15, 30, 60, 120] {
            let mut due = Duration::ZERO;
            let accepted = (0..fps * 10).filter(|&i| {
                let at = Duration::from_micros(i * 1_000_000 / fps + (i % 2) * 1200);
                frame_due(&mut due, at)
            }).count();
            assert_eq!(accepted, fps.min(30) as usize * 10);
        }
        let mut due = Duration::ZERO;
        assert!(frame_due(&mut due, Duration::from_secs(2)));
        assert!(!frame_due(&mut due, Duration::from_millis(2001)));
    }

    #[test]
    fn missing_frame_is_not_an_error() {
        assert_eq!(acquired_frame::<()>(Err(windows::core::Error::empty())).unwrap(), None);
    }

    #[test]
    fn acquired_frame_is_returned() {
        assert_eq!(acquired_frame(Ok(7)).unwrap(), Some(7));
    }

    #[test]
    fn acquisition_errors_propagate() {
        for code in [windows::Win32::Foundation::E_ACCESSDENIED, E_FAIL] {
            assert_eq!(acquired_frame::<()>(Err(code.into())).unwrap_err().code(), code);
        }
    }

    #[test]
    fn preview_dimensions_are_even_bounded_and_keep_the_camera_shape() {
        for (w, h, expected) in [(1920, 1080, (480, 270)), (640, 480, (480, 360)), (480, 640, (360, 480)), (321, 241, (320, 240))] {
            let s = preview_size(w, h).unwrap();
            assert_eq!((s.Width, s.Height), expected);
        }
        assert!(preview_size(0, 480).is_err());
    }

    #[test]
    fn a_camera_that_stops_answering_times_out() {
        let mut preview = Preview::new(std::future::pending());
        preview.last -= Duration::from_secs(11);
        assert!(preview.next().is_err());
    }
}
