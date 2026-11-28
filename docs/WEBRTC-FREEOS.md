# Звонки, микрофон и показ экрана без GStreamer (obsos-media)

Цель: WebRTC-звонки (микрофон, динамики) и показ экрана в OBSOS — сначала
на Windows, затем под FossAi, где GStreamer нет. Ветка `feat/freeos-webrtc`.

## Архитектура

```
страница (RTCPeerConnection, getUserMedia, getDisplayMedia, <audio>/<video>)
   │  servo-script (+ правки xtask: getDisplayMedia, addTrack)
   ▼
servo-media Backend  ←── crates/obsos-media/src/backend.rs  (возможность `servo`)
   │   плеер файлов, Web Audio, canPlayType → запасной бэкенд (пустышка/GStreamer)
   ▼
ядро obsos-media (без Servo):
   hub.rs      дорожка: источник → подписчики (очереди с потерей при переполнении)
   capture.rs  микрофон → куски по 10 мс; экран → кадры с частотой N
   rtc.rs      соединение на str0m: свой UDP-поток, кодеры/декодеры на потоках
   codec.rs    Opus (opus-rs, чистый Rust) · H.264 CB (OpenH264 из исходников)
   mixer.rs    один выход динамиков на все дорожки, запас от джиттера
   devices.rs  КОНТРАКТ ПЛАТФОРМЫ (ниже)
   ▲
   │  obsos_core::window::Platform::media_devices()
obsos-desktop/src/media.rs (cpal + xcap)    obsos-fossai/src/media.rs (SYS_SOUND, SYS_SCREENCAP)
```

### Почему так

* **Подмена бэкенда без правки Servo.** `servo::Servo` сам вызывает
  `ServoMedia::init::<…>()`, но экземпляр один (`OnceLock`, `get_or_init`):
  OBSOS до создания Servo ставит свой (`init_with_backend` + `get()`), и вызов
  Servo уже ничего не меняет (`obsos_media::install`, app.rs).
* **str0m, а не webrtc-rs.** Sans-IO и синхронный: ложится на модель
  servo-media (поток контроллера + свои потоки), не тянет tokio, а крипто —
  aws-lc-rs, который уже собран под FossAi для rustls (запасной путь —
  возможность `rust-crypto`, чистый Rust). Минус — нет TURN (см. план).
* **Opus — opus-rs** (чистый Rust, заявлена побитовая совместимость с
  libopus): ни C, ни cmake под FossAi. 48 кГц, моно, 20 мс, 32 кбит/с, FEC.
* **Видео — H.264 Constrained Baseline через OpenH264** (C++ из исходников
  крейта): его понимают Chrome/Firefox/Safari; VP8 потребовал бы libvpx (на
  FossAi — порт из Debian, следующий шаг, если сайт навяжет VP8). В SDP —
  только H.264 42e01f/42001f с packetization-mode=1.
* **Модель описаний.** servo-media писался под webrtcbin (createOffer →
  setLocal → setRemote), str0m — `apply()/accept_offer()/accept_answer()`:
  createOffer = `apply()` (предложение помнится до ответа), setRemote(offer) =
  `accept_offer()` (ответ готов сразу, его отдаёт createAnswer),
  setRemote(answer) = `accept_answer()`, setLocal — только состояние и выдача
  кандидатов. Обратные вызовы идут через `InternalEvent` контроллера — порядок
  `ontrack` / разрешения промиса сохраняется.

### Контракт платформы (`obsos_media::devices::MediaDevices`)

| метод | смысл |
|---|---|
| `open_microphone(device, sink)` | звук моно 48 кГц f32 → `sink` с потока платформы; страж закрывает |
| `open_speaker(source)` | платформа тянет моно 48 кГц f32 из `source` |
| `open_screen(id)` → `ScreenGrabber::grab()` | снимок BGRA(X), строки сверху вниз, `stride` |
| `microphones/speakers/screens` | списки для `enumerateDevices` и выбора |

Пересчёт частоты/каналов — забота платформы (`dsp::Resampler`, `downmix`).

### Правки Servo (xtask, `patches/README.md`)

* servo-media-streams: `display::set_factory/create_display_stream` — точка,
  через которую servo-script просит у бэкенда дорожку экрана.
* script-bindings: `MediaDevices.getDisplayMedia(DisplayMediaStreamOptions)`
  (+ `Bindings.conf`: `realm`), `RTCPeerConnection.addTrack(track, stream)`.
