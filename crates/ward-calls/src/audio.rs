//! Runtime-loaded Linux audio capture, Opus encoding/decoding, and playback bridge.
//!
//! Uses `dlopen` against `libopus.so.0` and `libpulse-simple.so.0` (with subprocess
//! fallback to `pw-record`/`pw-play` or `parec`/`pacat`) so Ward-Rust requires zero
//! additional compile-time C libraries and works seamlessly across native packages,
//! Flatpak (`--socket=pulseaudio`), AppImage, and headless test environments.

use std::ffi::{CString, c_char, c_int, c_void};
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::media::{MediaFrame, MediaTrackKind};

const SAMPLE_RATE: i32 = 48_000;
const CAPTURE_CHANNELS: usize = 1;
const PLAYBACK_CHANNELS: usize = 2;
const FRAME_SAMPLES: usize = 960; // 20 ms at 48 kHz
const MAX_DECODE_SAMPLES: usize = 5_760; // 120 ms max Opus frame at 48 kHz
const OPUS_APPLICATION_VOIP: c_int = 2048;

#[cfg(unix)]
const RTLD_LAZY: c_int = 1;
#[cfg(unix)]
const RTLD_LOCAL: c_int = 0;

#[cfg(unix)]
unsafe extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
}

/// Handle to running capture + playback threads for an active call.
pub struct AudioBridge {
    stop: Arc<AtomicBool>,
    capture_thread: Option<thread::JoinHandle<()>>,
    playback_thread: Option<thread::JoinHandle<()>>,
}

impl AudioBridge {
    /// Start microphone capture + speaker playback threads if audio libs/servers are available.
    /// Degrades gracefully to a no-op if `WARD_NO_AUDIO=1` is set or no sound server / `libopus`
    /// is reachable (e.g. headless CI or unit tests).
    pub fn start<F>(
        mic_device: String,
        speaker_device: String,
        muted: Arc<AtomicBool>,
        mic_gain_bits: Arc<AtomicU32>,
        speaker_gain_bits: Arc<AtomicU32>,
        mut frame_rx: mpsc::Receiver<MediaFrame>,
        send_opus: F,
    ) -> Option<Self>
    where
        F: Fn(u64, Vec<u8>) -> bool + Send + 'static,
    {
        if std::env::var_os("WARD_NO_AUDIO").is_some_and(|v| v == "1" || v == "true") {
            return None;
        }

        let opus = match OpusLib::load() {
            Some(lib) => Arc::new(lib),
            None => {
                tracing::warn!("libopus.so.0 not found; call audio encoding/decoding disabled");
                return None;
            }
        };

        let stop = Arc::new(AtomicBool::new(false));

        // Capture thread (mic -> Opus -> MediaSession)
        let stop_cap = Arc::clone(&stop);
        let opus_cap = Arc::clone(&opus);
        let capture_thread = thread::Builder::new()
            .name("ward-audio-cap".into())
            .spawn(move || {
                run_capture_loop(
                    opus_cap,
                    mic_device,
                    stop_cap,
                    muted,
                    mic_gain_bits,
                    send_opus,
                );
            })
            .ok();

        // Playback thread (MediaSession -> Opus -> speaker)
        let stop_play = Arc::clone(&stop);
        let opus_play = Arc::clone(&opus);
        let playback_thread = thread::Builder::new()
            .name("ward-audio-play".into())
            .spawn(move || {
                run_playback_loop(
                    opus_play,
                    speaker_device,
                    stop_play,
                    speaker_gain_bits,
                    &mut frame_rx,
                );
            })
            .ok();

        Some(Self {
            stop,
            capture_thread,
            playback_thread,
        })
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.capture_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.playback_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for AudioBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Detach threads rather than blocking an async runtime worker on Drop.
        let _ = self.capture_thread.take();
        let _ = self.playback_thread.take();
    }
}

// ---------------------------------------------------------------------------
// Dynamic libopus bindings
// ---------------------------------------------------------------------------

type OpusEncoderCreateFn =
    unsafe extern "C" fn(fs: i32, channels: c_int, application: c_int, error: *mut c_int) -> *mut c_void;
