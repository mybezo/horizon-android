//! Voice chat on servers running the Simple Voice Chat plugin or mod (Paper,
//! Fabric, NeoForge), so Horizon players talk with Java players who use it
//! (docs/extras.md#voice-chat). A client of its protocol, compatibility
//! version [`COMPATIBILITY`], written from how that protocol behaves on the
//! wire; none of its code is used.
//!
//! The handshake runs on Minecraft custom payloads: the client asks for a
//! secret ([`request_secret`]) and the server answers with [`Secret`]: a key,
//! a connection id and the UDP port of its voice server. Voice then travels
//! over UDP, each datagram AES-128-GCM sealed with that key, as Opus frames
//! of 20 ms. [`Client`] runs that connection on its own thread.
use aes_gcm::{Aes128Gcm, KeyInit, Nonce, aead::Aead};
use horizon_protocol::buf::{Reader, Writer};
use std::{
    collections::HashMap,
    net::{SocketAddr, ToSocketAddrs, UdpSocket},
    sync::mpsc::{Receiver, Sender, TryRecvError, channel},
    time::{Duration, Instant},
};

/// The protocol version the server checks (`voicechat_compatibility_version`).
pub const COMPATIBILITY: i32 = 21;
/// Client to server: asks for the secret.
pub const REQUEST_SECRET: &str = "voicechat:request_secret";
/// Server to client: the secret.
pub const SECRET: &str = "voicechat:secret";
/// Client to server: muted and disabled.
pub const CLIENT_STATE: &str = "voicechat:client_state";
/// The channels this client hears and sends, as `minecraft:register` lists them.
const CHANNELS: [&str; 5] = [
    SECRET,
    REQUEST_SECRET,
    CLIENT_STATE,
    "voicechat:state",
    "voicechat:states",
];
/// Samples a second this side works in; Opus frames carry no rate, and the
/// other clients decode them at their own (48 kHz).
const RATE: i32 = horizon_protocol::voice::RATE as i32;
const FRAME: usize = horizon_protocol::voice::FRAME;
/// The Opus payload's limit.
const MAX_OPUS: usize = 1275;
/// A datagram's limit.
const MAX_DATAGRAM: usize = 2048;

/// `minecraft:register`'s payload: the channels, each ended by a zero byte.
pub fn register() -> Vec<u8> {
    CHANNELS.join("\0").into_bytes()
}
/// `voicechat:request_secret`'s payload.
pub fn request_secret() -> Vec<u8> {
    COMPATIBILITY.to_be_bytes().to_vec()
}
/// `voicechat:client_state`'s payload.
pub fn client_state(muted: bool, disabled: bool) -> Vec<u8> {
    vec![u8::from(muted), u8::from(disabled)]
}

/// What `voicechat:secret` holds.
#[derive(Clone, Debug, PartialEq)]
pub struct Secret {
    pub key: [u8; 16],
    pub connection: u128,
    pub port: i32,
    pub player: u128,
    /// 0 speech, 1 music, 2 low delay.
    pub codec: u8,
    pub mtu: i32,
    pub distance: f64,
    /// Milliseconds between the server's keep-alives.
    pub keep_alive: i32,
    pub groups: bool,
    /// Where the voice server listens, when not at the game's address.
    pub host: String,
    pub recording: bool,
}
impl Secret {
    pub fn decode(data: &[u8]) -> horizon_protocol::Result<Self> {
        let mut r = Reader::new(data);
        let mut key = [0; 16];
        key.copy_from_slice(r.bytes(16)?);
        Ok(Self {
            key,
            connection: r.uuid()?,
            port: r.i32()?,
            player: r.uuid()?,
            codec: r.u8()?,
            mtu: r.i32()?,
            distance: r.f64()?,
            keep_alive: r.i32()?,
            groups: r.bool()?,
            host: r.string(32767)?,
            recording: r.bool()?,
        })
    }
    #[cfg(test)]
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.bytes(&self.key);
        w.uuid(self.connection);
        w.i32(self.port);
        w.uuid(self.player);
        w.u8(self.codec);
        w.i32(self.mtu);
        w.f64(self.distance);
        w.i32(self.keep_alive);
        w.bool(self.groups);
        w.string(&self.host);
        w.bool(self.recording);
        w.data
    }
}

