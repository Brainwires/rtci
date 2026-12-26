//! Microphone and speakers through `cpal` (CoreAudio, WASAPI, ALSA).
//!
//! The device callbacks run on the operating system's real-time audio threads. They do three
//! things only: convert the device's samples to or from mono `f32`, move them through a
//! wait-free single-producer single-consumer ring ([`rtrb`]), and store a few atomics. They
//! never allocate, lock, log or block; resampling, echo cancellation and the codec run on the
//! call's own audio thread, which talks to the rings through [`Microphone`] and [`Speaker`].
//!
//! A device that disappears mid-call (unplugged, the default changed under a pinned device)
//! is reported by `cpal`'s error callback into an atomic; the next [`AudioSource::read`] or
//! [`AudioSink::write`] returns an error and the call drops the device. Nothing panics.

use std::str::FromStr as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::Duration;

use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{FromSample, SampleFormat, SizedSample};

use crate::MediaError;
use crate::source::{AudioSink, AudioSource, DeviceInfo};

/// How long to wait for the device thread to open a stream.
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);

/// State shared between a stream's callbacks and its owner.
#[derive(Default)]
struct Shared {
    /// The device reported an error that ends the stream.
    failed: AtomicBool,
    /// Samples the ring could not take (input) or did not have (output).
    xruns: AtomicU32,
    /// The device-side latency the last callback reported, in microseconds.
    latency_us: AtomicU32,
    /// The largest callback so far, in sample times.
    max_callback: AtomicUsize,
    /// Tells the thread that owns the stream to drop it.
    stop: AtomicBool,
}

fn device_error(e: cpal::Error) -> MediaError {
    match e.kind() {
        cpal::ErrorKind::PermissionDenied => MediaError::PermissionDenied,
        cpal::ErrorKind::DeviceNotAvailable | cpal::ErrorKind::HostUnavailable => {
            MediaError::NoDevice
        }
        _ => MediaError::Device(e.to_string()),
    }
}

/// Whether a stream error ends the stream (a reroute of the default device does not).
fn is_fatal(e: &cpal::Error) -> bool {
    !matches!(
        e.kind(),
        cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied
    )
}

fn list(devices: impl Iterator<Item = cpal::Device>) -> Vec<DeviceInfo> {
    devices
        .filter_map(|d| {
            let id = d.id().ok()?.to_string();
            let name = d
                .description()
                .map(|desc| desc.name().to_owned())
                .unwrap_or_else(|_| id.clone());
            Some(DeviceInfo { id, name })
        })
        .collect()
}

/// The microphones (and other inputs) the system has. Empty when there are none or the audio
/// host is unavailable.
pub fn input_devices() -> Vec<DeviceInfo> {
    cpal::default_host()
        .input_devices()
        .map(|d| list(d))
        .unwrap_or_default()
}

/// The speakers (and other outputs) the system has.
pub fn output_devices() -> Vec<DeviceInfo> {
    cpal::default_host()
        .output_devices()
        .map(|d| list(d))
        .unwrap_or_default()
}

/// The device with `id` (as [`DeviceInfo::id`]), or the system default for `None`.
fn find(id: Option<&str>, input: bool) -> Result<cpal::Device, MediaError> {
    let host = cpal::default_host();
    let device = match id {
        Some(id) => {
            let id = cpal::DeviceId::from_str(id).map_err(|_| MediaError::NoDevice)?;
            host.device_by_id(&id)
        }
        None if input => host.default_input_device(),
        None => host.default_output_device(),
    };
    device.ok_or(MediaError::NoDevice)
}

/// Build the stream on a thread of its own and keep it there until `shared.stop`: a `cpal`
/// stream need not be `Send`, and this way [`Microphone`] and [`Speaker`] are whatever the
/// host does.
fn own_stream<F>(name: &str, shared: Arc<Shared>, build: F) -> Result<StreamOwner, MediaError>
where
    F: FnOnce() -> Result<cpal::Stream, MediaError> + Send + 'static,
{
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), MediaError>>(1);
    let stop = shared.clone();
    let thread = std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let stream = match build().and_then(|s| s.play().map(|()| s).map_err(device_error)) {
                Ok(stream) => {
                    let _ = ready_tx.send(Ok(()));
                    stream
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            while !shared.stop.load(Ordering::Relaxed) {
                std::thread::park_timeout(Duration::from_millis(200));
            }
            drop(stream);
        })
        .map_err(|e| MediaError::Device(format!("audio thread: {e}")))?;
    let owner = StreamOwner {
        shared: stop,
        thread: Some(thread),
    };
    match ready_rx.recv_timeout(OPEN_TIMEOUT) {
        Ok(Ok(())) => Ok(owner),
        Ok(Err(e)) => Err(e),
        Err(_) => {
            // Still opening: do not wait for it when the owner drops.
            let mut owner = owner;
            owner.thread = None;
            Err(MediaError::Device(
                "the audio device did not open in time".into(),
            ))
        }
    }
}