type OpusEncodeFn = unsafe extern "C" fn(
    st: *mut c_void,
    pcm: *const i16,
    frame_size: c_int,
    data: *mut u8,
    max_data_bytes: i32,
) -> i32;
type OpusEncoderDestroyFn = unsafe extern "C" fn(st: *mut c_void);

type OpusDecoderCreateFn =
    unsafe extern "C" fn(fs: i32, channels: c_int, error: *mut c_int) -> *mut c_void;
type OpusDecodeFn = unsafe extern "C" fn(
    st: *mut c_void,
    data: *const u8,
    len: i32,
    pcm: *mut i16,
    frame_size: c_int,
    decode_fec: c_int,
) -> c_int;
type OpusDecoderDestroyFn = unsafe extern "C" fn(st: *mut c_void);

pub(crate) struct OpusLib {
    _handle: *mut c_void,
    encoder_create: OpusEncoderCreateFn,
    encode: OpusEncodeFn,
    encoder_destroy: OpusEncoderDestroyFn,
    decoder_create: OpusDecoderCreateFn,
    decode: OpusDecodeFn,
    decoder_destroy: OpusDecoderDestroyFn,
}

unsafe impl Send for OpusLib {}
unsafe impl Sync for OpusLib {}

impl Drop for OpusLib {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            if !self._handle.is_null() {
                dlclose(self._handle);
            }
        }
    }
}

impl OpusLib {
    #[cfg(unix)]
    pub(crate) fn load() -> Option<Self> {
        let mut handle = std::ptr::null_mut();
        for name in ["libopus.so.0", "libopus.so"] {
            let Ok(cname) = CString::new(name) else {
                continue;
            };
            handle = unsafe { dlopen(cname.as_ptr(), RTLD_LAZY | RTLD_LOCAL) };
            if !handle.is_null() {
                break;
            }
        }
        if handle.is_null() {
            return None;
        }
        unsafe {
            let sym = |n: &str| -> Option<*mut c_void> {
                let cn = CString::new(n).ok()?;
                let ptr = dlsym(handle, cn.as_ptr());
                (!ptr.is_null()).then_some(ptr)
            };
            let (
                Some(ec),
                Some(en),
                Some(ed),
                Some(dc),
                Some(de),
                Some(dd),
            ) = (
                sym("opus_encoder_create"),
                sym("opus_encode"),
                sym("opus_encoder_destroy"),
                sym("opus_decoder_create"),
                sym("opus_decode"),
                sym("opus_decoder_destroy"),
            )
            else {
                dlclose(handle);
                return None;
            };
            Some(Self {
                _handle: handle,
                encoder_create: std::mem::transmute::<*mut c_void, OpusEncoderCreateFn>(ec),
                encode: std::mem::transmute::<*mut c_void, OpusEncodeFn>(en),
                encoder_destroy: std::mem::transmute::<*mut c_void, OpusEncoderDestroyFn>(ed),
                decoder_create: std::mem::transmute::<*mut c_void, OpusDecoderCreateFn>(dc),
                decode: std::mem::transmute::<*mut c_void, OpusDecodeFn>(de),
                decoder_destroy: std::mem::transmute::<*mut c_void, OpusDecoderDestroyFn>(dd),
            })
        }
    }

    #[cfg(not(unix))]
    pub(crate) fn load() -> Option<Self> {
        None
    }

    pub(crate) fn create_encoder(&self, sample_rate: i32, channels: i32) -> Option<OpusEncoder<'_>> {
        let mut err: c_int = 0;
        let ptr = unsafe {
            (self.encoder_create)(sample_rate, channels as c_int, OPUS_APPLICATION_VOIP, &mut err)
        };
        if ptr.is_null() || err != 0 {
            return None;
        }
        Some(OpusEncoder { lib: self, ptr })
    }

    pub(crate) fn create_decoder(&self, sample_rate: i32, channels: i32) -> Option<OpusDecoder<'_>> {
        let mut err: c_int = 0;
        let ptr = unsafe { (self.decoder_create)(sample_rate, channels as c_int, &mut err) };
        if ptr.is_null() || err != 0 {
            return None;
        }
        Some(OpusDecoder { lib: self, ptr })
    }
}

