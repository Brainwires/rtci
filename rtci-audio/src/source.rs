//! Audio capture/playback traits and synthetic implementations (`ToneSource`, `NullSink`,
//! `SimRoom`).
//!
//! All types in this module are deterministic and never read the ambient wall clock directly;
//! callers that want wall-clock pacing pass a clock closure to [`ToneSource::with_clock`] or
//! [`NullSink::with_clock`].

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::{MediaError, SAMPLE_RATE};

/// A capture or playback device, for device selection menus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Stable identifier to pass back to open this device.
    pub id: String,
    /// Human-readable device name.
    pub name: String,
}

/// A microphone (or synthetic source): mono `f32` samples at the device's rate.
pub trait AudioSource: Send {
    /// The rate of the samples [`AudioSource::read`] returns.
    fn sample_rate(&self) -> u32;

    /// Append the samples captured since the last call. Never blocks.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::Device`] if the underlying device failed or disconnected.
    fn read(&mut self, out: &mut Vec<f32>) -> Result<(), MediaError>;

    /// The time from the microphone to [`AudioSource::read`], as reported by the device.
    fn latency(&self) -> Duration {
        Duration::ZERO
    }
}

/// Speakers (or synthetic sink): mono `f32` samples at the device's rate.
pub trait AudioSink: Send {
    /// The rate [`AudioSink::write`] takes.
    fn sample_rate(&self) -> u32;

    /// Samples written and not played yet.
    fn queued(&self) -> usize;

    /// How many samples the sink wants queued to play without gaps.
    fn target_queue(&self) -> usize {
        self.sample_rate() as usize * 30 / 1000
    }

    /// Queue samples for playback. Never blocks; what does not fit is dropped.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::Device`] if the underlying device failed or disconnected.
    fn write(&mut self, samples: &[f32]) -> Result<(), MediaError>;

    /// The time from the queue's end to the loudspeaker, as reported by the device.
    fn latency(&self) -> Duration {
        Duration::ZERO
    }
}

/// A phase-continuous sine wave generator.
#[derive(Clone, Debug)]
pub struct Tone {
    step: f64,
    phase: f64,
    amplitude: f32,
}

impl Tone {
    /// Creates a sine wave generator at `sample_rate`, frequency `hz`, and peak `amplitude`.
    #[must_use]
    pub fn new(sample_rate: u32, hz: f64, amplitude: f32) -> Self {
        Self {
            step: std::f64::consts::TAU * hz / f64::from(sample_rate.max(1)),
            phase: 0.0,
            amplitude,
        }
    }

    /// Appends `n` generated samples to `out`.
    pub fn generate(&mut self, n: usize, out: &mut Vec<f32>) {
        out.reserve(n);
        for _ in 0..n {
            out.push(self.phase.sin() as f32 * self.amplitude);
            self.phase += self.step;
            if self.phase >= std::f64::consts::TAU {
                self.phase -= std::f64::consts::TAU;
            }
        }
    }
}

type ClockFn = Arc<dyn Fn() -> Instant + Send + Sync>;

enum TonePacing {
    FixedChunk(usize),
    Clock {
        clock: ClockFn,
        started: Instant,
        produced: u64,
    },
}

/// A synthetic tone [`AudioSource`].
///
/// By default (`ToneSource::new` / `ToneSource::with`) produces one 10 ms chunk per `read()`
/// deterministically (zero ambient clock reads). Use [`ToneSource::with_clock`] to pace sample
/// production against a caller-supplied clock (such as `Instant::now` in a live CLI).
pub struct ToneSource {
    tone: Tone,
    rate: u32,
    pacing: TonePacing,
}

impl ToneSource {
    /// A deterministic 440 Hz tone at -20 dBFS, 48 kHz (10 ms per `read()`).
    #[must_use]
    pub fn new() -> Self {
        Self::with(SAMPLE_RATE, 440.0, 0.1)
    }

