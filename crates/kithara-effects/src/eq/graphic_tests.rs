use std::num::NonZeroU32;

use kithara_dsp::filter::FilterError;
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use crate::{
    GainDb,
    eq::{GRAPHIC_EQ_CENTRES, GraphicEq, GraphicEqConfig, GraphicEqPreset},
};

const RATE: NonZeroU32 = NonZeroU32::new(48_000).expect("rate");
const WARMUP: usize = 4_096;
const MEASURE: usize = 4_800;
const AMP: f32 = 0.25;

fn db(value: f32) -> GainDb {
    GainDb::checked(value).expect("gain in range")
}

fn linear_db(gain: GainDb) -> f32 {
    10.0_f32.powf(f32::from(gain) / 20.0)
}

fn enabled() -> GraphicEqConfig {
    GraphicEqConfig::builder().enabled(true).build()
}

fn with_gains(gains: [GainDb; 10]) -> GraphicEqConfig {
    GraphicEqConfig::builder()
        .enabled(true)
        .gains(gains)
        .build()
}

fn graphic() -> GraphicEq {
    GraphicEq::new(RATE).expect("48 kHz graphic EQ")
}

fn prepared(config: GraphicEqConfig) -> GraphicEq {
    let mut eq = graphic();
    eq.configure(config).expect("configure");
    eq
}

fn tone(freq: f32, rate: NonZeroU32, frames: usize, amp: f32) -> Vec<f32> {
    (0..frames)
        .map(|frame| {
            let n = frame.to_f64().expect("frame fits f64");
            let hz = f64::from(rate.get());
            (f64::from(amp) * (std::f64::consts::TAU * f64::from(freq) * n / hz).sin())
                .to_f32()
                .expect("bounded tone")
        })
        .collect()
}

fn rms(samples: &[f32]) -> f32 {
    let n = samples.len().to_f32().expect("length fits f32");
    (samples.iter().map(|sample| sample * sample).sum::<f32>() / n).sqrt()
}

fn bits(samples: &[f32]) -> Vec<u32> {
    samples.iter().map(|sample| sample.to_bits()).collect()
}

fn run(eq: &mut GraphicEq, left: &[f32], right: &[f32]) -> (Vec<f32>, Vec<f32>, Option<[f32; 10]>) {
    let mut left = left.to_vec();
    let mut right = right.to_vec();
    let peaks = eq.process(&mut left, &mut right).expect("matched stereo");
    (left, right, peaks)
}

fn measure(eq: &mut GraphicEq, freq: f32) -> (f32, [f32; 10]) {
    let warmup = tone(freq, RATE, WARMUP, AMP);
    let _ = run(eq, &warmup, &warmup);
    let input = tone(freq, RATE, MEASURE, AMP);
    let (left, _, peaks) = run(eq, &input, &input);
    (rms(&left) / rms(&input), peaks.expect("enabled peaks"))
}

#[kithara::test]
fn centres_default_config_and_preset_recall() {
    assert_eq!(
        GRAPHIC_EQ_CENTRES,
        [
            31.0, 62.0, 125.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0
        ]
    );
    let config = GraphicEqConfig::default();
    let copied = config;
    assert_eq!(config, copied);
    assert_eq!(config, GraphicEqConfig::builder().build());
    assert!(!config.enabled());
    assert_eq!(config.preamp(), GainDb::DEFAULT);
    assert_eq!(config.gains(), [GainDb::DEFAULT; 10]);
    let _ = format!("{config:?}");
    let custom = GraphicEqConfig::builder()
        .enabled(true)
        .preamp(db(-3.0))
        .gains([db(1.0); 10])
        .build();
    assert!(custom.enabled());
    assert_eq!(custom.preamp(), db(-3.0));
    assert_eq!(custom.gains(), [db(1.0); 10]);
    let flat = GraphicEqPreset::Flat.config();
    assert!(flat.enabled());
    assert_eq!(flat.preamp(), GainDb::DEFAULT);
    assert_eq!(flat.gains(), [GainDb::DEFAULT; 10]);
    for preset in [
        GraphicEqPreset::Flat,
        GraphicEqPreset::Rock,
        GraphicEqPreset::Speech,
    ] {
        let config = preset.config();
        assert!(config.enabled());
        let recalled = GraphicEqConfig::builder()
            .enabled(true)
            .preamp(config.preamp())
            .gains(config.gains())
            .build();
        assert_eq!(recalled, config);
    }
    assert_ne!(GraphicEqPreset::Rock.config(), flat);
    assert_ne!(GraphicEqPreset::Speech.config(), flat);
    assert_ne!(
        GraphicEqPreset::Rock.config(),
        GraphicEqPreset::Speech.config()
    );
}

