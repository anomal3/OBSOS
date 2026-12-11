//! Контракт платформы: микрофон, динамики, экраны.
//!
//! Реализует программа-хозяин: obsos-desktop — через ОС (cpal, xcap),
//! obsos-fossai — через службы freeos. Звук всюду — моно, 48 кГц, f32 в
//! пределах ±1; пересчёт под устройство (частота, каналы) — забота
//! реализации (есть `dsp::Resampler`).

use std::any::Any;

/// Частота звука внутри OBSOS.
pub const SAMPLE_RATE: u32 = 48_000;
/// Кусок звука в хабе: 10 мс.
pub const CHUNK: usize = (SAMPLE_RATE / 100) as usize;

#[derive(Clone, Debug)]
pub struct DeviceInfo {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug)]
pub struct ScreenInfo {
    pub id: String,
    pub label: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// Снимок экрана: BGRA (или BGRX — альфа не смотрится), строки сверху вниз.
pub struct ScreenFrame {
    pub width: u32,
    pub height: u32,
    /// Байт на строку (не меньше `width * 4`).
    pub stride: usize,
    pub data: Vec<u8>,
}

/// Открытый захват экрана; `grab` вызывается с потока захвата с нужной
/// частотой кадров.
pub trait ScreenGrabber: Send {
    fn grab(&mut self) -> Result<ScreenFrame, String>;
}

/// Пока жив — устройство открыто; удаление закрывает.
pub type Guard = Box<dyn Any + Send>;
/// Получатель звука с микрофона (моно, 48 кГц, куски любой длины).
pub type MicSink = Box<dyn FnMut(&[f32]) + Send>;
/// Источник звука для динамиков: заполнить весь буфер (моно, 48 кГц).
pub type SpeakerSource = Box<dyn FnMut(&mut [f32]) + Send>;

/// Службы платформы для звонков.
pub trait MediaDevices: Send + Sync {
    fn microphones(&self) -> Vec<DeviceInfo> {
        Vec::new()
    }
    fn speakers(&self) -> Vec<DeviceInfo> {
        Vec::new()
    }
    fn screens(&self) -> Vec<ScreenInfo> {
        Vec::new()
    }
    /// Микрофон (`None` — по умолчанию); звук идёт в `sink` с потока платформы.
    fn open_microphone(&self, _device: Option<&str>, _sink: MicSink) -> Result<Guard, String> {
        Err(String::from("микрофон не поддержан"))
    }
    /// Динамики по умолчанию; `source` вызывается с потока платформы.
    fn open_speaker(&self, _source: SpeakerSource) -> Result<Guard, String> {
        Err(String::from("вывод звука не поддержан"))
    }
    /// Захват экрана (`None` — главный монитор).
    fn open_screen(&self, _screen: Option<&str>) -> Result<Box<dyn ScreenGrabber>, String> {
        Err(String::from("захват экрана не поддержан"))
    }
}
