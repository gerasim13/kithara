use firewheel::{
    mask::SilenceMask,
    node::{AudioNodeProcessor, ProcBuffers, ProcExtra, ProcInfo, ProcessStatus},
};
use kithara_effects::{
    GainDb,
    eq::{GraphicEqConfig, GraphicEqPreset},
};
use kithara_test_utils::kithara;

use super::*;
use crate::{
    rt::spans::test_helpers::{empty_proc_extra, proc_info_at, settings_store},
    settings::HostSettingsChange,
};

const CANARY: f32 = 0.75;
const DC: f32 = 0.25;
const PREAMP_DB: f32 = 6.0;
const SETTLE_BLOCKS: usize = 8;
const TAIL: usize = 3;

fn processor() -> GraphicEqProcessor {
    GraphicEqProcessor::new(proc_info_at(0).sample_rate).expect("graphic EQ")
}

fn extra(changes: &[(usize, HostSettingsChange)]) -> ProcExtra {
    empty_proc_extra(settings_store(changes))
}

fn on(config: GraphicEqConfig) -> HostSettingsChange {
    HostSettingsChange::MasterEq(config)
}

fn off() -> HostSettingsChange {
    HostSettingsChange::MasterEq(GraphicEqConfig::default())
}

fn bits(samples: &[f32]) -> Vec<u32> {
    samples.iter().map(|sample| sample.to_bits()).collect()
}

fn render(
    processor: &mut GraphicEqProcessor,
    extra: &mut ProcExtra,
    info: &ProcInfo,
    left: &[f32],
    right: &[f32],
    out_left: &mut [f32],
    out_right: &mut [f32],
) -> ProcessStatus {
    processor.process(
        info,
        ProcBuffers {
            inputs: &[left, right],
            outputs: &mut [out_left, out_right],
        },
        extra,
    )
}

fn dc(frames: usize) -> (Vec<f32>, Vec<f32>) {
    (vec![DC; frames], vec![-DC; frames])
}

fn canary(frames: usize) -> (Vec<f32>, Vec<f32>) {
    (vec![CANARY; frames + TAIL], vec![-CANARY; frames + TAIL])
}

#[kithara::test]
fn default_master_eq_bypasses_and_leaves_canary_outputs() {
    let info = proc_info_at(0);
    let frames = info.frames;
    let mut extra = extra(&[]);
    let mut processor = processor();
    let (left, right) = dc(frames);
    let (mut out_left, mut out_right) = canary(frames);
    assert_eq!(
        render(
            &mut processor,
            &mut extra,
            &info,
            &left,
            &right,
            &mut out_left,
            &mut out_right
        ),
        ProcessStatus::Bypass
    );
    assert_eq!(bits(&out_left), bits(&vec![CANARY; frames + TAIL]));
    assert_eq!(bits(&out_right), bits(&vec![-CANARY; frames + TAIL]));
}

#[kithara::test]
fn mixed_spans_copy_off_ranges_and_process_enabled_ranges() {
    let info = proc_info_at(0);
    let frames = info.frames;
    let split = frames / 2;
    let changes = [(0, on(GraphicEqPreset::Rock.config())), (split, off())];
    let mut extra = extra(&changes);
    let mut processor = processor();
    let left: Vec<_> = [0.25, -0.75, 0.5, -0.5]
        .into_iter()
        .cycle()
        .take(frames)
        .collect();
    let right: Vec<_> = left.iter().map(|sample| -*sample).collect();
    let mut out_left = vec![CANARY; frames];
    let mut out_right = vec![CANARY; frames];
    assert_eq!(
        render(
            &mut processor,
            &mut extra,
            &info,
            &left,
            &right,
            &mut out_left,
            &mut out_right
        ),
        ProcessStatus::OutputsModified
    );
    assert_eq!(bits(&out_left[split..]), bits(&left[split..]));
    assert_eq!(bits(&out_right[split..]), bits(&right[split..]));
    assert_ne!(bits(&out_left[..split]), bits(&left[..split]));
}