#[kithara::test]
fn bypass_returns_none_and_keeps_samples_including_signed_zero() {
    let mut eq = graphic();
    let input = [
        0.0,
        -0.0,
        0.5,
        -0.5,
        f32::from_bits(1),
        -f32::from_bits(1),
        AMP,
        -AMP,
    ];
    let (left, right, peaks) = run(&mut eq, &input, &input);
    assert_eq!(peaks, None);
    assert_eq!(bits(&left), bits(&input));
    assert_eq!(bits(&right), bits(&input));
    eq.configure(enabled()).expect("enable");
    let _ = run(&mut eq, &input, &input);
    eq.configure(GraphicEqConfig::default())
        .expect("bypass again");
    let (left, right, peaks) = run(&mut eq, &input, &input);
    assert_eq!(peaks, None);
    assert_eq!(bits(&left), bits(&input));
    assert_eq!(bits(&right), bits(&input));
}

#[kithara::test]
fn flat_enabled_returns_ten_finite_peaks_and_near_unity_gain() {
    let (gain, peaks) = measure(&mut prepared(enabled()), 1_000.0);
    assert!((gain - 1.0).abs() < 0.08, "flat magnitude {gain}");
    assert!(peaks.iter().all(|peak| peak.is_finite() && *peak >= 0.0));
    assert!(peaks.iter().copied().fold(0.0_f32, f32::max) > 0.01);
}

#[kithara::test]
fn preamp_scales_output_and_peaks_in_real_db() {
    let (unity_gain, unity_peaks) = measure(&mut prepared(enabled()), 1_000.0);
    for preamp in [db(6.0), db(-6.0), GainDb::MIN, GainDb::MAX] {
        let config = GraphicEqConfig::builder()
            .enabled(true)
            .preamp(preamp)
            .build();
        let (gain, peaks) = measure(&mut prepared(config), 1_000.0);
        let scale = linear_db(preamp);
        assert!(
            (gain / unity_gain - scale).abs() < 0.08,
            "preamp output {preamp:?}"
        );
        for (peak, unity_peak) in peaks.iter().zip(unity_peaks) {
            if unity_peak > 0.01 {
                assert!(
                    (peak / unity_peak - scale).abs() < 0.12,
                    "preamp peak {preamp:?}"
                );
            }
        }
    }
    assert!(
        linear_db(GainDb::MIN) > 0.05,
        "MIN stays a real -24 dB gain"
    );
}

#[kithara::test]
fn centre_boost_and_cut_move_magnitude_at_each_band() {
    for (index, freq) in GRAPHIC_EQ_CENTRES.into_iter().enumerate() {
        let mut boost_gains = [GainDb::DEFAULT; 10];
        let mut cut_gains = [GainDb::DEFAULT; 10];
        boost_gains[index] = db(6.0);
        cut_gains[index] = db(-6.0);
        let (boost, _) = measure(&mut prepared(with_gains(boost_gains)), freq);
        let (cut, _) = measure(&mut prepared(with_gains(cut_gains)), freq);
        assert!(boost > 1.25, "band {index} boost {boost} at {freq}");
        assert!(cut < 0.85, "band {index} cut {cut} at {freq}");
    }
    let mut gains = [GainDb::DEFAULT; 10];
    gains[5] = GainDb::MIN;
    let (killed, peaks) = measure(&mut prepared(with_gains(gains)), 1_000.0);
    assert!(
        killed > 0.03 && killed < 0.2,
        "MIN cut stays near -24 dB, got {killed}"
    );
    assert!(peaks[5] > 0.0, "MIN meter scale is not a kill");
}

#[kithara::test]
fn post_gain_meters_scale_and_use_stereo_max() {
    let (_, flat_peaks) = measure(&mut prepared(enabled()), 1_000.0);
    assert!(flat_peaks[5] > flat_peaks[0] && flat_peaks[5] > flat_peaks[9]);
    let mut gains = [GainDb::DEFAULT; 10];
    gains[5] = db(6.0);
    let (_, boost_peaks) = measure(&mut prepared(with_gains(gains)), 1_000.0);
    let scale = linear_db(db(6.0));
    assert!(
        (boost_peaks[5] / flat_peaks[5] - scale).abs() < 0.15,
        "post-gain meter"
    );
    for band in [0, 1, 2, 3, 4, 6, 7, 8, 9] {
        if flat_peaks[band] > 0.005 {
            assert!(
                (boost_peaks[band] / flat_peaks[band] - 1.0).abs() < 0.12,
                "band {band}"
            );
        }
    }
    gains[5] = GainDb::MIN;
    let (_, cut_peaks) = measure(&mut prepared(with_gains(gains)), 1_000.0);
    let min_scale = linear_db(GainDb::MIN);
    assert!(
        (cut_peaks[5] / flat_peaks[5] - min_scale).abs() < 0.05,
        "MIN meter"
    );
    let warmup = tone(1_000.0, RATE, WARMUP, 0.4);
    let input = tone(1_000.0, RATE, MEASURE, 0.4);
    let quiet: Vec<_> = input.iter().map(|sample| sample * 0.25).collect();
    let mut loud = prepared(enabled());
    let mut mixed = prepared(enabled());
    let _ = run(&mut loud, &warmup, &warmup);
    let _ = run(&mut mixed, &warmup, &warmup);
    let loud_peaks = run(&mut loud, &input, &input).2.expect("loud peaks");
    let mixed_peaks = run(&mut mixed, &input, &quiet).2.expect("mixed peaks");
    for (loud_peak, mixed_peak) in loud_peaks.iter().zip(mixed_peaks) {
        if *loud_peak > 0.01 {
            assert!((mixed_peak / loud_peak - 1.0).abs() < 0.08, "stereo max");
        }
    }
}