pub(crate) struct OpusEncoder<'a> {
    lib: &'a OpusLib,
    ptr: *mut c_void,
}

impl OpusEncoder<'_> {
    pub(crate) fn encode(&mut self, pcm: &[i16], frame_size: usize, out: &mut [u8]) -> Option<usize> {
        let n = unsafe {
            (self.lib.encode)(
                self.ptr,
                pcm.as_ptr(),
                frame_size as c_int,
                out.as_mut_ptr(),
                out.len() as i32,
            )
        };
        (n > 0).then_some(n as usize)
    }
}

impl Drop for OpusEncoder<'_> {
    fn drop(&mut self) {
        unsafe {
            (self.lib.encoder_destroy)(self.ptr);
        }
    }
}

pub(crate) struct OpusDecoder<'a> {
    lib: &'a OpusLib,
    ptr: *mut c_void,
}

impl OpusDecoder<'_> {
    pub(crate) fn decode(&mut self, data: &[u8], pcm_out: &mut [i16], max_frame_size: usize) -> Option<usize> {
        let n = unsafe {
            (self.lib.decode)(
                self.ptr,
                data.as_ptr(),
                data.len() as i32,
                pcm_out.as_mut_ptr(),
                max_frame_size as c_int,
                0,
            )
        };
        (n > 0).then_some(n as usize)
    }
}

impl Drop for OpusDecoder<'_> {
    fn drop(&mut self) {
        unsafe {
            (self.lib.decoder_destroy)(self.ptr);
        }
    }
}

// ---------------------------------------------------------------------------
// Dynamic libpulse-simple bindings + CLI fallback
// ---------------------------------------------------------------------------

#[repr(C)]
struct PaSampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct PaBufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

const PA_SAMPLE_S16LE: c_int = 3;
const PA_STREAM_PLAYBACK: c_int = 1;
const PA_STREAM_RECORD: c_int = 2;

type PaSimpleNewFn = unsafe extern "C" fn(
    server: *const c_char,
    name: *const c_char,
    dir: c_int,
    dev: *const c_char,
    stream_name: *const c_char,
    ss: *const PaSampleSpec,
    map: *const c_void,
    attr: *const PaBufferAttr,
    error: *mut c_int,
) -> *mut c_void;
type PaSimpleReadFn =
    unsafe extern "C" fn(s: *mut c_void, data: *mut c_void, bytes: usize, error: *mut c_int) -> c_int;
type PaSimpleWriteFn = unsafe extern "C" fn(
    s: *mut c_void,
    data: *const c_void,
    bytes: usize,
    error: *mut c_int,
) -> c_int;
type PaSimpleFreeFn = unsafe extern "C" fn(s: *mut c_void);

struct PulseSimpleLib {
    _handle: *mut c_void,
    new: PaSimpleNewFn,
    read: PaSimpleReadFn,
    write: PaSimpleWriteFn,
    free: PaSimpleFreeFn,
}

impl Drop for PulseSimpleLib {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            if !self._handle.is_null() {
                dlclose(self._handle);
            }
        }
    }
}

impl PulseSimpleLib {
    #[cfg(unix)]
    fn load() -> Option<Self> {
        let mut handle = std::ptr::null_mut();
        for name in ["libpulse-simple.so.0", "libpulse-simple.so"] {
            let Ok(cname) = CString::new(name) else {
                continue;
            };
            handle = unsafe { dlopen(cname.as_ptr(), RTLD_LAZY | RTLD_LOCAL) };
            if !handle.is_null() {
                break;
            }
        }
        if handle.is_null() {
            return None;
        }
        unsafe {
            let sym = |n: &str| -> Option<*mut c_void> {
                let cn = CString::new(n).ok()?;
                let ptr = dlsym(handle, cn.as_ptr());
                (!ptr.is_null()).then_some(ptr)
            };
            let (Some(n), Some(r), Some(w), Some(f)) = (
                sym("pa_simple_new"),
                sym("pa_simple_read"),
                sym("pa_simple_write"),
                sym("pa_simple_free"),
            ) else {
                dlclose(handle);
                return None;
            };
            Some(Self {
                _handle: handle,
                new: std::mem::transmute::<*mut c_void, PaSimpleNewFn>(n),
                read: std::mem::transmute::<*mut c_void, PaSimpleReadFn>(r),
                write: std::mem::transmute::<*mut c_void, PaSimpleWriteFn>(w),
                free: std::mem::transmute::<*mut c_void, PaSimpleFreeFn>(f),
            })
        }
    }