#[kithara::test]
fn flat_enabled_preamp_scales_settled_dc() {
    let info = proc_info_at(0);
    let frames = info.frames;
    let config = GraphicEqConfig::builder()
        .enabled(true)
        .preamp(GainDb::from(PREAMP_DB))
        .build();
    let mut extra = extra(&[(0, on(config))]);
    let mut processor = processor();
    let (left, right) = dc(frames);
    let mut out_left = vec![0.0; frames];
    let mut out_right = vec![0.0; frames];
    let scale = 10.0_f32.powf(PREAMP_DB / 20.0);
    for _ in 0..SETTLE_BLOCKS {
        assert_eq!(
            render(
                &mut processor,
                &mut extra,
                &info,
                &left,
                &right,
                &mut out_left,
                &mut out_right
            ),
            ProcessStatus::OutputsModified
        );
    }
    for sample in &out_left[frames - 32..] {
        assert!((sample - DC * scale).abs() < 1e-3, "{sample}");
    }
    for sample in &out_right[frames - 32..] {
        assert!((sample + DC * scale).abs() < 1e-3, "{sample}");
    }
}

#[kithara::test]
fn turning_eq_off_after_on_leaves_no_filter_tail() {
    let info = proc_info_at(0);
    let frames = info.frames;
    let mut on_extra = extra(&[(0, on(GraphicEqPreset::Rock.config()))]);
    let mut off_extra = extra(&[(0, off())]);
    let mut processor = processor();
    let (left, right) = dc(frames);
    let mut out_left = vec![0.0; frames];
    let mut out_right = vec![0.0; frames];
    assert_eq!(
        render(
            &mut processor,
            &mut on_extra,
            &info,
            &left,
            &right,
            &mut out_left,
            &mut out_right
        ),
        ProcessStatus::OutputsModified
    );
    let (mut canary_left, mut canary_right) = canary(frames);
    assert_eq!(
        render(
            &mut processor,
            &mut off_extra,
            &info,
            &left,
            &right,
            &mut canary_left,
            &mut canary_right
        ),
        ProcessStatus::Bypass
    );
    assert_eq!(bits(&canary_left), bits(&vec![CANARY; frames + TAIL]));
}

#[kithara::test]
fn reenabled_eq_matches_a_fresh_processor_after_bypass() {
    let info = proc_info_at(0);
    let frames = info.frames;
    let config = GraphicEqPreset::Speech.config();
    let (left, right) = dc(frames);
    let mut warm = processor();
    let mut warm_left = vec![0.0; frames];
    let mut warm_right = vec![0.0; frames];
    let mut on_extra = extra(&[(0, on(config))]);
    let mut off_extra = extra(&[(0, off())]);
    assert_eq!(
        render(
            &mut warm,
            &mut on_extra,
            &info,
            &left,
            &right,
            &mut warm_left,
            &mut warm_right
        ),
        ProcessStatus::OutputsModified
    );
    assert_eq!(
        render(
            &mut warm,
            &mut off_extra,
            &info,
            &left,
            &right,
            &mut warm_left,
            &mut warm_right
        ),
        ProcessStatus::Bypass
    );
    let mut impulse_left = vec![0.0; frames];
    impulse_left[0] = 1.0;
    let impulse_right = vec![0.0; frames];
    let mut resumed_left = vec![0.0; frames];
    let mut resumed_right = vec![0.0; frames];
    let mut on_again = extra(&[(0, on(config))]);
    assert_eq!(
        render(
            &mut warm,
            &mut on_again,
            &info,
            &impulse_left,
            &impulse_right,
            &mut resumed_left,
            &mut resumed_right
        ),
        ProcessStatus::OutputsModified
    );
    let mut fresh = processor();
    let mut fresh_extra = extra(&[(0, on(config))]);
    let mut fresh_left = vec![0.0; frames];
    let mut fresh_right = vec![0.0; frames];
    assert_eq!(
        render(
            &mut fresh,
            &mut fresh_extra,
            &info,
            &impulse_left,
            &impulse_right,
            &mut fresh_left,
            &mut fresh_right
        ),
        ProcessStatus::OutputsModified
    );
    assert_eq!(bits(&resumed_left), bits(&fresh_left));
    assert_eq!(bits(&resumed_right), bits(&fresh_right));
}

