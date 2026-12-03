//! Voice chat's sound (Simple Voice Chat servers, `horizon_client::voice_svc`):
//! other players' voices mixed into the output at their place, and the
//! microphone, read at [`RATE`] in mono.
use super::{distance_gain, stereo_gains};
use std::collections::{HashMap, VecDeque};

/// Voice samples per second, both ways.
pub const RATE: u32 = 16_000;
/// Samples in a voice frame (20 ms).
pub const FRAME: usize = 320;

/// A frame's loudness (RMS), for voice activation.
pub fn level(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

/// Samples a voice waits for before it starts (60 ms), so a late packet
/// does not cut it at once.
const PREFILL: usize = RATE as usize * 60 / 1000;
/// Samples a voice keeps at most (500 ms); past that the oldest go, so a
/// stall never leaves the voice lagging behind.
const MAX_QUEUE: usize = RATE as usize / 2;
/// What is kept of an overfull queue (150 ms).
const TRIM_TO: usize = RATE as usize * 150 / 1000;

/// One player's voice.
struct Stream {
    queue: VecDeque<f32>,
    /// Between `queue[0]` and `queue[1]`.
    fraction: f64,
    at: [f64; 3],
    /// Where it fades out, in blocks.
    range: f32,
    playing: bool,
}
/// Every voice heard, by the speaker's entity id.
#[derive(Default)]
pub(super) struct Voices {
    streams: HashMap<i32, Stream>,
    /// The voice volume times the master volume.
    pub(super) gain: f32,
}
impl Voices {
    pub(super) fn push(&mut self, speaker: i32, at: [f64; 3], samples: &[f32], range: f32) {
        let stream = self.streams.entry(speaker).or_insert_with(|| Stream {
            queue: VecDeque::new(),
            fraction: 0.0,
            at,
            range,
            playing: false,
        });
        stream.at = at;
        stream.range = range;
        stream.queue.extend(samples.iter().copied());
        if stream.queue.len() > MAX_QUEUE {
            let drop = stream.queue.len() - TRIM_TO;
            stream.queue.drain(..drop);
        }
    }
    pub(super) fn clear(&mut self) {
        self.streams.clear();
    }
    /// The speakers being heard right now.
    pub(super) fn speaking(&self) -> Vec<i32> {
        let mut ids: Vec<i32> = self
            .streams
            .iter()
            .filter(|(_, s)| s.playing || s.queue.len() >= PREFILL)
            .map(|(&id, _)| id)
            .collect();
        ids.sort_unstable();
        ids
    }
    /// Adds every voice to `data` as heard from `listener` facing `basis`
    /// (forward, up, right).
    pub(super) fn mix(
        &mut self,
        data: &mut [f32],
        channels: usize,
        rate: u32,
        listener: [f64; 3],
        (forward, up, right): super::Basis,
    ) {
        let step = f64::from(RATE) / f64::from(rate.max(1));
        let gain = self.gain.clamp(0.0, 4.0);
        let dot = |a: [f64; 3], b: [f64; 3]| (a[0] * b[0] + a[1] * b[1] + a[2] * b[2]) as f32;
        self.streams.retain(|_, s| s.playing || !s.queue.is_empty());
        for s in self.streams.values_mut() {
            if !s.playing {
                if s.queue.len() < PREFILL {
                    continue;
                }
                s.playing = true;
                s.fraction = 0.0;
            }
            let d = [
                s.at[0] - listener[0],
                s.at[1] - listener[1],
                s.at[2] - listener[2],
            ];
            let distance = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt() as f32;
            // An unbounded range (a group's voice) is never attenuated.
            let linear = s.range.is_finite().then_some(s.range);
            let g = gain * distance_gain(linear, distance);
            let [l, r] = stereo_gains(dot(d, right), dot(d, up), dot(d, forward));
            for frame in data.chunks_mut(channels) {
                if s.queue.len() < 2 {
                    // Ran dry: wait for the next packets to fill up again.
                    s.playing = false;
                    break;
                }
                let t = s.fraction as f32;
                let v = s.queue[0] * (1.0 - t) + s.queue[1] * t;
                if channels >= 2 {
                    frame[0] += v * g * l;
                    frame[1] += v * g * r;
                } else {
                    frame[0] += v * g;
                }
                s.fraction += step;
                while s.fraction >= 1.0 && !s.queue.is_empty() {
                    s.queue.pop_front();
                    s.fraction -= 1.0;
                }
            }
        }
    }
}

/// Turns a device's interleaved samples into mono at `RATE`: the channels
/// averaged, a one-pole low-pass under the new Nyquist rate, then linear
/// interpolation.
pub struct Resampler {
    channels: usize,
    step: f64,
    alpha: f32,
    smooth: f32,
    last: f32,
    fraction: f64,
}
impl Resampler {
    pub fn new(rate: u32, channels: usize) -> Self {
        let rate = rate.max(1);
        let cutoff = (RATE as f32 * 0.45).min(rate as f32 * 0.45);
        Self {
            channels: channels.max(1),
            step: f64::from(rate) / f64::from(RATE),
            alpha: if rate <= RATE {
                1.0
            } else {
                1.0 - (-std::f32::consts::TAU * cutoff / rate as f32).exp()
            },
            smooth: 0.0,
            last: 0.0,
            fraction: 0.0,
        }
    }
    pub fn push(&mut self, interleaved: &[f32], out: &mut Vec<f32>) {
        for frame in interleaved.chunks(self.channels) {
            let x = frame.iter().sum::<f32>() / frame.len() as f32;
            self.smooth += self.alpha * (x - self.smooth);
            let x = self.smooth;
            while self.fraction < 1.0 {
                out.push(self.last + (x - self.last) * self.fraction as f32);
                self.fraction += self.step;
            }
            self.fraction -= 1.0;
            self.last = x;
        }
    }
}

/// The open microphone. Dropped, it closes.
pub struct Mic {
    #[cfg(feature = "audio")]
    _stream: cpal::Stream,
    samples: std::sync::mpsc::Receiver<Vec<f32>>,
    failed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The input device's name.
    pub device: String,
}
impl Mic {
    /// The system's default input, or why it could not open.
    #[cfg(not(feature = "audio"))]
    pub fn open() -> crate::Result<Self> {
        Err("this build has no sound (built without the `audio` feature)".into())
    }
    #[cfg(feature = "audio")]
    pub fn open() -> crate::Result<Self> {
        use cpal::SampleFormat as F;
        use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
        if let Some(reason) = super::output_disabled(|name| std::env::var_os(name)) {
            return Err(reason.into());
        }
        let device = cpal::default_host()
            .default_input_device()
            .ok_or("no microphone found")?;
        let config = device.default_input_config()?;
        let (send, samples) = std::sync::mpsc::channel();
        let failed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stream = match config.sample_format() {
            F::F32 => input::<f32>(&device, &config, send, failed.clone()),
            F::I16 => input::<i16>(&device, &config, send, failed.clone()),
            F::I32 => input::<i32>(&device, &config, send, failed.clone()),
            F::U16 => input::<u16>(&device, &config, send, failed.clone()),
            F::U8 => input::<u8>(&device, &config, send, failed.clone()),
            F::I8 => input::<i8>(&device, &config, send, failed.clone()),
            F::F64 => input::<f64>(&device, &config, send, failed.clone()),
            other => Err(format!("unsupported microphone format {other}").into()),
        }?;
        stream.play()?;
        let device = device.name().unwrap_or_default();
        log::info!(
            "Horizon: voice chat microphone {device} ({} Hz, {} channels)",
            config.sample_rate().0,
            config.channels()
        );
        Ok(Self {
            _stream: stream,
            samples,
            failed,
            device,
        })
    }
    /// What the microphone heard since the last call, mono at `RATE`.
    pub fn take(&self, out: &mut Vec<f32>) {
        while let Ok(chunk) = self.samples.try_recv() {
            out.extend(chunk);
        }
    }
    /// The device went away or the stream broke.
    pub fn failed(&self) -> bool {
        self.failed.load(std::sync::atomic::Ordering::Relaxed)
    }
}
#[cfg(feature = "audio")]
fn input<T>(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
    send: std::sync::mpsc::Sender<Vec<f32>>,
    failed: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> crate::Result<cpal::Stream>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    use cpal::traits::DeviceTrait;
    let mut resampler = Resampler::new(config.sample_rate().0, config.channels() as usize);
    let mut scratch = Vec::new();
    let stream = device.build_input_stream(
        &config.config(),
        move |data: &[T], _| {
            scratch.clear();
            scratch.extend(data.iter().map(|s| s.to_sample::<f32>()));
            let mut out = Vec::with_capacity(scratch.len() / 2 + 2);
            resampler.push(&scratch, &mut out);
            let _ = send.send(out);
        },
        move |e| {
            log::warn!("Horizon: microphone error: {e}");
            failed.store(true, std::sync::atomic::Ordering::Relaxed);
        },
        None,
    )?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A typical proximity range, in blocks.
    const RANGE: f32 = 48.0;

    #[test]
    fn resampling_keeps_the_duration_and_a_low_tone() {
        // 100 ms of a 300 Hz tone at 48 kHz, stereo.
        let n = 4800;
        let tone = |i: usize, rate: f32| (i as f32 * 300.0 * std::f32::consts::TAU / rate).sin();
        let input: Vec<f32> = (0..n).flat_map(|i| [tone(i, 48_000.0); 2]).collect();
        let mut r = Resampler::new(48_000, 2);
        let mut out = Vec::new();
        // In uneven pieces, as a device delivers them.
        for piece in input.chunks(2 * 333) {
            r.push(piece, &mut out);
        }
        assert!((out.len() as i64 - 1600).abs() <= 1, "{}", out.len());
        // Past the filter's start, the tone comes through nearly unchanged in
        // amplitude (300 Hz is far below the cutoff).
        let peak = out[400..].iter().fold(0.0f32, |p, s| p.max(s.abs()));
        assert!((0.85..=1.01).contains(&peak), "{peak}");
    }

    #[test]
    fn a_voice_waits_for_its_prefill_then_plays_and_pans() {
        let mut v = Voices {
            gain: 1.0,
            ..Default::default()
        };
        let basis = ([0.0, 0.0, 1.0], [0.0, 1.0, 0.0], [-1.0, 0.0, 0.0]);
        let mut out = vec![0.0; 64];
        v.push(1, [-3.0, 0.0, 4.0], &[0.5; PREFILL - 1], RANGE);
        v.mix(&mut out, 2, RATE, [0.0; 3], basis);
        assert!(out.iter().all(|&s| s == 0.0));
        assert!(v.speaking().is_empty());
        v.push(1, [-3.0, 0.0, 4.0], &[0.5; 8], RANGE);
        assert_eq!(v.speaking(), [1]);
        v.mix(&mut out, 2, RATE, [0.0; 3], basis);
        // Ahead and to the right (right = -X here): louder on the right.
        assert!(out[1] > out[0] && out[0] > 0.0, "{:?}", &out[..2]);
    }

    #[test]
    fn a_voice_out_of_range_is_silent_and_a_stall_trims_the_queue() {
        let mut v = Voices {
            gain: 1.0,
            ..Default::default()
        };
        let basis = ([0.0, 0.0, 1.0], [0.0, 1.0, 0.0], [-1.0, 0.0, 0.0]);
        v.push(
            2,
            [0.0, 0.0, f64::from(RANGE) + 1.0],
            &[0.5; MAX_QUEUE + 10],
            RANGE,
        );
        assert_eq!(v.streams[&2].queue.len(), TRIM_TO);
        let mut out = vec![0.0; 64];
        v.mix(&mut out, 2, RATE, [0.0; 3], basis);
        assert!(out.iter().all(|&s| s == 0.0));
    }
}
