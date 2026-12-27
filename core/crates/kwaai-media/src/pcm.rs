//! PCM conversions between the wire format (s16le) and the engines (f32).

pub fn i16_to_f32(src: &[i16], dst: &mut Vec<f32>) {
    dst.extend(src.iter().map(|&s| s as f32 / 32768.0));
}

pub fn f32_to_i16(src: &[f32]) -> Vec<i16> {
    src.iter()
        .map(|&s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16)
        .collect()
}

/// Decodes little-endian s16 bytes; a trailing odd byte is an error, not padding.
pub fn s16le_to_i16(bytes: &[u8]) -> crate::Result<Vec<i16>> {
    if !bytes.len().is_multiple_of(2) {
        return Err(crate::MediaError::Input(format!(
            "odd PCM byte count {}",
            bytes.len()
        )));
    }
    Ok(bytes
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect())
}

pub fn i16_to_s16le(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

/// Linear resampling: adequate for speech fed to STT, not for playback.
/// A rate of 0 Hz has no samples to give: the result is empty.
pub fn resample_linear(src: &[i16], from_hz: u32, to_hz: u32) -> Vec<i16> {
    if from_hz == 0 || to_hz == 0 {
        return Vec::new();
    }
    if from_hz == to_hz || src.is_empty() {
        return src.to_vec();
    }
    let n = (src.len() as u64 * u64::from(to_hz) / u64::from(from_hz)) as usize;
    let step = f64::from(from_hz) / f64::from(to_hz);
    (0..n)
        .map(|i| {
            let x = i as f64 * step;
            let (j, f) = (x as usize, x.fract());
            let a = f64::from(src[j]);
            let b = f64::from(*src.get(j + 1).unwrap_or(&src[j]));
            (a + (b - a) * f).round() as i16
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_length_and_endpoints() {
        let src: Vec<i16> = (0..2400).map(|i| i as i16).collect();
        let out = resample_linear(&src, 24_000, 16_000);
        assert_eq!(out.len(), 1600);
        assert_eq!(out[0], 0);
        assert_eq!(out[3], 5, "sample 3 at 16k is sample 4.5 at 24k");
    }

    #[test]
    fn zero_hz_is_empty_not_a_panic() {
        assert!(resample_linear(&[1, 2, 3], 0, 16_000).is_empty());
        assert!(resample_linear(&[1, 2, 3], 16_000, 0).is_empty());
    }

    #[test]
    fn s16le_round_trip() {
        let s = vec![0i16, 1, -1, i16::MAX, i16::MIN];
        assert_eq!(s16le_to_i16(&i16_to_s16le(&s)).unwrap(), s);
    }

    #[test]
    fn odd_byte_count_rejected() {
        assert!(s16le_to_i16(&[1, 2, 3]).is_err());
    }

    #[test]
    fn f32_clamps() {
        assert_eq!(f32_to_i16(&[2.0, -2.0]), vec![32767, -32767]);
    }
}
