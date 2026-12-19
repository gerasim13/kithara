use std::collections::BTreeMap;

use bon::Builder;
use kithara_stream::AudioCodec;
use num_traits::ToPrimitive;
use serde::{Deserialize, Serialize};

use crate::{
    fmp4::GaplessEncoding,
    signal::{SweepMode, Wave},
};

/// Sample rate of the two-deck alignment click track, in Hz.
pub const TWO_DECK_ALIGNMENT_SAMPLE_RATE: u32 = 48_000;
/// Channel count of the two-deck alignment click track.
pub const TWO_DECK_ALIGNMENT_CHANNELS: u16 = 2;
/// Content frames of the two-deck alignment click track.
pub const TWO_DECK_ALIGNMENT_FRAMES: usize = 18_432 * 160;

const TWO_DECK_SEGMENT_FRAMES: usize = 18_432;
const AAC_CHOSEN_PADDING: u32 = 2_112;
const FLAC_FRAME_SAMPLES: usize = 4_608;
const AAC_LC_FRAME_SAMPLES: usize = 1_024;
const AAC_HE_FRAME_SAMPLES: usize = 2_048;

/// Click-track waveform shared by the alignment variants and the truth PCM.
#[must_use]
pub fn two_deck_alignment_signal() -> Wave {
    Wave::clicks(1_000.0, 24_000, 240)
}

/// HLS variants that share one click-track timeline for two-deck alignment.
///
/// If `real_encoder` is true, the list is FLAC 768 kbps, AAC-LC 64 kbps,
/// AAC-LC 256 kbps, and HE-AAC 64 kbps. Every variant uses encoder delay 0
/// and an edit list.
///
/// If `real_encoder` is false, the list has three variants.
/// FLAC 768 kbps has no gapless metadata.
/// AAC-LC 64 kbps uses delay 2112 and an edit list.
/// AAC-LC 256 kbps uses delay 2112 and no gapless metadata.
///
/// Trailing delay aligns each padded stream to the codec frame size.
#[must_use]
pub fn two_deck_alignment_inputs(real_encoder: bool) -> Vec<VariantInput> {
    let lanes: &[(AudioCodec, u64, u32, GaplessEncoding)] = if real_encoder {
        &[
            (AudioCodec::Flac, 768_000, 0, GaplessEncoding::Edts),
            (AudioCodec::AacLc, 64_000, 0, GaplessEncoding::Edts),
            (AudioCodec::AacLc, 256_000, 0, GaplessEncoding::Edts),
            (AudioCodec::AacHe, 64_000, 0, GaplessEncoding::Edts),
        ]
    } else {
        &[
            (AudioCodec::Flac, 768_000, 0, GaplessEncoding::None),
            (
                AudioCodec::AacLc,
                64_000,
                AAC_CHOSEN_PADDING,
                GaplessEncoding::Edts,
            ),
            (
                AudioCodec::AacLc,
                256_000,
                AAC_CHOSEN_PADDING,
                GaplessEncoding::None,
            ),
        ]
    };
    lanes
        .iter()
        .copied()
        .map(|(codec, bit_rate, encoder_delay, gapless_encoding)| {
            alignment_variant(codec, bit_rate, encoder_delay, gapless_encoding)
        })
        .collect()
}

fn alignment_frame_samples(codec: AudioCodec) -> usize {
    match codec {
        AudioCodec::Flac => FLAC_FRAME_SAMPLES,
        AudioCodec::AacLc => AAC_LC_FRAME_SAMPLES,
        AudioCodec::AacHe => AAC_HE_FRAME_SAMPLES,
        _ => panic!("unsupported two-deck alignment codec"),
    }
}

fn alignment_variant(
    codec: AudioCodec,
    bit_rate: u64,
    encoder_delay: u32,
    gapless_encoding: GaplessEncoding,
) -> VariantInput {
    let frame_samples = alignment_frame_samples(codec);
    let total = TWO_DECK_ALIGNMENT_FRAMES
        + usize::try_from(encoder_delay).expect("fixed alignment delay fits usize");
    let aligned = total.div_ceil(frame_samples).saturating_mul(frame_samples);
    let trailing_delay = aligned
        .saturating_sub(total)
        .to_u32()
        .expect("alignment padding fits u32");
    VariantInput::builder()
        .codec(codec)
        .gapless_encoding(gapless_encoding)
        .signal(two_deck_alignment_signal())
        .channels(TWO_DECK_ALIGNMENT_CHANNELS)
        .encoder_delay(encoder_delay)
        .sample_rate(TWO_DECK_ALIGNMENT_SAMPLE_RATE)
        .timescale(TWO_DECK_ALIGNMENT_SAMPLE_RATE)
        .trailing_delay(trailing_delay)
        .bit_rate(bit_rate)
        .content_frames(TWO_DECK_ALIGNMENT_FRAMES)
        .packets_per_segment(TWO_DECK_SEGMENT_FRAMES / frame_samples * 4)
        .start_frame(0)
        .build()
}

