//! Звонки на FossAi (obsos-media): вывод звука — `SYS_SOUND`, показ экрана —
//! `SYS_SCREENCAP` (те же вызовы, что у `/bin/screenrec`, user-abi в
//! репозитории FossAi), микрофон — `SYS_SOUND` `SOUND_MIC_*` (вход HDA, у
//! каждого открытия свой курсор; FossAi 28.11, `/bin/miccheck`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use obsos_core::media::devices::{
    CHUNK, DeviceInfo, Guard, MediaDevices, MicSink, ScreenFrame, ScreenGrabber, ScreenInfo, SpeakerSource,
};
use obsos_core::media::dsp::{downmix, f32_to_i16, i16_to_f32};

// user-abi FossAi.
const SYS_SOUND: usize = 82;
const SOUND_WRITE: usize = 1;
const SOUND_MIC_OPEN: usize = 4;
const SOUND_MIC_READ: usize = 5;
const SOUND_MIC_CLOSE: usize = 6;
const SOUND_MIC_INFO: usize = 7;

/// user-abi `SoundMic` (аргумент `SOUND_MIC_READ`).
#[repr(C)]
struct SoundMic {
    buf: u64,
    len: u32,
    handle: u32,
}
const SYS_SCREENCAP: usize = 95;
const CAP_INFO: usize = 0;
const CAP_START: usize = 1;
const CAP_GRAB: usize = 2;
const CAP_STOP: usize = 3;
const CAP_POINTER: u32 = 1;
const PIXEL_RGB: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapInfo {
    count: u32,
    format: u32,
    desk_w: u32,
    desk_h: u32,
    outputs: [[i32; 4]; 8],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapSpec {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    flags: u32,
    fps: u32,
}

/// Ловушка ядра FreeOS (как в window.rs).
///
/// # Safety
/// Аргументы-адреса должны быть верны для вызова `number`.
unsafe fn syscall3(number: usize, a0: usize, a1: usize, a2: usize) -> isize {
    let result: isize;
    // SAFETY: договор ловушки FreeOS; адреса проверяет вызывающий.
    unsafe {
        #[cfg(target_arch = "x86_64")]
        std::arch::asm!("int 0x80", inlateout("rax") number as isize => result,
            in("rdi") a0, in("rsi") a1, in("rdx") a2, options(nostack));
        #[cfg(target_arch = "aarch64")]
        std::arch::asm!("svc #0", in("x8") number, inlateout("x0") a0 as isize => result,
            in("x1") a1, in("x2") a2, options(nostack));
    }
    result
}

fn cap_info() -> Result<CapInfo, String> {
    let mut info = CapInfo::default();
    // SAFETY: CapInfo — #[repr(C)], как в user-abi.
    let r = unsafe { syscall3(SYS_SCREENCAP, CAP_INFO, &mut info as *mut CapInfo as usize, 0) };
    if r < 0 {
        return Err(format!("SYS_SCREENCAP info: {r}"));
    }
    Ok(info)
}

/// Имя входа микрофона (`SOUND_MIC_INFO`); `None` — входа нет.
fn mic_name() -> Option<String> {
    let mut buf = [0u8; 128];
    // SAFETY: буфер на стеке, ядро пишет не больше его длины.
    let len = unsafe { syscall3(SYS_SOUND, SOUND_MIC_INFO, buf.as_mut_ptr() as usize, buf.len()) };
    if len < 0 {
        return None;
    }
    Some(String::from_utf8_lossy(&buf[..(len as usize).min(buf.len())]).into_owned())
}

pub struct FossAiMedia;

struct StopFlag(Arc<AtomicBool>);

impl Drop for StopFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl MediaDevices for FossAiMedia {
    fn speakers(&self) -> Vec<DeviceInfo> {
        vec![DeviceInfo { id: String::from("default"), label: String::from("FossAi") }]
    }

    fn screens(&self) -> Vec<ScreenInfo> {
        let Ok(info) = cap_info() else { return Vec::new() };
        (0..info.count.min(8) as usize)
            .map(|i| {
                let [_, _, w, h] = info.outputs[i];
                ScreenInfo { id: i.to_string(), label: format!("Монитор {}", i + 1), width: w as u32, height: h as u32, primary: i == 0 }
            })
            .collect()
    }

    fn microphones(&self) -> Vec<DeviceInfo> {
        mic_name().map(|label| vec![DeviceInfo { id: String::from("default"), label }]).unwrap_or_default()
    }

    fn open_microphone(&self, _device: Option<&str>, mut sink: MicSink) -> Result<Guard, String> {
        let name = mic_name().ok_or_else(|| String::from("на этой машине нет микрофона или линейного входа"))?;
        // SAFETY: без памяти программы.
        let handle = unsafe { syscall3(SYS_SOUND, SOUND_MIC_OPEN, 0, 0) };
        if handle < 0 {
            return Err(format!("микрофон не открылся ({handle})"));
        }
        eprintln!("browser: microphone {name}: SYS_SOUND handle {handle}, 48000 Hz stereo -> mono");
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        thread::Builder::new()
            .name("obsos-mic".into())
            .spawn(move || {
                // 20 мс за чтение; ядро ждёт первого кадра до ~20 мс.
                let mut raw = vec![0u8; CHUNK * 2 * 4];
                let mut stereo: Vec<f32> = Vec::with_capacity(CHUNK * 4);
                let mut mono: Vec<f32> = Vec::with_capacity(CHUNK * 2);
                let (mut frames, mut first) = (0u64, true);
                while !flag.load(Ordering::Relaxed) {
                    let request = SoundMic { buf: raw.as_mut_ptr() as u64, len: raw.len() as u32, handle: handle as u32 };
                    // SAFETY: буфер raw жив, ядро пишет не больше len байт.
                    let r = unsafe { syscall3(SYS_SOUND, SOUND_MIC_READ, &request as *const SoundMic as usize, 0) };
                    if r < 0 {
                        eprintln!("browser: microphone read: {r}");
                        break;
                    }
                    if r == 0 {
                        continue;
                    }
                    let bytes = &raw[..r as usize];
                    stereo.clear();
                    stereo.extend(bytes.chunks_exact(2).map(|b| i16_to_f32(i16::from_le_bytes([b[0], b[1]]))));
                    mono.clear();
                    downmix(&stereo, 2, &mut mono);
                    frames += mono.len() as u64;
                    if first {
                        eprintln!("browser: microphone: first {} frames read", mono.len());
                        first = false;
                    }
                    sink(&mono);
                }
                // SAFETY: без памяти программы.
                unsafe { syscall3(SYS_SOUND, SOUND_MIC_CLOSE, handle as usize, 0) };
                eprintln!("browser: microphone closed after {frames} frames");
            })
            .map_err(|e| e.to_string())?;
        Ok(Box::new(StopFlag(stop)))
    }

    fn open_speaker(&self, mut source: SpeakerSource) -> Result<Guard, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        thread::Builder::new()
            .name("obsos-speaker".into())
            .spawn(move || {
                let mut mono = vec![0.0f32; CHUNK];
                let mut pcm = vec![0i16; CHUNK * 2];
                while !flag.load(Ordering::Relaxed) {
                    source(&mut mono);
                    for (i, v) in mono.iter().enumerate() {
                        let s = f32_to_i16(*v);
                        pcm[i * 2] = s;
                        pcm[i * 2 + 1] = s;
                    }
                    let bytes = pcm.len() * 2;
                    let mut sent = 0usize;
                    while sent < bytes {
                        // SAFETY: буфер pcm жив; запись ждёт места у карты.
                        let r = unsafe { syscall3(SYS_SOUND, SOUND_WRITE, pcm.as_ptr() as usize + sent, bytes - sent) };
                        if r <= 0 {
                            eprintln!("browser: SYS_SOUND write: {r}");
                            return;
                        }
                        sent += r as usize;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Box::new(StopFlag(stop)))
    }

    fn open_screen(&self, screen: Option<&str>) -> Result<Box<dyn ScreenGrabber>, String> {
        let info = cap_info()?;
        if info.count == 0 {
            return Err(String::from("нет мониторов"));
        }
        let index = screen.and_then(|s| s.parse::<usize>().ok()).filter(|&i| i < info.count as usize).unwrap_or(0);
        let [x, y, w, h] = info.outputs[index];
        let spec = CapSpec { x, y, w: w as u32, h: h as u32, flags: CAP_POINTER, fps: 15 };
        // SAFETY: CapSpec — #[repr(C)].
        let r = unsafe { syscall3(SYS_SCREENCAP, CAP_START, &spec as *const CapSpec as usize, 0) };
        if r < 0 {
            return Err(format!("захват экрана занят или недоступен ({r})"));
        }
        Ok(Box::new(FossAiGrabber {
            w: spec.w,
            h: spec.h,
            rgb: info.format == PIXEL_RGB,
            buf: vec![0u32; spec.w as usize * spec.h as usize],
            seq: 0,
        }))
    }
}

struct FossAiGrabber {
    w: u32,
    h: u32,
    rgb: bool,
    buf: Vec<u32>,
    seq: usize,
}

impl ScreenGrabber for FossAiGrabber {
    fn grab(&mut self) -> Result<ScreenFrame, String> {
        // SAFETY: буфер на w*h точек, как ждёт CAP_GRAB.
        let r = unsafe { syscall3(SYS_SCREENCAP, CAP_GRAB, self.buf.as_mut_ptr() as usize, self.seq) };
        if r < 0 {
            return Err(format!("SYS_SCREENCAP grab: {r}"));
        }
        self.seq = r as usize;
        let mut data = Vec::with_capacity(self.buf.len() * 4);
        for &p in &self.buf {
            let b = p.to_le_bytes();
            // PIXEL_RGB: байты R,G,B,A — в BGRA меняются R и B.
            if self.rgb {
                data.extend_from_slice(&[b[2], b[1], b[0], 255]);
            } else {
                data.extend_from_slice(&[b[0], b[1], b[2], 255]);
            }
        }
        Ok(ScreenFrame { width: self.w, height: self.h, stride: self.w as usize * 4, data })
    }
}

impl Drop for FossAiGrabber {
    fn drop(&mut self) {
        // Без пути — без уведомления «Запись сохранена».
        // SAFETY: пустой путь.
        unsafe { syscall3(SYS_SCREENCAP, CAP_STOP, 0, 0) };
    }
}
