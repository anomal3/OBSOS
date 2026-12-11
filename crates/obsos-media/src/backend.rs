//! Бэкенд servo-media: дорожки, плеер `srcObject`, WebRTC — свои; плеер
//! файлов, Web Audio и `canPlayType` — запасного бэкенда (GStreamer или
//! пустышка Servo).

use std::any::Any;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use servo_base::generic_channel::GenericCallback;
use servo_media::{Backend, MediaInstanceError, ServoMedia, SupportsMediaType};
use servo_media_audio::context::{AudioContext, AudioContextOptions};
use servo_media_audio::sink::AudioSinkError;
use servo_media_player::audio::AudioRenderer;
use servo_media_player::context::PlayerGLContext;
use servo_media_player::metadata::Metadata;
use servo_media_player::video::{Buffer, VideoFrame, VideoFrameData, VideoFrameRenderer};
use servo_media_player::{PlaybackState, Player, PlayerError, PlayerEvent, StreamType};
use servo_media_streams::capture::MediaTrackConstraintSet;
use servo_media_streams::device_monitor::{MediaDeviceInfo, MediaDeviceKind, MediaDeviceMonitor};
use servo_media_streams::registry::{MediaStreamId, get_stream, register_stream, unregister_stream};
use servo_media_streams::{MediaOutput, MediaSocket, MediaStream, MediaStreamType};
use servo_media_traits::{ClientContextId, MediaInstance};
use servo_media_webrtc::thread::InternalEvent;
use servo_media_webrtc::{
    BundlePolicy, DataChannelEvent, DataChannelId, DataChannelInit, DataChannelMessage, DataChannelState,
    DescriptionType, GatheringState, IceCandidate, IceConnectionState, SdpType, SessionDescription, SignalingState,
    WebRtcBackend, WebRtcController, WebRtcControllerBackend, WebRtcDataChannelResult, WebRtcResult, WebRtcSignaller,
};

use crate::capture::{self, ScreenParams};
use crate::devices::MediaDevices;
use crate::hub::{Frame, Hub, Kind, Origin};
use crate::mixer;
use crate::rtc::{self, ChannelInit, ChannelMsg, Gathering, IceState, Peer, PeerConfig, PeerEvent, SdpKind, Signaling};

static DEVICES: OnceLock<Arc<dyn MediaDevices>> = OnceLock::new();

/// Поставить бэкенд до создания Servo. `fallback` — для всего, чего здесь
/// нет (плеер файлов, Web Audio); `None` — пустышка Servo.
///
/// Servo сам вызывает `ServoMedia::init::<…>()` при запуске, но экземпляр
/// один (`OnceLock`): кто первым — того и бэкенд. Поэтому здесь ждём, пока
/// наш встанет.
pub fn install(devices: Arc<dyn MediaDevices>, fallback: Option<Box<dyn Fn() -> Box<dyn Backend> + Send>>) {
    if DEVICES.set(devices.clone()).is_err() {
        return;
    }
    mixer::init(devices.clone());
    servo_media_streams::display::set_factory(Box::new(|set| create_display_stream(set)));
    ServoMedia::init_with_backend(move || {
        let fallback: Box<dyn Backend> = match fallback {
            Some(ref f) => f(),
            None => Box::new(servo_media_dummy::DummyBackend),
        };
        Box::new(NativeBackend { fallback })
    });
    let _ = ServoMedia::get();
    log::info!("obsos-media: native media backend installed");
}

fn devices() -> &'static dyn MediaDevices {
    DEVICES.get().expect("obsos_media::install").as_ref()
}

fn register_hub(hub: Arc<Hub>) -> MediaStreamId {
    register_stream(Arc::new(Mutex::new(NativeStream { id: None, hub })))
}

fn hub_of(id: &MediaStreamId) -> Option<Arc<Hub>> {
    let stream = get_stream(id)?;
    let stream = stream.lock().ok()?;
    stream.as_any().downcast_ref::<NativeStream>().map(|s| s.hub.clone())
}

