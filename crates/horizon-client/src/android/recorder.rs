//! Video recording (Horizon, Android): the frames the renderer records before
//! the touch controls (`Renderer::start_recording`) and the mixer's sound
//! (`audio::capture`), encoded by the phone's hardware H.264 and AAC encoders
//! (NDK MediaCodec) into an MP4 (MediaMuxer) on a thread of its own.
use horizon_client_render::{audio::capture::Chunk, gfx::RecordedFrame};
use ndk::media::{
    media_codec::{
        DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
    },
    media_format::MediaFormat,
};
use std::{
    os::fd::AsRawFd,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, SyncSender, TryRecvError, sync_channel},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// MediaCodecInfo.CodecCapabilities: NV12, then I420 for an encoder without it.
const COLOR_SEMI_PLANAR: i32 = 21;
const COLOR_PLANAR: i32 = 19;
const END_OF_STREAM: u32 = 4;
const CODEC_CONFIG: u32 = 2;

/// A recording in progress.
pub struct Recording {
    pub frames: SyncSender<RecordedFrame>,
    pub path: PathBuf,
    pub started: Instant,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<Summary, String>>>,
}

/// What a finished recording holds.
pub struct Summary {
    pub path: PathBuf,
    pub frames: u64,
    pub seconds: f64,
    pub audio: bool,
}

impl Recording {
    /// Starts the encoder thread for `path`; the frames arrive on `frames`,
    /// the sound from `audio`.
    pub fn start(path: PathBuf, bitrate: i32, fps: i32, audio: Receiver<Chunk>) -> Self {
        let (frames, video) = sync_channel(6);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let file = path.clone();
        let thread = std::thread::Builder::new()
            .name("Horizon recorder".into())
            .spawn(move || encode(file, video, audio, flag, bitrate, fps))
            .ok();
        Self {
            frames,
            path,
            started: Instant::now(),
            stop,
            thread,
        }
    }
    /// Asks the thread to finish the file; `finished` then waits for it.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
    pub fn finished(mut self) -> Result<Summary, String> {
        match self.thread.take() {
            Some(thread) => thread
                .join()
                .unwrap_or_else(|_| Err("the recorder stopped unexpectedly".into())),
            None => Err("the recorder could not start".into()),
        }
    }
}

struct Muxer {
    raw: *mut ndk_sys::AMediaMuxer,
    _file: std::fs::File,
    started: bool,
    video: Option<usize>,
    audio: Option<usize>,
    /// Samples that came before the muxer could start (both tracks known).
    pending: Vec<(bool, Vec<u8>, ndk_sys::AMediaCodecBufferInfo)>,
}

impl Muxer {
    fn new(path: &PathBuf) -> Result<Self, String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let raw = unsafe {
            ndk_sys::AMediaMuxer_new(
                file.as_raw_fd(),
                ndk_sys::OutputFormat::AMEDIAMUXER_OUTPUT_FORMAT_MPEG_4,
            )
        };
        if raw.is_null() {
            return Err("Android could not create the MP4 muxer".into());
        }
        Ok(Self {
            raw,
            _file: file,
            started: false,
            video: None,
            audio: None,
            pending: Vec::new(),
        })
    }
    fn add(&mut self, format: &MediaFormat, video: bool) -> Result<(), String> {
        if self.started {
            // A track can't join a started muxer: sound that came too late is left out.
            log::warn!(
                "Horizon: the recording's {} track came too late",
                kind(video)
            );
            return Ok(());
        }
        let track = unsafe { ndk_sys::AMediaMuxer_addTrack(self.raw, format.as_ptr()) };
        if track < 0 {
            return Err(format!("the muxer refused the {} track", kind(video)));
        }
        if video {
            self.video = Some(track as usize);
        } else {
            self.audio = Some(track as usize);
        }
        Ok(())
    }
    /// Starts once the video track and, when sound is expected, the audio track exist.
    fn start_when_ready(&mut self, audio: bool) -> Result<(), String> {
        if self.started || self.video.is_none() || (audio && self.audio.is_none()) {
            return Ok(());
        }
        if unsafe { ndk_sys::AMediaMuxer_start(self.raw) }.0 != 0 {
            return Err("the muxer would not start".into());
        }
        self.started = true;
        for (video, data, info) in std::mem::take(&mut self.pending) {
            self.write(video, &data, info);
        }
        Ok(())
    }
    fn write(&mut self, video: bool, data: &[u8], info: ndk_sys::AMediaCodecBufferInfo) {
        if !self.started {
            self.pending.push((video, data.to_vec(), info));
            return;
        }
        let track = if video { self.video } else { self.audio };
        if let Some(track) = track {
            unsafe {
                ndk_sys::AMediaMuxer_writeSampleData(self.raw, track, data.as_ptr(), &info);
            }
        }
    }
}

