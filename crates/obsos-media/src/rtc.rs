//! Соединение WebRTC на str0m (sans-IO): свой поток с UDP-сокетом, кодеры и
//! декодеры дорожек — на своих потоках.
//!
//! Модель — как у `RTCPeerConnection` (и webrtcbin, под который писан
//! servo-media): createOffer → setLocalDescription → setRemoteDescription и
//! т. д. str0m устроен иначе (apply / accept_offer / accept_answer):
//! * createOffer — `sdp_api().apply()`, предложение запоминается до ответа;
//! * setRemoteDescription(offer) — `accept_offer`, ответ готов сразу и
//!   отдаётся в createAnswer;
//! * setRemoteDescription(answer) — `accept_answer`;
//! * setLocalDescription — только смена состояния и выдача кандидатов.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::channel::{ChannelConfig, ChannelId, Reliability};
use str0m::format::Codec;
use str0m::media::{Direction, Frequency, KeyframeRequestKind, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

use crate::codec::{H264Decoder, H264Encoder, OpusDecoder, OpusEncoder, VideoParams};
use crate::devices::CHUNK;
use crate::hub::{Frame, Hub, Kind, Origin, VideoImage};
use crate::turn::{Turn, TurnEvent, TurnServer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SdpKind {
    Offer,
    Answer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signaling {
    Stable,
    HaveLocalOffer,
    HaveRemoteOffer,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gathering {
    New,
    Gathering,
    Complete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IceState {
    New,
    Checking,
    Connected,
    Completed,
    Disconnected,
    Failed,
    Closed,
}

#[derive(Debug)]
pub enum ChannelMsg {
    Text(String),
    Binary(Vec<u8>),
}

/// Канал данных, как его просит страница.
#[derive(Clone, Debug, Default)]
pub struct ChannelInit {
    pub label: String,
    pub ordered: bool,
    pub max_packet_life_time: Option<u16>,
    pub max_retransmits: Option<u16>,
    pub protocol: String,
    pub negotiated: Option<u16>,
}

pub enum PeerEvent {
    LocalCandidate { mline: u32, candidate: String },
    Gathering(Gathering),
    Ice(IceState),
    Signaling(Signaling),
    NegotiationNeeded,
    /// Чужая дорожка: хаб, в который идут декодированные кадры.
    RemoteTrack(Arc<Hub>),
    /// Канал, открытый другой стороной (номер — наш).
    ChannelNew(usize),
    ChannelOpen(usize),
    ChannelClose(usize),
    ChannelMessage(usize, ChannelMsg),
}

pub type Done = Box<dyn FnOnce(Result<(), String>) + Send>;
pub type SdpDone = Box<dyn FnOnce(Result<String, String>) + Send>;
pub type EventSink = Box<dyn Fn(PeerEvent) + Send>;

/// Серверы ICE из строк `RTCPeerConnection` (см. правку servo-script):
/// `stun://host:port`, `turn://логин:пароль@host:port?transport=udp`, `relay`.
#[derive(Clone, Debug, Default)]
pub struct PeerConfig {
    pub stun: Vec<String>,
    pub turn: Vec<String>,
    pub relay_only: bool,
}

impl PeerConfig {
    pub fn parse(lines: &str) -> PeerConfig {
        let mut cfg = PeerConfig::default();
        for line in lines.lines().map(str::trim) {
            if let Some(rest) = line.strip_prefix("stun://").or_else(|| line.strip_prefix("stun:")) {
                cfg.stun.push(rest.split('?').next().unwrap_or(rest).to_string());
            } else if line.starts_with("turn") {
                cfg.turn.push(line.to_string());
            } else if line == "relay" {
                cfg.relay_only = true;
            }
        }
        cfg
    }
}

enum Cmd {
    AddTrack(Arc<Hub>),
    CreateOffer(SdpDone),
    CreateAnswer(SdpDone),
    SetLocal(SdpKind, Done),
    SetRemote(SdpKind, String, Done),
    RemoteCandidate(String),
    CreateChannel(usize, ChannelInit),
    SendChannel(usize, ChannelMsg),
    CloseChannel(usize),
    Close,
}

/// Закодированный кадр от потока кодера.
struct Encoded {
    mid: Mid,
    kind: Kind,
    data: Vec<u8>,
    time: MediaTime,
    wallclock: Instant,
}

struct Shared {
    closed: AtomicBool,
    connected: AtomicBool,
}

/// Вход потока соединения: пакеты от потока приёма и «проснись» от команд
/// и кодеров. Таймаут чтения сокета есть не везде (на FossAi `recv_from`
/// ждёт пакета сколько угодно) - поэтому сокет читает свой поток, а поток
/// соединения ждёт на канале с `recv_timeout` и не пропускает таймеры str0m.
enum Net {
    Packet(SocketAddr, Vec<u8>),
    Wake,
}

#[derive(Clone)]
struct Waker {
    tx: Sender<Net>,
}

impl Waker {
    fn wake(&self) {
        let _ = self.tx.send(Net::Wake);
    }
}

/// Поток приёма: блокирующее чтение сокета, пакеты - в канал. Кончается,
/// когда соединение закрыто (будит его пакет на свой порт из `shutdown`).
fn spawn_reader(socket: UdpSocket, tx: Sender<Net>, shared: Arc<Shared>) -> Result<(), String> {
    thread::Builder::new()
        .name("obsos-rtc-rx".into())
        .spawn(move || {
            let mut buf = vec![0u8; 2048];
            let mut errors = 0u32;
            while !shared.closed.load(Ordering::Relaxed) {
                match socket.recv_from(&mut buf) {
                    Ok((n, source)) => {
                        if tx.send(Net::Packet(source, buf[..n].to_vec())).is_err() {
                            break;
                        }
                    },
                    Err(e) if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                            // На Windows ответ ICMP <порт закрыт> приходит ошибкой чтения.
                            | std::io::ErrorKind::ConnectionReset
                    ) => {},
                    Err(e) => {
                        errors += 1;
                        if errors <= 3 {
                            println!("obsos-media: udp recv: {e}");
                        }
                        thread::sleep(Duration::from_millis(20));
                    },
                }
            }
        })
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Одно соединение. Методы не ждут: ответ — через обратный вызов или событие.
pub struct Peer {
    cmd: Sender<Cmd>,
    waker: Waker,
    next_channel: AtomicUsize,
    shared: Arc<Shared>,
}

impl Peer {
    pub fn new(config: PeerConfig, events: EventSink) -> Result<Peer, String> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| e.to_string())?;
        let port = socket.local_addr().map_err(|e| e.to_string())?.port();
        // Адрес, на который `shutdown` шлёт байт, чтобы поток приёма вышел из recv.
        let waker_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        let (net_tx, net_rx) = mpsc::channel();
        let waker = Waker { tx: net_tx.clone() };
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (enc_tx, enc_rx) = mpsc::channel();
        let shared = Arc::new(Shared { closed: AtomicBool::new(false), connected: AtomicBool::new(false) });
        let reader = socket.try_clone().map_err(|e| e.to_string())?;
        spawn_reader(reader, net_tx, shared.clone())?;
        let io = Io::new(socket, port, waker_addr, config, events, cmd_rx, enc_tx, enc_rx, net_rx, waker.clone(), shared.clone())?;
        thread::Builder::new().name("obsos-rtc".into()).spawn(move || io.run()).map_err(|e| e.to_string())?;
        Ok(Peer { cmd: cmd_tx, waker, next_channel: AtomicUsize::new(1), shared })
    }

    fn send(&self, cmd: Cmd) {
        if self.cmd.send(cmd).is_ok() {
            self.waker.wake();
        }
    }

    pub fn add_track(&self, hub: Arc<Hub>) {
        self.send(Cmd::AddTrack(hub));
    }

    pub fn create_offer(&self, done: SdpDone) {
        self.send(Cmd::CreateOffer(done));
    }

    pub fn create_answer(&self, done: SdpDone) {
        self.send(Cmd::CreateAnswer(done));
    }

    pub fn set_local_description(&self, kind: SdpKind, done: Done) {
        self.send(Cmd::SetLocal(kind, done));
    }

    pub fn set_remote_description(&self, kind: SdpKind, sdp: String, done: Done) {
        self.send(Cmd::SetRemote(kind, sdp, done));
    }

    pub fn add_remote_candidate(&self, candidate: String) {
        self.send(Cmd::RemoteCandidate(candidate));
    }

    /// Канал данных; номер действует сразу, открытие — событием.
    pub fn create_channel(&self, init: ChannelInit) -> usize {
        let id = self.next_channel.fetch_add(1, Ordering::Relaxed);
        self.send(Cmd::CreateChannel(id, init));
        id
    }

    pub fn send_channel(&self, id: usize, msg: ChannelMsg) {
        self.send(Cmd::SendChannel(id, msg));
    }

    pub fn close_channel(&self, id: usize) {
        self.send(Cmd::CloseChannel(id));
    }

    pub fn close(&self) {
        self.send(Cmd::Close);
    }

    pub fn is_connected(&self) -> bool {
        self.shared.connected.load(Ordering::Relaxed)
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.close();
    }
}

struct LocalTrack {
    hub: Arc<Hub>,
    mid: Option<Mid>,
    /// Поток кодера запущен.
    started: bool,
    keyframe: Arc<AtomicBool>,
}

struct RemoteTrack {
    kind: Kind,
    hub: Arc<Hub>,
    tx: Sender<(Arc<[u8]>, bool)>,
    last_pli: Option<Instant>,
}

struct Io {
    rtc: Rtc,
    socket: UdpSocket,
    host: SocketAddr,
    waker_addr: SocketAddr,
    events: EventSink,
    cmd_rx: Receiver<Cmd>,
    enc_tx: Sender<Encoded>,
    enc_rx: Receiver<Encoded>,
    net_rx: Receiver<Net>,
    waker: Waker,
    shared: Arc<Shared>,
    config: PeerConfig,

    signaling: Signaling,
    gathering: Gathering,
    ice: IceState,
    pending: Option<(SdpPendingOffer, String)>,
    answer: Option<String>,
    local_set: bool,
    candidates: Vec<String>,
    stun: Vec<(SocketAddr, [u8; 12])>,
    stun_deadline: Option<Instant>,
    app_negotiated: bool,
    app_pending: bool,
    /// m-line своего предложения (MediaAdded для них str0m не шлёт).
    offered: Vec<(Mid, MediaKind)>,

    local: Vec<LocalTrack>,
    remote: HashMap<Mid, RemoteTrack>,
    pts: HashMap<Mid, Pt>,
    channels: HashMap<usize, ChannelId>,
    channel_ids: HashMap<ChannelId, usize>,
    queued_channels: Vec<(usize, ChannelConfig)>,
    next_remote_channel: usize,
    /// Серверы TURN (relay-кандидаты) и срок, до которого их ждёт сбор кандидатов.
    turns: Vec<Turn>,
    turn_deadline: Option<Instant>,
    /// Кандидаты собеседника, пришедшие до его описания (addIceCandidate раньше
    /// setRemoteDescription): str0m получает их после описания.
    remote_set: bool,
    early_candidates: Vec<Candidate>,
    /// Счётчики RTP для журнала (`OBSOS_MEDIA_STATS=1`, первые пакеты - всегда).
    stats: RtpStats,
}

#[derive(Default)]
struct RtpStats {
    audio_out: u64,
    video_out: u64,
    audio_in: u64,
    video_in: u64,
    seen: Vec<Mid>,
    last: Option<Instant>,
    udp_out: u64,
    udp_in: u64,
    udp_errors: u64,
    loops: u64,
    next_timeout: Option<Instant>,
}

fn stats_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OBSOS_MEDIA_STATS").is_some())
}

impl Io {
    #[allow(clippy::too_many_arguments)]
    fn new(
        socket: UdpSocket,
        port: u16,
        waker_addr: SocketAddr,
        config: PeerConfig,
        events: EventSink,
        cmd_rx: Receiver<Cmd>,
        enc_tx: Sender<Encoded>,
        enc_rx: Receiver<Encoded>,
        net_rx: Receiver<Net>,
        waker: Waker,
        shared: Arc<Shared>,
    ) -> Result<Io, String> {
        let mut cfg = RtcConfig::new()
            .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
            .clear_codecs()
            .enable_opus(true, false);
        // H.264 только Constrained Baseline / Baseline с пакетами FU-A: это
        // и кодирует, и надёжно декодирует OpenH264.
        cfg.codec_config().add_h264(108.into(), Some(109.into()), true, 0x42e01f);
        cfg.codec_config().add_h264(127.into(), Some(121.into()), true, 0x42001f);
        let mut rtc = cfg.build(Instant::now());
        let ip = primary_ip();
        let host = SocketAddr::new(ip, port);
        println!("obsos-media: host address {host}, ice ufrag {}", rtc.direct_api().local_ice_credentials().ufrag);
        let mut candidates = Vec::new();
        if !config.relay_only {
            match Candidate::host(host, "udp") {
                Ok(c) => {
                    if let Some(c) = rtc.add_local_candidate(c) {
                        candidates.push(c.to_sdp_string());
                    }
                },
                Err(e) => log::warn!("obsos-media: host candidate {host}: {e:?}"),
            }
        }
        // TURN (turn.rs): адрес сервера - сразу, выделение - после старта.
        let mut turns = Vec::new();
        for line in config.turn.iter().take(2) {
            match TurnServer::parse(line) {
                Ok(server) => match server.resolve() {
                    Some(addr) if addr.is_ipv4() => turns.push(Turn::new(addr, &server)),
                    _ => log::warn!("obsos-media: {server:?}: no IPv4 address"),
                },
                // Строка не печатается: в ней пароль.
                Err(e) => log::warn!("obsos-media: TURN server skipped: {e}"),
            }
        }
        socket.set_read_timeout(Some(Duration::from_millis(50))).map_err(|e| e.to_string())?;
        let mut io = Io {
            rtc,
            socket,
            host,
            waker_addr,
            events,
            cmd_rx,
            enc_tx,
            enc_rx,
            net_rx,
            waker,
            shared,
            config,
            signaling: Signaling::Stable,
            gathering: Gathering::New,
            ice: IceState::New,
            pending: None,
            answer: None,
            local_set: false,
            candidates,
            stun: Vec::new(),
            stun_deadline: None,
            app_negotiated: false,
            app_pending: false,
            offered: Vec::new(),
            local: Vec::new(),
            remote: HashMap::new(),
            pts: HashMap::new(),
            channels: HashMap::new(),
            channel_ids: HashMap::new(),
            queued_channels: Vec::new(),
            next_remote_channel: 1 << 20,
            turns,
            turn_deadline: None,
            remote_set: false,
            early_candidates: Vec::new(),
            stats: RtpStats::default(),
        };
        io.start_stun();
        io.start_turn();
        Ok(io)
    }

    fn emit(&self, ev: PeerEvent) {
        (self.events)(ev);
    }

    fn run(mut self) {
        let mut buf = vec![0u8; 2048];
        loop {
            // Время - каждый оборот: и пакеты, и «проснись» тоже его двигают.
            if let Err(e) = self.rtc.handle_input(Input::Timeout(Instant::now())) {
                log::warn!("obsos-media: rtc timeout: {e:?}");
            }
            while let Ok(cmd) = self.cmd_rx.try_recv() {
                if !self.command(cmd) {
                    self.shutdown();
                    return;
                }
            }
            while let Ok(enc) = self.enc_rx.try_recv() {
                self.write_media(enc);
            }
            let timeout = match self.drain() {
                Some(t) => t,
                None => {
                    self.shutdown();
                    return;
                },
            };
            self.stats.loops += 1;
            self.stats.next_timeout = Some(timeout);
            self.check_stun_deadline();
            self.turn_tick();
            self.log_stats();
            let now = Instant::now();
            let wait = timeout.saturating_duration_since(now).clamp(Duration::from_millis(1), Duration::from_millis(100));
            let got = match self.net_rx.recv_timeout(wait) {
                Ok(Net::Packet(source, data)) => {
                    let n = data.len().min(buf.len());
                    buf[..n].copy_from_slice(&data[..n]);
                    Ok((n, source))
                },
                Ok(Net::Wake) | Err(mpsc::RecvTimeoutError::Timeout) => Err(std::io::Error::from(std::io::ErrorKind::TimedOut)),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.shutdown();
                    return;
                },
            };
            match got {
                Ok((n, source)) => {
                    // Будильник - один нулевой байт (на FossAi адрес отправителя у
                    // петли не 127.0.0.1); ни STUN, ни DTLS, ни RTP такими не бывают.
                    if source == self.waker_addr || (n == 1 && buf[0] == 0) {
                        continue;
                    }
                    if let Some(i) = self.turns.iter().position(|t| t.server() == source) {
                        self.turn_input(i, &buf[..n]);
                        continue;
                    }
                    if self.stun_response(&buf[..n], source) {
                        continue;
                    }
                    let destination = if source.ip().is_loopback() {
                        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), self.host.port())
                    } else {
                        self.host
                    };
                    self.stats.udp_in += 1;
                    let Ok(contents) = (&buf[..n]).try_into() else { continue };
                    let input = Input::Receive(Instant::now(), Receive { proto: Protocol::Udp, source, destination, contents });
                    if self.rtc.accepts(&input) {
                        if let Err(e) = self.rtc.handle_input(input) {
                            log::warn!("obsos-media: rtc input: {e:?}");
                        }
                    }
                },
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {},
                // На Windows ответ ICMP «порт закрыт» приходит ошибкой чтения.
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {},
                Err(e) => {
                    self.stats.udp_errors += 1;
                    if self.stats.udp_errors <= 3 {
                        println!("obsos-media: udp recv: {e}");
                    }
                },
            }
            if let Err(e) = self.rtc.handle_input(Input::Timeout(Instant::now())) {
                log::warn!("obsos-media: rtc timeout: {e:?}");
            }
        }
    }

    /// Вывести всё, что накопил str0m; `None` — соединение кончилось.
    fn drain(&mut self) -> Option<Instant> {
        loop {
            if !self.rtc.is_alive() {
                return None;
            }
            match self.rtc.poll_output() {
                Ok(Output::Timeout(t)) => return Some(t),
                Ok(Output::Transmit(t)) => {
                    if let Some(i) = self.turns.iter().position(|x| x.relay() == Some(t.source)) {
                        self.turns[i].send_to(Instant::now(), t.destination, &t.contents);
                        self.turn_flush(i);
                    } else {
                        self.stats.udp_out += 1;
                        if let Err(e) = self.socket.send_to(&t.contents, t.destination) {
                            self.stats.udp_errors += 1;
                            if self.stats.udp_errors <= 3 {
                                println!("obsos-media: udp send {}: {e}", t.destination);
                            }
                        }
                    }
                },
                Ok(Output::Event(e)) => self.event(e),
                Err(e) => {
                    log::warn!("obsos-media: rtc: {e:?}");
                    return None;
                },
            }
        }
    }

    fn event(&mut self, e: Event) {
        match e {
            Event::IceConnectionStateChange(s) => {
                let state = match s {
                    IceConnectionState::New => IceState::New,
                    IceConnectionState::Checking => IceState::Checking,
                    IceConnectionState::Connected => IceState::Connected,
                    IceConnectionState::Completed => IceState::Completed,
                    IceConnectionState::Disconnected => IceState::Disconnected,
                    #[allow(unreachable_patterns)]
                    _ => IceState::Failed,
                };
                let up = matches!(state, IceState::Connected | IceState::Completed);
                self.shared.connected.store(up, Ordering::Relaxed);
                if up {
                    // Ключевой кадр сразу после соединения: всё, что было до
                    // него, str0m отбросил.
                    for t in &self.local {
                        t.keyframe.store(true, Ordering::Relaxed);
                    }
                }
                self.set_ice(state);
            },
            Event::MediaAdded(m) => self.media_added(m.mid, m.kind, m.direction),
            Event::MediaChanged(m) => {
                if m.direction.is_sending() {
                    self.bind_local();
                }
            },
            Event::Connected => println!("obsos-media: connected (DTLS and SRTP up)"),
            Event::MediaData(d) => {
                let mid = d.mid;
                let mut want_pli = false;
                if let Some(track) = self.remote.get_mut(&mid) {
                    match track.kind {
                        Kind::Audio => self.stats.audio_in += 1,
                        Kind::Video => self.stats.video_in += 1,
                    }
                    if !self.stats.seen.contains(&mid) {
                        self.stats.seen.push(mid);
                        println!("obsos-media: first {:?} packet received on mid {mid}", track.kind);
                    }
                    if track.tx.send((d.data.clone(), d.contiguous)).is_err() {
                        track.hub.stop();
                    }
                    if track.kind == Kind::Video && !d.contiguous && track.last_pli.is_none_or(|t| t.elapsed() > Duration::from_millis(500)) {
                        track.last_pli = Some(Instant::now());
                        want_pli = true;
                    }
                }
                if want_pli {
                    if let Some(mut w) = self.rtc.writer(mid) {
                        let kind = if w.is_request_keyframe_possible(KeyframeRequestKind::Pli) {
                            KeyframeRequestKind::Pli
                        } else {
                            KeyframeRequestKind::Fir
                        };
                        let _ = w.request_keyframe(None, kind);
                    }
                }
            },
            Event::KeyframeRequest(r) => {
                for t in &self.local {
                    if t.mid == Some(r.mid) {
                        t.keyframe.store(true, Ordering::Relaxed);
                    }
                }
            },
            Event::ChannelOpen(cid, label) => {
                let id = match self.channel_ids.get(&cid) {
                    Some(&id) => id,
                    None => {
                        let id = self.next_remote_channel;
                        self.next_remote_channel += 1;
                        self.channel_ids.insert(cid, id);
                        self.channels.insert(id, cid);
                        log::info!("obsos-media: remote channel {id} '{label}'");
                        self.emit(PeerEvent::ChannelNew(id));
                        id
                    },
                };
                self.emit(PeerEvent::ChannelOpen(id));
            },
            Event::ChannelData(d) => {
                if let Some(&id) = self.channel_ids.get(&d.id) {
                    let msg = if d.binary {
                        ChannelMsg::Binary(d.data)
                    } else {
                        ChannelMsg::Text(String::from_utf8_lossy(&d.data).into_owned())
                    };
                    self.emit(PeerEvent::ChannelMessage(id, msg));
                }
            },
            Event::ChannelClose(cid) => {
                if let Some(id) = self.channel_ids.remove(&cid) {
                    self.channels.remove(&id);
                    self.emit(PeerEvent::ChannelClose(id));
                }
            },
            _ => {},
        }
    }

    fn set_ice(&mut self, state: IceState) {
        if self.ice != state {
            self.ice = state;
            println!("obsos-media: ice {state:?}");
            self.emit(PeerEvent::Ice(state));
        }
    }

    fn set_signaling(&mut self, state: Signaling) {
        if self.signaling != state {
            self.signaling = state;
            self.emit(PeerEvent::Signaling(state));
        }
    }

    fn media_added(&mut self, mid: Mid, kind: MediaKind, direction: Direction) {
        let kind = match kind {
            MediaKind::Audio => Kind::Audio,
            MediaKind::Video => Kind::Video,
        };
        if direction.is_receiving() && !self.remote.contains_key(&mid) {
            let hub = Hub::new(kind, Origin::Remote, format!("remote-{mid}"));
            let tx = spawn_decoder(kind, hub.clone());
            self.remote.insert(mid, RemoteTrack { kind, hub: hub.clone(), tx, last_pli: None });
            self.emit(PeerEvent::RemoteTrack(hub));
        }
        if direction.is_sending() {
            self.bind_local();
        }
    }

    /// Свободные свои дорожки — на согласованные m-line того же вида, где мы
    /// можем передавать.
    fn bind_local(&mut self) {
        let taken: Vec<Mid> = self.local.iter().filter_map(|t| t.mid).collect();
        let mut free: Vec<(Mid, Kind)> = Vec::new();
        for (&mid, track) in &self.remote {
            if taken.contains(&mid) {
                continue;
            }
            if let Some(m) = self.rtc.media(mid) {
                if m.direction().is_sending() {
                    free.push((mid, track.kind));
                }
            }
        }
        // Порядок m-line — по возрастанию (Mid сравнивается как строка).
        free.sort_by_key(|(m, _)| m.to_string());
        for t in self.local.iter_mut().filter(|t| t.mid.is_none()) {
            if let Some(pos) = free.iter().position(|(_, k)| *k == t.hub.kind()) {
                t.mid = Some(free.remove(pos).0);
            }
        }
        self.start_encoders();
    }

    fn start_encoders(&mut self) {
        for t in self.local.iter_mut() {
            let Some(mid) = t.mid else { continue };
            if t.started {
                continue;
            }
            // Можно ли уже писать (m-line согласована и передаёт)?
            if !self.rtc.media(mid).is_some_and(|m| m.direction().is_sending()) {
                continue;
            }
            t.started = true;
            spawn_encoder(mid, t.hub.clone(), t.keyframe.clone(), self.enc_tx.clone(), self.waker.clone(), self.shared.clone());
        }
    }

    fn write_media(&mut self, enc: Encoded) {
        let pt = match self.pts.get(&enc.mid) {
            Some(&pt) => pt,
            None => {
                let Some(w) = self.rtc.writer(enc.mid) else { return };
                let pt = w
                    .payload_params()
                    .find(|p| match enc.kind {
                        Kind::Audio => p.spec().codec == Codec::Opus,
                        Kind::Video => p.spec().codec == Codec::H264,
                    })
                    .map(|p| p.pt());
                let Some(pt) = pt else {
                    log::warn!("obsos-media: no payload type for {:?} on {}", enc.kind, enc.mid);
                    return;
                };
                self.pts.insert(enc.mid, pt);
                pt
            },
        };
        let Some(w) = self.rtc.writer(enc.mid) else { return };
        match w.write(pt, enc.wallclock, enc.time, enc.data) {
            Ok(()) => match enc.kind {
                Kind::Audio => self.stats.audio_out += 1,
                Kind::Video => self.stats.video_out += 1,
            },
            Err(e) => log::debug!("obsos-media: write {}: {e:?}", enc.mid),
        }
    }

    /// `false` — закрыть соединение.
    fn command(&mut self, cmd: Cmd) -> bool {
        match cmd {
            Cmd::AddTrack(hub) => {
                self.local.push(LocalTrack { hub, mid: None, started: false, keyframe: Arc::new(AtomicBool::new(true)) });
                self.bind_local();
                if self.local.iter().any(|t| t.mid.is_none()) {
                    self.emit(PeerEvent::NegotiationNeeded);
                }
            },
            Cmd::CreateOffer(done) => done(self.create_offer()),
            Cmd::CreateAnswer(done) => done(self.answer.clone().ok_or_else(|| String::from("no remote offer"))),
            Cmd::SetLocal(kind, done) => {
                match kind {
                    SdpKind::Offer if self.pending.is_some() => self.set_signaling(Signaling::HaveLocalOffer),
                    SdpKind::Answer if self.answer.is_some() => {
                        self.answer = None;
                        self.set_signaling(Signaling::Stable);
                    },
                    _ => {},
                }
                self.local_set = true;
                self.flush_candidates();
                done(Ok(()));
            },
            Cmd::SetRemote(kind, sdp, done) => {
                let r = self.set_remote(kind, &sdp);
                if r.is_ok() {
                    self.remote_set = true;
                    for cand in std::mem::take(&mut self.early_candidates) {
                        self.rtc.add_remote_candidate(cand);
                    }
                }
                if let Err(ref e) = r {
                    log::warn!("obsos-media: setRemoteDescription({kind:?}): {e}");
                }
                done(r);
            },
            Cmd::RemoteCandidate(c) => {
                let c = c.trim().trim_start_matches("a=");
                if c.is_empty() {
                    return true;
                }
                match Candidate::from_sdp_string(c) {
                    Ok(cand) => {
                        println!("obsos-media: remote candidate {} {:?}{}", cand.addr(), cand.kind(), if self.remote_set { "" } else { " (before the description, kept)" });
                        if self.remote_set {
                            self.rtc.add_remote_candidate(cand);
                        } else {
                            self.early_candidates.push(cand);
                        }
                    },
                    Err(e) => println!("obsos-media: remote candidate skipped ({e:?})"),
                }
            },
            Cmd::CreateChannel(id, init) => {
                let config = ChannelConfig {
                    label: init.label,
                    ordered: init.ordered,
                    reliability: match (init.max_packet_life_time, init.max_retransmits) {
                        (Some(lifetime), _) => Reliability::MaxPacketLifetime { lifetime },
                        (None, Some(retransmits)) => Reliability::MaxRetransmits { retransmits },
                        _ => Reliability::Reliable,
                    },
                    negotiated: init.negotiated,
                    protocol: init.protocol,
                };
                if self.app_negotiated {
                    let mut api = self.rtc.sdp_api();
                    let cid = api.add_channel_with_config(config);
                    if api.apply().is_some() {
                        log::warn!("obsos-media: channel {id} unexpectedly needs negotiation");
                    }
                    self.channels.insert(id, cid);
                    self.channel_ids.insert(cid, id);
                } else {
                    self.queued_channels.push((id, config));
                    self.emit(PeerEvent::NegotiationNeeded);
                }
            },
            Cmd::SendChannel(id, msg) => {
                let Some(&cid) = self.channels.get(&id) else { return true };
                if let Some(mut ch) = self.rtc.channel(cid) {
                    let r = match msg {
                        ChannelMsg::Text(t) => ch.write(false, t.as_bytes()),
                        ChannelMsg::Binary(b) => ch.write(true, &b),
                    };
                    if let Err(e) = r {
                        log::warn!("obsos-media: channel {id} write: {e:?}");
                    }
                }
            },
            Cmd::CloseChannel(id) => {
                if let Some(cid) = self.channels.remove(&id) {
                    self.channel_ids.remove(&cid);
                    self.rtc.direct_api().close_data_channel(cid);
                    self.emit(PeerEvent::ChannelClose(id));
                }
            },
            Cmd::Close => return false,
        }
        true
    }

    fn create_offer(&mut self) -> Result<String, String> {
        if let Some((_, ref sdp)) = self.pending {
            return Ok(sdp.clone());
        }
        let mut api = self.rtc.sdp_api();
        let mut planned: Vec<(usize, Mid)> = Vec::new();
        let mut offered: Vec<(Mid, MediaKind)> = Vec::new();
        for (i, t) in self.local.iter().enumerate() {
            if t.mid.is_none() {
                let kind = match t.hub.kind() {
                    Kind::Audio => MediaKind::Audio,
                    Kind::Video => MediaKind::Video,
                };
                let mid = api.add_media(kind, Direction::SendRecv, Some(String::from("obsos")), None, None);
                planned.push((i, mid));
                offered.push((mid, kind));
            }
        }
        for (id, config) in self.queued_channels.drain(..) {
            let cid = api.add_channel_with_config(config);
            self.channels.insert(id, cid);
            self.channel_ids.insert(cid, id);
        }
        if !api.has_changes() && self.remote.is_empty() {
            // Предложение «только принять» (addTransceiver в Servo не доходит
            // до движка): звук и видео на приём.
            offered.push((api.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None), MediaKind::Audio));
            offered.push((api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None), MediaKind::Video));
        }
        let Some((offer, pending)) = api.apply() else {
            return Err(String::from("nothing to negotiate"));
        };
        for (i, mid) in planned {
            self.local[i].mid = Some(mid);
        }
        self.offered = offered;
        let sdp = offer.to_sdp_string();
        self.pending = Some((pending, sdp.clone()));
        if sdp.contains("m=application") {
            self.app_pending = true;
        }
        Ok(sdp)
    }

    fn set_remote(&mut self, kind: SdpKind, sdp: &str) -> Result<(), String> {
        match kind {
            SdpKind::Offer => {
                let offer = SdpOffer::from_sdp_string(sdp).map_err(|e| e.to_string())?;
                if self.pending.take().is_some() {
                    // Встречное предложение: наше отменяется (rollback).
                    for t in self.local.iter_mut().filter(|t| !t.started) {
                        t.mid = None;
                    }
                }
                let answer = self.rtc.sdp_api().accept_offer(offer).map_err(|e| e.to_string())?;
                if sdp.contains("m=application") {
                    self.app_negotiated = true;
                }
                self.answer = Some(answer.to_sdp_string());
                self.set_signaling(Signaling::HaveRemoteOffer);
                // MediaAdded придут из poll_output — там же привязка дорожек.
                let _ = self.drain();
                self.bind_local();
                Ok(())
            },
            SdpKind::Answer => {
                let answer = SdpAnswer::from_sdp_string(sdp).map_err(|e| e.to_string())?;
                let Some((pending, _)) = self.pending.take() else {
                    return Err(String::from("no local offer"));
                };
                self.rtc.sdp_api().accept_answer(pending, answer).map_err(|e| e.to_string())?;
                if self.app_pending && sdp.contains("m=application") {
                    self.app_negotiated = true;
                }
                self.set_signaling(Signaling::Stable);
                let _ = self.drain();
                for (mid, kind) in std::mem::take(&mut self.offered) {
                    if let Some(dir) = self.rtc.media(mid).map(|m| m.direction()) {
                        self.media_added(mid, kind, dir);
                    }
                }
                self.bind_local();
                Ok(())
            },
        }
    }

    fn flush_candidates(&mut self) {
        if self.gathering == Gathering::New {
            self.gathering = Gathering::Gathering;
            self.emit(PeerEvent::Gathering(Gathering::Gathering));
        }
        for c in std::mem::take(&mut self.candidates) {
            self.emit(PeerEvent::LocalCandidate { mline: 0, candidate: c });
        }
        if self.stun.is_empty() && !self.turn_pending() && self.gathering != Gathering::Complete {
            self.gathering = Gathering::Complete;
            self.emit(PeerEvent::Gathering(Gathering::Complete));
        }
    }

    fn add_candidate(&mut self, c: Candidate) {
        let Some(c) = self.rtc.add_local_candidate(c) else { return };
        let line = c.to_sdp_string();
        if self.local_set {
            self.emit(PeerEvent::LocalCandidate { mline: 0, candidate: line });
        } else {
            self.candidates.push(line);
        }
    }

    // --- STUN: свой внешний адрес (кандидат srflx) -------------------------

    fn start_stun(&mut self) {
        if self.config.relay_only {
            return;
        }
        for server in self.config.stun.clone().iter().take(2) {
            let addr = server.to_socket_addrs().ok().and_then(|mut a| a.find(|a| a.is_ipv4()));
            let Some(addr) = addr else {
                log::debug!("obsos-media: stun {server}: no address");
                continue;
            };
            let mut id = [0u8; 12];
            let _ = getrandom_fill(&mut id);
            let mut req = Vec::with_capacity(20);
            req.extend_from_slice(&0x0001u16.to_be_bytes()); // Binding Request
            req.extend_from_slice(&0u16.to_be_bytes());
            req.extend_from_slice(&0x2112_A442u32.to_be_bytes());
            req.extend_from_slice(&id);
            if self.socket.send_to(&req, addr).is_ok() {
                self.stun.push((addr, id));
            }
        }
        if !self.stun.is_empty() {
            self.stun_deadline = Some(Instant::now() + Duration::from_secs(2));
        }
    }

    fn stun_response(&mut self, buf: &[u8], source: SocketAddr) -> bool {
        let Some(pos) = self.stun.iter().position(|(a, id)| *a == source && buf.len() >= 20 && &buf[8..20] == id) else {
            return false;
        };
        self.stun.remove(pos);
        if let Ok(msg) = str0m::ice::StunMessage::parse(buf) {
            if let Some(mapped) = msg.mapped_address() {
                if mapped != self.host {
                    match Candidate::server_reflexive(mapped, self.host, "udp") {
                        Ok(c) => self.add_candidate(c),
                        Err(e) => log::debug!("obsos-media: srflx {mapped}: {e:?}"),
                    }
                }
            }
        }
        if self.stun.is_empty() {
            self.stun_done();
        }
        true
    }

    fn check_stun_deadline(&mut self) {
        if self.stun_deadline.is_some_and(|d| Instant::now() > d) {
            self.stun.clear();
            self.stun_done();
        }
    }

    fn stun_done(&mut self) {
        self.stun_deadline = None;
        if self.local_set && self.stun.is_empty() && !self.turn_pending() && self.gathering != Gathering::Complete {
            self.gathering = Gathering::Complete;
            self.emit(PeerEvent::Gathering(Gathering::Complete));
        }
    }

    fn shutdown(&mut self) {
        self.shared.closed.store(true, Ordering::Relaxed);
        let _ = self.socket.send_to(&[0], self.waker_addr);
        self.rtc.disconnect();
        for i in 0..self.turns.len() {
            self.turns[i].close();
            self.turn_flush(i);
        }
        for t in self.remote.values() {
            t.hub.stop();
        }
        self.set_signaling(Signaling::Closed);
        self.set_ice(IceState::Closed);
    }

    // --- TURN: relay-кандидаты (turn.rs) ---------------------------------

    fn start_turn(&mut self) {
        if self.turns.is_empty() {
            return;
        }
        let now = Instant::now();
        for i in 0..self.turns.len() {
            log::info!("obsos-media: TURN allocate at {}", self.turns[i].server());
            self.turns[i].start(now);
            self.turn_flush(i);
        }
        // Сбор кандидатов не ждёт сервер дольше 5 с (как STUN - 2 с).
        self.turn_deadline = Some(now + Duration::from_secs(5));
    }

    fn turn_pending(&self) -> bool {
        self.turn_deadline.is_some_and(|d| Instant::now() < d) && self.turns.iter().any(Turn::pending)
    }

    fn turn_flush(&mut self, i: usize) {
        let server = self.turns[i].server();
        for d in self.turns[i].take_out() {
            if let Err(e) = self.socket.send_to(&d, server) {
                log::debug!("obsos-media: TURN send {server}: {e}");
            }
        }
    }

    fn turn_input(&mut self, i: usize, buf: &[u8]) {
        let now = Instant::now();
        if let Some((peer, range)) = self.turns[i].handle(now, buf) {
            if let (Some(relay), Ok(contents)) = (self.turns[i].relay(), (&buf[range]).try_into()) {
                let input = Input::Receive(now, Receive { proto: Protocol::Udp, source: peer, destination: relay, contents });
                if self.rtc.accepts(&input) {
                    if let Err(e) = self.rtc.handle_input(input) {
                        log::warn!("obsos-media: rtc input (relay): {e:?}");
                    }
                }
            }
        }
        self.turn_events(i);
        self.turn_flush(i);
    }

    fn turn_tick(&mut self) {
        let now = Instant::now();
        for i in 0..self.turns.len() {
            self.turns[i].poll(now);
            self.turn_events(i);
            self.turn_flush(i);
        }
        if self.turn_deadline.is_some_and(|d| now >= d) {
            self.turn_deadline = None;
            self.stun_done();
        }
    }

    fn turn_events(&mut self, i: usize) {
        let server = self.turns[i].server();
        for ev in self.turns[i].take_events() {
            match ev {
                TurnEvent::Allocated { relay, mapped } => {
                    println!("obsos-media: TURN {server}: relay {relay}");
                    match Candidate::relayed(relay, self.host, "udp") {
                        Ok(c) => self.add_candidate(c),
                        Err(e) => log::warn!("obsos-media: relay candidate {relay}: {e:?}"),
                    }
                    // Свой внешний адрес - заодно (если STUN не дал).
                    if let Some(mapped) = mapped.filter(|m| *m != self.host && !self.config.relay_only) {
                        if let Ok(c) = Candidate::server_reflexive(mapped, self.host, "udp") {
                            self.add_candidate(c);
                        }
                    }
                },
                TurnEvent::Failed(why) => println!("obsos-media: TURN {server}: {why}"),
            }
            if self.stun.is_empty() && !self.turn_pending() {
                self.stun_done();
            }
        }
    }

    fn log_stats(&mut self) {
        if !stats_on() {
            return;
        }
        let now = Instant::now();
        if self.stats.last.is_some_and(|t| now.duration_since(t) < Duration::from_secs(5)) {
            return;
        }
        self.stats.last = Some(now);
        if !self.shared.connected.load(Ordering::Relaxed) && self.stats.audio_in + self.stats.audio_out + self.stats.udp_out == 0 {
            return;
        }
        let s = &self.stats;
        let relayed: (u64, u64) = self.turns.iter().map(|t| t.stats()).fold((0, 0), |a, t| (a.0 + t.sent, a.1 + t.received));
        println!(
            "obsos-media: rtp sent audio {} video {}, received audio {} video {}, via TURN sent {} received {}, udp out {} in {}, ice {:?}, loops {}, next timer in {:?} ms, remote set {}",
            s.audio_out, s.video_out, s.audio_in, s.video_in, relayed.0, relayed.1, s.udp_out, s.udp_in, self.ice, s.loops,
            s.next_timeout.map(|t| t.saturating_duration_since(now).as_millis()), self.remote_set
        );
    }
}