fn create_display_stream(set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
    let mut params = ScreenParams::default();
    if let Some(servo_media_streams::capture::Constrain::Value(fps)) = set.frame_rate {
        params.fps = fps.clamp(1.0, 30.0) as u32;
    }
    match capture::screen(devices(), None, params) {
        Ok(hub) => Some(register_hub(hub)),
        Err(e) => {
            log::warn!("obsos-media: getDisplayMedia: {e}");
            None
        },
    }
}

/// Дорожка в реестре servo-media.
pub struct NativeStream {
    id: Option<MediaStreamId>,
    hub: Arc<Hub>,
}

impl MediaStream for NativeStream {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_mut_any(&mut self) -> &mut dyn Any {
        self
    }
    fn set_id(&mut self, id: MediaStreamId) {
        self.id = Some(id);
    }
    fn ty(&self) -> MediaStreamType {
        match self.hub.kind() {
            Kind::Audio => MediaStreamType::Audio,
            Kind::Video => MediaStreamType::Video,
        }
    }
    fn set_enabled(&mut self, enabled: bool) {
        self.hub.set_enabled(enabled);
    }
    fn stop(&mut self) {
        self.hub.stop();
    }
}

impl Drop for NativeStream {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            unregister_stream(&id);
        }
    }
}

struct NativeBackend {
    fallback: Box<dyn Backend>,
}

struct NullOutput;

impl MediaOutput for NullOutput {
    fn add_stream(&mut self, _stream: &MediaStreamId) {}
}

impl Backend for NativeBackend {
    fn create_player(
        &self,
        id: &ClientContextId,
        stream_type: StreamType,
        sender: GenericCallback<PlayerEvent>,
        video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
        audio_renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
        gl_context: Box<dyn PlayerGLContext>,
    ) -> Arc<Mutex<dyn Player>> {
        match stream_type {
            StreamType::Stream => Arc::new(Mutex::new(StreamPlayer::new(sender, video_renderer))),
            StreamType::Seekable => self.fallback.create_player(id, stream_type, sender, video_renderer, audio_renderer, gl_context),
        }
    }

    fn create_audiostream(&self) -> MediaStreamId {
        register_hub(Hub::new(Kind::Audio, Origin::Other, "audio"))
    }

    fn create_videostream(&self) -> MediaStreamId {
        register_hub(Hub::new(Kind::Video, Origin::Other, "video"))
    }

    fn create_stream_output(&self) -> Box<dyn MediaOutput> {
        Box::new(NullOutput)
    }

    fn create_stream_and_socket(&self, ty: MediaStreamType) -> (Box<dyn MediaSocket>, MediaStreamId) {
        self.fallback.create_stream_and_socket(ty)
    }

    fn create_audioinput_stream(&self, _set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        match capture::microphone(devices(), None) {
            Ok(hub) => Some(register_hub(hub)),
            Err(e) => {
                log::warn!("obsos-media: microphone: {e}");
                None
            },
        }
    }

    fn create_videoinput_stream(&self, _set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        // Камеры пока нет (docs/CALLS.md).
        None
    }

    fn create_audio_context(
        &self,
        id: &ClientContextId,
        options: AudioContextOptions,
    ) -> Result<Arc<Mutex<AudioContext>>, AudioSinkError> {
        self.fallback.create_audio_context(id, options)
    }

    fn create_webrtc(&self, signaller: Box<dyn WebRtcSignaller>) -> WebRtcController {
        WebRtcController::new::<NativeWebRtc>(signaller)
    }

    fn can_play_type(&self, media_type: &str) -> SupportsMediaType {
        self.fallback.can_play_type(media_type)
    }

    fn set_capture_mocking(&self, mock: bool) {
        self.fallback.set_capture_mocking(mock)
    }

    fn mute(&self, id: &ClientContextId, val: bool) {
        self.fallback.mute(id, val)
    }

    fn suspend(&self, id: &ClientContextId) {
        self.fallback.suspend(id)
    }