/// The thread that holds a stream. Dropping it closes the stream and waits for that, so the
/// same device can be opened again right away.
struct StreamOwner {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for StreamOwner {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// A microphone: mono samples at the device's rate.
pub struct Microphone {
    rx: rtrb::Consumer<f32>,
    rate: u32,
    name: String,
    shared: Arc<Shared>,
    _owner: StreamOwner,
}

impl Microphone {
    /// Open the input device with `id`, or the default one. On macOS the first use asks the
    /// user for microphone access.
    pub fn open(id: Option<&str>) -> Result<Self, MediaError> {
        let device = find(id, true)?;
        let name = device
            .description()
            .map(|d| d.name().to_owned())
            .unwrap_or_else(|_| "Microphone".to_owned());
        let supported = device.default_input_config().map_err(device_error)?;
        let rate = supported.sample_rate();
        let channels = usize::from(supported.channels()).max(1);
        let format = supported.sample_format();
        let config = supported.config();
        // Half a second: far more than the audio thread ever leaves unread.
        let (tx, rx) = rtrb::RingBuffer::<f32>::new(rate as usize / 2);
        let shared = Arc::new(Shared::default());
        let cb_shared = shared.clone();
        let owner = own_stream("mic-stream", shared.clone(), move || match format {
            SampleFormat::F32 => input_stream::<f32>(&device, config, channels, tx, cb_shared),
            SampleFormat::I16 => input_stream::<i16>(&device, config, channels, tx, cb_shared),
            SampleFormat::U16 => input_stream::<u16>(&device, config, channels, tx, cb_shared),
            SampleFormat::I32 => input_stream::<i32>(&device, config, channels, tx, cb_shared),
            other => Err(MediaError::Format(format!(
                "microphone sample format {other:?}"
            ))),
        })?;
        Ok(Self {
            rx,
            rate,
            name,
            shared,
            _owner: owner,
        })
    }

    /// The device's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Samples lost because the reader was too slow.
    pub fn overruns(&self) -> u32 {
        self.shared.xruns.load(Ordering::Relaxed)
    }
}

fn push_input_frames<T>(data: &[T], channels: usize, tx: &mut rtrb::Producer<f32>, shared: &Shared)
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = channels.max(1);
    let mut lost = 0u32;
    for frame in data.chunks_exact(channels) {
        let mut sum = 0f32;
        for &s in frame {
            sum += f32::from_sample_(s);
        }
        if tx.push(sum / channels as f32).is_err() {
            lost += 1;
        }
    }
    if lost > 0 {
        shared.xruns.fetch_add(lost, Ordering::Relaxed);
    }
}

fn read_ring(
    rx: &mut rtrb::Consumer<f32>,
    shared: &Shared,
    name: &str,
    out: &mut Vec<f32>,
) -> Result<(), MediaError> {
    if shared.failed.load(Ordering::Relaxed) {
        return Err(MediaError::Device(format!("{name} went away")));
    }
    let n = rx.slots();
    if let Ok(chunk) = rx.read_chunk(n) {
        let (a, b) = chunk.as_slices();
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        chunk.commit_all();
    }
    Ok(())
}

fn input_stream<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    channels: usize,
    mut tx: rtrb::Producer<f32>,
    shared: Arc<Shared>,
) -> Result<cpal::Stream, MediaError>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let err_shared = shared.clone();
    device
        .build_input_stream::<T, _, _>(
            config,
            move |data: &[T], info: &cpal::InputCallbackInfo| {
                // Real-time thread: no allocation, no locks.
                let ts = info.timestamp();
                let latency = ts.callback.duration_since(ts.capture);
                shared
                    .latency_us
                    .store(latency.as_micros().min(1_000_000) as u32, Ordering::Relaxed);
                push_input_frames(data, channels, &mut tx, &shared);
            },
            move |e| {
                if is_fatal(&e) {
                    err_shared.failed.store(true, Ordering::Relaxed);
                }
            },
            None,
        )
        .map_err(device_error)
}