    #[cfg(not(unix))]
    fn load() -> Option<Self> {
        None
    }

    fn open_stream(
        &self,
        dir: c_int,
        channels: u8,
        device: &str,
        stream_name: &str,
        frag_bytes: u32,
    ) -> Option<*mut c_void> {
        let app = CString::new("Ward").ok()?;
        let sname = CString::new(stream_name).ok()?;
        let dev_c = (!device.is_empty()).then(|| CString::new(device).ok()).flatten();
        let ss = PaSampleSpec {
            format: PA_SAMPLE_S16LE,
            rate: SAMPLE_RATE as u32,
            channels,
        };
        let attr = PaBufferAttr {
            maxlength: u32::MAX,
            tlength: if dir == PA_STREAM_PLAYBACK {
                frag_bytes.saturating_mul(3)
            } else {
                u32::MAX
            },
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: if dir == PA_STREAM_RECORD {
                frag_bytes
            } else {
                u32::MAX
            },
        };
        let mut err: c_int = 0;
        let ptr = unsafe {
            (self.new)(
                std::ptr::null(),
                app.as_ptr(),
                dir,
                dev_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                sname.as_ptr(),
                &ss,
                std::ptr::null(),
                &attr,
                &mut err,
            )
        };
        (!ptr.is_null()).then_some(ptr)
    }
}

enum AudioInput {
    Pulse { lib: PulseSimpleLib, stream: *mut c_void },
    Process { child: Child },
}

