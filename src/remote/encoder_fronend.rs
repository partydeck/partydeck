use std::{
    collections::HashMap,
    os::fd::RawFd,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};


use std::{
    num::NonZeroUsize,
    os::fd::BorrowedFd,
    slice,
};
use bytes::Bytes;

use anyhow::{Context, bail};

use image::{ColorType, RgbImage, codecs::jpeg::JpegEncoder, imageops::FilterType};

use nix::sys::mman::{MapFlags, ProtFlags, mmap, munmap};

use crate::{audio_video::{pipewire::PipewireID, pipewire_video::{DmaBufFrame, PipewireInstanceVideo, PipewireVideoListener}}, remote::encoder_backend::{EncoderOptions, HwEncodeSession}};
use anyhow::Result;

static ENCODER_ID_COUNTER: AtomicU64 = AtomicU64::new(0);


/// Callback receives encoded H.264 packet data as &[u8].
/// The data is valid only during the callback; copy if needed.
/// Arguments: (packet_data, pts_90khz, is_keyframe)
pub type EncoderCallback = Box<dyn FnMut(&[u8], i64, bool) + Send + Sync + 'static>;

struct EncoderInner {
    callbacks: Arc<Mutex<HashMap<u64, EncoderCallback>>>,
    keyframe_requested: Arc<AtomicBool>,
    _encoder_thread: JoinHandle<()>,
}

pub struct EncoderRegistry {
    pw_ref: PipewireInstanceVideo,
    encoders: Arc<Mutex<HashMap<PipewireID, EncoderInner>>>,
}

