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
use windows::Storage::Streams::{Buffer, DataReader};
use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG};
use windows::core::Result;

pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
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
    buffer: Buffer,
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
pub async fn start() -> Result<Stream> {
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
    let bytes = size.Width * size.Height * 4;
    let buffer = Buffer::Create(bytes)?;
    let frame = Frame { width: size.Width, height: size.Height, pixels: vec![0; bytes as usize] };
    let reader = camera.0.CreateFrameReaderWithSubtypeAndSizeAsync(&source, &MediaEncodingSubtypes::Bgra8()?, size)?.await?;
    let ready = Arc::new(AtomicBool::new(false));
    let flag = ready.clone();
    let token = reader.FrameArrived(&TypedEventHandler::new(move |_, _| {
        flag.store(true, Ordering::Relaxed);
        Ok(())
    }))?;
    let stream = Stream { reader, token, ready, _camera: camera, buffer, frame };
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
        let result = bitmap.CopyToBuffer(&self.buffer);
        let _ = bitmap.Close();
        result?;
        let data = DataReader::FromBuffer(&self.buffer)?;
        data.ReadBytes(&mut self.frame.pixels)?;
        data.DetachBuffer()?;
        Ok(())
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

    // The panel's timer polls only while visible. Late completions have no path back to a closed tab.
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
