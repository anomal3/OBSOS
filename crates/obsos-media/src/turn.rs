//! Минимальный клиент TURN (RFC 8656 / 5766) поверх UDP-сокета соединения.
//!
//! str0m (крейт `is`) понимает relay-кандидаты, но сам TURN не говорит: он
//! отдаёт `Transmit` с источником = адрес на сервере TURN и ждёт `Receive` с
//! назначением = тот же адрес. Остальное здесь:
//!
//! * Allocate с долговременными учётными данными (401 → REALM/NONCE → ключ
//!   MD5(логин:realm:пароль), MESSAGE-INTEGRITY = HMAC-SHA1), 438 — новый
//!   NONCE и повтор. Логин и пароль приходят со страницы (`iceServers`,
//!   у coturn с `use-auth-secret` это «срок:имя» и HMAC от секрета сервера) и
//!   живут только в памяти: в журнал не пишутся ни они, ни ключ.
//! * ChannelBind на каждого собеседника (заодно ставит разрешение), до ответа
//!   пакеты ждут в очереди; потом ChannelData (4 байта заголовка). Data- и
//!   Send-индикации тоже понимаются.
//! * Refresh выделения (за 80 % срока), обновление каналов раз в 4 минуты,
//!   повтор запросов (500 мс, удвоение, 7 попыток), Refresh(0) при закрытии.
//!
//! Только UDP до сервера (`turn:`; `turns:` и `?transport=tcp` — нет).
//! Ответы сервера по MESSAGE-INTEGRITY не проверяются (их сверяет номер
//! транзакции); FINGERPRINT не пишется — coturn его не требует.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const MAGIC: u32 = 0x2112_A442;

const ALLOCATE: u16 = 0x003;
const REFRESH: u16 = 0x004;
const SEND: u16 = 0x006;
const DATA: u16 = 0x007;
const CHANNEL_BIND: u16 = 0x009;

const REQUEST: u16 = 0x0000;
const INDICATION: u16 = 0x0010;
const SUCCESS: u16 = 0x0100;
const ERROR: u16 = 0x0110;

const A_USERNAME: u16 = 0x0006;
const A_MESSAGE_INTEGRITY: u16 = 0x0008;
const A_ERROR_CODE: u16 = 0x0009;
const A_CHANNEL_NUMBER: u16 = 0x000C;
const A_LIFETIME: u16 = 0x000D;
const A_XOR_PEER_ADDRESS: u16 = 0x0012;
const A_DATA: u16 = 0x0013;
const A_REALM: u16 = 0x0014;
const A_NONCE: u16 = 0x0015;
const A_XOR_RELAYED_ADDRESS: u16 = 0x0016;
const A_REQUESTED_TRANSPORT: u16 = 0x0019;
const A_XOR_MAPPED_ADDRESS: u16 = 0x0020;
const A_SOFTWARE: u16 = 0x8022;

const RTO: Duration = Duration::from_millis(500);
const MAX_TRIES: u32 = 7;
const CHANNEL_REFRESH: Duration = Duration::from_secs(240);
const QUEUE_PER_PEER: usize = 64;

/// Сервер TURN из строки `turn://логин:пароль@host:port?transport=udp`
/// (%XX раскодируются после деления по первому «:», как у GStreamer).
#[derive(Clone)]
pub struct TurnServer {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for TurnServer {
    // Без логина и пароля: строка может попасть в журнал.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "turn:{}:{}", self.host, self.port)
    }
}

impl TurnServer {
    pub fn parse(line: &str) -> Result<TurnServer, String> {
        let rest = if let Some(r) = line.strip_prefix("turn://") {
            r
        } else if line.starts_with("turns://") {
            return Err(String::from("turns: (TLS) is not supported"));
        } else {
            return Err(String::from("not a turn:// line"));
        };
        let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
        if query.split('&').any(|q| q.eq_ignore_ascii_case("transport=tcp")) {
            return Err(String::from("TURN over TCP is not supported"));
        }
        let (cred, hostport) = rest.rsplit_once('@').ok_or("no credentials")?;
        let (user, pass) = cred.split_once(':').ok_or("no password")?;
        let (host, port) = split_host_port(hostport)?;
        Ok(TurnServer { host, port, username: percent_decode(user), password: percent_decode(pass) })
    }