fn getrandom_fill(buf: &mut [u8]) -> Result<(), ()> {
    // Достаточно и не криптостойкого: номер запроса STUN.
    let seed = Instant::now().elapsed().as_nanos() as u64 ^ (buf.as_ptr() as u64) ^ std::process::id() as u64;
    let mut x = seed ^ 0x9E37_79B9_7F4A_7C15 ^ std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    for b in buf.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
    Ok(())
}

/// Адрес, через который идёт маршрут по умолчанию (без отправки пакетов).
fn primary_ip() -> IpAddr {
    UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .and_then(|s| {
            s.connect((Ipv4Addr::new(8, 8, 8, 8), 53))?;
            s.local_addr()
        })
        .map(|a| a.ip())
        .ok()
        .filter(|ip| !ip.is_unspecified())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

fn spawn_encoder(mid: Mid, hub: Arc<Hub>, keyframe: Arc<AtomicBool>, out: Sender<Encoded>, waker: Waker, shared: Arc<Shared>) {
    let rx = hub.subscribe();
    let kind = hub.kind();
    let screen = hub.origin() == Origin::Screen;
    let r = thread::Builder::new().name(format!("obsos-enc-{mid}")).spawn(move || {
        let start = Instant::now();
        match kind {
            Kind::Audio => {
                let mut enc = match OpusEncoder::new() {
                    Ok(e) => e,
                    Err(e) => return log::warn!("obsos-media: opus encoder: {e}"),
                };
                let mut samples: u64 = 0;
                while let Ok(frame) = rx.recv() {
                    if shared.closed.load(Ordering::Relaxed) {
                        break;
                    }
                    let Frame::Audio(pcm) = frame else { continue };
                    let mut packets = Vec::new();
                    enc.push(&pcm, |p| packets.push(p.to_vec()));
                    for p in packets {
                        let time = MediaTime::new(samples, Frequency::FORTY_EIGHT_KHZ);
                        samples += crate::codec::OPUS_FRAME as u64;
                        let _ = out.send(Encoded { mid, kind, data: p, time, wallclock: Instant::now() });
                        waker.wake();
                    }
                }
            },
            Kind::Video => {
                let params = if screen {
                    VideoParams { bitrate: 1_500_000, fps: 15.0, screen: true }
                } else {
                    VideoParams { bitrate: 800_000, fps: 30.0, screen: false }
                };
                let mut enc = match H264Encoder::new(params) {
                    Ok(e) => e,
                    Err(e) => return log::warn!("obsos-media: h264 encoder: {e}"),
                };
                while let Ok(frame) = rx.recv() {
                    if shared.closed.load(Ordering::Relaxed) {
                        break;
                    }
                    let Frame::Video(img) = frame else { continue };
                    if !shared.connected.load(Ordering::Relaxed) {
                        continue;
                    }
                    if keyframe.swap(false, Ordering::Relaxed) {
                        enc.request_keyframe();
                    }
                    match enc.encode(&img) {
                        Ok(data) if !data.is_empty() => {
                            let time = MediaTime::from_90khz((start.elapsed().as_secs_f64() * 90_000.0) as u64);
                            let _ = out.send(Encoded { mid, kind, data, time, wallclock: Instant::now() });
                            waker.wake();
                        },
                        Ok(_) => {},
                        Err(e) => log::warn!("obsos-media: h264 encode: {e}"),
                    }
                }
            },
        }
    });
    if let Err(e) = r {
        log::warn!("obsos-media: encoder thread: {e}");
    }
}

fn spawn_decoder(kind: Kind, hub: Arc<Hub>) -> Sender<(Arc<[u8]>, bool)> {
    let (tx, rx) = mpsc::channel::<(Arc<[u8]>, bool)>();
    let r = thread::Builder::new().name(format!("obsos-dec-{}", hub.label())).spawn(move || match kind {
        Kind::Audio => {
            let mut dec = match OpusDecoder::new() {
                Ok(d) => d,
                Err(e) => return log::warn!("obsos-media: opus decoder: {e}"),
            };
            while let Ok((data, contiguous)) = rx.recv() {
                if hub.is_ended() {
                    break;
                }
                if !contiguous {
                    if let Ok(pcm) = dec.conceal() {
                        publish_audio(&hub, pcm);
                    }
                }
                match dec.decode(&data) {
                    Ok(pcm) => publish_audio(&hub, pcm),
                    Err(e) => log::debug!("obsos-media: opus decode: {e}"),
                }
            }
        },
        Kind::Video => {
            let mut dec = match H264Decoder::new() {
                Ok(d) => d,
                Err(e) => return log::warn!("obsos-media: h264 decoder: {e}"),
            };
            let mut first = true;
            while let Ok((data, _)) = rx.recv() {
                if hub.is_ended() {
                    break;
                }
                match dec.decode(&data) {
                    Ok(Some(img)) => {
                        if first {
                            first = false;
                            println!("obsos-media: first video frame decoded {}x{}", img.width, img.height);
                        }
                        hub.publish(Frame::Video(Arc::new(img)));
                    },
                    Ok(None) => {},
                    Err(e) => log::debug!("obsos-media: h264 decode: {e}"),
                }
            }
        },
    });
    if let Err(e) = r {
        log::warn!("obsos-media: decoder thread: {e}");
    }
    tx
}

fn publish_audio(hub: &Hub, pcm: &[f32]) {
    for chunk in pcm.chunks(CHUNK) {
        hub.publish(Frame::Audio(chunk.to_vec().into()));
    }
}

#[allow(dead_code)]
fn _assert_send() {
    fn is_send<T: Send>() {}
    is_send::<Peer>();
    is_send::<VideoImage>();
    let _ = Mutex::new(());
}
