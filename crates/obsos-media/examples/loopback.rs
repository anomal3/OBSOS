//! Проверка ядра без Servo: два соединения в одном процессе.
//! A шлёт синус (Opus) и движущуюся картинку (H.264), B — синус; канал
//! данных A→B «ping», B→A «pong». Успех — код 0 и строка `LOOPBACK OK`.
//!
//!     cargo run -p obsos-media --example loopback --release
//!
//! Через TURN: `OBSOS_LOOPBACK_TURN=host:port` и учётные данные - либо
//! `OBSOS_LOOPBACK_TURN_SECRET=<секрет>` (REST, как coturn `use-auth-secret` у
//! Rupor: логин «срок:obsos», пароль base64(HMAC-SHA1(секрет, логин))), либо
//! `OBSOS_LOOPBACK_TURN_USER` / `OBSOS_LOOPBACK_TURN_PASS`; только relay-
//! кандидаты (как iceTransportPolicy 'relay').

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use obsos_media::devices::CHUNK;
use obsos_media::hub::{Frame, Hub, Kind, Origin, VideoImage};
use obsos_media::rtc::{ChannelInit, ChannelMsg, Peer, PeerConfig, PeerEvent, SdpKind};

enum Msg {
    Candidate(char, String),
    Track(char, Arc<Hub>),
    Open(char, usize),
    Text(char, String),
    Ice(char, String),
}

fn sink(side: char, tx: mpsc::Sender<Msg>) -> Box<dyn Fn(PeerEvent) + Send> {
    let tx = Mutex::new(tx);
    Box::new(move |ev| {
        let tx = tx.lock().unwrap();
        let _ = match ev {
            PeerEvent::LocalCandidate { candidate, .. } => tx.send(Msg::Candidate(side, candidate)),
            PeerEvent::RemoteTrack(h) => tx.send(Msg::Track(side, h)),
            PeerEvent::ChannelOpen(id) => tx.send(Msg::Open(side, id)),
            PeerEvent::ChannelMessage(_, ChannelMsg::Text(t)) => tx.send(Msg::Text(side, t)),
            PeerEvent::Ice(s) => tx.send(Msg::Ice(side, format!("{s:?}"))),
            _ => Ok(()),
        };
    })
}

fn sine(hub: Arc<Hub>, freq: f32) {
    thread::spawn(move || {
        let mut t = 0u64;
        let start = Instant::now();
        while !hub.is_ended() {
            let chunk: Vec<f32> = (0..CHUNK).map(|i| ((t + i as u64) as f32 * freq * std::f32::consts::TAU / 48_000.0).sin() * 0.3).collect();
            t += CHUNK as u64;
            hub.publish(Frame::Audio(chunk.into()));
            let due = start + Duration::from_millis(t / 48);
            if let Some(d) = due.checked_duration_since(Instant::now()) {
                thread::sleep(d);
            }
        }
    });
}

fn pattern(hub: Arc<Hub>) {
    thread::spawn(move || {
        let (w, h) = (640u32, 360u32);
        let mut n = 0u32;
        while !hub.is_ended() {
            let mut bgra = vec![0u8; (w * h * 4) as usize];
            for y in 0..h {
                for x in 0..w {
                    let i = ((y * w + x) * 4) as usize;
                    bgra[i] = ((x + n * 4) % 256) as u8;
                    bgra[i + 1] = (y % 256) as u8;
                    bgra[i + 2] = ((x / 3 + y / 3 + n) % 256) as u8;
                    bgra[i + 3] = 255;
                }
            }
            hub.publish(Frame::Video(Arc::new(VideoImage { width: w, height: h, bgra })));
            n += 1;
            thread::sleep(Duration::from_millis(66));
        }
    });
}

fn wait<T>(rx: &mpsc::Receiver<T>) -> T {
    rx.recv_timeout(Duration::from_secs(10)).expect("timeout")
}

fn base64(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn escape(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { char::from(b).to_string() } else { format!("%{b:02X}") }).collect()
}

/// Настройка соединений: без TURN - только host-кандидаты.
fn config() -> PeerConfig {
    let Ok(server) = std::env::var("OBSOS_LOOPBACK_TURN") else { return PeerConfig::default() };
    let (user, pass) = if let Ok(secret) = std::env::var("OBSOS_LOOPBACK_TURN_SECRET") {
        let expiry = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 3600;
        let user = format!("{expiry}:obsos");
        let pass = base64(&obsos_media::turn::hmac_sha1(secret.as_bytes(), user.as_bytes()));
        (user, pass)
    } else {
        (std::env::var("OBSOS_LOOPBACK_TURN_USER").unwrap_or_default(), std::env::var("OBSOS_LOOPBACK_TURN_PASS").unwrap_or_default())
    };
    println!("TURN {server}, relay only");
    PeerConfig::parse(&format!("turn://{}:{}@{server}?transport=udp\nrelay", escape(&user), escape(&pass)))
}