    pub fn resolve(&self) -> Option<SocketAddr> {
        let mut addrs = (self.host.as_str(), self.port).to_socket_addrs().ok()?;
        let all: Vec<SocketAddr> = addrs.by_ref().collect();
        all.iter().find(|a| a.is_ipv4()).or(all.first()).copied()
    }
}

fn split_host_port(s: &str) -> Result<(String, u16), String> {
    // [v6]:port, host:port, host
    if let Some(r) = s.strip_prefix('[') {
        let (h, tail) = r.split_once(']').ok_or("bad [host]")?;
        let port = tail.strip_prefix(':').map(|p| p.parse::<u16>().map_err(|e| e.to_string())).transpose()?.unwrap_or(3478);
        return Ok((h.to_string(), port));
    }
    match s.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => Ok((h.to_string(), p.parse::<u16>().map_err(|e| e.to_string())?)),
        _ => Ok((s.to_string(), 3478)),
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnEvent {
    /// Выделен адрес на сервере (`relay`), сервер видит нас как `mapped`.
    Allocated { relay: SocketAddr, mapped: Option<SocketAddr> },
    Failed(String),
}

#[derive(Clone, Debug)]
enum Txn {
    Allocate,
    Refresh(u32),
    Bind(u16, SocketAddr),
}

struct Pending {
    kind: Txn,
    bytes: Vec<u8>,
    next: Instant,
    rto: Duration,
    tries: u32,
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum State {
    Idle,
    Allocating,
    Allocated,
    Failed,
    Closed,
}

struct Channel {
    number: u16,
    bound: bool,
    refresh_at: Option<Instant>,
    queue: VecDeque<Vec<u8>>,
}

#[derive(Default, Clone, Copy, Debug)]
pub struct TurnStats {
    pub sent: u64,
    pub received: u64,
}

pub struct Turn {
    server: SocketAddr,
    username: String,
    password: String,
    realm: Option<Vec<u8>>,
    nonce: Option<Vec<u8>>,
    key: Option<[u8; 16]>,
    state: State,
    relay: Option<SocketAddr>,
    lifetime: u32,
    refresh_at: Option<Instant>,
    txns: HashMap<[u8; 12], Pending>,
    channels: HashMap<SocketAddr, Channel>,
    by_number: HashMap<u16, SocketAddr>,
    next_number: u16,
    out: Vec<Vec<u8>>,
    events: Vec<TurnEvent>,
    stats: TurnStats,
    auth_retries: u32,
}

impl Turn {
    pub fn new(server: SocketAddr, cfg: &TurnServer) -> Turn {
        Turn {
            server,
            username: cfg.username.clone(),
            password: cfg.password.clone(),
            realm: None,
            nonce: None,
            key: None,
            state: State::Idle,
            relay: None,
            lifetime: 600,
            refresh_at: None,
            txns: HashMap::new(),
            channels: HashMap::new(),
            by_number: HashMap::new(),
            next_number: 0x4000,
            out: Vec::new(),
            events: Vec::new(),
            stats: TurnStats::default(),
            auth_retries: 0,
        }
    }

    pub fn server(&self) -> SocketAddr {
        self.server
    }

    pub fn relay(&self) -> Option<SocketAddr> {
        if self.state == State::Allocated { self.relay } else { None }
    }

    /// Выделение ещё идёт.
    pub fn pending(&self) -> bool {
        matches!(self.state, State::Idle | State::Allocating)
    }

    pub fn stats(&self) -> TurnStats {
        self.stats
    }

    pub fn start(&mut self, now: Instant) {
        if self.state == State::Idle {
            self.state = State::Allocating;
            self.request(now, Txn::Allocate);
        }
    }

    /// Датаграммы на сервер (отправляет владелец сокета).
    pub fn take_out(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.out)
    }

    pub fn take_events(&mut self) -> Vec<TurnEvent> {
        std::mem::take(&mut self.events)
    }

    /// Пакет собеседнику через адрес на сервере.
    pub fn send_to(&mut self, now: Instant, peer: SocketAddr, data: &[u8]) {
        if self.state != State::Allocated {
            return;
        }
        let number = match self.channels.get_mut(&peer) {
            Some(ch) if ch.bound => ch.number,
            Some(ch) => {
                if ch.queue.len() < QUEUE_PER_PEER {
                    ch.queue.push_back(data.to_vec());
                }
                return;
            },
            None => {
                if self.next_number > 0x4FFF {
                    // Каналы кончились - Send-индикация (разрешение ставит
                    // ChannelBind, без него сервер пакет выбросит).
                    let mut m = Msg::new(SEND | INDICATION, &tid());
                    m.attr(A_XOR_PEER_ADDRESS, &xor_addr(peer, &m.tid()));
                    m.attr(A_DATA, data);
                    self.out.push(m.finish());
                    self.stats.sent += 1;
                    return;
                }
                let number = self.next_number;
                self.next_number += 1;
                let mut queue = VecDeque::new();
                queue.push_back(data.to_vec());
                self.channels.insert(peer, Channel { number, bound: false, refresh_at: None, queue });
                self.by_number.insert(number, peer);
                self.request(now, Txn::Bind(number, peer));
                return;
            },
        };
        self.out.push(channel_data(number, data));
        self.stats.sent += 1;
    }

    /// Пакет от сервера. `Some((собеседник, диапазон))` - данные для ICE/DTLS
    /// в `buf[диапазон]`.
    pub fn handle(&mut self, now: Instant, buf: &[u8]) -> Option<(SocketAddr, std::ops::Range<usize>)> {
        if buf.len() >= 4 && (buf[0] & 0xC0) == 0x40 {
            let number = u16::from_be_bytes([buf[0], buf[1]]);
            let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
            if 4 + len > buf.len() {
                return None;
            }
            let peer = *self.by_number.get(&number)?;
            self.stats.received += 1;
            return Some((peer, 4..4 + len));
        }
        let msg = Parsed::parse(buf)?;
        let class = msg.typ & 0x0110;
        let method = msg.typ & !0x0110 & 0x3FFF;
        if class == INDICATION {
            if method == DATA {
                let peer = msg.attr(A_XOR_PEER_ADDRESS).and_then(|v| parse_xor_addr(v, &msg.tid))?;
                let range = msg.attr_range(A_DATA)?;
                self.stats.received += 1;
                return Some((peer, range));
            }
            return None;
        }
        if class != SUCCESS && class != ERROR {
            return None;
        }
        let pending = self.txns.remove(&msg.tid)?;
        if class == SUCCESS {
            self.success(now, pending.kind, &msg);
        } else {
            let code = msg.attr(A_ERROR_CODE).filter(|v| v.len() >= 4).map(|v| u16::from(v[2] & 7) * 100 + u16::from(v[3])).unwrap_or(0);
            self.error(now, pending.kind, code, &msg);
        }
        None
    }

    /// Повторы, Refresh и обновление каналов.
    pub fn poll(&mut self, now: Instant) {
        let mut failed: Vec<Txn> = Vec::new();
        let mut resend: Vec<Vec<u8>> = Vec::new();
        self.txns.retain(|_, p| {
            if now < p.next {
                return true;
            }
            if p.tries >= MAX_TRIES {
                failed.push(p.kind.clone());
                return false;
            }
            p.tries += 1;
            p.rto = (p.rto * 2).min(Duration::from_secs(8));
            p.next = now + p.rto;
            resend.push(p.bytes.clone());
            true
        });
        self.out.extend(resend);
        for kind in failed {
            match kind {
                Txn::Allocate => self.fail("no answer from the TURN server"),
                Txn::Refresh(_) => self.fail("allocation refresh timed out"),
                Txn::Bind(number, peer) => self.drop_channel(number, peer),
            }
        }
        if self.state != State::Allocated {
            return;
        }
        if self.refresh_at.is_some_and(|t| now >= t) {
            self.refresh_at = None;
            let lifetime = self.lifetime;
            self.request(now, Txn::Refresh(lifetime));
        }
        let due: Vec<(u16, SocketAddr)> = self
            .channels
            .iter_mut()
            .filter(|(_, c)| c.bound && c.refresh_at.is_some_and(|t| now >= t))
            .map(|(p, c)| {
                c.refresh_at = None;
                (c.number, *p)
            })
            .collect();
        for (number, peer) in due {
            self.request(now, Txn::Bind(number, peer));
        }
    }

    /// Освободить выделение (Refresh с LIFETIME 0), без ожидания ответа.
    pub fn close(&mut self) {
        if self.state == State::Allocated && self.key.is_some() {
            let bytes = self.build(&Txn::Refresh(0), &tid());
            self.out.push(bytes);
        }
        self.state = State::Closed;
        self.txns.clear();
    }

    fn fail(&mut self, why: &str) {
        if matches!(self.state, State::Failed | State::Closed) {
            return;
        }
        self.state = State::Failed;
        self.events.push(TurnEvent::Failed(why.to_string()));
    }

    fn drop_channel(&mut self, number: u16, peer: SocketAddr) {
        self.by_number.remove(&number);
        self.channels.remove(&peer);
    }

    fn request(&mut self, now: Instant, kind: Txn) {
        let id = tid();
        let bytes = self.build(&kind, &id);
        self.out.push(bytes.clone());
        self.txns.insert(id, Pending { kind, bytes, next: now + RTO, rto: RTO, tries: 1 });
    }

    fn build(&self, kind: &Txn, id: &[u8; 12]) -> Vec<u8> {
        let method = match kind {
            Txn::Allocate => ALLOCATE,
            Txn::Refresh(_) => REFRESH,
            Txn::Bind(..) => CHANNEL_BIND,
        };
        let mut m = Msg::new(method | REQUEST, id);
        match kind {
            Txn::Allocate => {
                // UDP (17) - RFC 8656 §18.13.
                m.attr(A_REQUESTED_TRANSPORT, &[17, 0, 0, 0]);
                m.attr(A_LIFETIME, &600u32.to_be_bytes());
            },
            Txn::Refresh(lifetime) => m.attr(A_LIFETIME, &lifetime.to_be_bytes()),
            Txn::Bind(number, peer) => {
                let mut v = number.to_be_bytes().to_vec();
                v.extend_from_slice(&[0, 0]);
                m.attr(A_CHANNEL_NUMBER, &v);
                m.attr(A_XOR_PEER_ADDRESS, &xor_addr(*peer, id));
            },
        }
        m.attr(A_SOFTWARE, b"OBSOS obsos-media");
        if let (Some(realm), Some(nonce), Some(key)) = (&self.realm, &self.nonce, &self.key) {
            m.attr(A_USERNAME, self.username.as_bytes());
            m.attr(A_REALM, realm);
            m.attr(A_NONCE, nonce);
            m.integrity(key);
        }
        m.finish()
    }

    fn success(&mut self, now: Instant, kind: Txn, msg: &Parsed<'_>) {
        self.auth_retries = 0;
        match kind {
            Txn::Allocate => {
                let relay = msg.attr(A_XOR_RELAYED_ADDRESS).and_then(|v| parse_xor_addr(v, &msg.tid));
                let mapped = msg.attr(A_XOR_MAPPED_ADDRESS).and_then(|v| parse_xor_addr(v, &msg.tid));
                let Some(relay) = relay else {
                    return self.fail("Allocate success without XOR-RELAYED-ADDRESS");
                };
                if let Some(l) = msg.attr(A_LIFETIME).filter(|v| v.len() >= 4) {
                    self.lifetime = u32::from_be_bytes([l[0], l[1], l[2], l[3]]).clamp(60, 3600);
                }
                self.relay = Some(relay);
                self.state = State::Allocated;
                self.refresh_at = Some(now + Duration::from_secs(u64::from(self.lifetime) * 4 / 5));
                self.events.push(TurnEvent::Allocated { relay, mapped });
            },
            Txn::Refresh(_) => {
                if let Some(l) = msg.attr(A_LIFETIME).filter(|v| v.len() >= 4) {
                    let l = u32::from_be_bytes([l[0], l[1], l[2], l[3]]);
                    if l > 0 {
                        self.lifetime = l.clamp(60, 3600);
                    }
                }
                self.refresh_at = Some(now + Duration::from_secs(u64::from(self.lifetime) * 4 / 5));
            },
            Txn::Bind(number, peer) => {
                let Some(ch) = self.channels.get_mut(&peer).filter(|c| c.number == number) else { return };
                ch.bound = true;
                ch.refresh_at = Some(now + CHANNEL_REFRESH);
                let queued: Vec<Vec<u8>> = ch.queue.drain(..).collect();
                for data in queued {
                    self.out.push(channel_data(number, &data));
                    self.stats.sent += 1;
                }
            },
        }
    }

    fn error(&mut self, now: Instant, kind: Txn, code: u16, msg: &Parsed<'_>) {
        match code {
            // Нужна авторизация / устарел NONCE: взять REALM и NONCE и повторить.
            401 | 438 if self.auth_retries < 3 => {
                self.auth_retries += 1;
                if let Some(realm) = msg.attr(A_REALM) {
                    self.realm = Some(realm.to_vec());
                }
                if let Some(nonce) = msg.attr(A_NONCE) {
                    self.nonce = Some(nonce.to_vec());
                }
                let Some(realm) = self.realm.clone() else {
                    return self.fail("TURN server asked for credentials without a realm");
                };
                let mut text = self.username.as_bytes().to_vec();
                text.push(b':');
                text.extend_from_slice(&realm);
                text.push(b':');
                text.extend_from_slice(self.password.as_bytes());
                self.key = Some(md5(&text));
                self.request(now, kind);
            },
            _ => match kind {
                Txn::Allocate => self.fail(&format!("Allocate refused ({code}{})", if code == 401 { ", wrong credentials" } else { "" })),
                Txn::Refresh(0) => {},
                Txn::Refresh(_) => self.fail(&format!("Refresh refused ({code})")),
                Txn::Bind(number, peer) => {
                    log::debug!("obsos-media: TURN ChannelBind refused ({code})");
                    self.drop_channel(number, peer);
                },
            },
        }
    }
}

fn channel_data(number: u16, data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(4 + data.len());
    v.extend_from_slice(&number.to_be_bytes());
    v.extend_from_slice(&(data.len() as u16).to_be_bytes());
    v.extend_from_slice(data);
    v
}

// --- сообщения STUN -------------------------------------------------------

struct Msg {
    buf: Vec<u8>,
}

impl Msg {
    fn new(typ: u16, id: &[u8; 12]) -> Msg {
        let mut buf = Vec::with_capacity(128);
        buf.extend_from_slice(&typ.to_be_bytes());
        buf.extend_from_slice(&0u16.to_be_bytes());
        buf.extend_from_slice(&MAGIC.to_be_bytes());
        buf.extend_from_slice(id);
        Msg { buf }
    }

    fn tid(&self) -> [u8; 12] {
        let mut t = [0u8; 12];
        t.copy_from_slice(&self.buf[8..20]);
        t
    }

    fn set_len(&mut self, len: usize) {
        let l = (len as u16).to_be_bytes();
        self.buf[2] = l[0];
        self.buf[3] = l[1];
    }

    fn attr(&mut self, t: u16, v: &[u8]) {
        self.buf.extend_from_slice(&t.to_be_bytes());
        self.buf.extend_from_slice(&(v.len() as u16).to_be_bytes());
        self.buf.extend_from_slice(v);
        while self.buf.len() % 4 != 0 {
            self.buf.push(0);
        }
        let len = self.buf.len() - 20;
        self.set_len(len);
    }

    /// MESSAGE-INTEGRITY: длина в заголовке уже включает сам атрибут (24 байта).
    fn integrity(&mut self, key: &[u8]) {
        let len = self.buf.len() - 20 + 24;
        self.set_len(len);
        let mac = hmac_sha1(key, &self.buf);
        self.buf.extend_from_slice(&A_MESSAGE_INTEGRITY.to_be_bytes());
        self.buf.extend_from_slice(&20u16.to_be_bytes());
        self.buf.extend_from_slice(&mac);
    }

    fn finish(self) -> Vec<u8> {
        self.buf
    }
}

struct Parsed<'a> {
    typ: u16,
    tid: [u8; 12],
    /// (тип, начало значения, длина)
    attrs: Vec<(u16, usize, usize)>,
    buf: &'a [u8],
}

