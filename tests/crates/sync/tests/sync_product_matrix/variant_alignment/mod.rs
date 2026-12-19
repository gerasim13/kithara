mod ladder;
mod measurement;

use std::{collections::BTreeMap, num::NonZeroU32, panic::AssertUnwindSafe};

use futures::FutureExt;
use kithara::{
    abr::{AbrEvent, AbrReason},
    audio::DecoderBackend as EventDecoderBackend,
    decode::DecoderBackend,
    effects::reverb::ReverbConfig,
    hls::AbrMode,
    platform::sync::{Arc, mpsc},
    play::{DeckFxChange, RouteKnob},
    signal::{AudioSpec, ChannelLayout},
};
use kithara_command::When;
use kithara_integration_tests::{
    auto, kithara,
    offline::{capture::capture_slot, host::TapProbe},
    source_geometry::Interval,
    usdt_trace,
};
use kithara_test_fixtures::variant_input::two_deck_alignment_inputs;
use measurement::{ALIGNMENT_FRAMES, offset};

use super::{ProductHarness, SEQUENTIAL_SYNC, SyncCase};

const RATE: usize = 48_000;
const BLOCK: usize = 128;
const CASE: SyncCase = SyncCase {
    id: "two-deck-variant-alignment",
    paused: true,
    ..SEQUENTIAL_SYNC
}
.gridded();

#[derive(Clone, Copy, Debug)]
enum Scenario {
    Start,
    Seek,
    Switch,
    Auto,
    Tempo,
}

#[derive(Default)]
struct Take {
    pcm: [Vec<f32>; 2],
    failures: Vec<String>,
}

impl Take {
    fn measure(&mut self, label: &str, start: usize, end: usize) {
        let measured = offset(
            &self.pcm[0][start * 2..end * 2],
            &self.pcm[1][start * 2..end * 2],
        );
        match measured {
            Ok(offset) => {
                tracing_offset(label, &offset);
                if offset.frames.unsigned_abs() > ALIGNMENT_FRAMES {
                    self.failures.push(format!(
                        "{label}: offset={} frames, correlation={:.6}; suspected owner=kithara-decode",
                        offset.frames, offset.correlation,
                    ));
                }
            }
            Err(error) => self
                .failures
                .push(format!("{label}: {error}; suspected owner=kithara-decode")),
        }
    }

    async fn capture(&mut self, rig: &mut ProductHarness, probes: &mut [TapProbe], frames: usize) {
        assert_eq!(
            probes.len(),
            3,
            "shared-send probe followed by the two deck probes"
        );
        let spec = AudioSpec::new(
            ChannelLayout::STEREO,
            NonZeroU32::new(CASE.sample_rate).expect("48 kHz is a nonzero output rate"),
        );
        let mut left = frames;
        while left > 0 {
            let count = left.min(BLOCK);
            let _ = rig.render(CASE, count).await;
            let _ = probes[0].drain();
            for (deck, pcm) in self.pcm.iter_mut().enumerate() {
                let batch = probes[deck + 1].drain();
                assert_eq!(
                    batch.len(),
                    count * 2,
                    "deck {deck}: capture keeps every Host frame"
                );
                pcm.extend(batch);
            }
            for probe in probes.iter() {
                assert_eq!(probe.drops(), 0, "capture has no dropped frames");
            }
            let mut positions = Vec::new();
            for deck in &rig.decks {
                let snapshot = deck.read_snapshot().await;
                assert_eq!(snapshot.len(), 1, "one selected track per deck");
                let (track, _) = &snapshot[0];
                positions.push(
                    spec.frame_at(track.track.position)
                        .expect("reported content position maps to a frame"),
                );
            }
            if positions[0] != positions[1] && self.failures.len() < 32 {
                self.failures.push(format!(
                    "block ending at capture frame {}: reported content frames={positions:?}; suspected owner=kithara-link/kithara-play",
                    self.pcm[0].len() / 2,
                ));
            }
            left -= count;
        }
    }

    fn consumed_variants(
        rig: &ProductHarness,
        geometry: &BTreeMap<i64, Interval>,
    ) -> Vec<(usize, usize)> {
        let mut recorder = rig.decoded[1].lock();
        let decoded = recorder.view();
        let mut variants = Vec::new();
        for (frame, interval) in geometry {
            let (chunk, _) = decoded
                .chunk(interval.identity, interval.source.start())
                .expect("consumed source identity resolves to decoded PCM");
            let variant = chunk.variant_index.expect("decoded HLS variant");
            if variants
                .last()
                .is_none_or(|(_, previous)| *previous != variant)
            {
                variants.push((
                    usize::try_from(*frame).expect("capture-relative frame is nonnegative"),
                    variant,
                ));
            }
        }
        variants
    }