    fn resume(&self, id: &ClientContextId) {
        self.fallback.resume(id)
    }

    fn get_device_monitor(&self) -> Box<dyn MediaDeviceMonitor> {
        Box::new(DeviceMonitor)
    }
}

struct DeviceMonitor;

impl MediaDeviceMonitor for DeviceMonitor {
    fn enumerate_devices(&self) -> Option<Vec<MediaDeviceInfo>> {
        let d = devices();
        let mut list = Vec::new();
        for m in d.microphones() {
            list.push(MediaDeviceInfo { device_id: m.id, kind: MediaDeviceKind::AudioInput, label: m.label });
        }
        for s in d.speakers() {
            list.push(MediaDeviceInfo { device_id: s.id, kind: MediaDeviceKind::AudioOutput, label: s.label });
        }
        Some(list)
    }
}

// --- Плеер `srcObject = MediaStream` ------------------------------------

struct RawFrame(Arc<Vec<u8>>);

impl servo_malloc_size_of::MallocSizeOf for RawFrame {
    fn size_of(&self, _ops: &mut servo_malloc_size_of::MallocSizeOfOps) -> usize {
        self.0.len()
    }
}

impl Buffer for RawFrame {
    fn to_vec(&self) -> Option<VideoFrameData> {
        Some(VideoFrameData::Raw(self.0.clone()))
    }
}

static PLAYER_IDS: AtomicUsize = AtomicUsize::new(1 << 24);

struct PlayerState {
    sender: GenericCallback<PlayerEvent>,
    video: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
    paused: bool,
    muted: bool,
    volume: f64,
    audio: Option<mixer::MixHandle>,
    hubs: Vec<Arc<Hub>>,
    metadata_sent: bool,
    size: (u32, u32),
    closed: bool,
}

impl PlayerState {
    fn notify(&self, ev: PlayerEvent) {
        let _ = self.sender.send(ev);
    }

    fn metadata(&mut self) {
        if self.metadata_sent {
            return;
        }
        let has_video = self.hubs.iter().any(|h| h.kind() == Kind::Video);
        // С видео — ждём первый кадр: размер в метаданных один раз.
        if has_video && self.size == (0, 0) {
            return;
        }
        self.metadata_sent = true;
        let audio_tracks = self.hubs.iter().filter(|h| h.kind() == Kind::Audio).map(|h| h.label().to_string()).collect();
        let video_tracks = self.hubs.iter().filter(|h| h.kind() == Kind::Video).map(|h| h.label().to_string()).collect();
        self.notify(PlayerEvent::MetadataUpdated(Metadata {
            duration: None,
            width: self.size.0,
            height: self.size.1,
            format: String::from("webrtc"),
            is_seekable: false,
            video_tracks,
            audio_tracks,
            is_live: true,
            title: None,
        }));
        self.notify(PlayerEvent::StateChanged(if self.paused { PlaybackState::Paused } else { PlaybackState::Playing }));
    }
}

pub struct StreamPlayer {
    id: usize,
    state: Arc<Mutex<PlayerState>>,
}

// Кадры плеера учитываются у `RawFrame`; своё состояние у него маленькое.
impl servo_malloc_size_of::MallocSizeOf for StreamPlayer {
    fn size_of(&self, _ops: &mut servo_malloc_size_of::MallocSizeOfOps) -> usize {
        0
    }
}

impl StreamPlayer {
    fn new(sender: GenericCallback<PlayerEvent>, video: Option<Arc<Mutex<dyn VideoFrameRenderer>>>) -> StreamPlayer {
        StreamPlayer {
            id: PLAYER_IDS.fetch_add(1, Ordering::Relaxed),
            state: Arc::new(Mutex::new(PlayerState {
                sender,
                video,
                paused: true,
                muted: false,
                volume: 1.0,
                audio: None,
                hubs: Vec::new(),
                metadata_sent: false,
                size: (0, 0),
                closed: false,
            })),
        }
    }

