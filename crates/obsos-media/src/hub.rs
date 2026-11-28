//! Хаб — одна дорожка (звук или видео): источник кладёт кадры, подписчики
//! (соединения, плееры) получают копии через свои очереди.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};

use crate::devices::Guard;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Audio,
    Video,
}

/// Картинка: BGRA, строки сверху вниз без отступов.
pub struct VideoImage {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

#[derive(Clone)]
pub enum Frame {
    /// Моно, 48 кГц (обычно 10 мс).
    Audio(Arc<[f32]>),
    Video(Arc<VideoImage>),
}

/// Откуда дорожка — от этого зависят настройки кодера.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Microphone,
    Screen,
    Camera,
    Remote,
    Other,
}

pub struct Hub {
    kind: Kind,
    origin: Origin,
    label: String,
    subs: Mutex<Vec<SyncSender<Frame>>>,
    enabled: AtomicBool,
    ended: AtomicBool,
    source: Mutex<Option<Guard>>,
    last_video: Mutex<Option<Arc<VideoImage>>>,
}

impl Hub {
    pub fn new(kind: Kind, origin: Origin, label: impl Into<String>) -> Arc<Hub> {
        Arc::new(Hub {
            kind,
            origin,
            label: label.into(),
            subs: Mutex::new(Vec::new()),
            enabled: AtomicBool::new(true),
            ended: AtomicBool::new(false),
            source: Mutex::new(None),
            last_video: Mutex::new(None),
        })
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    pub fn origin(&self) -> Origin {
        self.origin
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    /// Устройство-источник: закрывается при `stop` или вместе с хабом.
    pub fn set_source(&self, guard: Guard) {
        *self.source.lock().unwrap() = Some(guard);
    }

    /// Новая очередь кадров. Последний кадр видео приходит сразу.
    pub fn subscribe(&self) -> Receiver<Frame> {
        let depth = match self.kind {
            Kind::Audio => 100,
            Kind::Video => 4,
        };
        let (tx, rx) = sync_channel(depth);
        if let Some(img) = self.last_video.lock().unwrap().clone() {
            let _ = tx.try_send(Frame::Video(img));
        }
        if !self.ended.load(Ordering::Relaxed) {
            self.subs.lock().unwrap().push(tx);
        }
        rx
    }

    pub fn subscribers(&self) -> usize {
        self.subs.lock().unwrap().len()
    }

    /// Кадр всем подписчикам. Выключенная дорожка шлёт тишину (звук) или
    /// ничего (видео); переполненная очередь теряет кадр.
    pub fn publish(&self, frame: Frame) {
        if self.ended.load(Ordering::Relaxed) {
            return;
        }
        let frame = if self.enabled.load(Ordering::Relaxed) {
            frame
        } else {
            match frame {
                Frame::Audio(a) => Frame::Audio(vec![0.0; a.len()].into()),
                Frame::Video(_) => return,
            }
        };
        if let Frame::Video(ref img) = frame {
            *self.last_video.lock().unwrap() = Some(img.clone());
        }
        self.subs.lock().unwrap().retain(|tx| !matches!(tx.try_send(frame.clone()), Err(TrySendError::Disconnected(_))));
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Конец дорожки: источник закрывается, подписчики получают конец очереди.
    pub fn stop(&self) {
        self.ended.store(true, Ordering::Relaxed);
        let source = self.source.lock().unwrap().take();
        drop(source);
        self.subs.lock().unwrap().clear();
        *self.last_video.lock().unwrap() = None;
    }

    pub fn is_ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }
}
