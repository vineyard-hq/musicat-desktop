//! The Opus decoder rodio is given in place of the libopus adapter, so a file's own output gain
//! is heard.
//!
//! An Ogg or Matroska Opus stream carries an output gain in its `OpusHead`, which every player
//! applies to what libopus decodes. Encoders lower it to fit loud masters, often by 10 dB or more,
//! and the ReplayGain tags of such a file are measured on the lowered signal. The libopus adapter
//! never reads it, so a stream with a gain is wrapped here and scaled as it decodes. A stream
//! without one gets the adapter's decoder straight back.

use symphonia::core::audio::{
    AsGenericAudioBufferRef as _, Audio as _, AudioBuffer, AudioMut as _, GenericAudioBufferRef,
};
use symphonia::core::codecs::CodecInfo;
use symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
use symphonia::core::codecs::audio::{
    AudioCodecParameters, AudioDecoder, AudioDecoderOptions, FinalizeResult,
};
use symphonia::core::codecs::registry::{RegisterableAudioDecoder, SupportedAudioCodec};
use symphonia::core::errors::Result;
use symphonia::core::packet::PacketRef;
use symphonia_adapter_libopus::OpusDecoder as Plain;

/// The one codec this decoder takes over from the libopus adapter.
const SUPPORTED: [SupportedAudioCodec; 1] = [SupportedAudioCodec {
    id: CODEC_ID_OPUS,
    info: CodecInfo {
        short_name: "opus",
        long_name: "Opus",
        profiles: &[],
    },
}];

/// The frames of the longest Opus packet, 120 ms at 48 kHz, which the buffer starts with.
const FRAMES: usize = 5760;

/// A libopus decoder whose output is scaled by the stream's `OpusHead` output gain, with the
/// buffer each scaled packet is copied into. [`crate::decode::builder`] registers it in place of
/// the adapter rodio brings.
pub struct Opus {
    decoder: Box<dyn AudioDecoder>,
    /// The output gain as a linear factor.
    gain: f32,
    buffer: AudioBuffer<f32>,
}

impl AudioDecoder for Opus {
    fn reset(&mut self) {
        self.decoder.reset();
    }

    fn codec_info(&self) -> &CodecInfo {
        &SUPPORTED[0].info
    }

    fn codec_params(&self) -> &AudioCodecParameters {
        self.decoder.codec_params()
    }

    /// Decodes one packet through libopus and copies it into the buffer at the output gain.
    fn decode_ref(&mut self, packet: &PacketRef<'_>) -> Result<GenericAudioBufferRef<'_>> {
        let decoded = self.decoder.decode_ref(packet)?;
        let frames = decoded.frames();
        if self.buffer.spec() != decoded.spec() {
            self.buffer = AudioBuffer::new(decoded.spec().clone(), frames.max(FRAMES));
        }
        self.buffer.clear();
        if frames > self.buffer.capacity() {
            self.buffer.grow_capacity(frames);
        }
        self.buffer.render_uninit(Some(frames));
        decoded.copy_to(&mut self.buffer);
        for plane in self.buffer.iter_planes_mut() {
            for sample in plane {
                *sample *= self.gain;
            }
        }
        Ok(self.buffer.as_generic_audio_buffer_ref())
    }

    fn finalize(&mut self) -> FinalizeResult {
        self.decoder.finalize()
    }

    fn last_decoded(&self) -> GenericAudioBufferRef<'_> {
        self.buffer.as_generic_audio_buffer_ref()
    }
}

impl RegisterableAudioDecoder for Opus {
    fn try_registry_new(
        params: &AudioCodecParameters,
        options: &AudioDecoderOptions,
    ) -> Result<Box<dyn AudioDecoder>> {
        let decoder = Plain::try_registry_new(params, options)?;
        let Some(gain) = params.extra_data.as_deref().and_then(output_gain) else {
            return Ok(decoder);
        };
        log::debug!("opus: applying the stream's output gain of {gain:.2} dB");
        let spec = decoder.last_decoded().spec().clone();
        Ok(Box::new(Opus {
            decoder,
            gain: 10f32.powf(gain / 20.0),
            buffer: AudioBuffer::new(spec, FRAMES),
        }))
    }

    fn supported_codecs() -> &'static [SupportedAudioCodec] {
        &SUPPORTED
    }
}