    fn attach(&self, hub: Arc<Hub>) {
        let rx = hub.subscribe();
        let state = self.state.clone();
        let kind = hub.kind();
        if kind == Kind::Audio {
            let mut s = state.lock().unwrap();
            if s.audio.is_none() {
                if let Some(m) = mixer::get() {
                    let h = m.add();
                    h.set_volume(s.volume as f32);
                    h.set_muted(s.muted);
                    h.set_playing(!s.paused);
                    s.audio = Some(h);
                }
            }
        }
        let _ = thread::Builder::new().name("obsos-player".into()).spawn(move || {
            while let Ok(frame) = rx.recv() {
                let mut s = state.lock().unwrap();
                if s.closed {
                    break;
                }
                match frame {
                    Frame::Audio(pcm) => {
                        if let Some(ref a) = s.audio {
                            a.push(&pcm);
                        }
                    },
                    Frame::Video(img) => {
                        s.size = (img.width, img.height);
                        s.metadata();
                        let (renderer, sender) = (s.video.clone(), s.sender.clone());
                        // Отрисовка ждёт композитор — не под замком плеера.
                        drop(s);
                        if let Some(r) = renderer {
                            let data = Arc::new(img.bgra.clone());
                            if let Some(f) = VideoFrame::new(img.width as i32, img.height as i32, Arc::new(RawFrame(data))) {
                                r.lock().unwrap().render(f);
                                let _ = sender.send(PlayerEvent::VideoFrameUpdated);
                            }
                        }
                    },
                }
            }
        });
    }
}

impl Drop for StreamPlayer {
    fn drop(&mut self) {
        let mut s = self.state.lock().unwrap();
        s.closed = true;
        s.audio = None;
    }
}

impl MediaInstance for StreamPlayer {
    fn get_id(&self) -> usize {
        self.id
    }
    fn mute(&self, val: bool) -> Result<(), MediaInstanceError> {
        self.set_mute(val).map_err(|_| MediaInstanceError)
    }
    fn suspend(&self) -> Result<(), MediaInstanceError> {
        self.pause().map_err(|_| MediaInstanceError)
    }
    fn resume(&self) -> Result<(), MediaInstanceError> {
        self.play().map_err(|_| MediaInstanceError)
    }
}