#[kithara::test]
fn mismatched_stereo_shape_is_refused_before_mutation() {
    let mut eq = prepared(enabled());
    let mut left = [0.5, -0.25, 0.125, -0.062_5];
    let mut right = [0.5, -0.25, 0.125];
    assert_eq!(eq.process(&mut left, &mut right), Err(FilterError::Shape));
    assert_eq!(bits(&left), bits(&[0.5, -0.25, 0.125, -0.062_5]));
    assert_eq!(bits(&right), bits(&[0.5, -0.25, 0.125]));
    let mut right = [0.5, -0.25, 0.125, -0.062_5, 0.0];
    assert_eq!(eq.process(&mut left, &mut right), Err(FilterError::Shape));
    assert_eq!(bits(&left), bits(&[0.5, -0.25, 0.125, -0.062_5]));
    assert_eq!(bits(&right), bits(&[0.5, -0.25, 0.125, -0.062_5, 0.0]));
    eq.process(&mut [], &mut []).expect("empty matched stereo");
    let input = tone(1_000.0, RATE, 64, AMP);
    let (left, right, peaks) = run(&mut eq, &input, &input);
    assert!(left.iter().chain(&right).all(|sample| sample.is_finite()));
    assert!(
        peaks
            .expect("peaks after refuse")
            .iter()
            .all(|peak| peak.is_finite())
    );
}

#[kithara::test]
fn low_rate_construction_stays_finite_or_refuses_parameters() {
    let _eq = GraphicEq::new(NonZeroU32::new(44_100).expect("rate")).expect("44.1 kHz graphic EQ");
    for hz in [8_000, 16_000, 32_000] {
        let rate = NonZeroU32::new(hz).expect("rate");
        match GraphicEq::new(rate) {
            Ok(mut eq) => {
                eq.configure(with_gains([db(6.0); 10])).expect("configure");
                let input = tone(440.0, rate, 128, AMP);
                let (left, right, peaks) = run(&mut eq, &input, &input);
                assert!(left.iter().chain(&right).all(|sample| sample.is_finite()));
                assert!(
                    peaks
                        .expect("enabled peaks")
                        .iter()
                        .all(|peak| peak.is_finite())
                );
            }
            Err(FilterError::Parameters) => {}
            Err(error) => panic!("unexpected low-rate error {error:?} at {hz}"),
        }
    }
}

#[kithara::test]
fn reset_retune_and_partition_keep_the_same_stream() {
    let mut gains = [GainDb::DEFAULT; 10];
    gains[0] = db(3.0);
    gains[5] = db(-4.0);
    gains[9] = db(2.0);
    let config = GraphicEqConfig::builder()
        .enabled(true)
        .preamp(db(-3.0))
        .gains(gains)
        .build();
    let input = tone(1_000.0, RATE, 513, AMP);
    let mut whole = prepared(config);
    let (whole_left, whole_right, _) = run(&mut whole, &input, &input);
    let mut split = prepared(config);
    let mut split_left = Vec::new();
    let mut split_right = Vec::new();
    let mut offset = 0;
    for frames in [1, 7, 64, 256, 185] {
        let end = offset + frames;
        let (left, right, _) = run(&mut split, &input[offset..end], &input[offset..end]);
        split_left.extend(left);
        split_right.extend(right);
        offset = end;
    }
    assert_eq!(bits(&split_left), bits(&whole_left));
    assert_eq!(bits(&split_right), bits(&whole_right));
    whole.reset();
    let (reset_left, reset_right, _) = run(&mut whole, &input, &input);
    let (fresh_left, fresh_right, _) = run(&mut prepared(config), &input, &input);
    assert_eq!(bits(&reset_left), bits(&fresh_left));
    assert_eq!(bits(&reset_right), bits(&fresh_right));
    let next = NonZeroU32::new(44_100).expect("rate");
    whole.retune(next).expect("retune");
    let mut retuned = GraphicEq::new(next).expect("44.1 kHz graphic EQ");
    retuned.configure(config).expect("configure");
    let retune_input = tone(1_000.0, next, 441, AMP);
    let (retune_left, retune_right, peaks) = run(&mut whole, &retune_input, &retune_input);
    let (expect_left, expect_right, _) = run(&mut retuned, &retune_input, &retune_input);
    assert_eq!(bits(&retune_left), bits(&expect_left));
    assert_eq!(bits(&retune_right), bits(&expect_right));
    assert!(
        peaks
            .expect("retuned peaks")
            .iter()
            .all(|peak| peak.is_finite())
    );
}