fn main() {
    let (tx, rx) = mpsc::channel();
    let relay = std::env::var_os("OBSOS_LOOPBACK_TURN").is_some();
    let a = Peer::new(config(), sink('A', tx.clone())).unwrap();
    let b = Peer::new(config(), sink('B', tx.clone())).unwrap();

    let a_audio = Hub::new(Kind::Audio, Origin::Other, "a-sine");
    let a_video = Hub::new(Kind::Video, Origin::Camera, "a-pattern");
    let b_audio = Hub::new(Kind::Audio, Origin::Other, "b-sine");
    sine(a_audio.clone(), 440.0);
    pattern(a_video.clone());
    sine(b_audio.clone(), 660.0);
    a.add_track(a_audio.clone());
    a.add_track(a_video.clone());
    b.add_track(b_audio.clone());
    let a_chan = a.create_channel(ChannelInit { label: "test".into(), ordered: true, ..Default::default() });

    // A: offer
    let (stx, srx) = mpsc::channel();
    let s = stx.clone();
    a.create_offer(Box::new(move |r| s.send(r.unwrap()).unwrap()));
    let offer = wait(&srx);
    println!("offer: {} bytes, m-lines: {}", offer.len(), offer.matches("m=").count());
    let (dtx, drx) = mpsc::channel();
    let d = dtx.clone();
    a.set_local_description(SdpKind::Offer, Box::new(move |r| d.send(r).unwrap()));
    wait(&drx).unwrap();
    let d = dtx.clone();
    b.set_remote_description(SdpKind::Offer, offer, Box::new(move |r| d.send(r).unwrap()));
    wait(&drx).unwrap();
    let s = stx.clone();
    b.create_answer(Box::new(move |r| s.send(r.unwrap()).unwrap()));
    let answer = wait(&srx);
    let d = dtx.clone();
    b.set_local_description(SdpKind::Answer, Box::new(move |r| d.send(r).unwrap()));
    wait(&drx).unwrap();
    let d = dtx.clone();
    a.set_remote_description(SdpKind::Answer, answer, Box::new(move |r| d.send(r).unwrap()));
    wait(&drx).unwrap();
    println!("negotiated");

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut tracks: Vec<(char, Arc<Hub>, mpsc::Receiver<Frame>)> = Vec::new();
    // (звук: отсчёты, энергия; видео: кадры, размер) по дорожкам
    let mut stats: Vec<(usize, f32, usize, (u32, u32))> = Vec::new();
    let mut got_ping = false;
    let mut got_pong = false;
    let mut b_chan = None;
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Msg::Candidate(side, c)) => {
                println!("{side} candidate {c}");
                if relay && !c.contains("typ relay") {
                    println!("LOOPBACK FAILED: non-relay candidate with relay only");
                    std::process::exit(1);
                }
                if side == 'A' { b.add_remote_candidate(c) } else { a.add_remote_candidate(c) }
            },
            Ok(Msg::Track(side, h)) => {
                println!("{side} remote track {:?}", h.kind());
                let r = h.subscribe();
                tracks.push((side, h, r));
                stats.push((0, 0.0, 0, (0, 0)));
            },
            Ok(Msg::Open(side, id)) => {
                println!("{side} channel {id} open");
                if side == 'A' {
                    a.send_channel(a_chan, ChannelMsg::Text("ping".into()));
                } else {
                    b_chan = Some(id);
                }
            },
            Ok(Msg::Text(side, t)) => {
                println!("{side} got '{t}'");
                if side == 'B' && t == "ping" {
                    got_ping = true;
                    if let Some(id) = b_chan {
                        b.send_channel(id, ChannelMsg::Text("pong".into()));
                    }
                }
                if side == 'A' && t == "pong" {
                    got_pong = true;
                }
            },
            Ok(Msg::Ice(side, s)) => println!("{side} ice {s}"),
            Err(_) => {},
        }
        for (i, (_, _, r)) in tracks.iter().enumerate() {
            while let Ok(f) = r.try_recv() {
                match f {
                    Frame::Audio(a) => {
                        stats[i].0 += a.len();
                        stats[i].1 += a.iter().map(|v| v * v).sum::<f32>();
                    },
                    Frame::Video(v) => {
                        stats[i].2 += 1;
                        stats[i].3 = (v.width, v.height);
                    },
                }
            }
        }
        if got_pong && Instant::now() + Duration::from_secs(9) > deadline {
            break;
        }
    }
    // Счёт кадров на приёме.
    let mut ok = got_ping && got_pong;
    for (i, (side, h, _)) in tracks.iter().enumerate() {
        let (audio, energy, video, size) = stats[i];
        let rms = if audio > 0 { (energy / audio as f32).sqrt() } else { 0.0 };
        println!("{side} {:?}: audio {audio} samples (rms {rms:.3}), video {video} frames {size:?}", h.kind());
        match h.kind() {
            Kind::Audio => ok &= audio > 48_000 && rms > 0.05,
            // Видео шлёт только A.
            Kind::Video if *side == 'B' => ok &= video > 5 && size == (640, 360),
            Kind::Video => {},
        }
    }
    ok &= tracks.iter().filter(|t| t.0 == 'B').count() >= 2 && tracks.iter().any(|t| t.0 == 'A');
    if relay {
        println!("(all candidates were relay: media went through the TURN server)");
    }
    a.close();
    b.close();
    if ok {
        println!("LOOPBACK OK");
    } else {
        println!("LOOPBACK FAILED (ping {got_ping}, pong {got_pong}, tracks {})", tracks.len());
        std::process::exit(1);
    }
}