    /// A deterministic tone at `sample_rate`, `hz`, `amplitude` (10 ms per `read()`).
    #[must_use]
    pub fn with(sample_rate: u32, hz: f64, amplitude: f32) -> Self {
        let rate = sample_rate.max(1);
        Self {
            tone: Tone::new(rate, hz, amplitude),
            rate,
            pacing: TonePacing::FixedChunk((rate / 100).max(1) as usize),
        }
    }

    /// A tone paced by a caller-provided monotonic clock closure (e.g. `Instant::now`).
    #[must_use]
    pub fn with_clock<F>(sample_rate: u32, hz: f64, amplitude: f32, clock: F) -> Self
    where
        F: Fn() -> Instant + Send + Sync + 'static,
    {
        let rate = sample_rate.max(1);
        let started = clock();
        Self {
            tone: Tone::new(rate, hz, amplitude),
            rate,
            pacing: TonePacing::Clock {
                clock: Arc::new(clock),
                started,
                produced: 0,
            },
        }
    }
}

impl Default for ToneSource {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioSource for ToneSource {
    fn sample_rate(&self) -> u32 {
        self.rate
    }

    fn read(&mut self, out: &mut Vec<f32>) -> Result<(), MediaError> {
        let n = match &mut self.pacing {
            TonePacing::FixedChunk(chunk) => *chunk,
            TonePacing::Clock {
                clock,
                started,
                produced,
            } => {
                let elapsed = clock().saturating_duration_since(*started);
                let due = (elapsed.as_secs_f64() * f64::from(self.rate)) as u64;
                let max = u64::from(self.rate) / 5;
                if due > *produced + max {
                    *produced = due - max;
                }
                let n = due.saturating_sub(*produced) as usize;
                *produced = due;
                n
            }
        };
        self.tone.generate(n, out);
        Ok(())
    }
}

enum SinkPacing {
    Immediate,
    Clock {
        clock: ClockFn,
        started: Instant,
        written: u64,
    },
}

/// A synthetic [`AudioSink`] that discards written samples.
///
/// By default (`NullSink::new`) drains immediately (`queued() == 0`). Use
/// [`NullSink::with_clock`] to pace virtual playout against a caller-supplied clock.
pub struct NullSink {
    rate: u32,
    pacing: SinkPacing,
}

impl NullSink {
    /// Creates an immediately-draining sink at `sample_rate`.
    #[must_use]
    pub fn new(sample_rate: u32) -> Self {
        Self {
            rate: sample_rate.max(1),
            pacing: SinkPacing::Immediate,
        }
    }

    /// Creates a sink paced by a caller-supplied monotonic clock closure (e.g. `Instant::now`).
    #[must_use]
    pub fn with_clock<F>(sample_rate: u32, clock: F) -> Self
    where
        F: Fn() -> Instant + Send + Sync + 'static,
    {
        let started = clock();
        Self {
            rate: sample_rate.max(1),
            pacing: SinkPacing::Clock {
                clock: Arc::new(clock),
                started,
                written: 0,
            },
        }
    }
}

impl AudioSink for NullSink {
    fn sample_rate(&self) -> u32 {
        self.rate
    }

    fn queued(&self) -> usize {
        match &self.pacing {
            SinkPacing::Immediate => 0,
            SinkPacing::Clock {
                clock,
                started,
                written,
            } => {
                let played = (clock().saturating_duration_since(*started).as_secs_f64()
                    * f64::from(self.rate)) as u64;
                written.saturating_sub(played) as usize
            }
        }
    }