/// Where the voice server is: the game server's host and the secret's port,
/// unless the server named another host, port or both (`voice_host`).
pub fn endpoint(voice_host: &str, game_host: &str, port: i32) -> (String, i32) {
    let voice_host = voice_host.trim();
    if voice_host.is_empty() {
        return (game_host.to_owned(), port);
    }
    if let Ok(p) = voice_host.parse::<i32>() {
        return (
            game_host.to_owned(),
            if (1..=65535).contains(&p) { p } else { port },
        );
    }
    // host, host:port, [v6] or [v6]:port.
    if let Some(rest) = voice_host.strip_prefix('[')
        && let Some((host, after)) = rest.split_once(']')
    {
        let p = after
            .strip_prefix(':')
            .and_then(|p| p.parse::<i32>().ok())
            .filter(|p| (1..=65535).contains(p));
        return (host.to_owned(), p.unwrap_or(port));
    }
    match voice_host.rsplit_once(':') {
        Some((host, p)) if !host.contains(':') => match p.parse::<i32>() {
            Ok(p) if (1..=65535).contains(&p) => (host.to_owned(), p),
            _ => (host.to_owned(), port),
        },
        _ => (voice_host.to_owned(), port),
    }
}

const MAGIC: u8 = 0xff;
const MIC: u8 = 0x1;
const PLAYER_SOUND: u8 = 0x2;
const GROUP_SOUND: u8 = 0x3;
const LOCATION_SOUND: u8 = 0x4;
const AUTHENTICATE: u8 = 0x5;
const AUTHENTICATE_ACK: u8 = 0x6;
const PING: u8 = 0x7;
const KEEP_ALIVE: u8 = 0x8;
const CONNECTION_CHECK: u8 = 0x9;
const CONNECTION_CHECK_ACK: u8 = 0xa;

