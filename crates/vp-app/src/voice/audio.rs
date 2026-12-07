pub const WHISPER_SAMPLE_RATE: u32 = 16_000;

pub fn to_whisper_input(samples: &[f32], channels: u16, rate: u32) -> Vec<f32> {
    if samples.is_empty() || channels == 0 || rate == 0 {
        return Vec::new();
    }
    let mono: Vec<f32> = samples
        .chunks(usize::from(channels))
        .map(|frame| frame.iter().sum::<f32>() / frame.len() as f32)
        .collect();
    if rate == WHISPER_SAMPLE_RATE {
        return mono;
    }
    let step = f64::from(rate) / f64::from(WHISPER_SAMPLE_RATE);
    let out_len = (mono.len() as f64 / step).round() as usize;
    let last = mono.len() - 1;
    (0..out_len)
        .map(|i| {
            let pos = i as f64 * step;
            let idx = (pos.floor() as usize).min(last);
            let frac = (pos - idx as f64) as f32;
            mono[idx] * (1.0 - frac) + mono[(idx + 1).min(last)] * frac
        })
        .collect()
}

/// 録れた音が無音か（ピーク -80 dBFS 未満）。マイクの許可が無いと error でなく無音が届くことがあり、
/// そのまま認識に回すと「何も言っていない」と区別できないので弾いて許可の確認を促す。
pub fn is_silent(samples: &[f32]) -> bool {
    const SILENCE_PEAK: f32 = 1e-4;
    samples.iter().all(|s| s.abs() < SILENCE_PEAK)
}

/// 短すぎるか（0.3 秒未満）。押してすぐ離すとデバイスを開く前に止まるので、[`is_silent`] より先に弾く（許可の案内が筋違いになる）。
pub fn is_too_short(samples: &[f32]) -> bool {
    const MIN_SAMPLES: usize = (WHISPER_SAMPLE_RATE as usize) * 3 / 10;
    samples.len() < MIN_SAMPLES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn under_300ms_is_too_short() {
        assert!(is_too_short(&[]));
        assert!(is_too_short(&[0.1; 4_799]));
        assert!(!is_too_short(&[0.1; 4_800]));
        assert!(!is_too_short(&[0.0; 16_000]));
    }

    #[test]
    fn all_zero_and_empty_are_silent() {
        assert!(is_silent(&[]));
        assert!(is_silent(&[0.0; 48_000]));
        assert!(is_silent(&[1e-5, -1e-5, 0.0]));
    }

    #[test]
    fn room_noise_and_speech_are_not_silent() {
        assert!(!is_silent(&[0.001, -0.001, 0.0]));
        assert!(!is_silent(&[0.0, -0.5, 0.1]));
    }

    #[test]
    fn mono_16k_passes_through_unchanged() {
        let input = vec![0.0, 0.25, -0.5, 1.0];
        assert_eq!(to_whisper_input(&input, 1, 16_000), input);
    }

    #[test]
    fn stereo_is_averaged_to_mono() {
        let input = vec![1.0, 0.0, -1.0, -1.0, 0.5, 0.25];
        assert_eq!(to_whisper_input(&input, 2, 16_000), vec![0.5, -1.0, 0.375]);
    }

    #[test]
    fn downsampling_48k_keeps_duration() {
        let input = vec![0.1; 48_000];
        let out = to_whisper_input(&input, 1, 48_000);
        assert_eq!(out.len(), 16_000);
        assert!(out.iter().all(|s| (s - 0.1).abs() < 1e-6));
    }

    #[test]
    fn upsampling_interpolates_between_samples() {
        let out = to_whisper_input(&[0.0, 1.0, 0.0], 1, 8_000);
        assert_eq!(out.len(), 6);
        assert!((out[1] - 0.5).abs() < 1e-6, "0 と 1 の中間: {out:?}");
        assert!((out[2] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn empty_or_degenerate_input_yields_empty() {
        assert!(to_whisper_input(&[], 1, 48_000).is_empty());
        assert!(to_whisper_input(&[0.1, 0.2], 0, 48_000).is_empty());
        assert!(to_whisper_input(&[0.1, 0.2], 1, 0).is_empty());
    }
}