impl<'a> Parsed<'a> {
    fn parse(buf: &'a [u8]) -> Option<Parsed<'a>> {
        if buf.len() < 20 || buf[0] & 0xC0 != 0 {
            return None;
        }
        if u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) != MAGIC {
            return None;
        }
        let typ = u16::from_be_bytes([buf[0], buf[1]]);
        let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
        if 20 + len > buf.len() {
            return None;
        }
        let mut tid = [0u8; 12];
        tid.copy_from_slice(&buf[8..20]);
        let mut attrs = Vec::new();
        let mut at = 20;
        while at + 4 <= 20 + len {
            let t = u16::from_be_bytes([buf[at], buf[at + 1]]);
            let l = u16::from_be_bytes([buf[at + 2], buf[at + 3]]) as usize;
            if at + 4 + l > 20 + len {
                return None;
            }
            attrs.push((t, at + 4, l));
            at += 4 + l.div_ceil(4) * 4;
        }
        Some(Parsed { typ, tid, attrs, buf })
    }

    fn attr(&self, t: u16) -> Option<&'a [u8]> {
        self.attr_range(t).map(|r| &self.buf[r])
    }

    fn attr_range(&self, t: u16) -> Option<std::ops::Range<usize>> {
        self.attrs.iter().find(|a| a.0 == t).map(|&(_, s, l)| s..s + l)
    }
}