impl AudioInput {
    fn open(device: &str) -> Option<Self> {
        let frag_bytes = (FRAME_SAMPLES * CAPTURE_CHANNELS * 2) as u32;
        if let Some(lib) = PulseSimpleLib::load() {
            if let Some(stream) = lib.open_stream(
                PA_STREAM_RECORD,
                CAPTURE_CHANNELS as u8,
                device,
                "Voice Call Mic",
                frag_bytes,
            ) {
                return Some(Self::Pulse { lib, stream });
            }
            if !device.is_empty()
                && let Some(stream) = lib.open_stream(
                    PA_STREAM_RECORD,
                    CAPTURE_CHANNELS as u8,
                    "",
                    "Voice Call Mic",
                    frag_bytes,
                )
            {
                return Some(Self::Pulse { lib, stream });
            }
        }
        // Fallback to pw-record or parec CLI
        for (bin, args) in [
            (
                "pw-record",
                vec![
                    "--format=s16",
                    "--rate=48000",
                    "--channels=1",
                    "--latency=20ms",
                    "-",
                ],
            ),
            (
                "parec",
                vec![
                    "--format=s16le",
                    "--rate=48000",
                    "--channels=1",
                    "--latency-msec=20",
                ],
            ),
        ] {
            if let Ok(child) = Command::new(bin)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            {
                return Some(Self::Process { child });
            }
        }
        None
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> bool {
        match self {
            Self::Pulse { lib, stream } => {
                let mut err: c_int = 0;
                let rc = unsafe {
                    (lib.read)(
                        *stream,
                        buf.as_mut_ptr().cast::<c_void>(),
                        buf.len(),
                        &mut err,
                    )
                };
                rc == 0
            }
            Self::Process { child } => child
                .stdout
                .as_mut()
                .is_some_and(|out| out.read_exact(buf).is_ok()),
        }
    }
}

impl Drop for AudioInput {
    fn drop(&mut self) {
        match self {
            Self::Pulse { lib, stream } => unsafe {
                (lib.free)(*stream);
            },
            Self::Process { child } => {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

enum AudioOutput {
    Pulse { lib: PulseSimpleLib, stream: *mut c_void },
    Process { child: Child },
}

impl AudioOutput {
    fn open(device: &str) -> Option<Self> {
        let frag_bytes = (FRAME_SAMPLES * PLAYBACK_CHANNELS * 2) as u32;
        if let Some(lib) = PulseSimpleLib::load() {
            if let Some(stream) = lib.open_stream(
                PA_STREAM_PLAYBACK,
                PLAYBACK_CHANNELS as u8,
                device,
                "Voice Call Audio",
                frag_bytes,
            ) {
                return Some(Self::Pulse { lib, stream });
            }
            if !device.is_empty()
                && let Some(stream) = lib.open_stream(
                    PA_STREAM_PLAYBACK,
                    PLAYBACK_CHANNELS as u8,
                    "",
                    "Voice Call Audio",
                    frag_bytes,
                )
            {
                return Some(Self::Pulse { lib, stream });
            }
        }
        for (bin, args) in [
            (
                "pw-play",
                vec![
                    "--format=s16",
                    "--rate=48000",
                    "--channels=2",
                    "--latency=20ms",
                    "-",
                ],
            ),
            (
                "pacat",
                vec![
                    "--playback",
                    "--format=s16le",
                    "--rate=48000",
                    "--channels=2",
                    "--latency-msec=20",
                ],
            ),
        ] {
            if let Ok(child) = Command::new(bin)
                .args(&args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                return Some(Self::Process { child });
            }
        }
        None
    }

    fn write_all(&mut self, buf: &[u8]) -> bool {
        match self {
            Self::Pulse { lib, stream } => {
                let mut err: c_int = 0;
                let rc = unsafe {
                    (lib.write)(
                        *stream,
                        buf.as_ptr().cast::<c_void>(),
                        buf.len(),
                        &mut err,
                    )
                };
                rc == 0
            }
            Self::Process { child } => child
                .stdin
                .as_mut()
                .is_some_and(|inp| inp.write_all(buf).is_ok()),
        }
    }
}

impl Drop for AudioOutput {
    fn drop(&mut self) {
        match self {
            Self::Pulse { lib, stream } => unsafe {
                (lib.free)(*stream);
            },
            Self::Process { child } => {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Capture & playback worker loops
// ---------------------------------------------------------------------------

fn apply_gain(samples: &mut [i16], gain: f32) {
    if (gain - 1.0).abs() < 0.005 {
        return;
    }
    let g = gain.clamp(0.0, 4.0);
    for s in samples.iter_mut() {
        let v = (*s as f32 * g).round();
        *s = v.clamp(i16::MIN as f32, i16::MAX as f32) as i16;
    }
}

fn run_capture_loop<F>(
    opus: Arc<OpusLib>,
    mic_device: String,
    stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    mic_gain_bits: Arc<AtomicU32>,
    send_opus: F,
) where
    F: Fn(u64, Vec<u8>) -> bool,
{
    let Some(mut encoder) = opus.create_encoder(SAMPLE_RATE, CAPTURE_CHANNELS as i32) else {
        tracing::warn!("failed to initialize Opus encoder");
        return;
    };
    let Some(mut input) = AudioInput::open(&mic_device) else {
        tracing::warn!("no Linux audio capture backend available; microphone capture disabled");
        return;
    };

    let mut raw_bytes = vec![0u8; FRAME_SAMPLES * CAPTURE_CHANNELS * 2];
    let mut pcm = vec![0i16; FRAME_SAMPLES * CAPTURE_CHANNELS];
    let mut encoded = vec![0u8; 4000];
    let started = Instant::now();
    let mut frame_index: u64 = 0;

    while !stop.load(Ordering::Relaxed) {
        if !input.read_exact(&mut raw_bytes) {
            tracing::debug!("audio capture stream ended");
            break;
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        frame_index = frame_index.wrapping_add(1);
        if muted.load(Ordering::Relaxed) {
            continue;
        }
        for (dst, chunk) in pcm.iter_mut().zip(raw_bytes.chunks_exact(2)) {
            *dst = i16::from_le_bytes([chunk[0], chunk[1]]);
        }
        let gain = f32::from_bits(mic_gain_bits.load(Ordering::Relaxed));
        apply_gain(&mut pcm, gain);

        if let Some(len) = encoder.encode(&pcm, FRAME_SAMPLES, &mut encoded) {
            let ts_us = frame_index
                .saturating_mul(20_000)
                .max(started.elapsed().as_micros() as u64);
            if !send_opus(ts_us, encoded[..len].to_vec()) {
                break;
            }
        }
    }
}

fn run_playback_loop(
    opus: Arc<OpusLib>,
    speaker_device: String,
    stop: Arc<AtomicBool>,
    speaker_gain_bits: Arc<AtomicU32>,
    frame_rx: &mut mpsc::Receiver<MediaFrame>,
) {
    let Some(mut decoder) = opus.create_decoder(SAMPLE_RATE, PLAYBACK_CHANNELS as i32) else {
        tracing::warn!("failed to initialize Opus decoder");
        return;
    };
    let mut output: Option<AudioOutput> = None;
    let mut open_attempted = false;
    let mut pcm = vec![0i16; MAX_DECODE_SAMPLES * PLAYBACK_CHANNELS];
    let mut raw_bytes = Vec::with_capacity(FRAME_SAMPLES * PLAYBACK_CHANNELS * 2);

    while !stop.load(Ordering::Relaxed) {
        match frame_rx.try_recv() {
            Ok(frame) => {
                if frame.kind != MediaTrackKind::Audio || frame.data.is_empty() {
                    continue;
                }
                if !open_attempted {
                    open_attempted = true;
                    output = AudioOutput::open(&speaker_device);
                    if output.is_none() {
                        tracing::warn!(
                            "no Linux audio playback backend available; speaker output disabled"
                        );
                    }
                }
                let Some(out) = output.as_mut() else {
                    continue;
                };
                if let Some(samples_per_ch) =
                    decoder.decode(&frame.data, &mut pcm, MAX_DECODE_SAMPLES)
                {
                    let total = samples_per_ch * PLAYBACK_CHANNELS;
                    let gain = f32::from_bits(speaker_gain_bits.load(Ordering::Relaxed));
                    apply_gain(&mut pcm[..total], gain);
                    raw_bytes.clear();
                    for &s in &pcm[..total] {
                        raw_bytes.extend_from_slice(&s.to_le_bytes());
                    }
                    if !out.write_all(&raw_bytes) {
                        tracing::debug!("audio playback stream ended");
                        break;
                    }
                }
            }
            Err(mpsc::error::TryRecvError::Empty) => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(mpsc::error::TryRecvError::Disconnected) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_encode_decode_roundtrip() {
        let Some(lib) = OpusLib::load() else {
            // Skip cleanly on systems without libopus.so.0
            return;
        };
        let mut enc = lib.create_encoder(SAMPLE_RATE, 1).expect("opus encoder");
        let mut dec = lib.create_decoder(SAMPLE_RATE, 2).expect("opus decoder");

        // 20ms 440Hz sine wave at 48kHz mono
        let mut pcm_in = vec![0i16; FRAME_SAMPLES];
        for (i, sample) in pcm_in.iter_mut().enumerate() {
            let t = i as f32 / SAMPLE_RATE as f32;
            *sample = ((2.0 * std::f32::consts::PI * 440.0 * t).sin() * 12000.0) as i16;
        }
        let mut packet = vec![0u8; 4000];
        let n = enc
            .encode(&pcm_in, FRAME_SAMPLES, &mut packet)
            .expect("encode opus frame");
        assert!(n > 2);

        let mut pcm_out = vec![0i16; MAX_DECODE_SAMPLES * 2];
        let decoded = dec
            .decode(&packet[..n], &mut pcm_out, MAX_DECODE_SAMPLES)
            .expect("decode opus frame");
        assert_eq!(decoded, FRAME_SAMPLES);
    }
}
