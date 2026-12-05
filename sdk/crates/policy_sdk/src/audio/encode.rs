//! What makes an audio stream's payloads out of its samples: an
//! [`AudioEncoder`] per bound stream. The SDK's own lay the samples out
//! as PCM; a host brings any other, in a codec the stream offers.

use bytes::Bytes;
use policy_proto::{Codec, pcm_bytes};

/// Makes one audio stream's payloads: called on the loop's thread for
/// each packet the source yields, in order.
pub trait AudioEncoder: Send {
    /// The codec the bytes are in.
    fn codec(&self) -> Codec;
    /// `samples`, interleaved `f32` in the stream's format, as one
    /// payload's bytes: the codec's form on the wire, as [`Codec`]
    /// documents it.
    fn encode(&mut self, samples: &[f32]) -> Result<Bytes, EncodeError>;
}

/// The samples as they are: [`Codec::Pcm32`].
pub struct Pcm32;

impl AudioEncoder for Pcm32 {
    fn codec(&self) -> Codec {
        Codec::Pcm32
    }

    fn encode(&mut self, samples: &[f32]) -> Result<Bytes, EncodeError> {
        Ok(pcm_bytes(Codec::Pcm32, samples).into())
    }
}

/// The samples as 16-bit integers: [`Codec::Pcm16`]. Those beyond full
/// scale are clamped; how many so far is said once per doubling.
#[derive(Default)]
pub struct Pcm16 {
    clipped: u64,
}

impl AudioEncoder for Pcm16 {
    fn codec(&self) -> Codec {
        Codec::Pcm16
    }

    fn encode(&mut self, samples: &[f32]) -> Result<Bytes, EncodeError> {
        let clipped = beyond_full_scale(samples);
        if clipped > 0 {
            let before = self.clipped;
            self.clipped += clipped;
            if before.checked_next_power_of_two() != self.clipped.checked_next_power_of_two()
                || before == 0
            {
                log::warn!(
                    "audio: {} samples beyond full scale so far, clamped on the wire",
                    self.clipped
                );
            }
        }
        Ok(pcm_bytes(Codec::Pcm16, samples).into())
    }
}

/// How many of `samples` a 16-bit codec would clamp: those beyond ±1.0.
fn beyond_full_scale(samples: &[f32]) -> u64 {
    samples.iter().filter(|s| s.abs() > 1.0).count() as u64
}

/// Why samples were not encoded: what the encoder reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodeError(pub String);

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the encoder failed: {}", self.0)
    }
}

impl std::error::Error for EncodeError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_beyond_full_scale_are_counted_not_the_rest() {
        assert_eq!(beyond_full_scale(&[0.0, 1.0, -1.0, 0.999]), 0);
        assert_eq!(beyond_full_scale(&[1.0001, -7.0, 0.5, f32::INFINITY]), 3);
    }

    #[test]
    fn each_pcm_encoder_lays_the_samples_out_in_its_codec() {
        let samples = [0.5, -0.25, 1.5];
        let mut pcm16 = Pcm16::default();
        assert_eq!(
            pcm16.encode(&samples).unwrap(),
            pcm_bytes(Codec::Pcm16, &samples)
        );
        assert_eq!(pcm16.clipped, 1);
        assert_eq!(
            Pcm32.encode(&samples).unwrap(),
            pcm_bytes(Codec::Pcm32, &samples)
        );
    }
}