/// Complete immutable input identity of one build-time encoded HLS variant.
#[derive(Builder, Debug, Clone)]
#[non_exhaustive]
pub struct VariantInput {
    pub codec: AudioCodec,
    pub gapless_encoding: GaplessEncoding,
    pub signal: Wave,
    pub channels: u16,
    pub encoder_delay: u32,
    pub sample_rate: u32,
    pub timescale: u32,
    pub trailing_delay: u32,
    pub bit_rate: u64,
    pub content_frames: usize,
    pub packets_per_segment: usize,
    pub start_frame: usize,
}

impl VariantInput {
    /// Exact identity shared by the producer and the fixture reader.
    ///
    /// # Panics
    ///
    /// Panics when the codec is not AAC LC, HE-AAC, HE-AAC v2, or FLAC.
    #[must_use]
    pub fn key(&self) -> String {
        let (version, codec) = match self.codec {
            AudioCodec::AacLc => ("v1", "aac-lc"),
            AudioCodec::AacHe => ("v2", "aac-he"),
            AudioCodec::AacHeV2 => ("v2", "aac-he-v2"),
            AudioCodec::Flac => ("v1", "flac"),
            _ => panic!("unsupported HLS fixture codec"),
        };
        let signal = match self.signal {
            Wave::Sawtooth => "saw".to_owned(),
            Wave::SawtoothDescending => "descending".to_owned(),
            Wave::SawtoothShifted => "shifted".to_owned(),
            Wave::Silence => "silence".to_owned(),
            Wave::Sine { hz, peak } => format!("sine/{}/{peak}", hz.to_bits()),
            Wave::Sweep {
                start_hz,
                end_hz,
                total_frames,
                mode,
            } => {
                let mode = match mode {
                    SweepMode::Linear => "linear",
                    SweepMode::Log => "log",
                };
                format!(
                    "sweep/{}/{}/{total_frames}/{mode}",
                    start_hz.to_bits(),
                    end_hz.to_bits()
                )
            }
            Wave::Clicks {
                hz,
                period_frames,
                burst_frames,
            } => format!("clicks/{}/{period_frames}/{burst_frames}", hz.to_bits()),
        };
        let gapless = match self.gapless_encoding {
            GaplessEncoding::None => "none",
            GaplessEncoding::Edts => "edts",
            GaplessEncoding::ItunSmpb => "itun-smpb",
            GaplessEncoding::Both => "both",
        };
        format!(
            "{version}/{codec}/{}/{}/{}/{}/{}/{}/{}/{}/{}/{gapless}/{signal}",
            self.sample_rate,
            self.channels,
            self.content_frames,
            self.packets_per_segment,
            self.start_frame,
            self.bit_rate,
            self.timescale,
            self.encoder_delay,
            self.trailing_delay
        )
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct VariantArtifact {
    pub init: String,
    pub durations: Vec<f64>,
    pub media: Vec<String>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct VariantCatalog {
    pub frame_samples: BTreeMap<String, usize>,
    pub variants: BTreeMap<String, VariantArtifact>,
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{
        AudioCodec, GaplessEncoding, TWO_DECK_ALIGNMENT_CHANNELS, TWO_DECK_ALIGNMENT_FRAMES,
        TWO_DECK_ALIGNMENT_SAMPLE_RATE, VariantInput, Wave, two_deck_alignment_inputs,
    };

    #[kithara::fixture]
    fn variant() -> VariantInput {
        VariantInput::builder()
            .codec(AudioCodec::AacLc)
            .sample_rate(44_100)
            .channels(2)
            .content_frames(8 * 22_528)
            .packets_per_segment(22)
            .signal(Wave::Sawtooth)
            .start_frame(0)
            .bit_rate(128_000)
            .timescale(44_100)
            .encoder_delay(0)
            .trailing_delay(0)
            .gapless_encoding(GaplessEncoding::Edts)
            .build()
    }

    #[kithara::test]
    fn variant_key_pins_the_prepared_input_identity(mut variant: VariantInput) {
        let original = variant.key();
        assert_eq!(
            original,
            "v1/aac-lc/44100/2/180224/22/0/128000/44100/0/0/edts/saw"
        );
        variant.start_frame = 1;
        assert_ne!(variant.key(), original);
        variant.start_frame = 0;
        variant.trailing_delay = 1;
        assert_ne!(variant.key(), original);
        variant.trailing_delay = 0;
        variant.signal = Wave::sine(440.0);
        let tone = variant.key();
        variant.signal = Wave::sine(f64::from_bits(440.0f64.to_bits() + 1));
        assert_ne!(variant.key(), tone);
    }

    #[kithara::test]
    #[case(AudioCodec::AacLc, "v1/aac-lc")]
    #[case(AudioCodec::AacHe, "v2/aac-he")]
    #[case(AudioCodec::AacHeV2, "v2/aac-he-v2")]
    #[case(AudioCodec::Flac, "v1/flac")]
    fn variant_key_pins_the_encoded_revision(
        mut variant: VariantInput,
        #[case] codec: AudioCodec,
        #[case] prefix: &str,
    ) {
        variant.codec = codec;
        assert_eq!(
            variant.key(),
            format!("{prefix}/44100/2/180224/22/0/128000/44100/0/0/edts/saw")
        );
    }

    #[kithara::test]
    #[case::native(true)]
    #[case::controlled(false)]
    fn two_deck_alignment_inputs_share_one_click_track_timeline(#[case] real_encoder: bool) {
        let inputs = two_deck_alignment_inputs(real_encoder);
        let expected = if real_encoder {
            vec![
                (
                    AudioCodec::Flac,
                    768_000,
                    0,
                    0,
                    GaplessEncoding::Edts,
                    4_608,
                ),
                (
                    AudioCodec::AacLc,
                    64_000,
                    0,
                    0,
                    GaplessEncoding::Edts,
                    1_024,
                ),
                (
                    AudioCodec::AacLc,
                    256_000,
                    0,
                    0,
                    GaplessEncoding::Edts,
                    1_024,
                ),
                (
                    AudioCodec::AacHe,
                    64_000,
                    0,
                    0,
                    GaplessEncoding::Edts,
                    2_048,
                ),
            ]
        } else {
            vec![
                (
                    AudioCodec::Flac,
                    768_000,
                    0,
                    0,
                    GaplessEncoding::None,
                    4_608,
                ),
                (
                    AudioCodec::AacLc,
                    64_000,
                    2_112,
                    960,
                    GaplessEncoding::Edts,
                    1_024,
                ),
                (
                    AudioCodec::AacLc,
                    256_000,
                    2_112,
                    960,
                    GaplessEncoding::None,
                    1_024,
                ),
            ]
        };
        assert_eq!(inputs.len(), expected.len());
        for (input, (codec, bit_rate, encoder_delay, trailing_delay, gapless, frame_samples)) in
            inputs.iter().zip(expected)
        {
            assert_eq!(input.codec, codec);
            assert_eq!(input.bit_rate, bit_rate);
            assert_eq!(input.encoder_delay, encoder_delay);
            assert_eq!(input.trailing_delay, trailing_delay);
            assert_eq!(input.gapless_encoding, gapless);
            assert_eq!(input.sample_rate, TWO_DECK_ALIGNMENT_SAMPLE_RATE);
            assert_eq!(input.timescale, TWO_DECK_ALIGNMENT_SAMPLE_RATE);
            assert_eq!(input.channels, TWO_DECK_ALIGNMENT_CHANNELS);
            assert_eq!(input.content_frames, TWO_DECK_ALIGNMENT_FRAMES);
            assert_eq!(input.start_frame, 0);
            assert_eq!(input.packets_per_segment, 18_432 / frame_samples * 4);
            let total = input
                .content_frames
                .saturating_add(
                    usize::try_from(input.encoder_delay).expect("fixed delay fits usize"),
                )
                .saturating_add(
                    usize::try_from(input.trailing_delay).expect("fixed padding fits usize"),
                );
            assert_eq!(total % frame_samples, 0);
            match input.signal {
                Wave::Clicks {
                    hz,
                    period_frames,
                    burst_frames,
                } => {
                    assert_eq!(hz.to_bits(), 1_000.0f64.to_bits());
                    assert_eq!(period_frames, 24_000);
                    assert_eq!(burst_frames, 240);
                }
                _ => panic!("alignment input must carry the click-track source"),
            }
        }
    }
}
