//! Источники дорожек: микрофон и экран платформы → хаб.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};

use crate::codec;
use crate::devices::{CHUNK, MediaDevices};
use crate::hub::{Frame, Hub, Kind, Origin, VideoImage};

/// Дорожка с микрофона: куски по 10 мс.
pub fn microphone(devices: &dyn MediaDevices, device: Option<&str>) -> Result<Arc<Hub>, String> {
    let hub = Hub::new(Kind::Audio, Origin::Microphone, "microphone");
    // Проверки без человека: `OBSOS_MEDIA_TEST_TONE=<Гц>` — синус вместо микрофона.
    if let Some(freq) = std::env::var("OBSOS_MEDIA_TEST_TONE").ok().and_then(|v| v.parse::<f32>().ok()) {
        let stop = Arc::new(AtomicBool::new(false));
        hub.set_source(Box::new(StopOnDrop(stop.clone())));
        let weak = Arc::downgrade(&hub);
        thread::Builder::new()
            .name("obsos-tone".into())
            .spawn(move || {
                let start = Instant::now();
                let mut t = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let Some(hub) = weak.upgrade() else { break };
                    let chunk: Vec<f32> = (0..CHUNK)
                        .map(|i| ((t + i as u64) as f32 * freq * std::f32::consts::TAU / 48_000.0).sin() * 0.3)
                        .collect();
                    t += CHUNK as u64;
                    hub.publish(Frame::Audio(chunk.into()));
                    drop(hub);
                    if let Some(d) = (start + Duration::from_millis(t / 48)).checked_duration_since(Instant::now()) {
                        thread::sleep(d);
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        return Ok(hub);
    }
    let weak: Weak<Hub> = Arc::downgrade(&hub);
    let mut pending: Vec<f32> = Vec::with_capacity(CHUNK * 4);
    let (mut peak, mut counted) = (0.0f32, 0usize);
    let guard = devices.open_microphone(
        device,
        Box::new(move |pcm: &[f32]| {
            pending.extend_from_slice(pcm);
            if crate::mixer::stats_enabled() {
                peak = pcm.iter().fold(peak, |m, v| m.max(v.abs()));
                counted += pcm.len();
                if counted >= crate::devices::SAMPLE_RATE as usize * 5 {
                    println!("obsos-media: microphone peak {peak:.3}");
                    peak = 0.0;
                    counted = 0;
                }
            }
            let Some(hub) = weak.upgrade() else {
                pending.clear();
                return;
            };
            while pending.len() >= CHUNK {
                let chunk: Arc<[f32]> = pending.drain(..CHUNK).collect::<Vec<_>>().into();
                hub.publish(Frame::Audio(chunk));
            }
        }),
    )?;
    hub.set_source(guard);
    Ok(hub)
}

/// Настройки показа экрана.
#[derive(Clone, Copy, Debug)]
pub struct ScreenParams {
    pub fps: u32,
    pub max_width: u32,
    pub max_height: u32,
}

impl Default for ScreenParams {
    fn default() -> Self {
        ScreenParams { fps: 10, max_width: 1920, max_height: 1080 }
    }
}

struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Дорожка с экрана: поток снимает кадры с частотой `params.fps`.
pub fn screen(devices: &dyn MediaDevices, screen: Option<&str>, params: ScreenParams) -> Result<Arc<Hub>, String> {
    let mut grabber = devices.open_screen(screen)?;
    // Первый снимок здесь: ошибка доступа видна сразу, а не в потоке.
    let first = grabber.grab()?;
    let hub = Hub::new(Kind::Video, Origin::Screen, "screen");
    let stop = Arc::new(AtomicBool::new(false));
    hub.set_source(Box::new(StopOnDrop(stop.clone())));
    let weak = Arc::downgrade(&hub);
    let period = Duration::from_secs_f64(1.0 / params.fps.clamp(1, 60) as f64);
    thread::Builder::new()
        .name("obsos-screen".into())
        .spawn(move || {
            let mut frame = Some(first);
            let mut next = Instant::now();
            let mut errors = 0u32;
            while !stop.load(Ordering::Relaxed) {
                let Some(hub) = weak.upgrade() else { break };
                let shot = match frame.take() {
                    Some(f) => Ok(f),
                    None => grabber.grab(),
                };
                match shot {
                    Ok(f) if f.width > 0 && f.height > 0 => {
                        errors = 0;
                        // Без подписчиков кадр не готовится (экономия ЦП).
                        if hub.subscribers() > 0 {
                            let img = pack(f);
                            hub.publish(Frame::Video(Arc::new(codec::fit(img, params.max_width, params.max_height))));
                        }
                    },
                    Ok(_) => {},
                    Err(e) => {
                        errors += 1;
                        if errors == 1 || errors % 100 == 0 {
                            log::warn!("screen capture: {e}");
                        }
                    },
                }
                drop(hub);
                next += period;
                let now = Instant::now();
                if next > now {
                    thread::sleep(next - now);
                } else {
                    next = now;
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(hub)
}

/// Снимок со страйдом → плотная картинка BGRA.
fn pack(f: crate::devices::ScreenFrame) -> VideoImage {
    let row = f.width as usize * 4;
    if f.stride == row {
        let mut data = f.data;
        data.truncate(row * f.height as usize);
        return VideoImage { width: f.width, height: f.height, bgra: data };
    }
    let mut bgra = Vec::with_capacity(row * f.height as usize);
    for y in 0..f.height as usize {
        bgra.extend_from_slice(&f.data[y * f.stride..][..row]);
    }
    VideoImage { width: f.width, height: f.height, bgra }
}