impl AudioSource for Microphone {
    fn sample_rate(&self) -> u32 {
        self.rate
    }

    fn read(&mut self, out: &mut Vec<f32>) -> Result<(), MediaError> {
        read_ring(&mut self.rx, &self.shared, &self.name, out)
    }

    fn latency(&self) -> Duration {
        Duration::from_micros(u64::from(self.shared.latency_us.load(Ordering::Relaxed)))
    }
}

/// Speakers: mono samples at the device's rate, copied to every output channel.
pub struct Speaker {
    tx: rtrb::Producer<f32>,
    capacity: usize,
    rate: u32,
    name: String,
    shared: Arc<Shared>,
    _owner: StreamOwner,
}

impl Speaker {
    /// Open the output device with `id`, or the default one.
    pub fn open(id: Option<&str>) -> Result<Self, MediaError> {
        let device = find(id, false)?;
        let name = device
            .description()
            .map(|d| d.name().to_owned())
            .unwrap_or_else(|_| "Speakers".to_owned());
        let supported = device.default_output_config().map_err(device_error)?;
        let rate = supported.sample_rate();
        let channels = usize::from(supported.channels()).max(1);
        let format = supported.sample_format();
        let config = supported.config();
        let capacity = rate as usize / 2;
        let (tx, rx) = rtrb::RingBuffer::<f32>::new(capacity);
        let shared = Arc::new(Shared::default());
        let cb_shared = shared.clone();
        let owner = own_stream("speaker-stream", shared.clone(), move || match format {
            SampleFormat::F32 => output_stream::<f32>(&device, config, channels, rx, cb_shared),
            SampleFormat::I16 => output_stream::<i16>(&device, config, channels, rx, cb_shared),
            SampleFormat::U16 => output_stream::<u16>(&device, config, channels, rx, cb_shared),
            SampleFormat::I32 => output_stream::<i32>(&device, config, channels, rx, cb_shared),
            other => Err(MediaError::Format(format!(
                "speaker sample format {other:?}"
            ))),
        })?;
        Ok(Self {
            tx,
            capacity,
            rate,
            name,
            shared,
            _owner: owner,
        })
    }

    /// The device's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Sample times the device played silence because nothing was queued.
    pub fn underruns(&self) -> u32 {
        self.shared.xruns.load(Ordering::Relaxed)
    }
}

fn pop_output_frames<T>(
    data: &mut [T],
    channels: usize,
    rx: &mut rtrb::Consumer<f32>,
    shared: &Shared,
) where
    T: SizedSample + FromSample<f32>,
{
    let channels = channels.max(1);
    let frames = data.len() / channels;
    shared.max_callback.fetch_max(frames, Ordering::Relaxed);
    let mut missing = 0u32;
    for frame in data.chunks_exact_mut(channels) {
        let v = match rx.pop() {
            Ok(v) => v,
            Err(_) => {
                missing += 1;
                0.0
            }
        };
        let s = T::from_sample_(v);
        for out in frame {
            *out = s;
        }
    }
    if missing > 0 {
        shared.xruns.fetch_add(missing, Ordering::Relaxed);
    }
}

fn write_ring(
    tx: &mut rtrb::Producer<f32>,
    shared: &Shared,
    name: &str,
    samples: &[f32],
) -> Result<(), MediaError> {
    if shared.failed.load(Ordering::Relaxed) {
        return Err(MediaError::Device(format!("{name} went away")));
    }
    let n = samples.len().min(tx.slots());
    if let Ok(chunk) = tx.write_chunk_uninit(n) {
        let written = chunk.fill_from_iter(samples[..n].iter().copied());
        debug_assert_eq!(written, n);
    }
    Ok(())
}

fn target_queue_samples(rate: u32, max_callback: usize) -> usize {
    let rate = rate as usize;
    (2 * max_callback + rate / 100).clamp(rate * 30 / 1000, rate / 5)
}