impl Player for StreamPlayer {
    fn play(&self) -> Result<(), PlayerError> {
        let mut s = self.state.lock().unwrap();
        s.paused = false;
        if let Some(ref a) = s.audio {
            a.set_playing(true);
        }
        if s.metadata_sent {
            s.notify(PlayerEvent::StateChanged(PlaybackState::Playing));
        }
        Ok(())
    }
    fn pause(&self) -> Result<(), PlayerError> {
        let mut s = self.state.lock().unwrap();
        s.paused = true;
        if let Some(ref a) = s.audio {
            a.set_playing(false);
        }
        if s.metadata_sent {
            s.notify(PlayerEvent::StateChanged(PlaybackState::Paused));
        }
        Ok(())
    }
    fn paused(&self) -> bool {
        self.state.lock().unwrap().paused
    }
    fn can_resume(&self) -> bool {
        true
    }
    fn stop(&self) -> Result<(), PlayerError> {
        self.pause()
    }
    fn seek(&self, _time: f64) -> Result<(), PlayerError> {
        Err(PlayerError::NonSeekableStream)
    }
    fn seekable(&self) -> Vec<Range<f64>> {
        Vec::new()
    }
    fn set_mute(&self, muted: bool) -> Result<(), PlayerError> {
        let mut s = self.state.lock().unwrap();
        s.muted = muted;
        if let Some(ref a) = s.audio {
            a.set_muted(muted);
        }
        Ok(())
    }
    fn muted(&self) -> bool {
        self.state.lock().unwrap().muted
    }
    fn set_volume(&self, volume: f64) -> Result<(), PlayerError> {
        let mut s = self.state.lock().unwrap();
        s.volume = volume;
        if let Some(ref a) = s.audio {
            a.set_volume(volume as f32);
        }
        Ok(())
    }
    fn volume(&self) -> f64 {
        self.state.lock().unwrap().volume
    }
    fn set_input_size(&self, _size: u64) -> Result<(), PlayerError> {
        Ok(())
    }
    fn set_seekable(&self, _seekable: bool) -> Result<(), PlayerError> {
        Ok(())
    }
    fn set_download_buffering_enabled(&self, _enabled: bool) -> Result<(), PlayerError> {
        Ok(())
    }
    fn set_playback_rate(&self, _rate: f64) -> Result<(), PlayerError> {
        Ok(())
    }
    fn playback_rate(&self) -> f64 {
        1.0
    }
    fn push_data(&self, _data: Vec<u8>) -> Result<(), PlayerError> {
        Err(PlayerError::BufferPushFailed)
    }
    fn end_of_stream(&self) -> Result<(), PlayerError> {
        Ok(())
    }
    fn buffered(&self) -> Vec<Range<f64>> {
        Vec::new()
    }
    fn set_stream(&self, stream: &MediaStreamId, only_stream: bool) -> Result<(), PlayerError> {
        let Some(hub) = hub_of(stream) else {
            log::warn!("obsos-media: player: not a native stream");
            return Err(PlayerError::SetStreamFailed);
        };
        self.state.lock().unwrap().hubs.push(hub.clone());
        self.attach(hub);
        if only_stream {
            self.state.lock().unwrap().metadata();
        }
        Ok(())
    }
    fn render_use_gl(&self) -> bool {
        false
    }
    fn set_audio_track(&self, _index: i32, _enabled: bool) -> Result<(), PlayerError> {
        Ok(())
    }
    fn set_video_track(&self, _index: i32, _enabled: bool) -> Result<(), PlayerError> {
        Ok(())
    }
}

// --- WebRTC ---------------------------------------------------------------

struct States {
    signaling: Signaling,
    gathering: Gathering,
    ice: IceState,
}

pub struct NativeWebRtc;

impl WebRtcBackend for NativeWebRtc {
    type Controller = NativeController;

    fn construct_webrtc_controller(signaller: Box<dyn WebRtcSignaller>, thread: WebRtcController) -> NativeController {
        NativeController {
            signaller,
            thread,
            peer: None,
            states: Arc::new(Mutex::new(States { signaling: Signaling::Stable, gathering: Gathering::New, ice: IceState::New })),
        }
    }
}

pub struct NativeController {
    signaller: Box<dyn WebRtcSignaller>,
    thread: WebRtcController,
    peer: Option<Peer>,
    states: Arc<Mutex<States>>,
}

/// Вызов на потоке контроллера (порядок с прочими событиями сохраняется).
fn later(thread: &WebRtcController, f: impl FnOnce() + Send + 'static) {
    thread.internal_event(InternalEvent::DescriptionAdded(Box::new(f), DescriptionType::Local, SdpType::Answer, 0));
}

impl NativeController {
    fn peer(&mut self) -> Result<&Peer, String> {
        if self.peer.is_none() {
            self.start(PeerConfig::default())?;
        }
        Ok(self.peer.as_ref().unwrap())
    }

