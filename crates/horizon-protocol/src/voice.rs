//! Proximity voice chat between Horizon players (Horizon only, no vanilla
//! counterpart; docs/extras.md#voice-chat).
//!
//! Voice travels over the game's own connection as [`CHANNEL`] custom
//! payloads, so it needs no second port and works wherever the game
//! connects (LAN, a dedicated server, the single player server thread).
//! A Horizon server announces it relays voice with an empty [`CHANNEL`]
//! payload in the configuration phase. A client then says whether it takes
//! part ([`Serverbound::State`]) and sends its microphone as
//! [`Serverbound::Audio`]; the server hands each packet to the players in
//! the same dimension within [`RANGE`] blocks who take part, with the
//! speaker's position ([`Clientbound::Audio`]).
//!
//! Sound is mono at [`RATE`] Hz in frames of [`FRAME`] samples (20 ms),
//! each compressed with IMA ADPCM to 4 bits a sample ([`encode_frame`]):
//! 64 kbit/s while someone talks, nothing while they don't.
use crate::{
    Error, Result,
    buf::{Reader, Writer},
};

/// The custom payload channel, both ways.
pub const CHANNEL: &str = "horizon:voice";
/// Samples per second.
pub const RATE: u32 = 16_000;
/// Samples in a frame (20 ms).
pub const FRAME: usize = 320;
/// Bytes of an encoded frame: the predictor (i16), the step index, a spare
/// byte, then two samples a byte.
pub const FRAME_BYTES: usize = 4 + FRAME / 2;
/// Frames in one payload at most.
pub const MAX_FRAMES: usize = 8;
/// How far a voice carries, in blocks.
pub const RANGE: f32 = 48.0;

const STATE: u8 = 0;
const AUDIO: u8 = 1;

/// What a client sends.
#[derive(Clone, Debug, PartialEq)]
pub enum Serverbound {
    /// Whether this player hears and is heard (voice chat on in their settings).
    State { enabled: bool },
    /// Microphone frames, in order; `sequence` counts payloads.
    Audio { sequence: u32, frames: Vec<u8> },
}
/// What the server relays.
#[derive(Clone, Debug, PartialEq)]
pub enum Clientbound {
    /// A nearby player's frames, heard from `at` (their eyes).
    Audio {
        speaker: i32,
        at: [f64; 3],
        sequence: u32,
        frames: Vec<u8>,
    },
}

fn frames_ok(frames: &[u8]) -> Result<()> {
    if frames.is_empty()
        || frames.len() % FRAME_BYTES != 0
        || frames.len() / FRAME_BYTES > MAX_FRAMES
    {
        return Err(Error::new("voice: bad frame data"));
    }
    Ok(())
}

impl Serverbound {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        match self {
            Self::State { enabled } => {
                w.u8(STATE);
                w.bool(*enabled);
            }
            Self::Audio { sequence, frames } => {
                w.u8(AUDIO);
                w.u32(*sequence);
                w.bytes(frames);
            }
        }
        w.data
    }
    pub fn decode(data: &[u8]) -> Result<Self> {
        let mut r = Reader::new(data);
        let message = match r.u8()? {
            STATE => Self::State { enabled: r.bool()? },
            AUDIO => {
                let sequence = r.u32()?;
                let frames = r.rest().to_vec();
                frames_ok(&frames)?;
                return Ok(Self::Audio { sequence, frames });
            }
            _ => return Err(Error::new("voice: unknown message")),
        };
        if r.remaining() != 0 {
            return Err(Error::new("voice: trailing bytes"));
        }
        Ok(message)
    }
}

