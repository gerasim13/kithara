#![cfg(not(target_arch = "wasm32"))]

use ::kithara::{
    assets::{AssetStore, StorageBackend},
    audio::{AudioDecoderConfig, ReadOutcome},
    decode::{DecoderBackend, GaplessMode},
    download::{Downloader, DownloaderConfig},
    net::{HttpClient, NetOptions},
    platform::{
        CancelToken,
        time::{self, Duration},
    },
    play::{Resource, ResourceConfig, ResourceSrc},
    stream::{AudioCodec, ContainerFormat},
    worker::Wake,
};
use kithara_integration_tests::{bufpool_ext::pools, hls_fixture::live::LiveRadio};
use kithara_test_utils::kithara;

#[kithara::test(tokio, multi_thread)]
#[case::adts_symphonia(platform = not(android), AudioCodec::AacLc, ContainerFormat::Adts, DecoderBackend::Symphonia)]
#[case::adts_apple(platform = apple, AudioCodec::AacLc, ContainerFormat::Adts, DecoderBackend::Apple)]
#[case::ts_lc_symphonia(platform = not(android), AudioCodec::AacLc, ContainerFormat::MpegTs, DecoderBackend::Symphonia)]
#[case::ts_lc_apple(platform = apple, AudioCodec::AacLc, ContainerFormat::MpegTs, DecoderBackend::Apple)]
#[case::ts_he_symphonia(platform = not(android), AudioCodec::AacHe, ContainerFormat::MpegTs, DecoderBackend::Symphonia)]
#[case::ts_he_apple(platform = apple, AudioCodec::AacHe, ContainerFormat::MpegTs, DecoderBackend::Apple)]
#[case::ts_hev2_symphonia(platform = not(android), AudioCodec::AacHeV2, ContainerFormat::MpegTs, DecoderBackend::Symphonia)]
#[case::ts_hev2_apple(platform = apple, AudioCodec::AacHeV2, ContainerFormat::MpegTs, DecoderBackend::Apple)]
async fn radio_keeps_producing_pcm_after_the_first_live_window(
    #[case] codec: AudioCodec,
    #[case] container: ContainerFormat,
    #[case] backend: DecoderBackend,
) {
    let radio = LiveRadio::with_codec(false, codec, container).await;
    let pools = pools();
    let downloader = Downloader::new(
        DownloaderConfig::for_client(HttpClient::new(
            NetOptions::default(),
            pools.clone(),
            CancelToken::never(),
        ))
        .runtime(::kithara::platform::tokio::runtime::Handle::current())
        .build(),
    );
    let mut config: ResourceConfig<kithara_integration_tests::bufpool_ext::TestPools> =
        ResourceConfig::for_src(ResourceSrc::parse(radio.url().as_str()).expect("URL"))
            .store(
                AssetStore::builder(pools.clone())
                    .backend(StorageBackend::Memory)
                    .build(),
            )
            .downloader(downloader)
            .decoder(
                AudioDecoderConfig::builder()
                    .backend(backend)
                    .gapless_mode(GaplessMode::Disabled)
                    .build(),
            )
            .build();
    config.set_host_sample_rate(std::num::NonZeroU32::new(48_000).expect("host rate"));
    let mut resource = Resource::open(config, Wake::default(), pools)
        .await
        .expect("live radio resource");
    assert_eq!(resource.spec().sample_rate.get(), 48_000);
    assert_eq!(resource.duration(), None);
    let mut peak = 0.0_f32;
    let mut buffer = [0.0_f32; 4096];
    for first in 0..6 {
        radio.advance(first);
        let target = Duration::from_secs(first as u64 + 2);
        while resource.position() < target {
            match resource.read(&mut buffer).expect("radio PCM") {
                ReadOutcome::Frames { .. } => {
                    for sample in buffer {
                        assert!(sample.is_finite());
                        peak = peak.max(sample.abs());
                    }
                }
                ReadOutcome::Pending { .. } => time::sleep(Duration::from_millis(5)).await,
                ReadOutcome::Eof { .. } => panic!("a live window is not the end of radio"),
            }
        }
    }
    assert!(peak > 0.1, "radio decoded authored audio");
    assert!(resource.position() >= Duration::from_secs(7));
    assert_eq!(resource.duration(), None);
}