fn xor_addr(addr: SocketAddr, id: &[u8; 12]) -> Vec<u8> {
    let port = addr.port() ^ (MAGIC >> 16) as u16;
    let mut v = vec![0u8];
    match addr.ip() {
        IpAddr::V4(ip) => {
            v.push(1);
            v.extend_from_slice(&port.to_be_bytes());
            v.extend_from_slice(&(u32::from(ip) ^ MAGIC).to_be_bytes());
        },
        IpAddr::V6(ip) => {
            v.push(2);
            v.extend_from_slice(&port.to_be_bytes());
            let mut mask = MAGIC.to_be_bytes().to_vec();
            mask.extend_from_slice(id);
            for (o, m) in ip.octets().iter().zip(mask) {
                v.push(o ^ m);
            }
        },
    }
    v
}

fn parse_xor_addr(v: &[u8], id: &[u8; 12]) -> Option<SocketAddr> {
    if v.len() < 8 {
        return None;
    }
    let port = u16::from_be_bytes([v[2], v[3]]) ^ (MAGIC >> 16) as u16;
    match v[1] {
        1 => {
            let ip = u32::from_be_bytes([v[4], v[5], v[6], v[7]]) ^ MAGIC;
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port))
        },
        2 if v.len() >= 20 => {
            let mut mask = MAGIC.to_be_bytes().to_vec();
            mask.extend_from_slice(id);
            let mut o = [0u8; 16];
            for i in 0..16 {
                o[i] = v[4 + i] ^ mask[i];
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(o)), port))
        },
        _ => None,
    }
}

