//! Session-owned WAN audio codec for 5 ms packets of 48 kHz stereo PCM.
use opus_rs::{Application, OpusDecoder, OpusEncoder};

pub const FRAMES: usize = 240;
pub const SAMPLES: usize = FRAMES * 2;

pub struct Encoder(OpusEncoder);

impl Encoder {
    pub fn new() -> Result<Self, &'static str> {
        let mut encoder = OpusEncoder::new(48_000, 2, Application::RestrictedLowDelay)?;
        encoder.bitrate_bps = 96_000;
        Ok(Self(encoder))
    }

    pub fn encode(
        &mut self,
        pcm: &[i16; SAMPLES],
        packet: &mut [u8],
    ) -> Result<usize, &'static str> {
        self.0.encode_i16(pcm, FRAMES, packet)
    }
}

pub struct Decoder(OpusDecoder);

impl Decoder {
    pub fn new() -> Result<Self, &'static str> {
        Ok(Self(OpusDecoder::new(48_000, 2)?))
    }

    /// Pass an empty packet for packet loss concealment.
    pub fn decode(&mut self, packet: &[u8], pcm: &mut [i16; SAMPLES]) -> Result<(), &'static str> {
        let mut samples = [0.0; SAMPLES];
        if self.0.decode(packet, FRAMES, &mut samples)? != FRAMES {
            return Err("unexpected Opus frame duration");
        }
        for (dst, sample) in pcm.iter_mut().zip(samples) {
            *dst = (sample * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_concealment() {
        let mut enc = Encoder::new().unwrap();
        let mut dec = Decoder::new().unwrap();
        let tone = std::array::from_fn(|i| ((i / 2) as f32 * 0.1).sin().mul_add(12000., 0.) as i16);
        let mut packet = [0; 1024];
        let mut pcm = [0; SAMPLES];
        for _ in 0..4 {
            let len = enc.encode(&tone, &mut packet).unwrap();
            dec.decode(&packet[..len], &mut pcm).unwrap();
        }
        assert!(pcm.iter().any(|sample| sample.unsigned_abs() > 500));
        dec.decode(&[], &mut pcm).unwrap();
    }
}
