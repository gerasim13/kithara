use std::num::{NonZeroU32, NonZeroUsize};

use kithara::{
    effects::{LimiterConfig, PeakLimiter},
    output::LiveOutput,
    platform::{time::Duration, tokio},
    play::{CrossfaderGain, DeckMixSettings},
    queue::QueueControl,
    signal::AudioSpec,
};

use crate::{
    bufpool_ext::{TestPools, pools},
    mock::PcmDeck,
    offline::{OfflinePlayer, OfflinePlayerOptions, host::FxSlot, load_source},
    pcm_oracle::Audio,
};

const BLOCK: usize = 512;
const PREROLL: usize = BLOCK * 96;

pub use super::capture::{capture_effect, capture_slot};

/// Replay static deck controls from actual pre-effect stereo PCM through a
/// deck built with `fx`, then run the session limiter.
pub async fn pre_effect_reference(
    inputs: &[Audio],
    mix: DeckMixSettings,
    fx: &[FxSlot],
    configure: impl Fn(&QueueControl<TestPools>) + Copy + Send + 'static,
) -> Audio {
    let first = inputs
        .first()
        .expect("effect reference needs actual inputs");
    let rate = NonZeroU32::new(first.sample_rate).expect("reference rate");
    let frames = first.samples.len() / 2;
    assert!(frames > 0 && frames.is_multiple_of(BLOCK));
    let mut sum = vec![0.0; frames * 2];
    for input in inputs {
        assert_eq!(input.channels, 2);
        assert_eq!(input.sample_rate, rate.get());
        assert_eq!(input.samples.len(), frames * 2);
        let output = render_reference(input, mix, fx, configure).await;
        for (sum, sample) in sum.iter_mut().zip(output) {
            *sum += sample;
        }
    }
    let mut limiter = PeakLimiter::new(
        rate,
        rate,
        NonZeroUsize::new(2).expect("stereo"),
        LimiterConfig::default(),
        &pools(),
    )
    .expect("actual session limiter");
    let mut output = Vec::with_capacity(sum.len());
    for input in sum.chunks(BLOCK * 2) {
        let mut left: Vec<_> = input
            .as_chunks::<2>()
            .0
            .iter()
            .map(|frame| frame[0])
            .collect();
        let mut right: Vec<_> = input
            .as_chunks::<2>()
            .0
            .iter()
            .map(|frame| frame[1])
            .collect();
        limiter.process_planar(&mut [&mut left, &mut right], []);
        output.extend(
            left.into_iter()
                .zip(right)
                .flat_map(|(left, right)| [left, right]),
        );
    }
    Audio {
        samples: output,
        sample_rate: rate.get(),
        channels: 2,
    }
}

async fn render_reference(
    input: &Audio,
    mix: DeckMixSettings,
    fx: &[FxSlot],
    configure: impl Fn(&QueueControl<TestPools>) + Copy + Send + 'static,
) -> Vec<f32> {
    let output = render_at_mix(input, mix, fx, configure).await;
    let half = CrossfaderGain::checked(f32::from(mix.crossfader()) * 0.5)
        .expect("half of the declared crossfader gain");
    let quiet_mix = DeckMixSettings::builder()
        .volume(mix.volume())
        .muted(mix.muted())
        .trim(mix.trim())
        .filter(mix.filter())
        .crossfader(half)
        .build();
    let quiet = render_at_mix(input, quiet_mix, fx, configure).await;
    assert!(
        unity_output(&output, &quiet),
        "solo recovery requires unity limiter output at the original gain"
    );
    output
}

fn unity_output(output: &[f32], half_gain_output: &[f32]) -> bool {
    output.len() == half_gain_output.len()
        && output.iter().zip(half_gain_output).all(|(full, half)| {
            full.is_finite()
                && half.is_finite()
                && (*full == *half * 2.0 || (*half == 0.0 && full.abs() < 2.0 * f32::MIN_POSITIVE))
        })
}

#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(20), ctx = String)]
async fn render_at_mix(
    input: &Audio,
    mix: DeckMixSettings,
    fx: &[FxSlot],
    configure: impl Fn(&QueueControl<TestPools>) + Copy + Send + 'static,
) -> Vec<f32> {
    let rate = NonZeroU32::new(input.sample_rate).expect("reference rate");
    let frames = input.samples.len() / 2;
    let latency = LimiterConfig::default().latency_frames(rate);
    let mut pcm = vec![0.0; PREROLL * 2];
    pcm.extend_from_slice(&input.samples);
    pcm.resize((PREROLL + frames + latency + BLOCK) * 2, 0.0);
    let source = PcmDeck::from_interleaved(AudioSpec::stereo(rate), &pcm);
    let player = OfflinePlayer::with_fx_rack(
        fx.to_vec(),
        OfflinePlayerOptions::builder()
            .crossfade_duration(0.0)
            .block_on_underrun(true)
            .mix(mix)
            .output_block_frames(NonZeroU32::new(BLOCK as u32).expect("reference block"))
            .build(),
        rate.get(),
    )
    .await;
    let player = load_source(player, source.source()).await;
    let mut output = Vec::new();
    for _ in 0..PREROLL / BLOCK {
        hang_tick!("settle reference over silent preroll".to_owned());
        output.extend(player.render(BLOCK).await);
        hang_reset!();
    }
    player.with_queue(move |control| configure(control)).await;
    for _ in 0..frames / BLOCK + latency.div_ceil(BLOCK) {
        hang_tick!("reconstruct actual owner effect chain".to_owned());
        output.extend(player.render(BLOCK).await);
        hang_reset!();
    }
    assert_eq!(player.metrics().underruns(), 0);
    assert_eq!(player.metrics().decode_errors(), 0);
    assert_eq!(player.metrics().event_overflows(), 0);
    let worker = player.worker().clone();
    player.close().await;
    tokio::task::spawn_blocking(move || worker.shutdown_and_join())
        .await
        .expect("reference join task")
        .expect("reference scheduler and TLS teardown");
    output[(PREROLL + latency) * 2..(PREROLL + latency + frames) * 2].to_vec()
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use kithara_test_utils::{bufpool::pools, kithara};

    use super::*;

    #[kithara::test]
    fn solo_recovery_rejects_actual_limiter_reduction() {
        for (amplitude, unlimited) in [(0.25, true), (f32::MIN_POSITIVE, true), (2.0, false)] {
            let render = |gain| {
                let rate = NonZeroU32::new(48_000).unwrap();
                let mut limiter = PeakLimiter::new(
                    rate,
                    rate,
                    NonZeroUsize::new(2).unwrap(),
                    LimiterConfig::default(),
                    &pools(),
                )
                .unwrap();
                let mut left = vec![amplitude * gain; BLOCK];
                let mut right = left.clone();
                limiter.process_planar(&mut [&mut left, &mut right], []);
                left
            };
            let original = render(1.0);
            let quiet = render(0.5);
            assert_eq!(unity_output(&original, &quiet), unlimited);
            if unlimited {
                assert_eq!(original, vec![amplitude; BLOCK]);
            } else {
                assert!(original.iter().any(|sample| *sample < amplitude));
                let ceiling = f32::from(LimiterConfig::default().ceiling());
                assert!(original.iter().all(|sample| sample.abs() <= ceiling));
            }
        }
    }
}