    async fn window(
        &mut self,
        rig: &mut ProductHarness,
        probes: &mut [TapProbe],
        label: &str,
        frames: usize,
    ) {
        let start = self.pcm[0].len() / 2;
        self.capture(rig, probes, frames).await;
        self.measure(label, start, self.pcm[0].len() / 2);
    }
}

fn tracing_offset(label: &str, offset: &measurement::Offset) {
    tracing::info!(
        window = label,
        offset_frames = offset.frames,
        correlation = offset.correlation,
        "two-deck variant alignment"
    );
}

async fn open_capture(rig: &ProductHarness) {
    let controls: Vec<_> = rig
        .decks
        .iter()
        .map(|deck| deck.control().clone())
        .collect();
    rig.host
        .run(move || {
            for control in controls {
                control
                    .fx(
                        When::Next,
                        vec![DeckFxChange::Route {
                            unit: 0,
                            value: RouteKnob::MAX,
                        }],
                    )
                    .expect("open the installed capture effect");
            }
        })
        .await;
}

async fn seek_together(rig: &ProductHarness) {
    let controls: Vec<_> = rig
        .decks
        .iter()
        .map(|deck| deck.control().clone())
        .collect();
    rig.host
        .run(move || {
            for control in controls {
                control
                    .seek(4.0)
                    .expect("seek both decks to the same content time");
            }
        })
        .await;
}