    fn write(&mut self, samples: &[f32]) -> Result<(), MediaError> {
        if let SinkPacing::Clock {
            clock,
            started,
            written,
        } = &mut self.pacing
        {
            let played = (clock().saturating_duration_since(*started).as_secs_f64()
                * f64::from(self.rate)) as u64;
            *written = (*written).max(played) + samples.len() as u64;
        }
        Ok(())
    }
}

/// A simulated acoustic room for tests and ERLE self-checks: a loudspeaker, a microphone
/// that hears the loudspeaker's delayed/attenuated reflections plus near-end speech, driven
/// by an explicit sample clock ([`SimRoom::advance`]).
#[derive(Clone)]
pub struct SimRoom(Arc<Mutex<RoomState>>);

struct RoomState {
    rate: u32,
    speaker: std::collections::VecDeque<f32>,
    played: std::collections::VecDeque<f32>,
    mic: Vec<f32>,
    echo: Vec<(usize, f32)>,
    underruns: u64,
}

impl SimRoom {
    /// Creates a room at `sample_rate` with one acoustic reflection per `(delay, gain)`.
    #[must_use]
    pub fn new(sample_rate: u32, echo: &[(Duration, f32)]) -> Self {
        let rate = sample_rate.max(1);
        let echo = echo
            .iter()
            .map(|(d, g)| ((d.as_secs_f64() * f64::from(rate)) as usize, *g))
            .collect();
        SimRoom(Arc::new(Mutex::new(RoomState {
            rate,
            speaker: Default::default(),
            played: Default::default(),
            mic: Vec::new(),
            echo,
            underruns: 0,
        })))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RoomState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Advances the room by `near_end.len()` sample times.
    pub fn advance(&self, near_end: &[f32]) {
        let mut s = self.lock();
        let longest = s.echo.iter().map(|(d, _)| *d).max().unwrap_or(0);
        for &near in near_end {
            let out = match s.speaker.pop_front() {
                Some(v) => v,
                None => {
                    s.underruns += 1;
                    0.0
                }
            };
            s.played.push_back(out);
            let n = s.played.len();
            let mut heard = near;
            for &(delay, gain) in &s.echo {
                if n > delay {
                    heard += s.played[n - 1 - delay] * gain;
                }
            }
            s.mic.push(heard);
            if s.played.len() > longest + 1 {
                s.played.pop_front();
            }
        }
    }

    /// Sample times the loudspeaker had nothing to play.
    #[must_use]
    pub fn underruns(&self) -> u64 {
        self.lock().underruns
    }

    /// Returns the room's loudspeaker sink.
    pub fn sink(&self) -> impl AudioSink + use<> {
        RoomSink(self.clone())
    }

    /// Returns the room's microphone source.
    pub fn source(&self) -> impl AudioSource + use<> {
        RoomSource(self.clone())
    }
}

struct RoomSink(SimRoom);
struct RoomSource(SimRoom);

impl AudioSink for RoomSink {
    fn sample_rate(&self) -> u32 {
        self.0.lock().rate
    }
    fn queued(&self) -> usize {
        self.0.lock().speaker.len()
    }
    fn write(&mut self, samples: &[f32]) -> Result<(), MediaError> {
        self.0.lock().speaker.extend(samples);
        Ok(())
    }
}

impl AudioSource for RoomSource {
    fn sample_rate(&self) -> u32 {
        self.0.lock().rate
    }
    fn read(&mut self, out: &mut Vec<f32>) -> Result<(), MediaError> {
        out.append(&mut self.0.lock().mic);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tone_source_generates_deterministic_chunks() {
        let mut src = ToneSource::new();
        let mut buf = Vec::new();
        src.read(&mut buf).unwrap();
        assert_eq!(buf.len(), 480);
        let peak = buf.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        assert!(peak > 0.08 && peak <= 0.101);
    }

    #[test]
    fn sim_room_delays_echo_by_configured_path() {
        let room = SimRoom::new(1000, &[(Duration::from_millis(5), 0.5)]);
        let mut sink = room.sink();
        let mut src = room.source();
        let mut impulse = vec![0.0f32; 10];
        impulse[0] = 1.0;
        sink.write(&impulse).unwrap();
        room.advance(&[0.0; 10]);
        let mut heard = Vec::new();
        src.read(&mut heard).unwrap();
        assert_eq!(heard.len(), 10);
        assert!((heard[5] - 0.5).abs() < 1e-6);
    }
}
