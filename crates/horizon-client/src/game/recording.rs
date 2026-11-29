//! Video recording (Horizon, Android, off until started): the game as drawn
//! before the touch controls, with its sound, into an MP4 in the app's own
//! `recordings`, then moved to Movies/HorizonAndroid (the gallery export
//! removes the private copy once the gallery has it).
use super::Game;
use horizon_client::text::Text;
use std::cell::RefCell;
use std::time::Duration;

/// Rows of the recording (its width follows the screen's aspect).
const HEIGHT: u32 = 720;
/// The frame rates the hub offers, the first the default.
const FRAME_RATES: [u32; 3] = [30, 60, 24];
/// options.txt keys (Horizon's own): the frame rate, and the virtual mouse in the video.
const FPS_KEY: &str = "horizonRecordFps";
const CURSOR_KEY: &str = "horizonRecordCursor";

/// H.264 bitrate for `fps`: 8 Mbit/s at 30, more for 60, light enough for a
/// phone to keep playing.
fn bitrate(fps: u32) -> i32 {
    (8_000_000 * fps as i32 / 30).clamp(6_000_000, 14_000_000)
}

thread_local! {
    /// The recording in progress, and the ones still writing their file.
    static ACTIVE: RefCell<Option<crate::recorder::Recording>> = const { RefCell::new(None) };
    static FINISHING: RefCell<Vec<crate::recorder::Recording>> = const { RefCell::new(Vec::new()) };
}

fn file_name(dir: &std::path::Path) -> String {
    let base = chrono::Local::now().format("%Y-%m-%d_%H.%M.%S").to_string();
    let mut n = 1;
    loop {
        let name = if n == 1 {
            format!("{base}.mp4")
        } else {
            format!("{base}_{n}.mp4")
        };
        if !dir.join(&name).exists() {
            return name;
        }
        n += 1;
    }
}

impl Game<'_> {
    /// The frame rate recordings use (Advanced tab of the hub).
    pub(super) fn recording_fps(&self) -> u32 {
        let fps = self.settings.file.int(FPS_KEY) as u32;
        if FRAME_RATES.contains(&fps) {
            fps
        } else {
            FRAME_RATES[0]
        }
    }
    /// Whether the virtual mouse is in the video.
    pub(super) fn recording_cursor(&self) -> bool {
        self.settings.file.bool(CURSOR_KEY)
    }
    /// The hub's Recording FPS: 30, 60, 24, then 30 again.
    pub(super) fn cycle_recording_fps(&mut self) {
        use horizon_client::options_file::V;
        let at = FRAME_RATES
            .iter()
            .position(|&f| f == self.recording_fps())
            .unwrap_or(0);
        let next = FRAME_RATES[(at + 1) % FRAME_RATES.len()];
        self.settings.file.set(FPS_KEY, V::Int(next as i32));
        self.settings.save(&Self::options_path());
        if self.recording_elapsed().is_some() {
            self.system_message(Text::literal(format!(
                "The next recording runs at {next} fps."
            )));
        }
    }
    pub(super) fn toggle_recording_cursor(&mut self) {
        use horizon_client::options_file::V;
        let next = !self.recording_cursor();
        self.settings.file.set(CURSOR_KEY, V::Bool(next));
        self.settings.save(&Self::options_path());
    }

    /// How long the current recording has run.
    pub(super) fn recording_elapsed(&self) -> Option<Duration> {
        ACTIVE.with(|a| a.borrow().as_ref().map(|r| r.started.elapsed()))
    }

    /// The hub's Record button and the custom "Record video" action.
    pub(super) fn toggle_recording(&mut self) {
        if self.recording_elapsed().is_some() {
            self.stop_recording();
        } else {
            self.start_recording();
        }
    }

    fn start_recording(&mut self) {
        if self.renderer.is_none() {
            return;
        }
        let dir = crate::backend::game_home().join("recordings");
        let path = dir.join(file_name(&dir));
        let fps = self.recording_fps();
        let sound = horizon_client_render::audio::capture::start();
        let recording = crate::recorder::Recording::start(path, bitrate(fps), fps as i32, sound);
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        renderer.start_recording(recording.frames.clone(), HEIGHT, fps);
        log::info!("Horizon: recording to {}", recording.path.display());
        ACTIVE.with(|a| *a.borrow_mut() = Some(recording));
        self.system_message(Text::colored(
            format!("Recording started (720p, {fps} fps). The touch controls are left out."),
            0xFF5555,
        ));
    }

    pub(super) fn stop_recording(&mut self) {
        let Some(recording) = ACTIVE.with(|a| a.borrow_mut().take()) else {
            return;
        };
        let dropped = self
            .renderer
            .as_mut()
            .map_or(0, |renderer| renderer.stop_recording());
        horizon_client_render::audio::capture::stop();
        recording.stop();
        if dropped > 0 {
            log::info!("Horizon: the recording dropped {dropped} frames");
        }
        FINISHING.with(|f| f.borrow_mut().push(recording));
        self.system_message(Text::literal("Saving the recording..."));
    }

    /// Each frame: the recordings that finished writing go to the gallery.
    pub(super) fn tick_recording(&mut self) {
        // A world closed or a renderer replaced under a recording ends it.
        if self.recording_elapsed().is_some()
            && !self.renderer.as_ref().is_some_and(|r| r.recording())
        {
            self.stop_recording();
        }
        let done: Vec<_> = FINISHING.with(|f| {
            let mut f = f.borrow_mut();
            let (done, still): (Vec<_>, Vec<_>) = f.drain(..).partition(|r| r.is_finished());
            *f = still;
            done
        });
        for recording in done {
            let message = match recording.finished() {
                Ok(summary) => {
                    log::info!(
                        "Horizon: recording finished: {} frames, {:.1} s, sound {}",
                        summary.frames,
                        summary.seconds,
                        summary.audio
                    );
                    match crate::gallery::save_video(&summary.path) {
                        Ok(()) => format!(
                            "Recording finished ({:.0} s){}. Exporting it to the gallery...",
                            summary.seconds,
                            if summary.audio { "" } else { ", without sound" }
                        ),
                        Err(e) => format!("Recording could not be exported to the gallery: {e}"),
                    }
                }
                Err(e) => format!("Recording failed: {e}"),
            };
            self.system_message(Text::literal(message));
        }
    }
}