    fn start(&mut self, config: PeerConfig) -> Result<(), String> {
        let thread = self.thread.clone();
        let states = self.states.clone();
        let peer = Peer::new(
            config,
            Box::new(move |ev| {
                let ie = match ev {
                    PeerEvent::LocalCandidate { mline, candidate } => {
                        InternalEvent::OnIceCandidate(IceCandidate { sdp_mline_index: mline, candidate })
                    },
                    PeerEvent::Gathering(g) => {
                        states.lock().unwrap().gathering = g;
                        InternalEvent::UpdateGatheringState
                    },
                    PeerEvent::Ice(s) => {
                        states.lock().unwrap().ice = s;
                        InternalEvent::UpdateIceConnectionState
                    },
                    PeerEvent::Signaling(s) => {
                        states.lock().unwrap().signaling = s;
                        InternalEvent::UpdateSignalingState
                    },
                    PeerEvent::NegotiationNeeded => InternalEvent::OnNegotiationNeeded,
                    PeerEvent::RemoteTrack(hub) => {
                        let ty = match hub.kind() {
                            Kind::Audio => MediaStreamType::Audio,
                            Kind::Video => MediaStreamType::Video,
                        };
                        InternalEvent::OnAddStream(register_hub(hub), ty)
                    },
                    PeerEvent::ChannelNew(id) => InternalEvent::OnDataChannelEvent(id, DataChannelEvent::NewChannel),
                    PeerEvent::ChannelOpen(id) => {
                        thread.internal_event(InternalEvent::OnDataChannelEvent(id, DataChannelEvent::StateChange(DataChannelState::Open)));
                        InternalEvent::OnDataChannelEvent(id, DataChannelEvent::Open)
                    },
                    PeerEvent::ChannelClose(id) => {
                        thread.internal_event(InternalEvent::OnDataChannelEvent(id, DataChannelEvent::StateChange(DataChannelState::Closed)));
                        InternalEvent::OnDataChannelEvent(id, DataChannelEvent::Close)
                    },
                    PeerEvent::ChannelMessage(id, msg) => InternalEvent::OnDataChannelEvent(
                        id,
                        DataChannelEvent::OnMessage(match msg {
                            ChannelMsg::Text(t) => DataChannelMessage::Text(t),
                            ChannelMsg::Binary(b) => DataChannelMessage::Binary(b),
                        }),
                    ),
                };
                thread.internal_event(ie);
            }),
        )?;
        self.peer = Some(peer);
        Ok(())
    }
}

fn sdp_kind(t: SdpType) -> Option<SdpKind> {
    match t {
        SdpType::Offer => Some(SdpKind::Offer),
        SdpType::Answer | SdpType::Pranswer => Some(SdpKind::Answer),
        SdpType::Rollback => None,
    }
}

impl WebRtcControllerBackend for NativeController {
    fn configure(&mut self, servers: &str, _policy: BundlePolicy) -> WebRtcResult {
        if self.peer.is_none() {
            self.start(PeerConfig::parse(servers))?;
        }
        Ok(())
    }

    fn set_remote_description(&mut self, desc: SessionDescription, cb: Box<dyn FnOnce() + Send + 'static>) -> WebRtcResult {
        let thread = self.thread.clone();
        let Some(kind) = sdp_kind(desc.type_) else {
            cb();
            return Ok(());
        };
        self.peer()?.set_remote_description(
            kind,
            desc.sdp,
            Box::new(move |_r| {
                // Ошибка уже в журнале; промис страницы не должен висеть.
                later(&thread, cb);
            }),
        );
        Ok(())
    }

    fn set_local_description(&mut self, desc: SessionDescription, cb: Box<dyn FnOnce() + Send + 'static>) -> WebRtcResult {
        let thread = self.thread.clone();
        let Some(kind) = sdp_kind(desc.type_) else {
            cb();
            return Ok(());
        };
        self.peer()?.set_local_description(kind, Box::new(move |_r| later(&thread, cb)));
        Ok(())
    }

    fn add_ice_candidate(&mut self, candidate: IceCandidate) -> WebRtcResult {
        self.peer()?.add_remote_candidate(candidate.candidate);
        Ok(())
    }

    fn create_offer(&mut self, cb: Box<dyn FnOnce(SessionDescription) + Send + 'static>) -> WebRtcResult {
        let thread = self.thread.clone();
        self.peer()?.create_offer(Box::new(move |r| match r {
            Ok(sdp) => later(&thread, move || cb(SessionDescription { type_: SdpType::Offer, sdp })),
            Err(e) => log::warn!("obsos-media: createOffer: {e}"),
        }));
        Ok(())
    }

