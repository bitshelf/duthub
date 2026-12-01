//! 30 fps `FFmpeg` MJPEG preview sampler for inline desktop monitor streaming.
//!
//! Spawns `ffmpeg` reading a running `Capture` HTTP MPEG-TS endpoint at 30 fps
//! and encodes JPEG frames at the stream's native resolution, extracts complete
//! SOI..EOI frames on a background reader thread, and stores the latest frame in
//! memory for non-blocking `media.frame` RPC pulls. The preview deliberately
//! does not downscale: the monitor is expected to show the HDMI source at the
//! resolution negotiated by the capture stream.

use std::io::Read;
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;

use duthub_core::util::{read_unpoisoned, write_unpoisoned};

const MAX_MJPEG_BUFFER_BYTES: usize = 8 * 1024 * 1024;
/// Preview cadence and scaling. Keep the stream resolution intact so sharp text
/// on the HDMI source is not blurred by a forced 640x360 downscale.
const PREVIEW_FILTER: &str = "fps=30";
/// Low-latency input probing, mirroring the external ffplay preview path in
/// [`crate::capture`]. `FFmpeg`'s defaults (5 MB / 5 s) make the sampler wait for
/// its full analysis window before emitting the first decoded JPEG from the
/// live MPEG-TS stream.
const PREVIEW_PROBESIZE: &str = "131072";
const PREVIEW_ANALYZEDURATION: &str = "750000";

/// Build the `ffmpeg` argument list for the preview sampler.
///
/// The probe limits must precede `-i`; otherwise ffmpeg applies its defaults to
/// the live MPEG-TS input and delays the first frame by seconds.
#[must_use]
fn preview_args(stream_url: &str) -> Vec<String> {
    vec![
        "-hide_banner".to_owned(),
        "-loglevel".to_owned(),
        "error".to_owned(),
        "-fflags".to_owned(),
        "nobuffer".to_owned(),
        "-flags".to_owned(),
        "low_delay".to_owned(),
        "-probesize".to_owned(),
        PREVIEW_PROBESIZE.to_owned(),
        "-analyzeduration".to_owned(),
        PREVIEW_ANALYZEDURATION.to_owned(),
        "-i".to_owned(),
        stream_url.to_owned(),
        "-an".to_owned(),
        "-vf".to_owned(),
        PREVIEW_FILTER.to_owned(),
        "-f".to_owned(),
        "image2pipe".to_owned(),
        "-vcodec".to_owned(),
        "mjpeg".to_owned(),
        "-q:v".to_owned(),
        "6".to_owned(),
        "pipe:1".to_owned(),
    ]
}

/// Single decoded JPEG frame metadata and encoded JPEG payload held by [`PreviewFrameSampler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewFrame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub jpeg_bytes: Vec<u8>,
}

/// Live 30 fps `FFmpeg` MJPEG sampler attached to one `Capture` HTTP-TS stream.
pub struct PreviewFrameSampler {
    url: String,
    latest: Arc<RwLock<Option<PreviewFrame>>>,
    stop: Arc<AtomicBool>,
    child: Option<Child>,
    reader_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for PreviewFrameSampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let seq = read_unpoisoned(&self.latest)
            .as_ref()
            .map_or(0, |frame| frame.seq);
        f.debug_struct("PreviewFrameSampler")
            .field("url", &self.url)
            .field("latest_seq", &seq)
            .field("stopped", &self.stop.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl PreviewFrameSampler {
    /// Start sampling `stream_url` at 30 fps using `ffmpeg_path`.
    pub fn start(ffmpeg_path: &Path, stream_url: &str) -> Result<Self, String> {
        let mut child = crate::capture::command(ffmpeg_path)
            .args(preview_args(stream_url))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| format!("failed to start 30 fps preview sampler: {err}"))?;

        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| "preview sampler stdout unavailable".to_owned())?;
        let stderr = child.stderr.take();

        let latest = Arc::new(RwLock::new(None));
        let stop = Arc::new(AtomicBool::new(false));

        let stderr_stop = Arc::clone(&stop);
        let stderr_thread = stderr.and_then(|mut pipe| {
            std::thread::Builder::new()
                .name("duthub-media-sampler-err".to_owned())
                .spawn(move || {
                    let mut sink = [0u8; 2048];
                    while !stderr_stop.load(Ordering::Relaxed) {
                        match pipe.read(&mut sink) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                    }
                })
                .ok()
        });

        let reader_latest = Arc::clone(&latest);
        let reader_stop = Arc::clone(&stop);
        let reader_thread = std::thread::Builder::new()
            .name("duthub-media-sampler".to_owned())
            .spawn(move || {
                let mut acc: Vec<u8> = Vec::with_capacity(64 * 1024);
                let mut buf = vec![0u8; 32 * 1024].into_boxed_slice();
                let mut seq = 0u64;
                while !reader_stop.load(Ordering::Relaxed) {
                    match stdout.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            acc.extend_from_slice(&buf[..n]);
                            while let Some(jpeg) = take_next_jpeg_frame(&mut acc) {
                                seq += 1;
                                let (width, height) = jpeg_dimensions(&jpeg).unwrap_or((0, 0));
                                *write_unpoisoned(&reader_latest) = Some(PreviewFrame {
                                    seq,
                                    width,
                                    height,
                                    jpeg_bytes: jpeg,
                                });
                            }
                            if acc.len() > MAX_MJPEG_BUFFER_BYTES {
                                acc.clear();
                            }
                        }
                    }
                }
                reader_stop.store(true, Ordering::Release);
            })
            .map_err(|err| format!("failed to spawn preview sampler reader: {err}"))?;

        Ok(Self {
            url: stream_url.to_owned(),
            latest,
            stop,
            child: Some(child),
            reader_thread: Some(reader_thread),
            stderr_thread,
        })
    }

    /// Stream URL this sampler reads from.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Return `true` while the sampler reader loop is still alive.
    #[must_use]
    pub fn is_running(&self) -> bool {
        !self.stop.load(Ordering::Acquire)
    }

    /// Return the latest frame unless it is exactly the one the client already
    /// has. A recreated sampler restarts `seq` at 1; treating only `seq >
    /// after_seq` as new would stall the preview on that reset.
    #[must_use]
    pub fn latest_after(&self, after_seq: u64) -> Option<PreviewFrame> {
        let guard = read_unpoisoned(&self.latest);
        let frame = guard.as_ref()?;
        (frame.seq != after_seq).then(|| frame.clone())
    }
}

