//! Proximity voice chat with servers running the Simple Voice Chat plugin
//! or mod (Paper, Fabric...; `horizon_client::voice_svc`,
//! docs/extras.md#voice-chat). Off by default: the Extras page turns it on.
//!
//! `tick_voice` asks the server for its voice chat secret, connects to its
//! UDP port, reads the microphone while the talk key is held (or, with voice
//! activation, while it hears a voice) and plays the voices heard at their
//! speakers' places, so Horizon players and Java players with that mod hear
//! each other.
use super::{Game, Screen};
use horizon_client::{
    audio::{Mic, VOICE_FRAME as FRAME, VOICE_RATE, voice_level},
    extras::Corner,
    extras_hud::{self, Corners},
    hud::HudBatch,
    voice_svc as svc,
};
use horizon_protocol::packets::{configuration::CustomPayload, play::Serverbound as S};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// Voice activation: the loudness (RMS) that counts as talking, and how many
/// frames it keeps sending after the voice stops (400 ms).
const ACTIVATION_LEVEL: f32 = 0.02;
const HANGOVER: u32 = 20;
/// How long a microphone that failed to open waits before the next try.
const RETRY: Duration = Duration::from_secs(5);
/// Microphone samples kept waiting at most (a stalled tick drops the rest).
const MAX_BACKLOG: usize = VOICE_RATE as usize / 2;

/// The window's side.
#[derive(Default)]
pub(crate) struct VoiceClient {
    mic: Option<Mic>,
    /// When the microphone last failed to open, and whether the player was told.
    failed_at: Option<Instant>,
    told: bool,
    samples: Vec<f32>,
    /// What the server was last told: taking part or not.
    sent: Option<bool>,
    /// Sending now, and voice activation's frames left after the voice stops.
    pub(super) talking: bool,
    hangover: u32,
    /// The touch controls' Talk button is held.
    pub(super) touch_held: bool,
    /// Android asked for the microphone permission.
    asked: bool,
    /// Simple Voice Chat: the secret was asked for, the server's answer, the
    /// connection, and whether the player was told it failed.
    svc_asked: bool,
    svc_secret: Option<svc::Secret>,
    svc: Option<svc::Client>,
    svc_told: bool,
    /// Speakers' names by the id they are heard under, where the level has no entity.
    pub(super) names: HashMap<i32, String>,
}

