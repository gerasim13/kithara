use kithara::{platform::sync::Arc, stream::AudioCodec};
use kithara_integration_tests::{Content, Delivery, FixtureBehavior, TestServerHelper};
use kithara_test_fixtures::{
    hls_fixtures::load_variant,
    variant_input::{
        TWO_DECK_ALIGNMENT_FRAMES, TWO_DECK_ALIGNMENT_SAMPLE_RATE, two_deck_alignment_inputs,
    },
};

use super::super::{PreparedSources, synthetic_grid, synthetic_sources};

fn serve(server: &TestServerHelper, bytes: Vec<u8>, name: &str, delivery: Delivery) -> String {
    server
        .register_behavior(FixtureBehavior {
            content: Content::StaticBytes {
                bytes: Arc::new(bytes),
                content_type: None,
            },
            delivery,
        })
        .child_url(name)
        .to_string()
}

/// Serve the generated packages unchanged, including their native edit lists.
pub(super) async fn sources(real_encoder: bool, throttled: bool) -> PreparedSources {
    let mut sources = synthetic_sources().await;
    let mut master = "#EXTM3U\n#EXT-X-VERSION:7\n".to_owned();
    for input in &two_deck_alignment_inputs(real_encoder) {
        let package = load_variant(input).expect("registered alignment click-track package");
        let init = serve(
            &sources.server,
            package.init_segment,
            "init.mp4",
            Delivery::Normal,
        );
        let mut media = format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
             #EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MAP:URI=\"{init}\"\n"
        );
        assert_eq!(
            package.media_segments.len(),
            package.segment_durations_secs.len()
        );
        for (index, (bytes, duration)) in package
            .media_segments
            .into_iter()
            .zip(package.segment_durations_secs)
            .enumerate()
        {
            // High qualities alternate between fast and constrained delivery.
            // Auto mode must observe several actual applied transitions.
            let delivery = if throttled && input.bit_rate > 64_000 && index % 4 >= 2 {
                Delivery::Throttle {
                    chunk: 1_024,
                    delay_ms: 50,
                }
            } else {
                Delivery::Normal
            };
            let url = serve(&sources.server, bytes, "segment.m4s", delivery);
            media.push_str(&format!("#EXTINF:{duration:.9},\n{url}\n"));
        }
        media.push_str("#EXT-X-ENDLIST\n");
        let url = serve(
            &sources.server,
            media.into_bytes(),
            "media.m3u8",
            Delivery::Normal,
        );
        let codec = match input.codec {
            AudioCodec::Flac => "fLaC",
            AudioCodec::AacLc => "mp4a.40.2",
            AudioCodec::AacHe => "mp4a.40.5",
            codec => panic!("unexpected alignment codec {codec:?}"),
        };
        master.push_str(&format!(
            "#EXT-X-STREAM-INF:BANDWIDTH={},CODECS=\"{codec}\"\n{url}\n",
            input.bit_rate
        ));
    }
    let url = serve(
        &sources.server,
        master.into_bytes(),
        "master.m3u8",
        Delivery::Normal,
    );
    sources.paths = vec![url.clone(), url];
    let mut grid = synthetic_grid().as_raw().clone();
    grid.model_id = "two-deck-alignment".to_owned();
    let seconds = num_traits::cast::<usize, f64>(TWO_DECK_ALIGNMENT_FRAMES)
        .expect("bounded source frames")
        / f64::from(TWO_DECK_ALIGNMENT_SAMPLE_RATE);
    grid.duration = Some(seconds);
    let beats = num_traits::cast::<f64, i32>((seconds * 2.0).ceil()).expect("bounded beat count");
    grid.beats = (0..beats)
        .map(|ordinal| kithara::beat::GridBeat {
            at: f64::from(ordinal) * 0.5,
            ordinal: i64::from(ordinal),
        })
        .collect();
    sources.with_grid(Arc::new(
        kithara::beat::BeatGridModel::try_from(grid).expect("click-track beat grid"),
    ))
}
