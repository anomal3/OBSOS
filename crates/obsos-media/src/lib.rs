//! obsos-media — звонки и захват без GStreamer.
//!
//! * `devices` — контракт платформы (микрофон, динамики, экраны);
//! * `hub` — дорожка: источник → подписчики;
//! * `capture` — микрофон и экран платформы как дорожки;
//! * `mixer` — общий вывод звука;
//! * `codec` — Opus (opus-rs) и H.264 (OpenH264);
//! * `rtc` — соединение WebRTC на str0m;
//! * `turn` — клиент TURN (relay-кандидаты) поверх сокета соединения;
//! * `backend` (возможность `servo`) — бэкенд servo-media: `install`.
//!
//! Решения и план — docs/WEBRTC-FREEOS.md.

pub mod capture;
pub mod codec;
pub mod devices;
pub mod dsp;
pub mod hub;
pub mod mixer;
pub mod rtc;
pub mod turn;

#[cfg(feature = "servo")]
mod backend;
#[cfg(feature = "servo")]
pub use backend::install;

pub use devices::MediaDevices;