fn output_stream<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    channels: usize,
    mut rx: rtrb::Consumer<f32>,
    shared: Arc<Shared>,
) -> Result<cpal::Stream, MediaError>
where
    T: SizedSample + FromSample<f32>,
{
    let err_shared = shared.clone();
    device
        .build_output_stream::<T, _, _>(
            config,
            move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
                // Real-time thread: no allocation, no locks.
                let ts = info.timestamp();
                let latency = ts.playback.duration_since(ts.callback);
                shared
                    .latency_us
                    .store(latency.as_micros().min(1_000_000) as u32, Ordering::Relaxed);
                pop_output_frames(data, channels, &mut rx, &shared);
            },
            move |e| {
                if is_fatal(&e) {
                    err_shared.failed.store(true, Ordering::Relaxed);
                }
            },
            None,
        )
        .map_err(device_error)
}

impl AudioSink for Speaker {
    fn sample_rate(&self) -> u32 {
        self.rate
    }

    fn queued(&self) -> usize {
        self.capacity.saturating_sub(self.tx.slots())
    }

    /// Enough for two of the device's callbacks plus 10 ms of slack for the audio thread's
    /// own cadence, at least 30 ms and at most 200 ms.
    fn target_queue(&self) -> usize {
        target_queue_samples(self.rate, self.shared.max_callback.load(Ordering::Relaxed))
    }

    fn write(&mut self, samples: &[f32]) -> Result<(), MediaError> {
        write_ring(&mut self.tx, &self.shared, &self.name, samples)
    }