async fn run_row(
    real: bool,
    pair: [usize; 2],
    backend: DecoderBackend,
    scenario: Scenario,
) -> Vec<String> {
    let sources = ladder::sources(real, matches!(scenario, Scenario::Auto)).await;
    let (sender, receiver) = mpsc::channel();
    let fx = vec![capture_slot(
        Arc::new(ReverbConfig::default()),
        RATE * 4,
        sender,
    )];
    let mut rig = ProductHarness::new_with_variant_capture(CASE, &sources, backend, pair, fx).await;
    let expected = match backend {
        #[cfg(not(target_os = "android"))]
        DecoderBackend::Symphonia => EventDecoderBackend::Symphonia,
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        DecoderBackend::Apple => EventDecoderBackend::Apple,
        #[cfg(target_os = "android")]
        DecoderBackend::Android => EventDecoderBackend::Android,
        backend => panic!("unlisted decoder backend {backend:?}"),
    };
    rig.assert_decoder_backend(expected);
    let mut probes: Vec<_> = receiver.try_iter().collect();
    open_capture(&rig).await;
    rig.request_sync(CASE).await;
    for probe in &mut probes {
        let _ = probe.drain();
    }
    rig.play_all().await;
    let mut take = Take::default();
    take.window(&mut rig, &mut probes, "start together", RATE * 2)
        .await;
    assert_consumed(&rig, pair[0], pair[1]).await;
    match scenario {
        Scenario::Start => {}
        Scenario::Seek => {
            seek_together(&rig).await;
            take.window(&mut rig, &mut probes, "across seek", RATE)
                .await;
            for deck in &rig.decks {
                let snapshot = deck.read_snapshot().await;
                let position = snapshot[0].0.track.position.as_secs_f64();
                assert!(
                    (4.0..6.0).contains(&position),
                    "seek must reach the requested content: {position}"
                );
            }
            take.window(&mut rig, &mut probes, "after seek", RATE * 2)
                .await;
        }
        Scenario::Switch => {
            let handle = rig.decks[1]
                .current_abr_handle()
                .expect("deck B HLS quality handle");
            for target in 0..two_deck_alignment_inputs(real).len() {
                if target == pair[1] {
                    continue;
                }
                for target in [target, pair[1]] {
                    let label = format!("B quality to {target}");
                    let start = take.pcm[0].len() / 2;
                    let mut events = rig.decks[1].subscribe::<AbrEvent>();
                    handle
                        .set_mode(AbrMode::manual(target))
                        .expect("manual variant exists");
                    for _ in 0..8 * RATE / BLOCK {
                        take.capture(&mut rig, &mut probes, BLOCK).await;
                        let snapshot = rig.decks[1].read_snapshot().await;
                        if snapshot[0]
                            .1
                            .source
                            .is_some_and(|source| source.variant_index == Some(target))
                        {
                            break;
                        }
                    }
                    take.window(&mut rig, &mut probes, &format!("after {label}"), RATE)
                        .await;
                    assert_eq!(handle.current_variant_index(), Some(target), "{label}");
                    let applied = std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
                        event.event, AbrEvent::VariantApplied { to, reason: AbrReason::ManualOverride, .. } if to.get() == target
                    ));
                    assert!(applied, "{label}: must apply an actual quality transition");
                    assert_consumed(&rig, pair[0], target).await;
                    take.measure(
                        &format!("before/across/after {label}"),
                        start.saturating_sub(RATE),
                        take.pcm[0].len() / 2,
                    );
                }
            }
        }
        Scenario::Auto => {
            let handle = rig.decks[1]
                .current_abr_handle()
                .expect("deck B HLS quality handle");
            let mut events = rig.decks[1].subscribe::<AbrEvent>();
            let auto_start = take.pcm[0].len() / 2;
            handle
                .set_mode(auto(pair[1]))
                .expect("automatic quality on B");
            let mut changes = 0;
            for _ in 0..12 {
                let start = take.pcm[0].len() / 2;
                take.window(&mut rig, &mut probes, "automatic quality window", RATE)
                    .await;
                for event in std::iter::from_fn(|| events.try_recv().ok()) {
                    if let AbrEvent::VariantApplied { from, to, reason } = event.event {
                        if from != to {
                            assert_ne!(
                                reason,
                                AbrReason::ManualOverride,
                                "auto must select the variant"
                            );
                            changes += 1;
                            take.measure(
                                &format!("auto {from:?}->{to:?} #{changes}"),
                                start.saturating_sub(RATE),
                                take.pcm[0].len() / 2,
                            );
                        }
                    }
                }
            }
            assert!(
                changes >= 2,
                "throttled Auto must apply several transitions; observed {changes}"
            );
            let (events, overflowed) = usdt_trace::recorded();
            assert!(!overflowed, "Auto requires complete native observations");
            let geometry = rig
                .source_geometry_from_events(CASE, take.pcm[0].len() / 2, &events)
                .expect("native consumption coordinates while Auto is active");
            let automatic_variants = Take::consumed_variants(&rig, &geometry[1]);
            let consumed_changes = automatic_variants
                .iter()
                .skip(1)
                .filter(|(at, _)| *at >= auto_start)
                .count();
            assert!(
                consumed_changes >= 2,
                "at least two transitions must reach sounding PCM inside Auto from frame {auto_start}: {automatic_variants:?}"
            );
            let selected = handle
                .current_variant_index()
                .expect("automatic selected variant");
            handle
                .set_mode(AbrMode::manual(selected))
                .expect("retain the final automatic quality");
            take.window(
                &mut rig,
                &mut probes,
                "after final automatic change",
                RATE * 4,
            )
            .await;
            assert_consumed(&rig, pair[0], selected).await;
        }
        Scenario::Tempo => {
            rig.set_tempo(CASE, 120.0 * 1.08, true).await;
            take.window(&mut rig, &mut probes, "across +8 percent tempo", RATE)
                .await;
            take.window(&mut rig, &mut probes, "at +8 percent tempo", RATE * 3)
                .await;
            for deck in &rig.decks {
                let snapshot = deck.read_snapshot().await;
                let speed = snapshot[0].0.track.speed;
                assert!(
                    (speed - 1.08).abs() < 0.0001,
                    "+8 percent must reach both tracks: {speed}"
                );
            }
        }
    }
    let geometry = rig
        .captured_source_geometry(CASE, take.pcm[0].len() / 2)
        .expect("complete native consumption coordinates for the take");
    for (index, (at, variant)) in Take::consumed_variants(&rig, &geometry[1])
        .into_iter()
        .enumerate()
        .skip(1)
    {
        let end = take.pcm[0].len() / 2;
        if at < RATE || at + RATE > end {
            take.failures.push(format!(
                "consumed change #{index} to {variant} at {at}: incomplete event window"
            ));
            continue;
        }
        take.measure(
            &format!("before consumed change #{index} to {variant}"),
            at - RATE,
            at,
        );
        take.measure(
            &format!("across consumed change #{index} to {variant}"),
            at - RATE,
            at + RATE,
        );
        take.measure(
            &format!("after consumed change #{index} to {variant}"),
            at,
            at + RATE,
        );
    }
    take.measure("whole capture", 0, take.pcm[0].len() / 2);
    take.failures.extend(rig.failures.clone());
    rig.close().await;
    take.failures
}

