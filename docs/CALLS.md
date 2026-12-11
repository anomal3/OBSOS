# Звонки, микрофон и показ экрана без GStreamer (obsos-media)

Цель: WebRTC-звонки (микрофон, динамики) и показ экрана в OBSOS без
GStreamer — на Windows и на платформах, где GStreamer нет (freeos).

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
   turn.rs     клиент TURN (relay-кандидаты) поверх сокета соединения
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
  aws-lc-rs, который уже в сборке для rustls (запасной путь — возможность
  `rust-crypto`, чистый Rust). TURN str0m не говорит — свой клиент
  (`turn.rs`, ниже).
* **Opus — opus-rs** (чистый Rust, заявлена побитовая совместимость с
  libopus): не нужны ни C, ни cmake. 48 кГц, моно, 20 мс, 32 кбит/с, FEC.
* **Видео — H.264 Constrained Baseline через OpenH264** (C++ из исходников
  крейта): его понимают Chrome/Firefox/Safari; VP8 потребовал бы libvpx
  (следующий шаг, если сайт навяжет VP8). В SDP — только H.264 42e01f/42001f с
  packetization-mode=1.
* **Модель описаний.** servo-media писался под webrtcbin (createOffer →
  setLocal → setRemote), str0m — `apply()/accept_offer()/accept_answer()`:
  createOffer = `apply()` (предложение помнится до ответа), setRemote(offer) =
  `accept_offer()` (ответ готов сразу, его отдаёт createAnswer),
  setRemote(answer) = `accept_answer()`, setLocal — только состояние и выдача
  кандидатов. Обратные вызовы идут через `InternalEvent` контроллера — порядок
  `ontrack` / разрешения промиса сохраняется.
* **Приём UDP — отдельным потоком** (`obsos-rtc-rx`). Таймаут чтения сокета
  действует не везде: если `recv_from` ждёт пакета бесконечно, str0m не
  получает время и ICE не двигается. Поток соединения ждёт на канале
  (`recv_timeout`) и передаёт время каждый оборот; кандидаты, пришедшие раньше
  удалённого описания, копятся до него.

## Контракт платформы (`obsos_media::devices::MediaDevices`)

| метод | смысл |
|---|---|
| `open_microphone(device, sink)` | звук моно 48 кГц f32 → `sink` с потока платформы; страж закрывает |
| `open_speaker(source)` | платформа тянет моно 48 кГц f32 из `source` |
| `open_screen(id)` → `ScreenGrabber::grab()` | снимок BGRA(X), строки сверху вниз, `stride` |
| `microphones/speakers/screens` | списки для `enumerateDevices` и выбора |

Пересчёт частоты/каналов — забота платформы (`dsp::Resampler`, `downmix`).

## Правки Servo (xtask, `patches/README.md`)

* servo-media-streams: `display::set_factory/create_display_stream` — точка,
  через которую servo-script просит у бэкенда дорожку экрана.
* script-bindings: `MediaDevices.getDisplayMedia(DisplayMediaStreamOptions)`
  (+ `Bindings.conf`: `realm`), `RTCPeerConnection.addTrack(track, stream)`.
* servo-script: `GetDisplayMedia` (разрешение — как у камеры: своего имени в
  Servo нет), `AddTrack` (как `addStream`, без `RTCRtpSender`).

## TURN (`crates/obsos-media/src/turn.rs`)

str0m (крейт `is`) понимает relay-кандидаты (`Candidate::relayed`, `Transmit`
с источником = адрес на сервере, `Receive` с назначением = он же), но сам
TURN не говорит. Свой клиент поверх того же UDP-сокета:

* Allocate с долговременными учётными данными: 401 → REALM/NONCE → ключ
  MD5(логин:realm:пароль) → MESSAGE-INTEGRITY (HMAC-SHA1); 438 — новый NONCE и
  повтор; REQUESTED-TRANSPORT UDP, LIFETIME 600.
* На каждого собеседника ChannelBind (заодно ставит разрешение), пакеты до
  ответа ждут в очереди, потом ChannelData; Data- и Send-индикации понимаются.
* Refresh за 80 % срока, каналы — раз в 4 минуты, повторы запросов (500 мс,
  удвоение, 7 попыток), Refresh(0) при закрытии.
* Сбор кандидатов ждёт сервер до 5 с; адрес на сервере → relay-кандидат,
  внешний адрес из ответа → srflx (если не `relay`).
* Логин и пароль приходят со страницы (`iceServers` → правка servo-script →
  `turn://логин:пароль@host:port`) и живут только в памяти: ни они, ни ключ в
  журнал не пишутся (`Debug` у `TurnServer` — только адрес).
* SHA-1/HMAC/MD5 — свои (без новых крейтов, одинаково на всех платформах),
  тесты: векторы RFC 2202/5769, обмен с «сервером» в памяти.
* Нет: `turns:` (TLS) и TURN по TCP; проверка MESSAGE-INTEGRITY ответов
  сервера (ответы сопоставляются по номеру транзакции).

## Проверка

На Windows (`obsos.exe --features native-media`, без GStreamer):

* `cargo run -p obsos-media --example loopback --release` — два соединения в
  одном процессе: ICE, DTLS, SCTP-канал (ping/pong), Opus в обе стороны,
  H.264. Успех — строка `LOOPBACK OK`. Через TURN — переменные
  `OBSOS_LOOPBACK_TURN…` (см. начало `examples/loopback.rs`).
* `tools\webrtc-test\run.cmd auto` — страница с двумя RTCPeerConnection внутри
  OBSOS, показ экрана в `<video>`. Успех — `WEBRTC OK`.
* `powershell -File tools\webrtc-test\run-relay.ps1` — то же только через
  relay-кандидаты локального coturn в Docker (`use-auth-secret`, секрет
  создаётся на запуск).

Переменные для проверок: `OBSOS_MEDIA_TEST_TONE` (синус вместо микрофона),
`OBSOS_MEDIA_AUTOALLOW`, `OBSOS_MEDIA_STATS`; там, где окружения программам не
передают, — ключом `--env OBSOS_…=…`.

`MediaDevices` в Servo — `[SecureContext]`: проверочную страницу нужно
открывать по `https:`, с `127.0.0.1` или как `file://`.

## Чего нет / план

1. Живой звонок через TURN-сервер в интернете со сторонним браузером.
2. Живой микрофон на настоящем железе (в `OBSOS_MEDIA_STATS=1` пик больше
   нуля, голос слышен у собеседника).
3. freeos: производительность показа экрана (меньший размер и частота,
   перекладка BGRA без попиксельного цикла в `obsos-fossai/src/media.rs`).
4. `turns:`/TCP для сетей, где UDP закрыт.
5. Камера (`create_videoinput_stream` → None), `deviceId`/`setSinkId`,
   `getStats`, эхоподавление, `replaceTrack`, выбор монитора и окно выбора
   экрана в оболочке.
6. Вместе с `video` (GStreamer): запасным бэкендом GStreamer, чтобы
   `<video src>` файлов играл (сейчас при native-media — пустышка Servo).
7. mDNS-кандидаты Chrome (`*.local`) пропускаются — с Chrome в одной сети
   нужен srflx/relay.