    fn latency(&self) -> Duration {
        Duration::from_micros(u64::from(self.shared.latency_us.load(Ordering::Relaxed)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_downmix_and_overrun_counter_tracking() {
        let (mut tx, mut rx) = rtrb::RingBuffer::<f32>::new(4);
        let shared = Shared::default();

        // Stereo input: 3 frames -> average of each (L, R) pair.
        let stereo = [0.2f32, 0.6, -0.4, 0.4, 1.0, 0.0];
        push_input_frames(&stereo, 2, &mut tx, &shared);
        assert_eq!(shared.xruns.load(Ordering::Relaxed), 0);

        // Push 3 more mono frames into ring with only 1 slot remaining -> 2 overruns!
        let extra = [0.5f32, 0.25, 0.75];
        push_input_frames(&extra, 1, &mut tx, &shared);
        assert_eq!(shared.xruns.load(Ordering::Relaxed), 2);

        let mut out = Vec::new();
        read_ring(&mut rx, &shared, "test-mic", &mut out).expect("read succeeds");
        assert_eq!(out.len(), 4);
        assert!((out[0] - 0.4).abs() < 1e-6);
        assert!((out[1] - 0.0).abs() < 1e-6);
        assert!((out[2] - 0.5).abs() < 1e-6);
        assert!((out[3] - 0.5).abs() < 1e-6);

        // Device failure propagates as MediaError::Device on read.
        shared.failed.store(true, Ordering::Relaxed);
        let err = read_ring(&mut rx, &shared, "test-mic", &mut out).unwrap_err();
        assert!(matches!(err, MediaError::Device(msg) if msg.contains("test-mic")));
    }

    #[test]
    fn output_upmix_max_callback_and_underrun_counter_tracking() {
        let capacity = 8;
        let (mut tx, mut rx) = rtrb::RingBuffer::<f32>::new(capacity);
        let shared = Shared::default();

        // Queue 3 mono samples.
        write_ring(&mut tx, &shared, "test-spk", &[0.25, -0.5, 0.75]).expect("write succeeds");
        assert_eq!(capacity - tx.slots(), 3);

        // Device callback asks for 5 stereo frames (10 interleaved samples) -> 2 underruns!
        let mut stereo_out = vec![99.0f32; 10];
        pop_output_frames(&mut stereo_out, 2, &mut rx, &shared);
        assert_eq!(shared.max_callback.load(Ordering::Relaxed), 5);
        assert_eq!(shared.xruns.load(Ordering::Relaxed), 2);
        assert_eq!(
            stereo_out,
            vec![0.25, 0.25, -0.5, -0.5, 0.75, 0.75, 0.0, 0.0, 0.0, 0.0]
        );

        // Smaller callback does not shrink max_callback.
        let mut small_out = vec![1.0f32; 4];
        pop_output_frames(&mut small_out, 2, &mut rx, &shared);
        assert_eq!(shared.max_callback.load(Ordering::Relaxed), 5);
        assert_eq!(shared.xruns.load(Ordering::Relaxed), 4);
        assert_eq!(small_out, vec![0.0, 0.0, 0.0, 0.0]);

        // Device failure propagates as MediaError::Device on write.
        shared.failed.store(true, Ordering::Relaxed);
        let err = write_ring(&mut tx, &shared, "test-spk", &[0.1]).unwrap_err();
        assert!(matches!(err, MediaError::Device(msg) if msg.contains("test-spk")));
    }

    #[test]
    fn ring_buffer_wraparound_preserves_exact_samples_and_zero_xruns() {
        let (mut tx, mut rx) = rtrb::RingBuffer::<f32>::new(16);
        let shared = Shared::default();
        let mut drained = Vec::new();
        let mut expected = Vec::new();

        // Write 10 samples and drain 10 samples across 50 rounds -> wraps ring >30 times.
        for round in 0..50usize {
            let batch: Vec<f32> = (0..10).map(|i| ((round * 10 + i) as f32) * 0.001).collect();
            expected.extend_from_slice(&batch);
            push_input_frames(&batch, 1, &mut tx, &shared);
            read_ring(&mut rx, &shared, "wrap-mic", &mut drained).expect("read ok");
        }
        assert_eq!(shared.xruns.load(Ordering::Relaxed), 0);
        assert_eq!(drained, expected);
    }

    #[test]
    fn target_queue_clamps_bounds_and_i16_conversion_round_trips() {
        // 48 kHz: min = 30 ms (1440), max = 200 ms (9600).
        assert_eq!(target_queue_samples(48_000, 0), 1_440);
        assert_eq!(target_queue_samples(48_000, 1_000), 2_480);
        assert_eq!(target_queue_samples(48_000, 20_000), 9_600);

        // Verify i16 input/output sample conversion through ring buffer.
        let (mut tx, mut rx) = rtrb::RingBuffer::<f32>::new(8);
        let shared = Shared::default();
        let in_i16: [i16; 4] = [16_384, 16_384, -16_384, -16_384];
        push_input_frames(&in_i16, 2, &mut tx, &shared);
        let mut out_i16 = [0i16; 4];
        pop_output_frames(&mut out_i16, 2, &mut rx, &shared);
        assert_eq!(shared.xruns.load(Ordering::Relaxed), 0);
        for (a, b) in in_i16.iter().zip(out_i16.iter()) {
            assert!((i32::from(*a) - i32::from(*b)).abs() <= 2);
        }
    }

    #[test]
    fn lock_free_spsc_concurrent_stress_preserves_sample_count_plus_xruns() {
        const TOTAL_SAMPLES: usize = 20_000;
        let (mut tx, mut rx) = rtrb::RingBuffer::<f32>::new(256);
        let shared = Arc::new(Shared::default());
        let prod_shared = shared.clone();

        let producer = std::thread::spawn(move || {
            let mut batch = [0.0f32; 64];
            let mut produced = 0usize;
            while produced < TOTAL_SAMPLES {
                let n = (TOTAL_SAMPLES - produced).min(batch.len());
                for (i, slot) in batch[..n].iter_mut().enumerate() {
                    *slot = (produced + i) as f32;
                }
                push_input_frames(&batch[..n], 1, &mut tx, &prod_shared);
                produced += n;
                std::thread::yield_now();
            }
            prod_shared.stop.store(true, Ordering::Release);
        });

        let mut received = Vec::new();
        loop {
            read_ring(&mut rx, &shared, "spsc", &mut received).expect("read ok");
            if shared.stop.load(Ordering::Acquire) && rx.slots() == 0 {
                break;
            }
            std::thread::yield_now();
        }
        producer.join().expect("producer finished");
        // Final drain after join.
        read_ring(&mut rx, &shared, "spsc", &mut received).expect("final read ok");

        let overruns = shared.xruns.load(Ordering::Relaxed) as usize;
        assert_eq!(
            received.len() + overruns,
            TOTAL_SAMPLES,
            "every pushed sample is either received or counted as an overrun"
        );
        // Received samples must be strictly increasing (no reordering or corruption).
        for w in received.windows(2) {
            assert!(w[1] > w[0], "samples out of order: {} -> {}", w[0], w[1]);
        }
    }
}