impl Drop for Muxer {
    fn drop(&mut self) {
        unsafe {
            if self.started {
                ndk_sys::AMediaMuxer_stop(self.raw);
            }
            ndk_sys::AMediaMuxer_delete(self.raw);
        }
    }
}

fn kind(video: bool) -> &'static str {
    if video { "video" } else { "audio" }
}

struct Video {
    codec: MediaCodec,
    size: [u32; 2],
    semi_planar: bool,
    frames: u64,
    last_us: i64,
    done: bool,
}

fn video_encoder(size: [u32; 2], bitrate: i32, fps: i32) -> Result<Video, String> {
    let mut last = String::new();
    for color in [COLOR_SEMI_PLANAR, COLOR_PLANAR] {
        let Some(codec) = MediaCodec::from_encoder_type("video/avc") else {
            return Err("this phone has no H.264 encoder".into());
        };
        let mut format = MediaFormat::new();
        format.set_str("mime", "video/avc");
        format.set_i32("width", size[0] as i32);
        format.set_i32("height", size[1] as i32);
        format.set_i32("color-format", color);
        format.set_i32("bitrate", bitrate);
        format.set_i32("frame-rate", fps);
        format.set_i32("i-frame-interval", 1);
        // BT.709, limited range, SDR: what the renderer's conversion writes.
        format.set_i32("color-standard", 1);
        format.set_i32("color-range", 2);
        format.set_i32("color-transfer", 3);
        match codec
            .configure(&format, None, MediaCodecDirection::Encoder)
            .and_then(|()| codec.start())
        {
            Ok(()) => {
                return Ok(Video {
                    codec,
                    size,
                    semi_planar: color == COLOR_SEMI_PLANAR,
                    frames: 0,
                    last_us: -1,
                    done: false,
                });
            }
            Err(e) => last = format!("{e:?}"),
        }
    }
    Err(format!(
        "the H.264 encoder refused {}x{}: {last}",
        size[0], size[1]
    ))
}

struct Audio {
    codec: MediaCodec,
    rate: u32,
    channels: usize,
    /// Frames (samples per channel) queued so far: the next one's time.
    queued: u64,
    /// Interleaved 16-bit samples waiting for an input buffer.
    waiting: Vec<i16>,
    done: bool,
}

fn audio_encoder(rate: u32, channels: usize) -> Result<Audio, String> {
    let codec =
        MediaCodec::from_encoder_type("audio/mp4a-latm").ok_or("this phone has no AAC encoder")?;
    let mut format = MediaFormat::new();
    format.set_str("mime", "audio/mp4a-latm");
    format.set_i32("sample-rate", rate as i32);
    format.set_i32("channel-count", channels as i32);
    format.set_i32("bitrate", 160_000);
    // MediaCodecInfo.CodecProfileLevel.AACObjectLC.
    format.set_i32("aac-profile", 2);
    format.set_i32("max-input-size", 16384);
    codec
        .configure(&format, None, MediaCodecDirection::Encoder)
        .and_then(|()| codec.start())
        .map_err(|e| format!("the AAC encoder refused {rate} Hz: {e:?}"))?;
    Ok(Audio {
        codec,
        rate,
        channels,
        queued: 0,
        waiting: Vec::new(),
        done: false,
    })
}

/// Copies `frame` into one of the encoder's input buffers, or drops it when
/// none is free (the encoder is behind).
fn feed_video(video: &mut Video, frame: &RecordedFrame) -> bool {
    if [frame.width, frame.height] != video.size || frame.time_us <= video.last_us {
        return false;
    }
    let Ok(DequeuedInputBufferResult::Buffer(mut input)) =
        video.codec.dequeue_input_buffer(Duration::from_millis(5))
    else {
        return false;
    };
    let buffer = input.buffer_mut();
    let (y, uv) = (frame.y.len(), frame.uv.len());
    if buffer.len() < y + uv {
        // An encoder that wants padded planes: the frame cannot be given as is.
        let _ = video.codec.queue_input_buffer(input, 0, 0, 0, 0);
        return false;
    }
    let write = |buffer: &mut [std::mem::MaybeUninit<u8>], at: usize, bytes: &[u8]| {
        for (out, b) in buffer[at..at + bytes.len()].iter_mut().zip(bytes) {
            out.write(*b);
        }
    };
    write(buffer, 0, &frame.y);
    if video.semi_planar {
        write(buffer, y, &frame.uv);
    } else {
        let quarter = uv / 2;
        let u: Vec<u8> = frame.uv.iter().step_by(2).copied().collect();
        let v: Vec<u8> = frame.uv.iter().skip(1).step_by(2).copied().collect();
        write(buffer, y, &u);
        write(buffer, y + quarter, &v);
    }
    let queued = video
        .codec
        .queue_input_buffer(input, 0, y + uv, frame.time_us.max(0) as u64, 0)
        .is_ok();
    if queued {
        video.frames += 1;
        video.last_us = frame.time_us;
    }
    queued
}