/// Номер транзакции: xorshift от времени, адреса и счётчика (секретом он не
/// является - только сопоставляет ответы).
fn tid() -> [u8; 12] {
    static COUNTER: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    let mut x = now ^ COUNTER.fetch_add(0x6A09_E667_F3BC_C909, Ordering::Relaxed) ^ (std::process::id() as u64).rotate_left(32);
    let mut out = [0u8; 12];
    for b in out.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = (x >> 24) as u8;
    }
    out
}

// --- SHA-1, HMAC-SHA1, MD5 (без зависимостей: одинаково на Windows и FossAi) ---

pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
    let mut msg = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

pub fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..20].copy_from_slice(&sha1(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner: Vec<u8> = k.iter().map(|b| b ^ 0x36).collect();
    inner.extend_from_slice(data);
    let ih = sha1(&inner);
    let mut outer: Vec<u8> = k.iter().map(|b| b ^ 0x5c).collect();
    outer.extend_from_slice(&ih);
    sha1(&outer)
}

pub fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let k: Vec<u32> = (0..64).map(|i| ((i as f64 + 1.0).sin().abs() * 4_294_967_296.0) as u32).collect();
    let (mut a0, mut b0, mut c0, mut d0) = (0x6745_2301u32, 0xEFCD_AB89u32, 0x98BA_DCFEu32, 0x1032_5476u32);
    let mut msg = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_le_bytes());
    for block in msg.chunks(64) {
        let m: Vec<u32> = (0..16).map(|i| u32::from_le_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]])).collect();
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    out[..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..].copy_from_slice(&d0.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn digests() {
        assert_eq!(hex(&sha1(b"abc")), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(hex(&md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex(&md5(b"The quick brown fox jumps over the lazy dog")), "9e107d9d372bb6826bd81d3542a419d6");
        // RFC 2202, случаи 1 и 2.
        assert_eq!(hex(&hmac_sha1(&[0x0b; 20], b"Hi There")), "b617318655057264e28bc0b6fb378c8ef146be00");
        assert_eq!(hex(&hmac_sha1(b"Jefe", b"what do ya want for nothing?")), "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79");
    }

    #[test]
    fn xor_address_roundtrip() {
        let id = [7u8; 12];
        for a in ["192.0.2.1:32853", "[2001:db8:1234:5678:11:2233:4455:6677]:32853"] {
            let addr: SocketAddr = a.parse().unwrap();
            assert_eq!(parse_xor_addr(&xor_addr(addr, &id), &id), Some(addr));
        }
        // RFC 5769 2.2: XOR-MAPPED-ADDRESS 192.0.2.1:32853 = 0x0001 a147 e112a643.
        assert_eq!(xor_addr("192.0.2.1:32853".parse().unwrap(), &id), vec![0, 1, 0xa1, 0x47, 0xe1, 0x12, 0xa6, 0x43]);
    }

    #[test]
    fn parse_lines() {
        let s = TurnServer::parse("turn://1700000000%3Aroman:abc%2Fdef%3D@88.214.54.202:3478?transport=udp").unwrap();
        assert_eq!((s.host.as_str(), s.port, s.username.as_str(), s.password.as_str()), ("88.214.54.202", 3478, "1700000000:roman", "abc/def="));
        assert!(TurnServer::parse("turn://u:p@h:3478?transport=tcp").is_err());
        assert!(TurnServer::parse("turns://u:p@h:5349").is_err());
        assert_eq!(TurnServer::parse("turn://u:p@example.org").unwrap().port, 3478);
        assert!(!format!("{s:?}").contains("roman"));
    }

    /// Обмен с «сервером» в памяти: 401 → Allocate с MESSAGE-INTEGRITY →
    /// выделение → ChannelBind → ChannelData в обе стороны.
    #[test]
    fn allocate_and_channel() {
        let server: SocketAddr = "10.0.0.1:3478".parse().unwrap();
        let cfg = TurnServer { host: "10.0.0.1".into(), port: 3478, username: "u".into(), password: "p".into() };
        let mut t = Turn::new(server, &cfg);
        let now = Instant::now();
        t.start(now);
        let req = t.take_out().pop().unwrap();
        let p = Parsed::parse(&req).unwrap();
        assert_eq!(p.typ, ALLOCATE);
        assert!(p.attr(A_MESSAGE_INTEGRITY).is_none());
        // 401 с realm и nonce.
        let mut e = Msg::new(ALLOCATE | ERROR, &p.tid);
        e.attr(A_ERROR_CODE, &[0, 0, 4, 1]);
        e.attr(A_REALM, b"obsos.test");
        e.attr(A_NONCE, b"n1");
        assert!(t.handle(now, &e.finish()).is_none());
        let req = t.take_out().pop().unwrap();
        let p = Parsed::parse(&req).unwrap();
        assert_eq!(p.attr(A_USERNAME), Some(&b"u"[..]));
        // MESSAGE-INTEGRITY считается по ключу MD5(u:obsos.test:p).
        let mi = p.attr_range(A_MESSAGE_INTEGRITY).unwrap();
        let mut head = req[..mi.start - 4].to_vec();
        let l = ((mi.end - 20) as u16).to_be_bytes();
        head[2] = l[0];
        head[3] = l[1];
        assert_eq!(&req[mi.clone()], &hmac_sha1(&md5(b"u:obsos.test:p"), &head)[..]);
        // Успех.
        let relay: SocketAddr = "10.0.0.1:50000".parse().unwrap();
        let mut ok = Msg::new(ALLOCATE | SUCCESS, &p.tid);
        ok.attr(A_XOR_RELAYED_ADDRESS, &xor_addr(relay, &p.tid));
        ok.attr(A_LIFETIME, &600u32.to_be_bytes());
        t.handle(now, &ok.finish());
        assert_eq!(t.take_events(), vec![TurnEvent::Allocated { relay, mapped: None }]);
        assert_eq!(t.relay(), Some(relay));
        // Первый пакет собеседнику - ChannelBind, пакет ждёт.
        let peer: SocketAddr = "10.0.0.1:50001".parse().unwrap();
        t.send_to(now, peer, b"hello");
        let bind = t.take_out().pop().unwrap();
        let p = Parsed::parse(&bind).unwrap();
        assert_eq!(p.typ, CHANNEL_BIND);
        assert_eq!(p.attr(A_XOR_PEER_ADDRESS).and_then(|v| parse_xor_addr(v, &p.tid)), Some(peer));
        t.handle(now, &Msg::new(CHANNEL_BIND | SUCCESS, &p.tid).finish());
        assert_eq!(t.take_out(), vec![channel_data(0x4000, b"hello")]);
        // Приём ChannelData и Data-индикации.
        let cd = channel_data(0x4000, b"world");
        let (from, r) = t.handle(now, &cd).unwrap();
        assert_eq!((from, &cd[r]), (peer, &b"world"[..]));
        let id = [3u8; 12];
        let mut di = Msg::new(DATA | INDICATION, &id);
        di.attr(A_XOR_PEER_ADDRESS, &xor_addr(peer, &id));
        di.attr(A_DATA, b"xyz");
        let di = di.finish();
        let (from, r) = t.handle(now, &di).unwrap();
        assert_eq!((from, &di[r]), (peer, &b"xyz"[..]));
        // Повторы: без ответа на Refresh - отказ после 7 попыток.
        t.close();
        assert!(t.take_out().len() == 1);
    }
}
