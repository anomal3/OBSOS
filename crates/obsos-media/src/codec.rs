//! Кодеки звонка: Opus (звук, opus-rs — чистый Rust) и H.264 Constrained
//! Baseline (видео, OpenH264).

use openh264::OpenH264API;
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, UsageType};
use openh264::formats::{BgraSliceU8, YUVBuffer, YUVSource};

use crate::devices::SAMPLE_RATE;
use crate::hub::VideoImage;

/// 20 мс при 48 кГц.
pub const OPUS_FRAME: usize = 960;
/// Самый длинный пакет Opus — 120 мс.
const OPUS_MAX: usize = 5760;

pub struct OpusEncoder {
    enc: opus_rs::OpusEncoder,
    pending: Vec<f32>,
    out: Vec<u8>,
}

impl OpusEncoder {
    pub fn new() -> Result<OpusEncoder, String> {
        let mut enc = opus_rs::OpusEncoder::new(SAMPLE_RATE as i32, 1, opus_rs::Application::Voip).map_err(String::from)?;
        enc.bitrate_bps = 32_000;
        enc.use_inband_fec = true;
        enc.packet_loss_perc = 5;
        Ok(OpusEncoder { enc, pending: Vec::with_capacity(OPUS_FRAME * 2), out: vec![0; 1500] })
    }

    /// Добавить звук; на каждые 20 мс — пакет в `emit`.
    pub fn push(&mut self, pcm: &[f32], mut emit: impl FnMut(&[u8])) {
        self.pending.extend_from_slice(pcm);
        while self.pending.len() >= OPUS_FRAME {
            match self.enc.encode(&self.pending[..OPUS_FRAME], OPUS_FRAME, &mut self.out) {
                Ok(n) => emit(&self.out[..n]),
                Err(e) => log::warn!("opus encode: {e}"),
            }
            self.pending.drain(..OPUS_FRAME);
        }
    }
}

pub struct OpusDecoder {
    dec: opus_rs::OpusDecoder,
    out: Vec<f32>,
}

impl OpusDecoder {
    pub fn new() -> Result<OpusDecoder, String> {
        let dec = opus_rs::OpusDecoder::new(SAMPLE_RATE as i32, 1).map_err(String::from)?;
        Ok(OpusDecoder { dec, out: vec![0.0; OPUS_MAX] })
    }

    /// Пакет → моно 48 кГц.
    pub fn decode(&mut self, packet: &[u8]) -> Result<&[f32], String> {
        let n = self.dec.decode(packet, OPUS_MAX, &mut self.out).map_err(String::from)?;
        Ok(&self.out[..n.min(OPUS_MAX)])
    }

    /// Потерянный пакет: 20 мс маскировки.
    pub fn conceal(&mut self) -> Result<&[f32], String> {
        let n = self.dec.decode(&[], OPUS_FRAME, &mut self.out).map_err(String::from)?;
        Ok(&self.out[..n.min(OPUS_MAX)])
    }
}

/// Настройки кодера видео.
#[derive(Clone, Copy, Debug)]
pub struct VideoParams {
    pub bitrate: u32,
    pub fps: f32,
    pub screen: bool,
}

pub struct H264Encoder {
    enc: Encoder,
    params: VideoParams,
    force_key: bool,
}

impl H264Encoder {
    pub fn new(params: VideoParams) -> Result<H264Encoder, String> {
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(params.bitrate))
            .max_frame_rate(FrameRate::from_hz(params.fps))
            .usage_type(if params.screen { UsageType::ScreenContentRealTime } else { UsageType::CameraVideoRealTime })
            .skip_frames(true)
            // Ключевой кадр раз в ~4 с: новый зритель не ждёт долго.
            .intra_frame_period(IntraFramePeriod::from_num_frames((params.fps * 4.0) as u32));
        let enc = Encoder::with_api_config(OpenH264API::from_source(), config).map_err(|e| e.to_string())?;
        Ok(H264Encoder { enc, params, force_key: true })
    }

    pub fn params(&self) -> VideoParams {
        self.params
    }

    pub fn request_keyframe(&mut self) {
        self.force_key = true;
    }

    /// Кадр → поток Annex B (пусто — кодер пропустил кадр).
    pub fn encode(&mut self, img: &VideoImage) -> Result<Vec<u8>, String> {
        let (w, h) = (img.width as usize & !1, img.height as usize & !1);
        if w == 0 || h == 0 {
            return Ok(Vec::new());
        }
        let yuv = if w == img.width as usize && h == img.height as usize {
            YUVBuffer::from_bgra8_source(BgraSliceU8::new(&img.bgra, (w, h)))
        } else {
            // Нечётный размер: последняя строка или столбец отбрасываются.
            let mut packed = Vec::with_capacity(w * h * 4);
            for row in img.bgra.chunks_exact(img.width as usize * 4).take(h) {
                packed.extend_from_slice(&row[..w * 4]);
            }
            YUVBuffer::from_bgra8_source(BgraSliceU8::new(&packed, (w, h)))
        };
        if self.force_key {
            self.enc.force_intra_frame();
            self.force_key = false;
        }
        let stream = self.enc.encode(&yuv).map_err(|e| e.to_string())?;
        Ok(stream.to_vec())
    }
}

pub struct H264Decoder {
    dec: openh264::decoder::Decoder,
    rgba: Vec<u8>,
}

impl H264Decoder {
    pub fn new() -> Result<H264Decoder, String> {
        let dec = openh264::decoder::Decoder::with_api_config(OpenH264API::from_source(), openh264::decoder::DecoderConfig::new())
            .map_err(|e| e.to_string())?;
        Ok(H264Decoder { dec, rgba: Vec::new() })
    }

    /// Кадр Annex B → картинка (None — декодеру нужно больше данных).
    pub fn decode(&mut self, annexb: &[u8]) -> Result<Option<VideoImage>, String> {
        let Some(yuv) = self.dec.decode(annexb).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let (w, h) = yuv.dimensions();
        self.rgba.resize(w * h * 4, 0);
        yuv.write_rgba8(&mut self.rgba);
        let mut bgra = std::mem::take(&mut self.rgba);
        for px in bgra.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        Ok(Some(VideoImage { width: w as u32, height: h as u32, bgra }))
    }
}

/// Уменьшить картинку, чтобы она влезла в `max_w`×`max_h` (ближайший
/// отсчёт; стороны чётные — для H.264).
pub fn fit(img: VideoImage, max_w: u32, max_h: u32) -> VideoImage {
    let scale = (max_w as f64 / img.width as f64).min(max_h as f64 / img.height as f64).min(1.0);
    let w = ((img.width as f64 * scale) as u32).max(2) & !1;
    let h = ((img.height as f64 * scale) as u32).max(2) & !1;
    if w == img.width && h == img.height {
        return img;
    }
    let mut out = vec![0u8; (w * h * 4) as usize];
    let sw = img.width as usize;
    for y in 0..h as usize {
        let sy = (y as u64 * img.height as u64 / h as u64) as usize;
        let src = &img.bgra[sy * sw * 4..][..sw * 4];
        let dst = &mut out[y * w as usize * 4..][..w as usize * 4];
        for x in 0..w as usize {
            let sx = (x as u64 * img.width as u64 / w as u64) as usize;
            dst[x * 4..x * 4 + 4].copy_from_slice(&src[sx * 4..sx * 4 + 4]);
        }
    }
    VideoImage { width: w, height: h, bgra: out }
}