impl Drop for PreviewFrameSampler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Extract the next complete JPEG frame delimited by SOI (`0xFF 0xD8`) and EOI (`0xFF 0xD9`).
#[must_use]
pub fn take_next_jpeg_frame(buffer: &mut Vec<u8>) -> Option<Vec<u8>> {
    let soi = buffer.windows(2).position(|pair| pair == [0xFF, 0xD8])?;
    if soi > 0 {
        buffer.drain(..soi);
    }
    let eoi_rel = buffer[2..]
        .windows(2)
        .position(|pair| pair == [0xFF, 0xD9])?;
    let end = 2 + eoi_rel + 2;
    let frame = buffer[..end].to_vec();
    buffer.drain(..end);
    Some(frame)
}

/// Parse baseline/progressive JPEG dimensions (`SOF0` `0xC0` / `SOF2` `0xC2`) from frame bytes.
#[must_use]
pub fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 3 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        // Standalone markers (TEM, RST0..RST7, SOI, EOI).
        if marker == 0x01 || (0xD0..=0xD9).contains(&marker) {
            if marker == 0xD9 {
                break;
            }
            continue;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let segment_len = usize::from(u16::from_be_bytes([bytes[i], bytes[i + 1]]));
        if segment_len < 2 || i + segment_len > bytes.len() {
            break;
        }
        // SOF0..=SOF3, SOF5..=SOF7, SOF9..=SOF11, SOF13..=SOF15 encode height/width at +3..+7.
        if matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        ) && segment_len >= 7
        {
            let height = u32::from(u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]));
            let width = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
            if width > 0 && height > 0 {
                return Some((width, height));
            }
        }
        i += segment_len;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_mjpeg_frames_and_parses_sof0_dimensions() {
        let mut buf = vec![0x00, 0x11]; // leading garbage before SOI
        // Minimal SOI + SOF0 (640x360) + EOI
        buf.extend_from_slice(&[
            0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x01, 0x68, 0x02, 0x80, 0x01, 0x01, 0x11,
            0x00, 0xFF, 0xD9, 0xFF, 0xD8, 0x01,
        ]);
        let frame = take_next_jpeg_frame(&mut buf).expect("extract complete frame");
        assert_eq!(jpeg_dimensions(&frame), Some((640, 360)));
        assert_eq!(buf, vec![0xFF, 0xD8, 0x01]);
        assert_eq!(take_next_jpeg_frame(&mut buf), None);
    }

    #[test]
    fn preview_filter_keeps_the_stream_resolution() {
        assert!(PREVIEW_FILTER.contains("fps=30"));
        assert!(
            !PREVIEW_FILTER.contains("scale="),
            "preview must not downscale the capture stream: {PREVIEW_FILTER}"
        );
    }

    #[test]
    fn preview_args_set_low_latency_probes_before_input() {
        let args = preview_args("http://127.0.0.1:9/live/test.ts");
        let input = args.iter().position(|arg| arg == "-i").expect("input arg");
        let probe = args
            .iter()
            .position(|arg| arg == "-probesize")
            .expect("probesize arg");
        let analyzed = args
            .iter()
            .position(|arg| arg == "-analyzeduration")
            .expect("analyzeduration arg");
        assert!(probe < input, "-probesize must precede -i");
        assert!(analyzed < input, "-analyzeduration must precede -i");
        assert_eq!(
            args.get(probe + 1).map(String::as_str),
            Some(PREVIEW_PROBESIZE)
        );
        assert_eq!(
            args.get(analyzed + 1).map(String::as_str),
            Some(PREVIEW_ANALYZEDURATION)
        );
    }

    fn sampler_with_latest(frame: PreviewFrame) -> PreviewFrameSampler {
        PreviewFrameSampler {
            url: "http://127.0.0.1:9/live/test.ts".to_owned(),
            latest: Arc::new(RwLock::new(Some(frame))),
            stop: Arc::new(AtomicBool::new(false)),
            child: None,
            reader_thread: None,
            stderr_thread: None,
        }
    }

    #[test]
    fn latest_after_survives_a_sampler_restart() {
        let sampler = sampler_with_latest(PreviewFrame {
            seq: 3,
            width: 1,
            height: 1,
            jpeg_bytes: vec![0xFF, 0xD8, 0xFF, 0xD9],
        });
        assert!(sampler.latest_after(3).is_none(), "same frame is not new");
        assert_eq!(
            sampler.latest_after(100).map(|frame| frame.seq),
            Some(3),
            "a restarted sampler with a lower seq must still deliver"
        );
        assert_eq!(sampler.latest_after(0).map(|frame| frame.seq), Some(3));
    }
}
