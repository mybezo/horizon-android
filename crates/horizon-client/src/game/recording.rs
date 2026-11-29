//! Video recording (Horizon, Android, off until started): the game as drawn
//! before the touch controls, with its sound, into an MP4 in the app's own
//! `recordings`, then moved to Movies/HorizonAndroid (the gallery export
//! removes the private copy once the gallery has it).
use super::Game;
use horizon_client::text::Text;
use std::cell::RefCell;
use std::time::Duration;

/// The recording's rows the hub offers (its width follows the screen's
/// aspect; never more than the frame drawn), the first the default.
const HEIGHTS: [u32; 3] = [720, 1080, 480];
/// The frame rates the hub offers, the first the default.
const FRAME_RATES: [u32; 3] = [30, 60, 24];
/// The hub's recording choices, kept in the game folder's `recording.txt`
/// (`fps:30`, `height:720`, `cursor:false`): options.txt keeps only the
/// options it knows.
#[derive(Clone, Copy)]
struct Prefs {
    fps: u32,
    height: u32,
    cursor: bool,
}

fn prefs_path() -> std::path::PathBuf {
    crate::backend::game_home().join("recording.txt")
}

static PREFS: std::sync::Mutex<Option<Prefs>> = std::sync::Mutex::new(None);

/// The choices, read once from the file.
fn prefs() -> Prefs {
    let mut cached = PREFS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *cached.get_or_insert_with(|| {
        let text = std::fs::read_to_string(prefs_path()).unwrap_or_default();
        let value = |key: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))
                .map(str::trim)
        };
        let number = |key| value(key).and_then(|v| v.parse::<i32>().ok()).unwrap_or(0);
        Prefs {
            fps: offered(number("fps"), &FRAME_RATES),
            height: offered(number("height"), &HEIGHTS),
            cursor: value("cursor") == Some("true"),
        }
    })
}

/// Changes the choices and writes them back.
fn update_prefs(change: impl FnOnce(&mut Prefs)) -> Prefs {
    let mut prefs = prefs();
    change(&mut prefs);
    *PREFS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(prefs);
    let text = format!(
        "fps:{}\nheight:{}\ncursor:{}\n",
        prefs.fps, prefs.height, prefs.cursor
    );
    if let Err(e) = std::fs::write(prefs_path(), text) {
        log::warn!("Horizon: could not save {}: {e}", prefs_path().display());
    }
    prefs
}

/// H.264 bitrate: 8 Mbit/s for 720p at 30 fps, following the pixels a second,
/// light enough for a phone to keep playing.
fn bitrate(fps: u32, height: u32) -> i32 {
    let pixels = f64::from(height) * f64::from(height) * f64::from(fps);
    let base = 720.0 * 720.0 * 30.0;
    ((8_000_000.0 * pixels / base) as i32).clamp(3_000_000, 20_000_000)
}

/// `value` when the hub offers it, else the first choice.
fn offered(value: i32, choices: &[u32]) -> u32 {
    let value = value as u32;
    if choices.contains(&value) {
        value
    } else {
        choices[0]
    }
}

/// The choice after `current`, wrapping round.
fn next(current: u32, choices: &[u32]) -> u32 {
    let at = choices.iter().position(|&c| c == current).unwrap_or(0);
    choices[(at + 1) % choices.len()]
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
        prefs().fps
    }
    /// The rows recordings use (Advanced tab of the hub).
    pub(super) fn recording_height(&self) -> u32 {
        prefs().height
    }
    /// Whether the virtual mouse is in the video.
    pub(super) fn recording_cursor(&self) -> bool {
        prefs().cursor
    }
    /// The hub's Resolution: 720p, 1080p, 480p, then 720p again.
    pub(super) fn cycle_recording_height(&mut self) {
        let height = update_prefs(|p| p.height = next(p.height, &HEIGHTS)).height;
        if self.recording_elapsed().is_some() {
            self.system_message(Text::literal(format!("The next recording is {height}p.")));
        }
    }
    /// The hub's Recording FPS: 30, 60, 24, then 30 again.
    pub(super) fn cycle_recording_fps(&mut self) {
        let fps = update_prefs(|p| p.fps = next(p.fps, &FRAME_RATES)).fps;
        if self.recording_elapsed().is_some() {
            self.system_message(Text::literal(format!(
                "The next recording runs at {fps} fps."
            )));
        }
    }
    pub(super) fn toggle_recording_cursor(&mut self) {
        update_prefs(|p| p.cursor = !p.cursor);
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
        let height = self.recording_height();
        let sound = horizon_client_render::audio::capture::start();
        let recording =
            crate::recorder::Recording::start(path, bitrate(fps, height), fps as i32, sound);
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        renderer.start_recording(recording.frames.clone(), height, fps);
        log::info!("Horizon: recording to {}", recording.path.display());
        ACTIVE.with(|a| *a.borrow_mut() = Some(recording));
        self.system_message(Text::colored(
            format!("Recording started ({height}p, {fps} fps). The touch controls are left out."),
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