/// A packet inside a datagram.
#[derive(Clone, Debug, PartialEq)]
enum Packet {
    Mic {
        data: Vec<u8>,
        sequence: i64,
        whispering: bool,
    },
    /// A player's voice, heard from them (`distance`: where it fades out).
    PlayerSound {
        sender: u128,
        data: Vec<u8>,
        sequence: i64,
        distance: f32,
        whisper: bool,
    },
    /// A group member's voice: not placed.
    GroupSound {
        sender: u128,
        data: Vec<u8>,
        sequence: i64,
    },
    /// A voice heard from a place.
    LocationSound {
        sender: u128,
        at: [f64; 3],
        data: Vec<u8>,
        sequence: i64,
        distance: f32,
    },
    Authenticate,
    AuthenticateAck([u8; 16]),
    Ping(u128, i64),
    KeepAlive,
    ConnectionCheck([u8; 16]),
    ConnectionCheckAck,
}
impl Packet {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        match self {
            Self::Mic {
                data,
                sequence,
                whispering,
            } => {
                w.u8(MIC);
                w.byte_array(data);
                w.i64(*sequence);
                w.bool(*whispering);
            }
            Self::Authenticate => w.u8(AUTHENTICATE),
            Self::KeepAlive => w.u8(KEEP_ALIVE),
            Self::ConnectionCheck(nonce) => {
                w.u8(CONNECTION_CHECK);
                w.bytes(nonce);
            }
            Self::Ping(id, time) => {
                w.u8(PING);
                w.uuid(*id);
                w.i64(*time);
            }
            // The server's packets; written only by the tests.
            Self::PlayerSound {
                sender,
                data,
                sequence,
                distance,
                whisper,
            } => {
                w.u8(PLAYER_SOUND);
                w.uuid(*sender);
                w.uuid(*sender);
                w.byte_array(data);
                w.i64(*sequence);
                w.f32(*distance);
                w.u8(u8::from(*whisper));
            }
            Self::GroupSound {
                sender,
                data,
                sequence,
            } => {
                w.u8(GROUP_SOUND);
                w.uuid(*sender);
                w.uuid(*sender);
                w.byte_array(data);
                w.i64(*sequence);
                w.u8(0);
            }
            Self::LocationSound {
                sender,
                at,
                data,
                sequence,
                distance,
            } => {
                w.u8(LOCATION_SOUND);
                w.uuid(*sender);
                w.uuid(*sender);
                for v in at {
                    w.f64(*v);
                }
                w.byte_array(data);
                w.i64(*sequence);
                w.f32(*distance);
                w.u8(0);
            }
            Self::AuthenticateAck(nonce) => {
                w.u8(AUTHENTICATE_ACK);
                w.bytes(nonce);
            }
            Self::ConnectionCheckAck => w.u8(CONNECTION_CHECK_ACK),
        }
        w.data
    }
    fn decode(data: &[u8]) -> horizon_protocol::Result<Self> {
        let mut r = Reader::new(data);
        let nonce = |r: &mut Reader| -> horizon_protocol::Result<[u8; 16]> {
            let mut n = [0; 16];
            n.copy_from_slice(r.bytes(16)?);
            Ok(n)
        };
        // The flags byte: whispering, and a category name after it.
        let flags = |r: &mut Reader| -> horizon_protocol::Result<bool> {
            let flags = r.u8()?;
            if flags & 2 != 0 {
                r.string(16)?;
            }
            Ok(flags & 1 != 0)
        };
        Ok(match r.u8()? {
            MIC => Self::Mic {
                data: r.byte_array(MAX_OPUS)?,
                sequence: r.i64()?,
                whispering: r.bool()?,
            },
            PLAYER_SOUND => {
                let _channel = r.uuid()?;
                Self::PlayerSound {
                    sender: r.uuid()?,
                    data: r.byte_array(MAX_OPUS)?,
                    sequence: r.i64()?,
                    distance: r.f32()?,
                    whisper: flags(&mut r)?,
                }
            }
            GROUP_SOUND => {
                let _channel = r.uuid()?;
                let p = Self::GroupSound {
                    sender: r.uuid()?,
                    data: r.byte_array(MAX_OPUS)?,
                    sequence: r.i64()?,
                };
                flags(&mut r)?;
                p
            }
            LOCATION_SOUND => {
                let _channel = r.uuid()?;
                let sender = r.uuid()?;
                let at = [r.f64()?, r.f64()?, r.f64()?];
                let p = Self::LocationSound {
                    sender,
                    at,
                    data: r.byte_array(MAX_OPUS)?,
                    sequence: r.i64()?,
                    distance: r.f32()?,
                };
                flags(&mut r)?;
                p
            }
            AUTHENTICATE => Self::Authenticate,
            AUTHENTICATE_ACK => Self::AuthenticateAck(nonce(&mut r)?),
            PING => Self::Ping(r.uuid()?, r.i64()?),
            KEEP_ALIVE => Self::KeepAlive,
            CONNECTION_CHECK => Self::ConnectionCheck(nonce(&mut r)?),
            CONNECTION_CHECK_ACK => Self::ConnectionCheckAck,
            other => {
                return Err(horizon_protocol::Error::new(format!(
                    "voice chat: unknown packet {other}"
                )));
            }
        })
    }
}