impl Clientbound {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        match self {
            Self::Audio {
                speaker,
                at,
                sequence,
                frames,
            } => {
                w.u8(AUDIO);
                w.i32(*speaker);
                for v in at {
                    w.f64(*v);
                }
                w.u32(*sequence);
                w.bytes(frames);
            }
        }
        w.data
    }
    pub fn decode(data: &[u8]) -> Result<Self> {
        let mut r = Reader::new(data);
        match r.u8()? {
            AUDIO => {
                let speaker = r.i32()?;
                let at = [r.f64()?, r.f64()?, r.f64()?];
                if at.iter().any(|v| !v.is_finite()) {
                    return Err(Error::new("voice: bad position"));
                }
                let sequence = r.u32()?;
                let frames = r.rest().to_vec();
                frames_ok(&frames)?;
                Ok(Self::Audio {
                    speaker,
                    at,
                    sequence,
                    frames,
                })
            }
            _ => Err(Error::new("voice: unknown message")),
        }
    }
}

/// IMA ADPCM's step sizes.
const STEPS: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];
/// IMA ADPCM's step index changes per code.
const INDEX: [i32; 8] = [-1, -1, -1, -1, 2, 4, 6, 8];

/// The decoder's (and the encoder's model of it) state.
#[derive(Clone, Copy)]
struct Adpcm {
    predictor: i32,
    index: i32,
}
impl Adpcm {
    /// Applies `code` and gives the sample it decodes to.
    fn step(&mut self, code: u8) -> i16 {
        let step = STEPS[self.index as usize];
        let mut diff = step >> 3;
        if code & 4 != 0 {
            diff += step;
        }
        if code & 2 != 0 {
            diff += step >> 1;
        }
        if code & 1 != 0 {
            diff += step >> 2;
        }
        if code & 8 != 0 {
            self.predictor -= diff;
        } else {
            self.predictor += diff;
        }
        self.predictor = self.predictor.clamp(-32768, 32767);
        self.index = (self.index + INDEX[usize::from(code & 7)]).clamp(0, 88);
        self.predictor as i16
    }
    /// The code nearest `sample` from this state, applied.
    fn encode(&mut self, sample: i16) -> u8 {
        let step = STEPS[self.index as usize];
        let mut diff = i32::from(sample) - self.predictor;
        let mut code = 0u8;
        if diff < 0 {
            code = 8;
            diff = -diff;
        }
        let mut threshold = step;
        for bit in [4u8, 2, 1] {
            if diff >= threshold {
                code |= bit;
                diff -= threshold;
            }
            threshold >>= 1;
        }
        self.step(code);
        code
    }
}

/// Compresses one frame of [`FRAME`] samples in -1..1 (more are cut, fewer
/// padded with silence) into [`FRAME_BYTES`] bytes. `state` carries the
/// step index from frame to frame, as a stream encoder would; every frame
/// still decodes on its own.
pub fn encode_frame(samples: &[f32], state: &mut u8) -> Vec<u8> {
    let pcm = |i: usize| -> i16 {
        let s = samples.get(i).copied().unwrap_or(0.0);
        let s = if s.is_finite() { s } else { 0.0 };
        (s.clamp(-1.0, 1.0) * 32767.0).round() as i16
    };
    let first = pcm(0);
    let mut adpcm = Adpcm {
        predictor: i32::from(first),
        index: i32::from((*state).min(88)),
    };
    let mut out = Vec::with_capacity(FRAME_BYTES);
    out.extend_from_slice(&first.to_le_bytes());
    out.push(adpcm.index as u8);
    out.push(0);
    for pair in 0..FRAME / 2 {
        let low = adpcm.encode(pcm(pair * 2));
        let high = adpcm.encode(pcm(pair * 2 + 1));
        out.push(low | (high << 4));
    }
    *state = adpcm.index as u8;
    out
}

/// One encoded frame back to [`FRAME`] samples in -1..1; `None` for a block
/// of the wrong size.
pub fn decode_frame(block: &[u8]) -> Option<Vec<f32>> {
    if block.len() != FRAME_BYTES {
        return None;
    }
    let mut adpcm = Adpcm {
        predictor: i32::from(i16::from_le_bytes([block[0], block[1]])),
        index: i32::from(block[2]).min(88),
    };
    let mut out = Vec::with_capacity(FRAME);
    for &byte in &block[4..] {
        for code in [byte & 15, byte >> 4] {
            out.push(f32::from(adpcm.step(code)) / 32768.0);
        }
    }
    Some(out)
}

