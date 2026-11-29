//! Video recording (Horizon, Android, off until started): the game as drawn
//! before the touch controls, with its sound, into an MP4 in the game folder's
//! `recordings`, then exported to Movies/HorizonAndroid.
use super::Game;
use horizon_client::text::Text;
use std::cell::RefCell;
use std::time::Duration;

/// Rows of the recording (its width follows the screen's aspect), frames a
/// second, and the H.264 bitrate: light enough for a phone to keep playing.
const HEIGHT: u32 = 720;
const FPS: u32 = 30;
const BITRATE: i32 = 8_000_000;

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
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        let dir = crate::backend::game_home().join("recordings");
        let path = dir.join(file_name(&dir));
        let sound = horizon_client_render::audio::capture::start();
        let recording = crate::recorder::Recording::start(path, BITRATE, FPS as i32, sound);
        renderer.start_recording(recording.frames.clone(), HEIGHT, FPS);
        log::info!("Horizon: recording to {}", recording.path.display());
        ACTIVE.with(|a| *a.borrow_mut() = Some(recording));
        self.system_message(Text::colored(
            "Recording started (720p, 30 fps). The touch controls are left out.",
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
                        Err(e) => format!(
                            "Recording saved in the game folder (recordings), not the gallery: {e}"
                        ),
                    }
                }
                Err(e) => format!("Recording failed: {e}"),
            };
            self.system_message(Text::literal(message));
        }
    }
}