* servo-script: `GetDisplayMedia` (разрешение — как у камеры: своего имени в
  Servo нет), `AddTrack` (как `addStream`, без `RTCRtpSender`).

## Состояние (28.11.2026)

Сделано и проверено на Windows (`obsos.exe --features native-media`, без
GStreamer):

* `cargo run -p obsos-media --example loopback --release` — два соединения в
  одном процессе: ICE (host), DTLS, SCTP-канал (ping/pong), Opus в обе
  стороны (rms 0.212 у синуса 0.3), H.264 640×360 — 89 кадров за ~14 с при
  подаче 15 к/с (кодер пропускает кадры по битрейту на «шумной» картинке —
  проверить частоту на настоящем экране).
* `tools\webrtc-test\run.cmd auto` — страница с двумя RTCPeerConnection
  внутри OBSOS: `WEBRTC OK` — канал в обе стороны, звук A↔B, показ экрана
  1920×1080 в `<video>`; с `OBSOS_MEDIA_TEST_TONE=440` пик на динамиках 0.305
  (тон 0.3): микрофон → Opus → SRTP → декодер → `<audio>` → микшер → cpal.
* Выбор микрофона: виртуальные входы (Oculus, VB-Cable…) пропускаются,
  `OBSOS_MIC=<часть имени>` — явный выбор. На ПК Романа оба входа отдают
  тишину (в Realtek ничего не включено) — живой голос не проверен.
* obsos-fossai: `media.rs` — динамики через `SYS_SOUND` (i16 стерео 48 кГц,
  запись ждёт карту), экран через `SYS_SCREENCAP` (CAP_INFO/START/GRAB/STOP,
  с указателем).
* **Сборка под FossAi проходит** (fossai-builder, снимок ветки в
  `build\obsos-src-webrtc`, вывод — `build\obsos-webrtc-out\servo-browser-x86_64`,
  общий `build\linux` не трогался): getrandom 0.3.4 «как vita» (FossAi
  ac4fa0d, build-servoprobe.sh), openh264-sys2 через xtask (ОС freeos как
  linux, env newlib, ветка Fuchsia в WelsThreadLib.cpp, `usleep` → `nanosleep`).
  Без nasm OpenH264 собран без ассемблера (медленнее; nasm в образ — потом).

Переменные для проверок: `OBSOS_MEDIA_AUTOALLOW=<origin>` (разрешение без
вопроса одному сайту), `OBSOS_MEDIA_STATS=1` (пики раз в 5 с),
`OBSOS_MEDIA_TEST_TONE=<Гц>` (синус вместо микрофона).

## Чего нет / план

1. **TURN** (Rupor ходит через coturn 88.214.54.202): клиент TURN поверх того
   же сокета — Allocate с долговременными учётными данными, CreatePermission,
   ChannelBind/Send-индикации; relay-кандидат → `Candidate::relayed`. STUN-
   сообщения уже разбирает `str0m::ice::StunMessage`. Без TURN звонок пройдёт
   только при прямой/srflx-связности.
2. **Микрофон FossAi** — когда у ядра будет вход HDA для своих программ
   (сейчас делается; в слое Linux это `hw:0,1`, 48 кГц/16 бит/стерео).
3. **QEMU под FossAi** (сборка уже есть): положить
   `servo-browser-x86_64` в пакет OBSOS образа (через замок xt.ps1, образ —
   только по слову Романа), сценарий: tools/webrtc-test/index.html?auto из
   локального сервера, `OBSOS_MEDIA_AUTOALLOW`, снимок `<video>` и журнал
   `obsos-media: speaker peak` с `OBSOS_MEDIA_TEST_TONE`.
4. Камера (`create_videoinput_stream` → None), `deviceId`/`setSinkId`,
   `getStats`, эхоподавление, `replaceTrack`, несколько мониторов на выбор
   (сейчас главный), окно выбора экрана в оболочке.
5. С `video` (GStreamer) вместе: запасным бэкендом поставить GStreamer, чтобы
   `<video src>` файлов играл (сейчас при native-media — пустышка Servo).
6. Пробуждение потока соединения пакетом на петлю — заменить на ожидание с
   несколькими источниками; mDNS-кандидаты Chrome (`*.local`) пропускаются.
