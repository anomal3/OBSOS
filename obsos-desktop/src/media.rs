//! Звонки без GStreamer (возможность `native-media`): микрофон и динамики —
//! cpal (WASAPI на Windows, ALSA/PulseAudio на Linux), экран — xcap.
//! Контракт — `obsos_media::devices` (docs/CALLS.md).

use std::sync::mpsc;
use std::thread;

use cpal::SampleFormat;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use obsos_core::media::devices::{
    CHUNK, DeviceInfo, Guard, MediaDevices, MicSink, SAMPLE_RATE, ScreenFrame, ScreenGrabber, ScreenInfo, SpeakerSource,
};
use obsos_core::i18n::t;
use obsos_core::media::dsp::{Resampler, downmix, i16_to_f32};

pub struct DesktopMedia;

/// Поток с открытым устройством живёт, пока жив этот страж.
struct ThreadGuard(#[allow(dead_code)] mpsc::Sender<()>);

/// Открыть устройство на своём потоке (поток cpal::Stream не обязан быть
/// Send) и держать, пока жив страж.
fn hold<F>(name: &str, open: F) -> Result<Guard, String>
where
    F: FnOnce() -> Result<cpal::Stream, String> + Send + 'static,
{
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let (ok_tx, ok_rx) = mpsc::channel::<Result<(), String>>();
    thread::Builder::new()
        .name(name.into())
        .spawn(move || match open() {
            Ok(stream) => {
                let _ = ok_tx.send(Ok(()));
                let _ = stop_rx.recv();
                drop(stream);
            },
            Err(e) => {
                let _ = ok_tx.send(Err(e));
            },
        })
        .map_err(|e| e.to_string())?;
    ok_rx.recv().map_err(|_| obsos_core::tf!("{name}: поток не ответил", "{name}: thread did not respond"))??;
    Ok(Box::new(ThreadGuard(stop_tx)))
}

/// Микрофон: `OBSOS_MIC=<часть имени>`, иначе устройство по умолчанию — если
/// только оно не виртуальное (Oculus, VB-Cable и т. п. молчат), тогда первое
/// настоящее. TODO: устройство «для связи» Windows и `deviceId` страницы.
fn pick_microphone() -> Option<cpal::Device> {
    let host = cpal::default_host();
    let all: Vec<cpal::Device> = host.input_devices().map(|it| it.collect()).unwrap_or_default();
    if let Ok(want) = std::env::var("OBSOS_MIC") {
        let want = want.to_lowercase();
        if let Some(d) = all.iter().find(|d| name_of(d).to_lowercase().contains(&want)) {
            return Some(d.clone());
        }
    }
    let virtual_name = |n: &str| {
        let n = n.to_lowercase();
        ["virtual", "cable", "voicemeeter", "oculus", "steam streaming"].iter().any(|w| n.contains(w))
    };
    let default = host.default_input_device();
    match default {
        Some(d) if !virtual_name(&name_of(&d)) => Some(d),
        other => all.into_iter().find(|d| !virtual_name(&name_of(d))).or(other),
    }
}

fn name_of(d: &cpal::Device) -> String {
    d.description().map(|d| d.name().to_string()).unwrap_or_else(|_| String::from("?"))
}

impl MediaDevices for DesktopMedia {
    fn microphones(&self) -> Vec<DeviceInfo> {
        let host = cpal::default_host();
        host.input_devices()
            .map(|it| it.enumerate().map(|(i, d)| DeviceInfo { id: format!("in{i}"), label: name_of(&d) }).collect())
            .unwrap_or_default()
    }

    fn speakers(&self) -> Vec<DeviceInfo> {
        let host = cpal::default_host();
        host.output_devices()
            .map(|it| it.enumerate().map(|(i, d)| DeviceInfo { id: format!("out{i}"), label: name_of(&d) }).collect())
            .unwrap_or_default()
    }

    fn screens(&self) -> Vec<ScreenInfo> {
        xcap::Monitor::all()
            .map(|all| {
                all.iter()
                    .map(|m| ScreenInfo {
                        id: m.id().map(|i| i.to_string()).unwrap_or_default(),
                        label: m.friendly_name().or_else(|_| m.name()).unwrap_or_default(),
                        width: m.width().unwrap_or(0),
                        height: m.height().unwrap_or(0),
                        primary: m.is_primary().unwrap_or(false),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn open_microphone(&self, _device: Option<&str>, mut sink: MicSink) -> Result<Guard, String> {
        hold("obsos-mic", move || {
            let dev = pick_microphone().ok_or(t("нет микрофона", "no microphone"))?;
            let cfg = dev.default_input_config().map_err(|e| e.to_string())?;
            let (channels, rate, format) = (cfg.channels() as usize, cfg.sample_rate(), cfg.sample_format());
            println!("browser: microphone '{}' {rate} Hz x{channels} {format:?}", name_of(&dev));
            let mut rs = Resampler::new(rate, SAMPLE_RATE);
            let (mut mono, mut out) = (Vec::new(), Vec::new());
            let mut feed = move |samples: &[f32]| {
                mono.clear();
                downmix(samples, channels, &mut mono);
                out.clear();
                rs.process(&mono, &mut out);
                sink(&out);
            };
            let err = |e| eprintln!("browser: microphone: {e}");
            let stream = match format {
                SampleFormat::F32 => dev.build_input_stream::<f32, _, _>(cfg.config(), move |d: &[f32], _: &_| feed(d), err, None),
                SampleFormat::I16 => {
                    let mut buf = Vec::new();
                    dev.build_input_stream::<i16, _, _>(
                        cfg.config(),
                        move |d: &[i16], _: &_| {
                            buf.clear();
                            buf.extend(d.iter().map(|&v| i16_to_f32(v)));
                            feed(&buf)
                        },
                        err,
                        None,
                    )
                },
                other => return Err(obsos_core::tf!("формат микрофона {other:?} не поддержан", "microphone format {other:?} is not supported")),
            }
            .map_err(|e| e.to_string())?;
            stream.play().map_err(|e| e.to_string())?;
            Ok(stream)
        })
    }

    fn open_speaker(&self, mut source: SpeakerSource) -> Result<Guard, String> {
        hold("obsos-speaker", move || {
            let dev = cpal::default_host().default_output_device().ok_or(t("нет динамиков по умолчанию", "no default speakers"))?;
            let cfg = dev.default_output_config().map_err(|e| e.to_string())?;
            let (channels, rate, format) = (cfg.channels() as usize, cfg.sample_rate(), cfg.sample_format());
            println!("browser: speaker '{}' {rate} Hz x{channels} {format:?}", name_of(&dev));
            let mut rs = Resampler::new(SAMPLE_RATE, rate);
            let mut fifo: std::collections::VecDeque<f32> = std::collections::VecDeque::new();
            let (mut chunk, mut tmp) = (vec![0.0f32; CHUNK], Vec::new());
            // Кадров устройства → моно-отсчёты частоты устройства.
            let mut pull = move |frames: usize, out: &mut dyn FnMut(usize, f32)| {
                while fifo.len() < frames {
                    source(&mut chunk);
                    tmp.clear();
                    rs.process(&chunk, &mut tmp);
                    fifo.extend(tmp.iter().copied());
                }
                for i in 0..frames {
                    out(i, fifo.pop_front().unwrap_or(0.0));
                }
            };
            let err = |e| eprintln!("browser: speaker: {e}");
            let stream = match format {
                SampleFormat::F32 => dev.build_output_stream::<f32, _, _>(
                    cfg.config(),
                    move |d: &mut [f32], _: &_| {
                        let frames = d.len() / channels;
                        pull(frames, &mut |i, v| d[i * channels..(i + 1) * channels].fill(v));
                    },
                    err,
                    None,
                ),
                SampleFormat::I16 => dev.build_output_stream::<i16, _, _>(
                    cfg.config(),
                    move |d: &mut [i16], _: &_| {
                        let frames = d.len() / channels;
                        pull(frames, &mut |i, v| d[i * channels..(i + 1) * channels].fill(obsos_core::media::dsp::f32_to_i16(v)));
                    },
                    err,
                    None,
                ),
                other => return Err(obsos_core::tf!("формат динамиков {other:?} не поддержан", "speaker format {other:?} is not supported")),
            }
            .map_err(|e| e.to_string())?;
            stream.play().map_err(|e| e.to_string())?;
            Ok(stream)
        })
    }

    fn open_screen(&self, screen: Option<&str>) -> Result<Box<dyn ScreenGrabber>, String> {
        let all = xcap::Monitor::all().map_err(|e| e.to_string())?;
        let pick = match screen {
            Some(id) => all.iter().position(|m| m.id().ok().map(|i| i.to_string()).as_deref() == Some(id)),
            None => all.iter().position(|m| m.is_primary().unwrap_or(false)).or(if all.is_empty() { None } else { Some(0) }),
        };
        let index = pick.ok_or(t("монитор не найден", "display not found"))?;
        Ok(Box::new(XcapGrabber { index }))
    }
}

/// Монитор ищется заново на потоке захвата (дескриптор xcap может быть не Send).
struct XcapGrabber {
    index: usize,
}

impl ScreenGrabber for XcapGrabber {
    fn grab(&mut self) -> Result<ScreenFrame, String> {
        let all = xcap::Monitor::all().map_err(|e| e.to_string())?;
        let m = all.get(self.index).ok_or(t("монитор пропал", "display disconnected"))?;
        let img = m.capture_image().map_err(|e| e.to_string())?;
        let (width, height) = (img.width(), img.height());
        let mut data = img.into_raw();
        for px in data.chunks_exact_mut(4) {
            px.swap(0, 2); // RGBA → BGRA
        }
        Ok(ScreenFrame { width, height, stride: width as usize * 4, data })
    }
}