/// Queues the sound waiting for the encoder, as much as it takes now.
fn feed_audio(audio: &mut Audio, base_us: i64) {
    while !audio.waiting.is_empty() {
        let Ok(DequeuedInputBufferResult::Buffer(mut input)) =
            audio.codec.dequeue_input_buffer(Duration::ZERO)
        else {
            return;
        };
        let buffer = input.buffer_mut();
        let frame_bytes = 2 * audio.channels;
        let take = (buffer.len() / frame_bytes * frame_bytes / 2).min(audio.waiting.len());
        for (i, s) in audio.waiting[..take].iter().enumerate() {
            let [lo, hi] = s.to_le_bytes();
            buffer[2 * i].write(lo);
            buffer[2 * i + 1].write(hi);
        }
        let time = base_us + (audio.queued * 1_000_000 / u64::from(audio.rate)) as i64;
        if audio
            .codec
            .queue_input_buffer(input, 0, take * 2, time.max(0) as u64, 0)
            .is_err()
        {
            return;
        }
        audio.queued += (take / audio.channels) as u64;
        audio.waiting.drain(..take);
    }
}

/// Moves the encoder's finished samples into the muxer; whether its end of
/// stream came out.
fn drain(codec: &MediaCodec, muxer: &mut Muxer, video: bool) -> Result<bool, String> {
    loop {
        match codec.dequeue_output_buffer(Duration::ZERO) {
            Ok(DequeuedOutputBufferInfoResult::Buffer(output)) => {
                let info = *output.info();
                let end = info.flags() & END_OF_STREAM != 0;
                if info.flags() & CODEC_CONFIG == 0 && info.size() > 0 {
                    let data = output.buffer();
                    let at = info.offset().max(0) as usize;
                    let len = (info.size() as usize).min(data.len().saturating_sub(at));
                    muxer.write(
                        video,
                        &data[at..at + len],
                        ndk_sys::AMediaCodecBufferInfo {
                            offset: 0,
                            size: len as i32,
                            presentationTimeUs: info.presentation_time_us(),
                            flags: info.flags(),
                        },
                    );
                }
                let _ = codec.release_output_buffer(output, false);
                if end {
                    return Ok(true);
                }
            }
            Ok(DequeuedOutputBufferInfoResult::OutputFormatChanged) => {
                muxer.add(&codec.output_format(), video)?;
            }
            Ok(DequeuedOutputBufferInfoResult::OutputBuffersChanged) => {}
            Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => return Ok(false),
            Err(e) => return Err(format!("the {} encoder failed: {e:?}", kind(video))),
        }
    }
}

fn to_pcm(chunk: &Chunk, channels: usize) -> impl Iterator<Item = i16> + '_ {
    chunk
        .samples
        .chunks(chunk.channels.max(1))
        .flat_map(move |frame| {
            (0..channels).map(move |c| {
                let s = frame.get(c).or(frame.first()).copied().unwrap_or(0.0);
                (s.clamp(-1.0, 1.0) * 32767.0) as i16
            })
        })
}

