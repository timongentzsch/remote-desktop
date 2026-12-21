//! The desktop's sound as it goes to the client: 48 kHz stereo, encoded as Opus in packets of 10 ms. What
//! records it is the platform's (see `platform::record_sound`); silence is not sent.

use unsafe_libopus::{
    OPUS_APPLICATION_RESTRICTED_LOWDELAY, OPUS_OK, OPUS_SET_BITRATE_REQUEST, OPUS_SET_COMPLEXITY_REQUEST,
    OPUS_SET_DTX_REQUEST, OPUS_SET_INBAND_FEC_REQUEST, OPUS_SET_PACKET_LOSS_PERC_REQUEST, OpusEncoder, opus_encode,
    opus_encoder_create, opus_encoder_ctl, opus_encoder_destroy,
};

/// The sound as it is recorded: samples a second, and channels, interleaved as 16-bit integers. The client
/// (index.html) plays it at the same.
pub const RATE: u32 = 48000;
pub const CHANNELS: usize = 2;
/// 10 ms low-latency Opus frame, in samples of each channel and in bytes.
pub const FRAME_SAMPLES: usize = RATE as usize / 100;
#[cfg(target_os = "linux")]
pub const FRAME_BYTES: usize = FRAME_SAMPLES * CHANNELS * 2;
const BITRATE: i32 = 128_000;
const COMPLEXITY: i32 = 6;
const EXPECTED_LOSS_PERC: i32 = 5;
/// Ignore ±2 LSB mixer/dither floor noise (~-84 dBFS) rather than streaming silent frames continuously.
const SILENCE_FLOOR: u16 = 2;
/// The most an encoded packet of sound may take, in bytes, as Opus recommends.
const LARGEST_PACKET: usize = 4000;

/// Receives each encoded packet of sound.
pub type Packets = Box<dyn FnMut(&[u8]) + Send>;

/// Turns recorded samples into packets: cuts them into frames, leaves out the silent ones and encodes the rest.
pub struct Sound {
    encoder: Encoder,
    samples: Vec<i16>,
    encoded: [u8; LARGEST_PACKET],
    packet: Packets,
}

impl Sound {
    pub fn new(packet: Packets) -> Result<Self, String> {
        Ok(Self { encoder: Encoder::new()?, samples: Vec::new(), encoded: [0; LARGEST_PACKET], packet })
    }

    /// Takes the next interleaved samples, as many as there are, and sends each frame that is complete.
    pub fn take(&mut self, samples: impl IntoIterator<Item = i16>) -> Result<(), String> {
        self.samples.extend(samples);
        let frame_len = FRAME_SAMPLES * CHANNELS;
        let mut offset = 0;
        let mut result = Ok(());
        while self.samples.len() - offset >= frame_len {
            let frame = &self.samples[offset..offset + frame_len];
            offset += frame_len;
            if frame.iter().any(|&sample| sample.unsigned_abs() > SILENCE_FLOOR) {
                match self.encoder.encode(frame, &mut self.encoded) {
                    Ok(size) => (self.packet)(&self.encoded[..size]),
                    Err(error) => {
                        result = Err(error);
                        break;
                    }
                }
            }
        }
        self.samples.drain(..offset);
        result
    }
}

struct Encoder(*mut OpusEncoder);

impl Encoder {
    fn new() -> Result<Self, String> {
        let mut error = 0;
        // "Restricted low delay" drops the codec's look-ahead; the sound follows the picture more closely.
        let raw = unsafe {
            opus_encoder_create(RATE as i32, CHANNELS as i32, OPUS_APPLICATION_RESTRICTED_LOWDELAY, &mut error)
        };
        if raw.is_null() || error != OPUS_OK {
            return Err(format!("cannot create the audio encoder (Opus error {error})"));
        }
        unsafe {
            opus_encoder_ctl!(raw, OPUS_SET_BITRATE_REQUEST, BITRATE);
            opus_encoder_ctl!(raw, OPUS_SET_DTX_REQUEST, 1i32);
            opus_encoder_ctl!(raw, OPUS_SET_COMPLEXITY_REQUEST, COMPLEXITY);
            opus_encoder_ctl!(raw, OPUS_SET_INBAND_FEC_REQUEST, 1i32);
            opus_encoder_ctl!(raw, OPUS_SET_PACKET_LOSS_PERC_REQUEST, EXPECTED_LOSS_PERC);
        }
        Ok(Self(raw))
    }

    /// Encodes one frame of interleaved samples into `out` and returns the packet's length.
    fn encode(&mut self, frame: &[i16], out: &mut [u8]) -> Result<usize, String> {
        match unsafe { opus_encode(self.0, frame.as_ptr(), FRAME_SAMPLES as i32, out.as_mut_ptr(), out.len() as i32) } {
            size if size > 0 => Ok(size as usize),
            error => Err(format!("the audio encoder failed (Opus error {error})")),
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { opus_encoder_destroy(self.0) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tone_encodes_to_small_packets() {
        let mut encoder = Encoder::new().unwrap();
        let mut out = [0; LARGEST_PACKET];
        let mut total = 0;
        for index in 0..100 {
            // One second of a 440 Hz tone on both channels, 10 ms at a time.
            let frame: Vec<i16> = (0..FRAME_SAMPLES)
                .flat_map(|i| {
                    let time = (index * FRAME_SAMPLES + i) as f32 / RATE as f32;
                    let sample = ((time * 440.0 * std::f32::consts::TAU).sin() * 12000.0) as i16;
                    [sample, sample]
                })
                .collect();
            total += encoder.encode(&frame, &mut out).unwrap();
        }
        // About 128 kbit/s at most; a pure tone needs less.
        assert!((500..=17_000).contains(&total), "one second took {total} bytes");
    }

    #[test]
    fn silence_floor_ignores_low_level_dither_noise() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let send = |samples: Vec<i16>| {
            let packets = Arc::new(AtomicUsize::new(0));
            let mut sound = Sound::new(Box::new({
                let packets = packets.clone();
                move |_| {
                    packets.fetch_add(1, Ordering::Relaxed);
                }
            }))
            .unwrap();
            sound.take(samples).unwrap();
            packets.load(Ordering::Relaxed)
        };
        let len = FRAME_SAMPLES * CHANNELS;
        let noise: Vec<i16> = (0..len).map(|i| [2, -2, 1, -1, 0][i % 5]).collect();
        assert_eq!(send(noise), 0);
        assert_eq!(send(vec![1000i16; len]), 1);
    }
}