/// A packet sealed: a random 12-byte IV, then the AES-GCM ciphertext and tag.
fn seal(cipher: &Aes128Gcm, plain: &[u8]) -> Option<Vec<u8>> {
    let mut iv = [0u8; 12];
    horizon_protocol::crypto::random_bytes(&mut iv).ok()?;
    let sealed = cipher.encrypt(Nonce::from_slice(&iv), plain).ok()?;
    let mut out = iv.to_vec();
    out.extend(sealed);
    Some(out)
}
fn open(cipher: &Aes128Gcm, sealed: &[u8]) -> Option<Vec<u8>> {
    if sealed.len() < 12 + 16 {
        return None;
    }
    let (iv, rest) = sealed.split_at(12);
    cipher.decrypt(Nonce::from_slice(iv), rest).ok()
}
/// A datagram to the server: the magic byte, the connection id, then the
/// sealed packet with its length.
fn client_datagram(cipher: &Aes128Gcm, connection: u128, packet: &Packet) -> Option<Vec<u8>> {
    let sealed = seal(cipher, &packet.encode())?;
    let mut w = Writer::new();
    w.u8(MAGIC);
    w.uuid(connection);
    w.byte_array(&sealed);
    Some(w.data)
}
/// A datagram from the server: the sealed packet with its length, with or
/// without the client's header before it.
fn server_packet(cipher: &Aes128Gcm, datagram: &[u8]) -> Option<Packet> {
    let read = |data: &[u8]| -> Option<Vec<u8>> {
        let mut r = Reader::new(data);
        let sealed = r.byte_array(MAX_DATAGRAM).ok()?;
        (r.remaining() == 0).then_some(sealed)
    };
    let sealed = read(datagram).or_else(|| {
        (datagram.first() == Some(&MAGIC) && datagram.len() > 17)
            .then(|| read(&datagram[17..]))
            .flatten()
    })?;
    Packet::decode(&open(cipher, &sealed)?).ok()
}

/// A voice the server sent, decoded (mono at `horizon_protocol::voice::RATE`).
#[derive(Clone, Debug, PartialEq)]
pub enum Heard {
    /// From the player `sender`, fading out at `distance`.
    Player {
        sender: u128,
        samples: Vec<f32>,
        distance: f32,
    },
    /// From the place `at`.
    Location {
        sender: u128,
        at: [f64; 3],
        samples: Vec<f32>,
        distance: f32,
    },
    /// A group member's, at full volume.
    Group { sender: u128, samples: Vec<f32> },
}

/// What the game asks of the connection.
enum Command {
    /// A frame of the microphone (`FRAME` samples at `RATE`).
    Talk(Vec<f32>),
    /// Talking stopped.
    Stop,
}

/// The connection's state, as the game shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Connecting,
    Connected,
    /// The address could not be found or the socket opened.
    Failed,
}

/// A voice chat connection, on a thread of its own; dropped, it closes.
pub struct Client {
    commands: Sender<Command>,
    heard: Receiver<Heard>,
    status: Receiver<Status>,
    last: Status,
}
impl Client {
    /// Connects to the voice server at `host`:`port` with `secret`.
    pub fn start(secret: Secret, host: String, port: i32) -> Self {
        let (commands, command_rx) = channel();
        let (heard_tx, heard) = channel();
        let (status_tx, status) = channel();
        let _ = std::thread::Builder::new()
            .name("Voice chat".into())
            .spawn(move || {
                let addr = (host.as_str(), port as u16)
                    .to_socket_addrs()
                    .ok()
                    .and_then(|mut a| a.next());
                let Some(addr) = addr else {
                    log::warn!("Horizon: voice chat server {host}:{port} not found");
                    let _ = status_tx.send(Status::Failed);
                    return;
                };
                if let Err(e) = run(&secret, addr, &command_rx, &heard_tx, &status_tx) {
                    log::warn!("Horizon: voice chat connection to {addr} ended: {e}");
                    let _ = status_tx.send(Status::Failed);
                }
            });
        Self {
            commands,
            heard,
            status,
            last: Status::Connecting,
        }
    }
    pub fn talk(&self, frame: Vec<f32>) {
        let _ = self.commands.send(Command::Talk(frame));
    }
    pub fn stop(&self) {
        let _ = self.commands.send(Command::Stop);
    }
    pub fn heard(&self) -> Vec<Heard> {
        self.heard.try_iter().collect()
    }
    pub fn status(&mut self) -> Status {
        if let Some(s) = self.status.try_iter().last() {
            self.last = s;
        }
        self.last
    }
}

/// One sender's decoder and the last frame heard from them.
struct Decoder {
    opus: opus_pure::OpusDecoder,
    sequence: i64,
}