/// The loudness of `samples`: their root mean square, 0 to 1.
pub fn level(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hz: f32, amplitude: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| amplitude * (i as f32 * hz * std::f32::consts::TAU / RATE as f32).sin())
            .collect()
    }

    #[test]
    fn a_tone_survives_compression() {
        let input = tone(440.0, 0.5, FRAME * 10);
        let mut state = 0;
        let mut output = Vec::new();
        for frame in input.chunks(FRAME) {
            let block = encode_frame(frame, &mut state);
            assert_eq!(block.len(), FRAME_BYTES);
            output.extend(decode_frame(&block).unwrap());
        }
        // After the first frame (the step size adapting), the error stays far
        // below the signal: better than 20 dB.
        let skip = FRAME;
        let signal: f32 = input[skip..].iter().map(|s| s * s).sum();
        let noise: f32 = input[skip..]
            .iter()
            .zip(&output[skip..])
            .map(|(a, b)| (a - b).powi(2))
            .sum();
        assert!(signal / noise > 100.0, "SNR {}", signal / noise);
    }

    #[test]
    fn silence_decodes_to_near_silence() {
        let mut state = 0;
        let block = encode_frame(&[0.0; FRAME], &mut state);
        let out = decode_frame(&block).unwrap();
        // The smallest step leaves a dither of at most 7/32768 around zero.
        assert!(out.iter().all(|s| s.abs() < 8.0 / 32768.0));
        assert_eq!(state, 0);
    }

    #[test]
    fn short_and_bad_input_still_makes_a_frame() {
        let mut state = 0;
        let block = encode_frame(&[f32::NAN, 2.0, -2.0], &mut state);
        assert_eq!(block.len(), FRAME_BYTES);
        assert_eq!(decode_frame(&block).unwrap().len(), FRAME);
        assert!(decode_frame(&block[1..]).is_none());
    }

    #[test]
    fn messages_round_trip() {
        let mut state = 0;
        let frames = [
            encode_frame(&tone(200.0, 0.3, FRAME), &mut state),
            encode_frame(&tone(200.0, 0.3, FRAME), &mut state),
        ]
        .concat();
        for m in [
            Serverbound::State { enabled: true },
            Serverbound::Audio {
                sequence: 7,
                frames: frames.clone(),
            },
        ] {
            assert_eq!(Serverbound::decode(&m.encode()).unwrap(), m);
        }
        let m = Clientbound::Audio {
            speaker: 42,
            at: [1.5, 64.0, -3.25],
            sequence: 9,
            frames,
        };
        assert_eq!(Clientbound::decode(&m.encode()).unwrap(), m);
    }

    #[test]
    fn oversized_or_ragged_audio_is_refused() {
        let ragged = Serverbound::Audio {
            sequence: 0,
            frames: vec![0; FRAME_BYTES + 1],
        };
        assert!(Serverbound::decode(&ragged.encode()).is_err());
        let big = Serverbound::Audio {
            sequence: 0,
            frames: vec![0; FRAME_BYTES * (MAX_FRAMES + 1)],
        };
        assert!(Serverbound::decode(&big.encode()).is_err());
        let empty = Serverbound::Audio {
            sequence: 0,
            frames: Vec::new(),
        };
        assert!(Serverbound::decode(&empty.encode()).is_err());
        assert!(Serverbound::decode(&[9]).is_err());
        assert!(Serverbound::decode(&[STATE, 1, 0]).is_err());
    }

    #[test]
    fn level_is_rms() {
        assert_eq!(level(&[]), 0.0);
        assert!((level(&[0.5, -0.5, 0.5, -0.5]) - 0.5).abs() < 1e-6);
    }
}
