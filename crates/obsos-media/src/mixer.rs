//! Общий выход звука: все играющие дорожки сводятся в один поток динамиков.
//! Динамики открываются при первой дорожке и остаются открытыми.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::devices::{Guard, MediaDevices, SAMPLE_RATE};

/// Сколько набрать, прежде чем играть (джиттер сети), мс.
const PREBUFFER_MS: usize = 60;
/// Больше этого в очереди — лишнее отбрасывается (задержка не копится), мс.
const MAX_QUEUE_MS: usize = 300;
const KEEP_MS: usize = 100;

fn ms(n: usize) -> usize {
    n * SAMPLE_RATE as usize / 1000
}

struct Source {
    id: u64,
    queue: VecDeque<f32>,
    volume: f32,
    muted: bool,
    playing: bool,
    started: bool,
}

#[derive(Default)]
struct State {
    sources: Vec<Source>,
    peak: f32,
    counted: usize,
}

pub struct Mixer {
    state: Arc<Mutex<State>>,
    devices: Arc<dyn MediaDevices>,
    speaker: Mutex<Option<Guard>>,
    next: AtomicU64,
}

static MIXER: OnceLock<Mixer> = OnceLock::new();

/// Поставить смеситель (один на программу).
pub fn init(devices: Arc<dyn MediaDevices>) {
    let _ = MIXER.set(Mixer { state: Arc::default(), devices, speaker: Mutex::new(None), next: AtomicU64::new(1) });
}

pub fn get() -> Option<&'static Mixer> {
    MIXER.get()
}

impl Mixer {
    /// Новая дорожка вывода.
    pub fn add(&'static self) -> MixHandle {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.state.lock().unwrap().sources.push(Source {
            id,
            queue: VecDeque::new(),
            volume: 1.0,
            muted: false,
            playing: false,
            started: false,
        });
        self.ensure_speaker();
        MixHandle { id, mixer: self }
    }

    fn ensure_speaker(&self) {
        let mut speaker = self.speaker.lock().unwrap();
        if speaker.is_some() {
            return;
        }
        let state = self.state.clone();
        match self.devices.open_speaker(Box::new(move |out: &mut [f32]| mix(&state, out))) {
            Ok(guard) => *speaker = Some(guard),
            Err(e) => log::warn!("obsos-media: speaker: {e}"),
        }
    }

    fn with(&self, id: u64, f: impl FnOnce(&mut Source)) {
        if let Some(s) = self.state.lock().unwrap().sources.iter_mut().find(|s| s.id == id) {
            f(s)
        }
    }
}

/// `OBSOS_MEDIA_STATS=1` — раз в 5 с уровень на выходе (проверки).
pub(crate) fn stats_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OBSOS_MEDIA_STATS").is_some())
}

fn mix(state: &Mutex<State>, out: &mut [f32]) {
    out.fill(0.0);
    let mut state = state.lock().unwrap();
    for s in state.sources.iter_mut() {
        if !s.playing {
            continue;
        }
        if !s.started {
            if s.queue.len() < ms(PREBUFFER_MS) {
                continue;
            }
            s.started = true;
        }
        let gain = if s.muted { 0.0 } else { s.volume };
        for o in out.iter_mut() {
            match s.queue.pop_front() {
                Some(v) => *o += v * gain,
                None => {
                    // Кончилось — снова копим запас.
                    s.started = false;
                    break;
                },
            }
        }
    }
    for o in out.iter_mut() {
        *o = o.clamp(-1.0, 1.0);
    }
    if stats_enabled() {
        let peak = out.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        state.peak = state.peak.max(peak);
        state.counted += out.len();
        if state.counted >= SAMPLE_RATE as usize * 5 {
            let playing = state.sources.iter().filter(|s| s.playing).count();
            println!("obsos-media: speaker peak {:.3}, playing sources {playing}", state.peak);
            state.peak = 0.0;
            state.counted = 0;
        }
    }
}

/// Дорожка в смесителе; удаление — убрать из вывода.
pub struct MixHandle {
    id: u64,
    mixer: &'static Mixer,
}

impl MixHandle {
    pub fn push(&self, pcm: &[f32]) {
        self.mixer.with(self.id, |s| {
            if !s.playing {
                return;
            }
            s.queue.extend(pcm.iter().copied());
            if s.queue.len() > ms(MAX_QUEUE_MS) {
                let drop = s.queue.len() - ms(KEEP_MS);
                s.queue.drain(..drop);
            }
        });
    }

    pub fn set_volume(&self, volume: f32) {
        self.mixer.with(self.id, |s| s.volume = volume);
    }

    pub fn set_muted(&self, muted: bool) {
        self.mixer.with(self.id, |s| s.muted = muted);
    }

    pub fn set_playing(&self, playing: bool) {
        self.mixer.with(self.id, |s| {
            s.playing = playing;
            if !playing {
                s.queue.clear();
                s.started = false;
            }
        });
    }
}

impl Drop for MixHandle {
    fn drop(&mut self) {
        self.mixer.state.lock().unwrap().sources.retain(|s| s.id != self.id);
    }
}