fn encode(
    path: PathBuf,
    frames: Receiver<RecordedFrame>,
    sound: Receiver<Chunk>,
    stop: Arc<AtomicBool>,
    bitrate: i32,
    fps: i32,
) -> Result<Summary, String> {
    let mut muxer = Muxer::new(&path)?;
    let mut video: Option<Video> = None;
    let mut audio: Option<Audio> = None;
    // Sound only joins with the video: chunks before the first frame are let go.
    let mut base_us = None;
    let mut first_frame: Option<Instant> = None;
    let mut no_sound = false;
    let mut frames_open = true;
    loop {
        let mut busy = false;
        let stop_now = stop.load(Ordering::Acquire);
        // Video frames, at most a couple per turn so the sound keeps up.
        for _ in 0..2 {
            match frames.try_recv() {
                Ok(frame) => {
                    busy = true;
                    if video.is_none() {
                        video = Some(video_encoder([frame.width, frame.height], bitrate, fps)?);
                        base_us = Some(frame.time_us);
                        first_frame = Some(Instant::now());
                    }
                    if let Some(v) = &mut video
                        && !v.done
                    {
                        feed_video(v, &frame);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    frames_open = false;
                    break;
                }
            }
        }
        // Sound.
        while let Ok(chunk) = sound.try_recv() {
            busy = true;
            if base_us.is_none() || no_sound {
                continue;
            }
            if audio.is_none() {
                match audio_encoder(chunk.rate, chunk.channels.clamp(1, 2)) {
                    Ok(a) => audio = Some(a),
                    Err(e) => {
                        log::warn!("Horizon: recording without sound: {e}");
                        no_sound = true;
                        continue;
                    }
                }
            }
            if let Some(a) = &mut audio
                && a.rate == chunk.rate
            {
                let channels = a.channels;
                a.waiting.extend(to_pcm(&chunk, channels));
                // A second of sound at most: an encoder that stalls drops the rest.
                let cap = a.rate as usize * channels;
                if a.waiting.len() > cap {
                    let extra = a.waiting.len() - cap;
                    a.waiting.drain(..extra);
                }
            }
        }
        if let (Some(a), Some(base)) = (&mut audio, base_us) {
            feed_audio(a, base);
        }
        // The muxer starts once the encoders said what they make; the sound,
        // when the game plays any, is part of it.
        if let Some(v) = &mut video
            && !v.done
        {
            v.done = drain(&v.codec, &mut muxer, true)?;
        }
        if let Some(a) = &mut audio
            && !a.done
        {
            a.done = drain(&a.codec, &mut muxer, false)?;
        }
        // The game's sound starts within moments of the first frame; a game
        // with sound off (or none yet) records video alone.
        let wait_for_sound = audio.is_some()
            || first_frame.is_some_and(|t| t.elapsed() < Duration::from_millis(400));
        muxer.start_when_ready(wait_for_sound)?;
        // Stop: the end of both streams, then the file is closed.
        if stop_now || !frames_open {
            if let Some(v) = &video
                && let Ok(DequeuedInputBufferResult::Buffer(input)) =
                    v.codec.dequeue_input_buffer(Duration::from_millis(100))
            {
                let time = (v.last_us + 1).max(0) as u64;
                let _ = v.codec.queue_input_buffer(input, 0, 0, time, END_OF_STREAM);
            }
            if let Some(a) = &mut audio {
                feed_audio(a, base_us.unwrap_or(0));
                if let Ok(DequeuedInputBufferResult::Buffer(input)) =
                    a.codec.dequeue_input_buffer(Duration::from_millis(100))
                {
                    let time =
                        base_us.unwrap_or(0) + (a.queued * 1_000_000 / u64::from(a.rate)) as i64;
                    let _ =
                        a.codec
                            .queue_input_buffer(input, 0, 0, time.max(0) as u64, END_OF_STREAM);
                }
            }
            break;
        }
        if !busy {
            std::thread::sleep(Duration::from_millis(3));
        }
    }
    // Drain to the end of both streams, two seconds at most.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let mut finished = true;
        if let Some(v) = &mut video
            && !v.done
        {
            v.done = drain(&v.codec, &mut muxer, true)?;
            finished &= v.done;
        }
        if let Some(a) = &mut audio
            && !a.done
        {
            a.done = drain(&a.codec, &mut muxer, false)?;
            finished &= a.done;
        }
        muxer.start_when_ready(audio.is_some())?;
        if finished {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // Whatever track never said its format: the file goes out without it.
    muxer.start_when_ready(false)?;
    let Some(v) = &video else {
        drop(muxer);
        let _ = std::fs::remove_file(&path);
        return Err("no frames were recorded".into());
    };
    if !muxer.started {
        drop(muxer);
        let _ = std::fs::remove_file(&path);
        return Err("the encoder produced no video".into());
    }
    let summary = Summary {
        path: path.clone(),
        frames: v.frames,
        seconds: (v.last_us - base_us.unwrap_or(0)).max(0) as f64 / 1e6,
        audio: audio.is_some(),
    };
    let _ = v.codec.stop();
    if let Some(a) = &audio {
        let _ = a.codec.stop();
    }
    drop(muxer);
    Ok(summary)
}