async fn assert_consumed(rig: &ProductHarness, a: usize, b: usize) {
    for (deck, expected) in rig.decks.iter().zip([a, b]) {
        let snapshot = deck.read_snapshot().await;
        let source = snapshot[0].1.source.expect("consumed source");
        assert_eq!(
            source.variant_index,
            Some(expected),
            "quality command reaches sounding PCM"
        );
    }
}

#[kithara::test(
    native,
    tokio,
    multi_thread,
    serial,
    timeout(Heavy),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
#[case::packaged_0_1_symphonia(platform = not(android), false, [0, 1], DecoderBackend::Symphonia)]
#[case::packaged_0_1_apple(platform = apple, false, [0, 1], DecoderBackend::Apple)]
#[case::packaged_0_1_android(platform = android, false, [0, 1], DecoderBackend::Android)]
#[case::packaged_0_2_symphonia(platform = not(android), false, [0, 2], DecoderBackend::Symphonia)]
#[case::packaged_0_2_apple(platform = apple, false, [0, 2], DecoderBackend::Apple)]
#[case::packaged_0_2_android(platform = android, false, [0, 2], DecoderBackend::Android)]
#[case::packaged_1_2_symphonia(platform = not(android), false, [1, 2], DecoderBackend::Symphonia)]
#[case::packaged_1_2_apple(platform = apple, false, [1, 2], DecoderBackend::Apple)]
#[case::packaged_1_2_android(platform = android, false, [1, 2], DecoderBackend::Android)]
#[case::real_0_1_symphonia(platform = not(android), true, [0, 1], DecoderBackend::Symphonia)]
#[case::real_0_1_apple(platform = apple, true, [0, 1], DecoderBackend::Apple)]
#[case::real_0_1_android(platform = android, true, [0, 1], DecoderBackend::Android)]
#[case::real_0_2_symphonia(platform = not(android), true, [0, 2], DecoderBackend::Symphonia)]
#[case::real_0_2_apple(platform = apple, true, [0, 2], DecoderBackend::Apple)]
#[case::real_0_2_android(platform = android, true, [0, 2], DecoderBackend::Android)]
#[case::real_0_3_symphonia(platform = not(android), true, [0, 3], DecoderBackend::Symphonia)]
#[case::real_0_3_apple(platform = apple, true, [0, 3], DecoderBackend::Apple)]
#[case::real_0_3_android(platform = android, true, [0, 3], DecoderBackend::Android)]
#[case::real_1_2_symphonia(platform = not(android), true, [1, 2], DecoderBackend::Symphonia)]
#[case::real_1_2_apple(platform = apple, true, [1, 2], DecoderBackend::Apple)]
#[case::real_1_2_android(platform = android, true, [1, 2], DecoderBackend::Android)]
#[case::real_1_3_symphonia(platform = not(android), true, [1, 3], DecoderBackend::Symphonia)]
#[case::real_1_3_apple(platform = apple, true, [1, 3], DecoderBackend::Apple)]
#[case::real_1_3_android(platform = android, true, [1, 3], DecoderBackend::Android)]
#[case::real_2_3_symphonia(platform = not(android), true, [2, 3], DecoderBackend::Symphonia)]
#[case::real_2_3_apple(platform = apple, true, [2, 3], DecoderBackend::Apple)]
#[case::real_2_3_android(platform = android, true, [2, 3], DecoderBackend::Android)]
async fn two_decks_hold_one_content_timeline(
    #[case] real: bool,
    #[case] pair: [usize; 2],
    #[case] backend: DecoderBackend,
) {
    let mut failures = Vec::new();
    for scenario in [
        Scenario::Start,
        Scenario::Seek,
        Scenario::Switch,
        Scenario::Auto,
        Scenario::Tempo,
    ] {
        let result = AssertUnwindSafe(run_row(real, pair, backend, scenario))
            .catch_unwind()
            .await;
        let row = format!("real={real}, pair={pair:?}, backend={backend:?}, scenario={scenario:?}");
        match result {
            Ok(errors) => {
                failures.extend(errors.into_iter().map(|error| format!("{row}: {error}")))
            }
            Err(panic) => {
                let error = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| {
                        panic
                            .downcast_ref::<&str>()
                            .map(|error| (*error).to_owned())
                    })
                    .unwrap_or_else(|| "non-string panic".to_owned());
                failures.push(format!("{row}: {error}; inspect fixture/capture evidence before assigning a production owner"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "two-deck alignment rows failed:\n{}",
        failures.join("\n")
    );
}