impl EncoderRegistry {
    pub fn new(pw_ref: &PipewireInstanceVideo) -> Self {
        Self {
            pw_ref: pw_ref.clone(),
            encoders: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Register a WebRTC consumer for a PipeWire stream.
    /// Callback receives (packet_data, pts_90khz, is_keyframe).
    pub fn listen(&self, pw_id: PipewireID, callback: EncoderCallback) -> Result<EncoderReference> {
        let encoder_id = ENCODER_ID_COUNTER.fetch_add(1, Ordering::SeqCst);

        let mut map = self.encoders.lock().unwrap();
        let inner = map.entry(pw_id).or_insert_with(|| {
            let (latest_frame_tx, latest_frame_rx) = mpsc::sync_channel::<()>(1);
            let callbacks: Arc<Mutex<HashMap<u64, EncoderCallback>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let keyframe_requested = Arc::new(AtomicBool::new(false));

            let latest_frame_tx_clone = latest_frame_tx.clone();
            let pw_listener = PipewireVideoListener::new(
                self.pw_ref.clone(),
                pw_id,
                Box::new(move || {
                    let _ = latest_frame_tx_clone.try_send(());
                }),
            );

            
            let encoder_thread = thread::spawn({
                let callbacks = callbacks.clone();
                let keyframe = keyframe_requested.clone();
                move || {
                    if let Err(e) = encoder_thread_inner(
                        pw_listener,
                        latest_frame_rx,
                        callbacks,
                        keyframe,
                        EncoderOptions::default(),
                    ) {
                        eprintln!("encoder {pw_id} failed: {e:#}");
                    }
                }
            });

            EncoderInner {
                callbacks,
                keyframe_requested,
                _encoder_thread: encoder_thread,
            }
        });

        inner.keyframe_requested.swap(true, Ordering::Relaxed);
        inner.callbacks.lock().unwrap().insert(encoder_id, callback);

        Ok(EncoderReference {
            registry: self.encoders.clone(),
            pw_id,
            encoder_id,
        })
    }
}

pub struct EncoderReference {
    registry: Arc<Mutex<HashMap<PipewireID, EncoderInner>>>,
    pw_id: PipewireID,
    encoder_id: u64,
}

impl Drop for EncoderReference {
    fn drop(&mut self) {
        let mut map = self.registry.lock().unwrap();
        if let Some(inner) = map.get_mut(&self.pw_id) {
            inner.callbacks.lock().unwrap().remove(&self.encoder_id);
            if inner.callbacks.lock().unwrap().is_empty() {
                map.remove(&self.pw_id);
            }
        }
    }
}

/// Encoder thread: receives frame notifications, reads latest frame from stream, encodes to H.264.
/// Runs on a dedicated thread to avoid blocking PipeWire or WebRTC.
fn encoder_thread_inner(
    stream: PipewireVideoListener,
    frame_rx: mpsc::Receiver<()>,
    callbacks: Arc<Mutex<HashMap<u64, EncoderCallback>>>,
    keyframe_requested: Arc<AtomicBool>,
    mut opts: EncoderOptions,
) -> Result<()> {
    if opts.bitrate_bps == 0 {
        opts.bitrate_bps = 2_000_000;
    }
    let mut session: Option<HwEncodeSession> = None;

    // Just only log errors every 10s
    let mut last_err = std::time::Instant::now() - Duration::from_secs(10);

    let frame_recv_arc = stream.stream().context("Stream doesn't exist")?;

    while frame_rx.recv().is_ok() {
        // Read latest frame from PipeWire stream state
        // I just assume dmabuf is still valid if we get it here.
        let Some(frame)=
            &frame_recv_arc.read().ok().context("Failed to read")?.latest_frame else {
                anyhow::bail!("No latest frame")
            };

        let mut force_idr = keyframe_requested.swap(false, Ordering::Relaxed);

        // Recreate session if resolution changed
        if !session
            .as_ref()
            .is_some_and(|s| s.width == frame.width && s.height == frame.height)
        {
            session.take();
            match HwEncodeSession::new(&opts, frame.width, frame.height, frame.offset, frame.stride)
            {
                Ok(s) => {
                    session = Some(s);
                    force_idr = true;
                },
                Err(e) => {
                    if last_err.elapsed() > Duration::from_secs(5) {
                        eprintln!("encoder hw setup failed: {e:#}");
                        last_err = std::time::Instant::now();
                    }
                    continue;
                }
            }
        }

        let Some(sess) = session.as_mut() else {
            continue;
        };

        // Encode the frame (fd consumed by FrameData::drop in encode)
        match sess.encode(frame, force_idr) {
            Ok(packets) => {
                for (data, pts, is_keyframe) in packets {
                    let mut cbs = callbacks.lock().unwrap();
                    for cb in cbs.values_mut() {
                        cb(&data, pts, is_keyframe);
                    }
                }
            }
            Err(e) => {
                if last_err.elapsed() > Duration::from_secs(5) {
                    eprintln!("encode error: {e:#}");
                    last_err = std::time::Instant::now();
                }
                session = None;
            }
        }
    }
    Ok(())
}




pub fn dmabuf_bgrx_to_jpeg(frame: &DmaBufFrame) -> Result<Bytes> {
    let width = frame.width;
    let height = frame.height;

    if width == 0 || height == 0 {
        bail!("image dimensions must be non-zero");
    }

    let width_usize = width as usize;
    let height_usize = height as usize;

    let row_bytes = width_usize
        .checked_mul(4)
        .context("input row size overflow")?;

    let stride = usize::try_from(frame.stride).context("stride must be non-negative")?;

    if stride < row_bytes {
        bail!("stride is smaller than width * 4");
    }

    let input_len = stride
        .checked_mul(height_usize)
        .context("input image size overflow")?;

    let map_len = NonZeroUsize::new(input_len).context("cannot mmap an empty image")?;

    let borrowed_fd = unsafe { BorrowedFd::borrow_raw(frame.fd as RawFd) };

    let mapped = unsafe {
        mmap(
            None,
            map_len,
            ProtFlags::PROT_READ,
            MapFlags::MAP_SHARED,
            borrowed_fd,
            frame.offset as i64,
        )
    }
    .context("mmap dmabuf")?;

    // Copy and swizzle BGRX -> RGB while the dmabuf is mapped.
    let rgb_bytes = unsafe {
        let bgrx = mapped.as_ptr() as *const u8;

        let mut rgb = Vec::with_capacity(
            width_usize
                .checked_mul(height_usize)
                .and_then(|size| size.checked_mul(3))
                .context("RGB image size overflow")?,
        );

        for y in 0..height_usize {
            let row = slice::from_raw_parts(bgrx.add(y * stride), row_bytes);

            for pixel in row.chunks_exact(4) {
                rgb.push(pixel[2]); // R
                rgb.push(pixel[1]); // G
                rgb.push(pixel[0]); // B
            }
        }

        munmap(mapped, input_len).context("munmap dmabuf")?;

        rgb
    };

    let image =
        RgbImage::from_raw(width, height, rgb_bytes).context("invalid RGB image dimensions")?;

    // Do not upscale. If either dimension is larger than 512,
    // scale the image so its largest dimension becomes 512.
    let largest_dimension = width.max(height);

    let (output_width, output_height) = if largest_dimension > 512 {
        let scale = 512.0 / largest_dimension as f64;

        let output_width = ((width as f64 * scale).round() as u32).max(1);
        let output_height = ((height as f64 * scale).round() as u32).max(1);

        (output_width, output_height)
    } else {
        (width, height)
    };

    let resized = if output_width == width && output_height == height {
        image
    } else {
        image::imageops::resize(&image, output_width, output_height, FilterType::Triangle)
    };

    let mut jpeg = Vec::new();

    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, 40);

    encoder
        .encode(
            resized.as_raw(),
            resized.width(),
            resized.height(),
            ColorType::Rgb8.into(),
        )
        .context("encode JPEG")?;

    Ok(Bytes::from(jpeg))
}