impl Game<'_> {
    /// Leaving a server: the microphone closes and the voices go.
    pub(super) fn voice_stop(&mut self) {
        let touch_held = self.voice.touch_held;
        self.voice = VoiceClient {
            touch_held,
            asked: self.voice.asked,
            ..Default::default()
        };
        self.audio.voice_clear();
    }

    /// Each client tick: asks for Simple Voice Chat's secret, talks to its
    /// UDP connection once the server answers, and sends what the microphone
    /// heard while talking.
    pub(super) fn tick_voice(&mut self) {
        let Some(endpoint) = self
            .remote
            .as_ref()
            .filter(|r| r.joined)
            .map(|r| r.endpoint.clone())
        else {
            return;
        };
        let enabled = self.settings.extras.voice_chat;
        self.tick_svc(enabled, endpoint);
        if !enabled {
            if self.voice.mic.is_some() || self.voice.talking {
                self.voice.mic = None;
                self.voice.talking = false;
                self.audio.voice_clear();
            }
            return;
        }
        self.audio
            .voice_gain(f32::from(self.settings.extras.voice_volume) / 100.0 * self.audio.master);
        // Nobody to talk to yet (a server without voice chat, or still connecting).
        if self.voice.svc.is_none() {
            return;
        }
        if !self.voice_mic_ready() {
            return;
        }
        let Some(mic) = &self.voice.mic else {
            return;
        };
        if mic.failed() {
            log::warn!("Horizon: voice chat lost its microphone; opening it again");
            self.voice.mic = None;
            return;
        }
        mic.take(&mut self.voice.samples);
        if self.voice.samples.len() > MAX_BACKLOG {
            let drop = self.voice.samples.len() - MAX_BACKLOG;
            self.voice.samples.drain(..drop);
        }
        let gain = f32::from(self.settings.extras.mic_volume) / 100.0;
        let held = self.voice_key_held();
        let whole = self.voice.samples.len() / FRAME * FRAME;
        let taken: Vec<f32> = self.voice.samples.drain(..whole).collect();
        for chunk in taken.chunks(FRAME) {
            let frame: Vec<f32> = chunk.iter().map(|s| (s * gain).clamp(-1.0, 1.0)).collect();
            let talking = if self.settings.extras.voice_activation {
                if voice_level(&frame) >= ACTIVATION_LEVEL {
                    self.voice.hangover = HANGOVER;
                } else {
                    self.voice.hangover = self.voice.hangover.saturating_sub(1);
                }
                self.voice.hangover > 0
            } else {
                held
            };
            let Some(svc) = &self.voice.svc else {
                break;
            };
            if self.voice.talking && !talking {
                svc.stop();
            }
            self.voice.talking = talking;
            if talking {
                svc.talk(frame);
            }
        }
    }

    /// Simple Voice Chat: asks for the secret once, connects once it came,
    /// says whether voice chat is on, and plays what the connection heard.
    fn tick_svc(&mut self, enabled: bool, endpoint: Option<(String, u16)>) {
        if enabled && !self.voice.svc_asked {
            self.voice.svc_asked = true;
            self.send_payload("minecraft:register", svc::register());
            self.send_payload(svc::REQUEST_SECRET, svc::request_secret());
        }
        if self.voice.sent != Some(enabled) && self.voice.svc_secret.is_some() {
            self.voice.sent = Some(enabled);
            self.send_payload(svc::CLIENT_STATE, svc::client_state(false, !enabled));
        }
        if !enabled {
            self.voice.svc = None;
            return;
        }
        if self.voice.svc.is_none()
            && let Some(secret) = self.voice.svc_secret.clone()
        {
            let game_host = endpoint
                .map(|(host, _)| host)
                .or_else(|| {
                    let address = &self.remote.as_ref()?.session.address;
                    Some(
                        address
                            .rsplit_once(':')
                            .map_or(address.as_str(), |(h, _)| h)
                            .to_owned(),
                    )
                })
                .unwrap_or_default();
            let (host, port) = svc::endpoint(&secret.host, &game_host, secret.port);
            log::info!("Horizon: voice chat connecting to {host}:{port}");
            self.voice.svc = Some(svc::Client::start(secret, host, port));
        }
        let Some(client) = self.voice.svc.as_mut() else {
            return;
        };
        let failed = client.status() == svc::Status::Failed;
        let heard = client.heard();
        if failed && !self.voice.svc_told {
            self.voice.svc_told = true;
            self.system_message(horizon_client::text::Text::literal(
                "Voice chat: the server's voice chat could not be reached.",
            ));
        }
        for heard in heard {
            let (sender, at, samples, range) = match heard {
                svc::Heard::Player {
                    sender,
                    samples,
                    distance,
                } => (sender, None, samples, distance),
                svc::Heard::Location {
                    sender,
                    at,
                    samples,
                    distance,
                } => (sender, Some(at), samples, distance),
                svc::Heard::Group { sender, samples } => {
                    (sender, Some(self.audio.listener), samples, f32::INFINITY)
                }
            };
            let id = self.svc_speaker(sender);
            let at = at
                .or_else(|| {
                    let [x, y, z] = self.remote_entity_position(id)?;
                    Some([x, y + 1.62, z])
                })
                .unwrap_or(self.audio.listener);
            self.audio.voice_push(id, at, &samples, range);
        }
    }

    /// The id a Simple Voice Chat speaker is heard under: their entity's when
    /// it is in this level, else one made from their UUID; their name kept.
    fn svc_speaker(&mut self, uuid: u128) -> i32 {
        let Some(r) = self.remote.as_ref() else {
            return 0;
        };
        let id = r
            .level_player_id(uuid)
            .unwrap_or(i32::MIN | (uuid as i32 & 0x3fff_ffff));
        if let Some(name) = r.player_name(uuid) {
            self.voice.names.insert(id, name);
        }
        id
    }

    /// `voicechat:secret` from the server.
    pub(super) fn remote_svc_secret(&mut self, data: &[u8]) {
        match svc::Secret::decode(data) {
            Ok(secret) => self.voice.svc_secret = Some(secret),
            Err(e) => log::warn!("Horizon: a bad voice chat secret: {e}"),
        }
    }

    fn send_payload(&self, channel: &str, data: Vec<u8>) {
        self.send(S::CustomPayload(CustomPayload {
            channel: channel.into(),
            data,
        }));
    }

    /// Push to talk: the talk key while playing (not while typing in chat),
    /// or the touch controls' Talk button anywhere.
    fn voice_key_held(&self) -> bool {
        if self.voice.touch_held {
            return true;
        }
        self.focused
            && self.screen == Screen::Playing
            && horizon_client::keybinds::key_code(&self.settings.extras.voice_key)
                .is_some_and(|key| self.physical_keys.contains(&key))
    }

    /// Opens the microphone once it may be: on Android, after the player
    /// allowed it. A failure is said once in the chat and tried again later.
    fn voice_mic_ready(&mut self) -> bool {
        if self.voice.mic.is_some() {
            return true;
        }
        #[cfg(target_os = "android")]
        if !crate::microphone::granted() {
            if !self.voice.asked {
                self.voice.asked = true;
                crate::microphone::request();
            }
            return false;
        }
        if self.voice.failed_at.is_some_and(|at| at.elapsed() < RETRY) {
            return false;
        }
        match Mic::open() {
            Ok(mic) => {
                self.voice.mic = Some(mic);
                self.voice.failed_at = None;
                self.voice.told = false;
                true
            }
            Err(e) => {
                log::warn!("Horizon: voice chat has no microphone: {e}");
                self.voice.failed_at = Some(Instant::now());
                if !self.voice.told {
                    self.voice.told = true;
                    self.system_message(horizon_client::text::Text::literal(format!(
                        "Voice chat: no microphone ({e}). Others can still be heard."
                    )));
                }
                false
            }
        }
    }

    /// Who talks: this player while sending, and the players heard.
    pub(super) fn draw_voice(&self, batch: &mut HudBatch, corners: &mut Corners) {
        if !self.settings.extras.voice_chat || self.voice.svc.is_none() || self.debug {
            return;
        }
        let mut lines: Vec<(String, u32)> = Vec::new();
        if self.voice.talking {
            lines.push(("\u{25cf} Talking".into(), 0x55_ff55));
        }
        let names = self.voice_speaker_names();
        lines.extend(
            names
                .into_iter()
                .map(|n| (format!("\u{266a} {n}"), 0xff_ffff)),
        );
        if lines.is_empty() {
            return;
        }
        let refs: Vec<(&str, u32)> = lines.iter().map(|(t, c)| (t.as_str(), *c)).collect();
        extras_hud::draw_lines(batch, &self.gui.atlas, corners, Corner::TopLeft, &refs);
    }
}