    fn create_answer(&mut self, cb: Box<dyn FnOnce(SessionDescription) + Send + 'static>) -> WebRtcResult {
        let thread = self.thread.clone();
        self.peer()?.create_answer(Box::new(move |r| match r {
            Ok(sdp) => later(&thread, move || cb(SessionDescription { type_: SdpType::Answer, sdp })),
            Err(e) => log::warn!("obsos-media: createAnswer: {e}"),
        }));
        Ok(())
    }

    fn add_stream(&mut self, stream: &MediaStreamId) -> WebRtcResult {
        match hub_of(stream) {
            Some(hub) => self.peer()?.add_track(hub),
            None => log::warn!("obsos-media: addStream: not a native stream"),
        }
        Ok(())
    }

    fn create_data_channel(&mut self, init: &DataChannelInit) -> WebRtcDataChannelResult {
        let id = self.peer()?.create_channel(ChannelInit {
            label: init.label.clone(),
            ordered: init.ordered,
            max_packet_life_time: init.max_packet_life_time,
            max_retransmits: init.max_retransmits,
            protocol: init.protocol.clone(),
            negotiated: if init.negotiated { init.id } else { None },
        });
        Ok(id as DataChannelId)
    }

    fn close_data_channel(&mut self, channel: &DataChannelId) -> WebRtcResult {
        self.peer()?.close_channel(*channel);
        Ok(())
    }

    fn send_data_channel_message(&mut self, channel: &DataChannelId, message: &DataChannelMessage) -> WebRtcResult {
        let msg = match message {
            DataChannelMessage::Text(t) => ChannelMsg::Text(t.clone()),
            DataChannelMessage::Binary(b) => ChannelMsg::Binary(b.clone()),
        };
        self.peer()?.send_channel(*channel, msg);
        Ok(())
    }

    fn internal_event(&mut self, event: InternalEvent) -> WebRtcResult {
        match event {
            InternalEvent::OnNegotiationNeeded => self.signaller.on_negotiation_needed(&self.thread),
            InternalEvent::OnIceCandidate(c) => self.signaller.on_ice_candidate(&self.thread, c),
            InternalEvent::OnAddStream(id, ty) => self.signaller.on_add_stream(&id, ty),
            InternalEvent::OnDataChannelEvent(id, ev) => self.signaller.on_data_channel_event(id, ev, &self.thread),
            InternalEvent::DescriptionAdded(cb, ..) => cb(),
            InternalEvent::UpdateSignalingState => {
                let s = self.states.lock().unwrap().signaling;
                self.signaller.update_signaling_state(match s {
                    Signaling::Stable => SignalingState::Stable,
                    Signaling::HaveLocalOffer => SignalingState::HaveLocalOffer,
                    Signaling::HaveRemoteOffer => SignalingState::HaveRemoteOffer,
                    Signaling::Closed => SignalingState::Closed,
                });
            },
            InternalEvent::UpdateGatheringState => {
                let g = self.states.lock().unwrap().gathering;
                self.signaller.update_gathering_state(match g {
                    Gathering::New => GatheringState::New,
                    Gathering::Gathering => GatheringState::Gathering,
                    Gathering::Complete => GatheringState::Complete,
                });
            },
            InternalEvent::UpdateIceConnectionState => {
                let s = self.states.lock().unwrap().ice;
                self.signaller.update_ice_connection_state(match s {
                    IceState::New => IceConnectionState::New,
                    IceState::Checking => IceConnectionState::Checking,
                    IceState::Connected => IceConnectionState::Connected,
                    IceState::Completed => IceConnectionState::Completed,
                    IceState::Disconnected => IceConnectionState::Disconnected,
                    IceState::Failed => IceConnectionState::Failed,
                    IceState::Closed => IceConnectionState::Closed,
                });
            },
        }
        Ok(())
    }

    fn quit(&mut self) {
        if let Some(p) = self.peer.take() {
            p.close();
        }
        self.signaller.close();
    }
}

#[allow(dead_code)]
fn _unused(_: rtc::Gathering) {}