#[kithara::test]
fn silent_blocks_bypass_when_off_and_still_process_when_on() {
    let mut info = proc_info_at(0);
    info.in_silence_mask = SilenceMask::STEREO_SILENT;
    let frames = info.frames;
    let left = vec![0.0; frames];
    let right = vec![0.0; frames];
    let mut processor = processor();
    let mut off_extra = extra(&[]);
    let (mut canary_left, mut canary_right) = canary(frames);
    assert_eq!(
        render(
            &mut processor,
            &mut off_extra,
            &info,
            &left,
            &right,
            &mut canary_left,
            &mut canary_right
        ),
        ProcessStatus::Bypass
    );
    assert_eq!(bits(&canary_left), bits(&vec![CANARY; frames + TAIL]));
    let mut on_extra = extra(&[(0, on(GraphicEqPreset::Flat.config()))]);
    let mut out_left = vec![CANARY; frames];
    let mut out_right = vec![CANARY; frames];
    assert_eq!(
        render(
            &mut processor,
            &mut on_extra,
            &info,
            &left,
            &right,
            &mut out_left,
            &mut out_right
        ),
        ProcessStatus::OutputsModified
    );
    assert!(
        out_left
            .iter()
            .chain(&out_right)
            .all(|sample| sample.abs().to_bits() == 0.0_f32.to_bits())
    );
}

#[kithara::test]
#[case::active(false)]
#[case::through_bypass(true)]
fn valid_configuration_recovers_after_a_rejected_shelf(#[case] through_bypass: bool) {
    let mut info = proc_info_at(0);
    info.sample_rate = NonZeroU32::new(768_000).expect("rate");
    info.sample_rate_recip = f64::from(info.sample_rate.get()).recip();
    let mut processor = GraphicEqProcessor::new(info.sample_rate).expect("flat EQ at 768 kHz");
    let mut gains = [GainDb::DEFAULT; 10];
    gains[0] = GainDb::MAX;
    let rejected = GraphicEqConfig::builder()
        .enabled(true)
        .gains(gains)
        .build();
    let mut rejected_extra = extra(&[(0, on(rejected))]);
    let (left, right) = dc(info.frames);
    let (mut out_left, mut out_right) = (vec![CANARY; info.frames], vec![CANARY; info.frames]);
    assert_eq!(
        render(
            &mut processor,
            &mut rejected_extra,
            &info,
            &left,
            &right,
            &mut out_left,
            &mut out_right,
        ),
        ProcessStatus::OutputsModified
    );
    assert!(processor.muted);
    assert!(
        out_left
            .iter()
            .chain(&out_right)
            .all(|sample| *sample == 0.0)
    );
    if through_bypass {
        let mut bypass_extra = extra(&[(0, off())]);
        assert_eq!(
            render(
                &mut processor,
                &mut bypass_extra,
                &info,
                &left,
                &right,
                &mut out_left,
                &mut out_right,
            ),
            ProcessStatus::Bypass
        );
        assert!(!processor.muted);
    }
    let flat = GraphicEqPreset::Flat.config();
    let mut valid_extra = extra(&[(0, on(flat))]);
    assert_eq!(
        render(
            &mut processor,
            &mut valid_extra,
            &info,
            &left,
            &right,
            &mut out_left,
            &mut out_right,
        ),
        ProcessStatus::OutputsModified
    );
    assert!(!processor.muted);
    let mut reference = GraphicEqProcessor::new(info.sample_rate).expect("fresh flat EQ");
    let mut reference_extra = extra(&[(0, on(flat))]);
    let (mut expected_left, mut expected_right) = (vec![0.0; info.frames], vec![0.0; info.frames]);
    assert_eq!(
        render(
            &mut reference,
            &mut reference_extra,
            &info,
            &left,
            &right,
            &mut expected_left,
            &mut expected_right,
        ),
        ProcessStatus::OutputsModified
    );
    assert!(
        out_left
            .iter()
            .all(|sample| sample.is_finite() && *sample > 0.0)
    );
    assert_eq!(bits(&out_left), bits(&expected_left));
    assert_eq!(bits(&out_right), bits(&expected_right));
}

