//! Простая обработка звука: пересчёт частоты, сведение каналов.

/// Линейный пересчёт частоты (для речи достаточно).
pub struct Resampler {
    step: f64,
    pos: f64,
    last: f32,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Resampler {
        Resampler { step: from as f64 / to as f64, pos: 0.0, last: 0.0 }
    }

    pub fn is_identity(&self) -> bool {
        self.step == 1.0
    }

    /// Добавить к `out` пересчитанный `input`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.is_identity() {
            out.extend_from_slice(input);
            return;
        }
        // `pos` — место следующей выходной точки относительно input[0];
        // -1 соответствует `last` (последний отсчёт прошлого куска).
        let n = input.len() as f64;
        while self.pos < n - 1.0 + 1e-9 && !input.is_empty() {
            let i = self.pos.floor();
            let frac = (self.pos - i) as f32;
            let a = if i < 0.0 { self.last } else { input[i as usize] };
            let b = input[(i + 1.0).max(0.0) as usize];
            out.push(a + (b - a) * frac);
            self.pos += self.step;
        }
        if let Some(&l) = input.last() {
            self.last = l;
        }
        self.pos -= n;
    }
}

/// Перемежённые каналы → моно.
pub fn downmix(input: &[f32], channels: usize, out: &mut Vec<f32>) {
    if channels <= 1 {
        out.extend_from_slice(input);
        return;
    }
    for frame in input.chunks_exact(channels) {
        out.push(frame.iter().sum::<f32>() / channels as f32);
    }
}

pub fn i16_to_f32(v: i16) -> f32 {
    v as f32 / 32768.0
}

pub fn f32_to_i16(v: f32) -> i16 {
    (v.clamp(-1.0, 1.0) * 32767.0) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_44_to_48_length() {
        let mut r = Resampler::new(44_100, 48_000);
        let mut out = Vec::new();
        for _ in 0..100 {
            r.process(&[0.5; 441], &mut out);
        }
        // 100 кусков по 10 мс → около 48000 отсчётов.
        assert!((out.len() as i64 - 48_000).abs() <= 2, "{}", out.len());
        assert!(out.iter().all(|&v| (v - 0.5).abs() < 1e-6 || v == 0.0));
    }
}