#[kithara::test(tokio)]
#[case::adts_sw(platform = not(android), kithara_test_fixtures::assets::radio_adts_lc(), ::kithara::stream::AudioCodec::AacLc, ContainerFormat::Adts, DecoderBackend::Symphonia)]
#[case::ts_lc_sw(platform = not(android), kithara_test_fixtures::assets::radio_mpegts_lc(), ::kithara::stream::AudioCodec::AacLc, ContainerFormat::MpegTs, DecoderBackend::Symphonia)]
#[case::ts_he_sw(platform = not(android), kithara_test_fixtures::assets::radio_mpegts_he(), ::kithara::stream::AudioCodec::AacHe, ContainerFormat::MpegTs, DecoderBackend::Symphonia)]
#[case::ts_hev2_sw(platform = not(android), kithara_test_fixtures::assets::radio_mpegts_hev2(), ::kithara::stream::AudioCodec::AacHeV2, ContainerFormat::MpegTs, DecoderBackend::Symphonia)]
#[case::adts_apple(platform = apple, kithara_test_fixtures::assets::radio_adts_lc(), ::kithara::stream::AudioCodec::AacLc, ContainerFormat::Adts, DecoderBackend::Apple)]
#[case::ts_lc_apple(platform = apple, kithara_test_fixtures::assets::radio_mpegts_lc(), ::kithara::stream::AudioCodec::AacLc, ContainerFormat::MpegTs, DecoderBackend::Apple)]
#[case::ts_he_apple(platform = apple, kithara_test_fixtures::assets::radio_mpegts_he(), ::kithara::stream::AudioCodec::AacHe, ContainerFormat::MpegTs, DecoderBackend::Apple)]
#[case::ts_hev2_apple(platform = apple, kithara_test_fixtures::assets::radio_mpegts_hev2(), ::kithara::stream::AudioCodec::AacHeV2, ContainerFormat::MpegTs, DecoderBackend::Apple)]
#[case::http_mp3_sw(platform = not(android), kithara_test_fixtures::assets::radio_mp3_stereo(), ::kithara::stream::AudioCodec::Mp3, ContainerFormat::MpegAudio, DecoderBackend::Symphonia)]
#[case::http_mp3_apple(platform = apple, kithara_test_fixtures::assets::radio_mp3_stereo(), ::kithara::stream::AudioCodec::Mp3, ContainerFormat::MpegAudio, DecoderBackend::Apple)]
async fn radio_profile_matches_prepared_pcm(
    #[case] asset: kithara_test_fixtures::asset::Asset,
    #[case] codec: AudioCodec,
    #[case] container: ContainerFormat,
    #[case] backend: DecoderBackend,
) {
    use std::io::Cursor;

    use ::kithara::{
        decode::{DecoderChunkOutcome, DecoderConfig, DecoderFactory},
        stream::MediaInfo,
    };
    use kithara_test_fixtures::{reference, signal::rms};
    let reference = reference::audio(&asset).expect("build-decoded radio PCM");
    let config: DecoderConfig<
        ::kithara::resampler::NoResamplerBackend,
        kithara_integration_tests::bufpool_ext::TestPools,
    > = DecoderConfig::builder()
        .backend(backend)
        .gapless(false)
        .pools(pools())
        .build();
    let mut decoder = DecoderFactory::create_from_media_info(
        Cursor::new(asset.bytes().to_vec()),
        &MediaInfo::builder()
            .codec(codec)
            .container(container)
            .build(),
        config,
    )
    .expect("radio decoder");
    let mut pcm = Vec::new();
    loop {
        match decoder.next_chunk().expect("radio PCM") {
            DecoderChunkOutcome::Chunk(chunk) => pcm.extend_from_slice(&chunk.samples),
            DecoderChunkOutcome::Pending(_) => time::sleep(Duration::from_millis(1)).await,
            DecoderChunkOutcome::Eof => break,
        }
    }
    let spec = decoder.spec();
    assert_eq!(
        (spec.sample_rate.get(), spec.channels),
        (reference.sample_rate, reference.channels)
    );
    assert!(!pcm.is_empty() && pcm.iter().all(|sample| sample.is_finite()));
    let skip = 8192 * usize::from(spec.channels);
    let window = 8000 * usize::from(spec.channels);
    assert!(pcm.len() >= skip + window && reference.samples.len() >= skip + window);
    // Eighty tone periods after priming and before final padding.
    let candidate = rms(&pcm[skip..skip + window]);
    let expected = rms(&reference.samples[skip..skip + window]);
    assert!(expected > 0.1);
    assert!(
        (candidate - expected).abs() < 0.01,
        "radio RMS {candidate} differs from independent PCM {expected}"
    );
}