fn run(
    secret: &Secret,
    addr: SocketAddr,
    commands: &Receiver<Command>,
    heard: &Sender<Heard>,
    status: &Sender<Status>,
) -> std::io::Result<()> {
    let socket = UdpSocket::bind(if addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })?;
    socket.connect(addr)?;
    socket.set_read_timeout(Some(Duration::from_millis(10)))?;
    let cipher = Aes128Gcm::new_from_slice(&secret.key)
        .map_err(|_| std::io::Error::other("bad voice chat key"))?;
    let send = |packet: &Packet| {
        if let Some(d) = client_datagram(&cipher, secret.connection, packet) {
            let _ = socket.send(&d);
        }
    };
    let application = match secret.codec {
        1 => opus_pure::Application::Audio,
        2 => opus_pure::Application::RestrictedLowDelay,
        _ => opus_pure::Application::Voip,
    };
    let mut encoder = opus_pure::OpusEncoder::new(RATE, 1, application)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut decoders: HashMap<u128, Decoder> = HashMap::new();
    let keep_alive = Duration::from_millis(secret.keep_alive.max(1000) as u64);
    let mut nonce = None;
    let mut connected = false;
    let mut last_try = Instant::now() - Duration::from_secs(10);
    let mut last_alive = Instant::now();
    let mut sequence = 0i64;
    let mut talking = false;
    let mut opus = vec![0u8; MAX_OPUS];
    let mut buf = vec![0u8; MAX_DATAGRAM + 64];
    let mut samples = vec![0f32; FRAME];
    let _ = status.send(Status::Connecting);
    loop {
        // The game's microphone frames.
        loop {
            match commands.try_recv() {
                Ok(Command::Talk(frame)) if connected => {
                    let Ok(n) = encoder.encode(&frame, FRAME, &mut opus) else {
                        continue;
                    };
                    send(&Packet::Mic {
                        data: opus[..n].to_vec(),
                        sequence,
                        whispering: false,
                    });
                    sequence += 1;
                    talking = true;
                }
                Ok(Command::Talk(_)) => {}
                Ok(Command::Stop) => {
                    if connected && talking {
                        send(&Packet::Mic {
                            data: Vec::new(),
                            sequence,
                            whispering: false,
                        });
                        sequence += 1;
                    }
                    talking = false;
                }
                Err(TryRecvError::Empty) => break,
                // The game let go of the connection.
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        // Authenticate, then prove the address, once a second until answered.
        if !connected && last_try.elapsed() >= Duration::from_secs(1) {
            last_try = Instant::now();
            match nonce {
                None => send(&Packet::Authenticate),
                Some(n) => send(&Packet::ConnectionCheck(n)),
            }
        }
        if connected && last_alive.elapsed() > keep_alive * 10 {
            // The server stopped answering: start over.
            log::warn!("Horizon: voice chat timed out; connecting again");
            connected = false;
            nonce = None;
            decoders.clear();
            let _ = status.send(Status::Connecting);
        }
        let n = match socket.recv(&mut buf) {
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            // An ICMP "port unreachable" from an earlier send: keep trying.
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => continue,
            Err(e) => return Err(e),
        };
        let Some(packet) = server_packet(&cipher, &buf[..n]) else {
            continue;
        };
        let mut voice = |sender: u128, data: &[u8], seq: i64| -> Option<Vec<f32>> {
            let d = match decoders.entry(sender) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => e.insert(Decoder {
                    opus: opus_pure::OpusDecoder::new(RATE, 1).ok()?,
                    sequence: -1,
                }),
            };
            if data.is_empty() {
                // The end of a talk: the next starts afresh.
                d.sequence = -1;
                if let Ok(fresh) = opus_pure::OpusDecoder::new(RATE, 1) {
                    d.opus = fresh;
                }
                return None;
            }
            if d.sequence >= 0 && seq <= d.sequence {
                return None;
            }
            d.sequence = seq;
            let n = d.opus.decode(data, FRAME, &mut samples).ok()?;
            Some(samples[..n].to_vec())
        };
        match packet {
            Packet::AuthenticateAck(n) if nonce.is_none() => {
                nonce = Some(n);
                last_try = Instant::now();
                send(&Packet::ConnectionCheck(n));
            }
            Packet::ConnectionCheckAck if !connected && nonce.is_some() => {
                connected = true;
                last_alive = Instant::now();
                log::info!("Horizon: voice chat connected to {addr}");
                let _ = status.send(Status::Connected);
            }
            Packet::KeepAlive => {
                last_alive = Instant::now();
                send(&Packet::KeepAlive);
            }
            Packet::Ping(id, time) => send(&Packet::Ping(id, time)),
            Packet::PlayerSound {
                sender,
                data,
                sequence,
                distance,
                ..
            } => {
                if let Some(samples) = voice(sender, &data, sequence) {
                    let _ = heard.send(Heard::Player {
                        sender,
                        samples,
                        distance,
                    });
                }
            }
            Packet::LocationSound {
                sender,
                at,
                data,
                sequence,
                distance,
            } => {
                if let Some(samples) = voice(sender, &data, sequence) {
                    let _ = heard.send(Heard::Location {
                        sender,
                        at,
                        samples,
                        distance,
                    });
                }
            }
            Packet::GroupSound {
                sender,
                data,
                sequence,
            } => {
                if let Some(samples) = voice(sender, &data, sequence) {
                    let _ = heard.send(Heard::Group { sender, samples });
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret() -> Secret {
        Secret {
            key: *b"0123456789abcdef",
            connection: 0x1234_5678_9abc_def0_0fed_cba9_8765_4321,
            port: 24454,
            player: 7,
            codec: 0,
            mtu: 1024,
            distance: 48.0,
            keep_alive: 1000,
            groups: true,
            host: String::new(),
            recording: false,
        }
    }

    #[test]
    fn handshake_payloads() {
        assert_eq!(request_secret(), [0, 0, 0, 21]);
        assert_eq!(client_state(false, true), [0, 1]);
        let s = secret();
        assert_eq!(Secret::decode(&s.encode()).unwrap(), s);
        // The fields in order: 16 key bytes, the connection id right after.
        let bytes = s.encode();
        assert_eq!(&bytes[..16], b"0123456789abcdef");
        assert_eq!(&bytes[16..20], &[0x12, 0x34, 0x56, 0x78]);
        assert_eq!(
            String::from_utf8(register()).unwrap().split('\0').next(),
            Some(SECRET)
        );
    }

    #[test]
    fn voice_host_overrides() {
        let e = |h| endpoint(h, "mc.example.net", 24454);
        assert_eq!(e(""), ("mc.example.net".into(), 24454));
        assert_eq!(e("25000"), ("mc.example.net".into(), 25000));
        assert_eq!(e("99999"), ("mc.example.net".into(), 24454));
        assert_eq!(e("voice.example.net"), ("voice.example.net".into(), 24454));
        assert_eq!(
            e("voice.example.net:3000"),
            ("voice.example.net".into(), 3000)
        );
        assert_eq!(e("[2001:db8::1]:3000"), ("2001:db8::1".into(), 3000));
        assert_eq!(e("[2001:db8::1]"), ("2001:db8::1".into(), 24454));
    }

    #[test]
    fn datagrams_are_sealed_and_read_back() {
        let s = secret();
        let cipher = Aes128Gcm::new_from_slice(&s.key).unwrap();
        let mic = Packet::Mic {
            data: vec![1, 2, 3],
            sequence: 5,
            whispering: false,
        };
        let d = client_datagram(&cipher, s.connection, &mic).unwrap();
        assert_eq!(d[0], MAGIC);
        assert_eq!(Reader::new(&d[1..17]).uuid().unwrap(), s.connection);
        // A varint length, then IV, ciphertext (1 + 1 + 3 + 8 + 1 bytes) and tag.
        assert_eq!(d[17] as usize, 12 + 14 + 16);
        assert_eq!(d.len(), 18 + 12 + 14 + 16);
        // The server's own datagrams leave the header out; both read back.
        assert_eq!(server_packet(&cipher, &d), Some(mic.clone()));
        let sealed = seal(&cipher, &mic.encode()).unwrap();
        let mut w = Writer::new();
        w.byte_array(&sealed);
        assert_eq!(server_packet(&cipher, &w.data), Some(mic));
        // Another key can't read it.
        let other = Aes128Gcm::new_from_slice(b"fedcba9876543210").unwrap();
        assert_eq!(server_packet(&other, &w.data), None);
        // Two seals of one packet differ (a fresh IV each).
        assert_ne!(seal(&cipher, &[1]).unwrap(), seal(&cipher, &[1]).unwrap());
    }

    #[test]
    fn server_packets_decode() {
        for p in [
            Packet::PlayerSound {
                sender: 9,
                data: vec![7; 40],
                sequence: 3,
                distance: 48.0,
                whisper: true,
            },
            Packet::LocationSound {
                sender: 9,
                at: [1.0, 2.0, 3.0],
                data: vec![7; 40],
                sequence: 3,
                distance: 24.0,
            },
            Packet::GroupSound {
                sender: 9,
                data: vec![7; 40],
                sequence: 3,
            },
            Packet::AuthenticateAck([3; 16]),
            Packet::ConnectionCheckAck,
            Packet::KeepAlive,
            Packet::Ping(5, 77),
        ] {
            assert_eq!(Packet::decode(&p.encode()).unwrap(), p);
        }
        // A category name after the flags is read past.
        let mut w = Writer::new();
        w.u8(PLAYER_SOUND);
        w.uuid(1);
        w.uuid(2);
        w.byte_array(&[9]);
        w.i64(4);
        w.f32(10.0);
        w.u8(2);
        w.string("music");
        assert!(matches!(
            Packet::decode(&w.data),
            Ok(Packet::PlayerSound {
                sender: 2,
                whisper: false,
                ..
            })
        ));
    }

    /// A whole session against a stand-in server on this machine: the
    /// handshake, a keep-alive, a frame of voice each way.
    #[test]
    fn talks_to_a_server() {
        let s = secret();
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let port = server.local_addr().unwrap().port();
        let cipher = Aes128Gcm::new_from_slice(&s.key).unwrap();
        let mut client = Client::start(s.clone(), "127.0.0.1".into(), i32::from(port));
        let mut buf = [0u8; 4096];
        let mut recv = || -> (Packet, SocketAddr) {
            let (n, from) = server.recv_from(&mut buf).unwrap();
            assert_eq!(buf[0], MAGIC);
            assert_eq!(Reader::new(&buf[1..17]).uuid().unwrap(), s.connection);
            let mut r = Reader::new(&buf[17..n]);
            let sealed = r.byte_array(4096).unwrap();
            (
                Packet::decode(&open(&cipher, &sealed).unwrap()).unwrap(),
                from,
            )
        };
        let reply = |p: Packet, to: SocketAddr| {
            let mut w = Writer::new();
            w.byte_array(&seal(&cipher, &p.encode()).unwrap());
            server.send_to(&w.data, to).unwrap();
        };
        let (p, from) = recv();
        assert_eq!(p, Packet::Authenticate);
        reply(Packet::AuthenticateAck([4; 16]), from);
        let (p, _) = recv();
        assert_eq!(p, Packet::ConnectionCheck([4; 16]));
        reply(Packet::ConnectionCheckAck, from);
        reply(Packet::KeepAlive, from);
        assert_eq!(recv().0, Packet::KeepAlive);
        let deadline = Instant::now() + Duration::from_secs(5);
        while client.status() != Status::Connected {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        // A tone from the microphone arrives as Opus, then the stop.
        let tone: Vec<f32> = (0..FRAME).map(|i| 0.3 * (i as f32 * 0.1).sin()).collect();
        client.talk(tone.clone());
        client.stop();
        let Packet::Mic { data, sequence, .. } = recv().0 else {
            panic!("expected voice")
        };
        assert!(!data.is_empty() && sequence == 0);
        assert_eq!(
            recv().0,
            Packet::Mic {
                data: Vec::new(),
                sequence: 1,
                whispering: false
            }
        );
        // Another player's voice comes back decoded.
        reply(
            Packet::PlayerSound {
                sender: 42,
                data,
                sequence: 0,
                distance: 48.0,
                whisper: false,
            },
            from,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(Heard::Player {
                sender,
                samples,
                distance,
            }) = client.heard().pop()
            {
                assert_eq!((sender, distance, samples.len()), (42, 48.0, FRAME));
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