/// The output gain in dB an `OpusHead` asks for, a signed Q7.8 number at byte 16. Ogg and
/// Matroska carry RFC 7845's header, version 1, in little-endian order. MP4 carries its `dOps`
/// box behind the same magic, version 0, in big-endian order. `None` for a gain of zero and for
/// anything else.
fn output_gain(head: &[u8]) -> Option<f32> {
    if !head.starts_with(b"OpusHead") {
        return None;
    }
    let bytes = head.get(16..18)?.try_into().ok()?;
    let raw = match head[8] {
        0 => i16::from_be_bytes(bytes),
        1..=15 => i16::from_le_bytes(bytes),
        _ => return None,
    };
    (raw != 0).then(|| f32::from(raw) / 256.0)
}

#[cfg(test)]
mod tests {
    use symphonia::core::audio::layouts::CHANNEL_LAYOUT_MONO;
    use symphonia::core::packet::Packet;
    use symphonia::core::units::{Duration, Timestamp};

    use super::*;

    /// One 20 ms mono packet of a 440 Hz tone, as libopus encodes it at 12 kbit/s.
    const TONE: [u8; 30] = [
        0x4b, 0x41, 0x01, 0x9c, 0x46, 0x8e, 0xd7, 0x2d, 0xd6, 0x48, 0xf3, 0x9f, 0xe4, 0xcf, 0xcc,
        0x0a, 0x23, 0x5c, 0x56, 0xdc, 0x76, 0xf1, 0xf7, 0x2a, 0xaa, 0x69, 0x30, 0xee, 0xc0, 0x00,
    ];

    /// What the decoder registered for a mono stream with `gain` in its header makes of
    /// [`TONE`].
    fn tone(gain: i16) -> Vec<f32> {
        let mut head = head(gain);
        head[9] = 1;
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_ID_OPUS)
            .with_sample_rate(48_000)
            .with_channels(CHANNEL_LAYOUT_MONO)
            .with_extra_data(head.into());
        let mut decoder = Opus::try_registry_new(&params, &AudioDecoderOptions::default()).unwrap();
        let packet = Packet::new(0, Timestamp::ZERO, Duration::new(960), TONE);
        let decoded = decoder.decode_ref(&packet.as_packet_ref()).unwrap();
        let mut samples = Vec::new();
        decoded.copy_to_vec_interleaved(&mut samples);
        samples
    }

    /// An `OpusHead` for a stereo 48 kHz stream with `gain` as its raw Q7.8 output gain.
    fn head(gain: i16) -> Vec<u8> {
        let mut head = b"OpusHead".to_vec();
        head.extend([1, 2]);
        head.extend(312u16.to_le_bytes());
        head.extend(48_000u32.to_le_bytes());
        head.extend(gain.to_le_bytes());
        head.push(0);
        head
    }

    #[test]
    fn reads_the_signed_q7_8_gain() {
        assert_eq!(output_gain(&head(-4096)), Some(-16.0));
        assert_eq!(output_gain(&head(-2583)), Some(-2583.0 / 256.0));
        assert_eq!(output_gain(&head(384)), Some(1.5));
    }

    #[test]
    fn reads_an_mp4_gain_in_big_endian_order() {
        let mut dops = head(0);
        dops[8] = 0;
        dops[16..18].copy_from_slice(&(-4096i16).to_be_bytes());
        assert_eq!(output_gain(&dops), Some(-16.0));
    }

    #[test]
    fn leaves_a_zero_gain_and_other_headers_alone() {
        assert_eq!(output_gain(&head(0)), None);
        assert_eq!(output_gain(&head(-4096)[..17]), None);
        let mut tags = head(-4096);
        tags[..8].copy_from_slice(b"OpusTags");
        assert_eq!(output_gain(&tags), None);
    }

    #[test]
    fn scales_what_libopus_decodes_by_the_gain() {
        let plain = tone(0);
        assert!(plain.iter().any(|sample| sample.abs() > 0.01));
        for (gain, decibels) in [(-2560, -10.0), (1536, 6.0)] {
            let factor = 10f32.powf(decibels / 20.0);
            let scaled: Vec<f32> = plain.iter().map(|sample| sample * factor).collect();
            assert_eq!(tone(gain), scaled);
        }
    }
}