#[kithara::test]
fn failed_stream_retune_stays_muted_until_both_banks_are_valid() {
    let mut info = proc_info_at(0);
    let mut processor = processor();
    let mut gains = [GainDb::DEFAULT; 10];
    gains[0] = GainDb::MAX;
    let boosted = GraphicEqConfig::builder()
        .enabled(true)
        .gains(gains)
        .build();
    let mut boosted_extra = extra(&[(0, on(boosted))]);
    let (left, right) = dc(info.frames);
    let (mut out_left, mut out_right) = (vec![0.0; info.frames], vec![0.0; info.frames]);
    assert_eq!(
        render(
            &mut processor,
            &mut boosted_extra,
            &info,
            &left,
            &right,
            &mut out_left,
            &mut out_right,
        ),
        ProcessStatus::OutputsModified
    );
    assert!(!processor.muted);
    info.sample_rate = NonZeroU32::new(768_000).expect("rate");
    info.sample_rate_recip = f64::from(info.sample_rate.get()).recip();
    processor.new_stream(
        &StreamInfo {
            sample_rate: info.sample_rate,
            ..Default::default()
        },
        &mut ProcStreamCtx {
            store: &mut boosted_extra.store,
            logger: &mut boosted_extra.logger,
        },
    );
    assert!(processor.muted);
    assert_eq!(
        processor.eq.configure(boosted),
        Err(FilterError::Parameters)
    );
    out_left.copy_from_slice(&left);
    out_right.copy_from_slice(&right);
    assert_eq!(
        processor.eq.process(&mut out_left, &mut out_right),
        Err(FilterError::Parameters)
    );
    assert_eq!(bits(&out_left), bits(&left));
    assert_eq!(bits(&out_right), bits(&right));
    assert_eq!(
        render(
            &mut processor,
            &mut boosted_extra,
            &info,
            &left,
            &right,
            &mut out_left,
            &mut out_right,
        ),
        ProcessStatus::OutputsModified
    );
    assert!(processor.muted);
    assert!(
        out_left
            .iter()
            .chain(&out_right)
            .all(|sample| *sample == 0.0)
    );
    let flat = GraphicEqPreset::Flat.config();
    let mut flat_extra = extra(&[(0, on(flat))]);
    assert_eq!(
        render(
            &mut processor,
            &mut flat_extra,
            &info,
            &left,
            &right,
            &mut out_left,
            &mut out_right,
        ),
        ProcessStatus::OutputsModified
    );
    assert!(!processor.muted);
    let mut reference = GraphicEq::new(info.sample_rate).expect("flat EQ at the new rate");
    reference.configure(flat).expect("enable flat EQ");
    let (mut expected_left, mut expected_right) = (left.clone(), right.clone());
    assert!(
        reference
            .process(&mut expected_left, &mut expected_right)
            .expect("reference block")
            .is_some()
    );
    assert!(
        out_left
            .iter()
            .all(|sample| sample.is_finite() && *sample > 0.0)
    );
    assert_eq!(bits(&out_left), bits(&expected_left));
    assert_eq!(bits(&out_right), bits(&expected_right));
    out_left.copy_from_slice(&left);
    out_right.copy_from_slice(&right);
    expected_left.copy_from_slice(&left);
    expected_right.copy_from_slice(&right);
    let peaks = processor
        .eq
        .process(&mut out_left, &mut out_right)
        .expect("recovered block")
        .expect("recovered peaks");
    let expected_peaks = reference
        .process(&mut expected_left, &mut expected_right)
        .expect("reference block")
        .expect("reference peaks");
    assert_eq!(peaks.map(f32::to_bits), expected_peaks.map(f32::to_bits));
}
