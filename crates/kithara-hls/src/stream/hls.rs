#![forbid(unsafe_code)]

use std::{marker::PhantomData, sync::OnceLock};

use kithara_abr::VariantInfo;
use kithara_assets::{AssetSource, ResourceKey};
use kithara_bufpool::HasPool;
use kithara_download::Peer;
use kithara_events::{DeferredBus, EventBus};
use kithara_platform::{
    CancelScope, CancelToken, sync::Arc, time::Duration, tokio::sync::mpsc, traits::FromWithParams,
};
use kithara_stream::{
    Activity, ActivityWriter, PlayheadState, PlayheadWrite, SourceError, StreamType,
};

use super::{
    coord::{HlsCoord, HlsCoordEnv},
    source::HlsSource,
};
use crate::{
    HlsEvent, HlsFailure,
    config::HlsConfig,
    handle::StreamPeer,
    peer::HlsPeer,
    playlist::{
        KeyStore, MasterPlaylist, MediaPlaylist, ParsedMaster, PlaylistCache, PlaylistState,
        load_variant_playlists, resolve_init_decrypt_ctx, resolve_variant_decrypt_contexts,
    },
    signal::SizeSignal,
    variant::{HlsVariant, PlanCtx},
};

/// Marker type for HLS streaming.
pub struct Hls<S>(PhantomData<fn() -> S>);

/// Playlist-level metadata resolved without downloading keys or segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct HlsMetadata {
    pub duration: Option<Duration>,
    pub has_protected_content: bool,
}

impl<S> Hls<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Fetch and parse the master and variant playlists to resolve duration
    /// and encryption status without prefetching keys or media segments.
    ///
    /// # Errors
    /// Returns a source error when playlist loading or parsing fails.
    pub async fn probe_metadata(config: HlsConfig<S>) -> Result<HlsMetadata, SourceError> {
        let stream_scope = CancelScope::new(config.cancel.clone());
        let cancel = stream_scope.token();
        let activity_writer = ActivityWriter::new();
        let result = async {
            let peer = register_stream_peer(&config, activity_writer.reader(), &cancel)?;
            let (master, media_playlists) =
                load_playlists(&peer.stream_peer, &peer.bus, &config).await?;
            let playlist_state = PlaylistState::build(&master.variants[..], &media_playlists[..]);
            let metadata = HlsMetadata {
                duration: playlist_state.track_duration(),
                has_protected_content: has_protected_content(&media_playlists),
            };
            peer.bus.publish(HlsEvent::PlaylistsLoaded {
                duration: metadata.duration,
                has_protected_content: metadata.has_protected_content,
            });
            Ok(metadata)
        }
        .await;
        stream_scope.cancel();
        result
    }
}

fn has_protected_content(media_playlists: &[MediaPlaylist]) -> bool {
    media_playlists.iter().any(|playlist| {
        playlist
            .init_segment
            .as_ref()
            .is_some_and(|init| init.key.is_some())
            || playlist
                .segments
                .iter()
                .any(|segment| segment.key.is_some())
    })
}

struct RegisteredPeer<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    bus: EventBus,
    hls_peer: Arc<HlsPeer<S>>,
    stream_peer: StreamPeer<S>,
}

fn register_stream_peer<S>(
    config: &HlsConfig<S>,
    activity: Activity,
    cancel: &CancelToken,
) -> Result<RegisteredPeer<S>, SourceError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let bus = config
        .bus
        .clone()
        .unwrap_or_else(|| EventBus::new(config.event_channel_capacity));
    let source = AssetSource::Remote {
        url: config.url.clone(),
        discriminator: config.discriminator.clone(),
    };
    let scope = config
        .store
        .scope::<Hls<S>>(&source)
        .map_err(crate::HlsError::from)?;
    let hls_peer = Arc::new(HlsPeer::new(
        activity,
        config.initial_abr_mode,
        cancel.clone(),
    ));
    let stream_peer = StreamPeer::register(
        &config.downloader,
        Arc::clone(&hls_peer) as Arc<dyn Peer>,
        bus.clone(),
        scope,
    );
    Ok(RegisteredPeer {
        bus,
        hls_peer,
        stream_peer,
    })
}

fn effective_look_ahead_segments<S>(config: &HlsConfig<S>) -> Option<usize>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let capacity = config.store.ephemeral_cache_capacity()?;
    let maximum = config
        .ephemeral_cache_max_media_window
        .max(config.ephemeral_cache_min_media_window);
    let bounded = capacity
        .get()
        .saturating_sub(config.ephemeral_cache_non_media_reserve)
        .max(config.ephemeral_cache_min_media_window)
        .min(maximum);
    Some(capacity.get().min(bounded))
}

impl<S> StreamType for Hls<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    type Config = HlsConfig<S>;
    type Events = EventBus;
    type Source = HlsSource<S>;

    /// Builds a single readiness-gate handle shared by the off-RT `wait_range(_, None)` park and
    /// the late-bound audio-worker wake.
    async fn create(config: Self::Config) -> Result<Self::Source, SourceError> {
        let config = Arc::new(config);
        let stream_scope = CancelScope::new(config.cancel.clone());
        let cancel = stream_scope.token();
        let playhead = Arc::new(PlayheadState::new());
        let activity_writer = ActivityWriter::new();
        let RegisteredPeer {
            bus,
            hls_peer,
            stream_peer,
        } = register_stream_peer(&config, activity_writer.reader(), &cancel)?;
        let (evict_tx, evict_rx) = mpsc::unbounded_channel::<ResourceKey>();
        let invalidation_guard = config
            .store
            .subscribe_eviction(Arc::from(stream_peer.scope().asset_root()), evict_tx);

        let (master, media_playlists) = load_playlists(&stream_peer, &bus, &config).await?;

        let key_store = KeyStore::with_options(
            stream_peer.peer_handle(),
            stream_peer.scope(),
            bus.clone(),
            config.headers.clone(),
            config.keys.clone(),
            config.pools.clone(),
        );

        let playlist_state = Arc::new(PlaylistState::build(
            &master.variants[..],
            &media_playlists[..],
        ));
        let duration = playlist_state.track_duration();
        let protected = has_protected_content(&media_playlists);
        playhead.set_duration(duration);
        bus.publish(HlsEvent::PlaylistsLoaded {
            duration,
            has_protected_content: protected,
        });

        let abr_variants: Vec<VariantInfo> = FromWithParams::build(&master, &media_playlists[..]);
        hls_peer.set_abr_variants(abr_variants);

        key_store
            .prefetch_aes128_keys(&media_playlists)
            .await
            .map_err(SourceError::from)?;
        let look_ahead_segments = effective_look_ahead_segments(&config);

        let signal = SizeSignal::new(
            Arc::new(kithara_platform::sync::CondvarGate::default()),
            Arc::new(OnceLock::new()),
        );
        let emit = Arc::new(DeferredBus::new(bus.clone(), 256));

        let plan_ctx = PlanCtx {
            config: Arc::clone(&config),
            look_ahead_segments,
            bus: bus.clone(),
            scope: stream_peer.scope(),
            signal: signal.clone(),
        };

        let variants: Vec<Arc<HlsVariant<S>>> = media_playlists
            .iter()
            .enumerate()
            .map(|(idx, mp)| {
                let init_decrypt_ctx = resolve_init_decrypt_ctx(&key_store, mp);
                let decrypt_contexts = resolve_variant_decrypt_contexts(&key_store, mp);
                HlsVariant::try_build(&playlist_state)
                    .ctx(&plan_ctx)
                    .decrypt_contexts(&decrypt_contexts)
                    .init_decrypt_ctx(init_decrypt_ctx)
                    .variant_idx(idx)
                    .call()
            })
            .collect::<crate::HlsResult<Vec<_>>>()?;
        let variants: Arc<[Arc<HlsVariant<S>>]> = variants.into();

        let coord = Arc::new(HlsCoord::new(
            HlsCoordEnv {
                signal,
                cancel: cancel.clone(),
                scope: stream_peer.scope(),
                config,
                look_ahead_segments,
                emit: Arc::clone(&emit),
            },
            playhead,
            activity_writer,
            stream_peer.peer_handle().abr().clone(),
            hls_peer.abr_state(),
            Arc::clone(&variants),
        ));

        let mut source = HlsSource::new(Arc::clone(&coord), emit, stream_scope);

        hls_peer.activate(coord, evict_rx);

        source.set_peer_handle(stream_peer.peer_handle());
        source.set_hls_peer(hls_peer);
        source.set_invalidation_guard(invalidation_guard);

        Ok(source)
    }

    fn event_bus(config: &Self::Config) -> Option<Self::Events> {
        config.bus.clone()
    }
}

/// Build the playlist cache and load the master plus every variant media
/// playlist (master order).
async fn load_playlists<S>(
    stream_peer: &StreamPeer<S>,
    bus: &EventBus,
    config: &HlsConfig<S>,
) -> Result<(ParsedMaster, Vec<MediaPlaylist>), SourceError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let playlist_cache = PlaylistCache::new(
        stream_peer.scope(),
        stream_peer.peer_handle(),
        config.pools.clone(),
    );
    playlist_cache.set_base_url(config.base_url.clone());
    playlist_cache.set_headers(config.headers.clone());

    let master_playlist = MasterPlaylist::new(
        playlist_cache.clone(),
        &stream_peer.scope(),
        config.url.clone(),
    )
    .map_err(SourceError::from)?;
    let master_key = master_playlist.key().clone();
    let master = master_playlist.load().await.map_err(|err| {
        publish_playlist_error(bus, &err);
        SourceError::from(err)
    })?;

    let media_playlists = load_variant_playlists(
        &playlist_cache,
        &stream_peer.scope(),
        &config.url,
        &master_key,
        &master.variants,
    )
    .await
    .map_err(|err| {
        publish_playlist_error(bus, &err);
        SourceError::from(err)
    })?;

    Ok((master, media_playlists))
}

fn publish_playlist_error(bus: &EventBus, err: &crate::HlsError) {
    if let crate::HlsError::PlaylistParse(detail) = err {
        bus.publish(HlsEvent::Error {
            error: HlsFailure::Playlist(detail.clone()),
        });
    }
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroUsize,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use axum::{Router, routing::get};
    use kithara_assets::{AssetStore, StorageBackend};
    use kithara_platform::{sync::Notify, tokio::task::spawn};
    use kithara_test_utils::{TestHttpServer, kithara};
    use url::Url;

    use super::*;

    fn config_with_capacity(capacity: usize) -> HlsConfig<crate::test_pools::TestPools> {
        let capacity = NonZeroUsize::new(capacity).expect("test capacity must be non-zero");
        let store = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Memory)
            .cache_capacity(capacity)
            .build();
        let url = Url::parse("https://example.com/master.m3u8").expect("valid test URL");
        HlsConfig::for_url(url)
            .downloader(kithara_download::Downloader::new({
                let config =
                    kithara_download::DownloaderConfig::for_client(kithara_net::HttpClient::new(
                        kithara_net::NetOptions::default(),
                        crate::test_pools::pools(),
                        CancelToken::never(),
                    ));
                #[cfg(not(target_arch = "wasm32"))]
                let config = config.runtime(kithara_platform::tokio::runtime::Handle::current());
                config.build()
            }))
            .store(store)
            .pools(crate::test_pools::pools())
            .build()
    }

    #[kithara::test(tokio)]
    async fn default_window_keeps_two_streams_within_shared_capacity() {
        let config = config_with_capacity(128);

        assert_eq!(effective_look_ahead_segments(&config), Some(60));
    }

    #[kithara::test(tokio)]
    async fn window_preserves_reserve_below_default_maximum() {
        let config = config_with_capacity(63);

        assert_eq!(effective_look_ahead_segments(&config), Some(59));
    }

    #[kithara::test(tokio)]
    async fn window_preserves_minimum_until_capacity_is_exhausted() {
        let at_minimum = config_with_capacity(3);
        let below_minimum = config_with_capacity(2);

        assert_eq!(effective_look_ahead_segments(&at_minimum), Some(3));
        assert_eq!(effective_look_ahead_segments(&below_minimum), Some(2));
    }

    #[kithara::test(tokio)]
    async fn configured_maximum_bounds_the_window() {
        let mut config = config_with_capacity(128);
        config.ephemeral_cache_max_media_window = 10;

        assert_eq!(effective_look_ahead_segments(&config), Some(10));
    }

    #[kithara::test(tokio)]
    async fn configured_minimum_takes_precedence_over_smaller_maximum() {
        let mut config = config_with_capacity(128);
        config.ephemeral_cache_min_media_window = 8;
        config.ephemeral_cache_max_media_window = 2;

        assert_eq!(effective_look_ahead_segments(&config), Some(8));
    }

    struct HlsFixtureCounters {
        master: AtomicUsize,
        media: AtomicUsize,
        key: AtomicUsize,
        segment: AtomicUsize,
    }

    impl HlsFixtureCounters {
        fn new() -> Self {
            Self {
                master: AtomicUsize::new(0),
                media: AtomicUsize::new(0),
                key: AtomicUsize::new(0),
                segment: AtomicUsize::new(0),
            }
        }
    }

    fn build_hls_test_config(
        url: Url,
        store: AssetStore<crate::test_pools::TestPools>,
        bus: Option<EventBus>,
    ) -> HlsConfig<crate::test_pools::TestPools> {
        let downloader = kithara_download::Downloader::new(
            kithara_download::DownloaderConfig::for_client(kithara_net::HttpClient::new(
                kithara_net::NetOptions::default(),
                crate::test_pools::pools(),
                CancelToken::never(),
            ))
            .runtime(kithara_platform::tokio::runtime::Handle::current())
            .build(),
        );
        HlsConfig::for_url(url)
            .downloader(downloader)
            .store(store)
            .maybe_events(bus)
            .pools(crate::test_pools::pools())
            .build()
    }

    async fn spawn_hls_fixture(
        encrypted: bool,
        key_gate: Option<(Arc<Notify>, Arc<Notify>)>,
    ) -> (TestHttpServer, Arc<HlsFixtureCounters>) {
        let counters = Arc::new(HlsFixtureCounters::new());
        let master_body =
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nmedia.m3u8\n";
        let media_body = if encrypted {
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-KEY:METHOD=AES-128,URI=\"/key.bin\"\n#EXTINF:2.0,\nseg0.ts\n#EXTINF:1.5,\nseg1.ts\n#EXT-X-ENDLIST\n"
        } else {
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg0.ts\n#EXTINF:1.5,\nseg1.ts\n#EXT-X-ENDLIST\n"
        };

        let c_master = Arc::clone(&counters);
        let c_media = Arc::clone(&counters);
        let c_key = Arc::clone(&counters);
        let c_seg0 = Arc::clone(&counters);
        let c_seg1 = Arc::clone(&counters);

        let app = Router::new()
            .route(
                "/master.m3u8",
                get(move || {
                    let c = Arc::clone(&c_master);
                    async move {
                        c.master.fetch_add(1, Ordering::SeqCst);
                        master_body
                    }
                }),
            )
            .route(
                "/media.m3u8",
                get(move || {
                    let c = Arc::clone(&c_media);
                    async move {
                        c.media.fetch_add(1, Ordering::SeqCst);
                        media_body
                    }
                }),
            )
            .route(
                "/key.bin",
                get(move || {
                    let c = Arc::clone(&c_key);
                    let gate = key_gate.clone();
                    async move {
                        c.key.fetch_add(1, Ordering::SeqCst);
                        if let Some((seen, release)) = gate {
                            seen.notify_one();
                            release.notified().await;
                        }
                        vec![0x11_u8; 16]
                    }
                }),
            )
            .route(
                "/seg0.ts",
                get(move || {
                    let c = Arc::clone(&c_seg0);
                    async move {
                        c.segment.fetch_add(1, Ordering::SeqCst);
                        vec![0_u8; 188]
                    }
                }),
            )
            .route(
                "/seg1.ts",
                get(move || {
                    let c = Arc::clone(&c_seg1);
                    async move {
                        c.segment.fetch_add(1, Ordering::SeqCst);
                        vec![0_u8; 188]
                    }
                }),
            );
        (TestHttpServer::new(app).await, counters)
    }

    #[kithara::test(tokio)]
    #[case::cleartext(false)]
    #[case::aes128(true)]
    async fn probe_metadata_resolves_duration_and_protection_without_fetching_keys_or_segments(
        #[case] encrypted: bool,
    ) {
        let (server, counters) = spawn_hls_fixture(encrypted, None).await;
        let capacity = NonZeroUsize::new(128).expect("test capacity must be non-zero");
        let store = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Memory)
            .cache_capacity(capacity)
            .build();
        let config = build_hls_test_config(server.url("/master.m3u8"), store, None);

        let metadata = Hls::<crate::test_pools::TestPools>::probe_metadata(config.clone())
            .await
            .expect("HLS probe_metadata must succeed");

        assert_eq!(metadata.duration, Some(Duration::from_millis(3500)));
        assert_eq!(metadata.has_protected_content, encrypted);
        assert_eq!(counters.master.load(Ordering::SeqCst), 1);
        assert_eq!(counters.media.load(Ordering::SeqCst), 1);
        assert_eq!(counters.key.load(Ordering::SeqCst), 0);
        assert_eq!(counters.segment.load(Ordering::SeqCst), 0);

        let _source = Hls::<crate::test_pools::TestPools>::create(config)
            .await
            .expect("HLS create reuses cached playlists");
        assert_eq!(counters.master.load(Ordering::SeqCst), 1);
        assert_eq!(counters.media.load(Ordering::SeqCst), 1);
    }

    #[kithara::test(tokio)]
    async fn hls_create_publishes_playlists_loaded_before_key_prefetch_completes() {
        let key_seen = Arc::new(Notify::default());
        let key_release = Arc::new(Notify::default());
        let (server, _counters) = spawn_hls_fixture(
            true,
            Some((Arc::clone(&key_seen), Arc::clone(&key_release))),
        )
        .await;
        let capacity = NonZeroUsize::new(128).expect("test capacity must be non-zero");
        let store = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Memory)
            .cache_capacity(capacity)
            .build();
        let bus = EventBus::new(64);
        let mut rx = bus.subscribe::<HlsEvent>();
        let config = build_hls_test_config(server.url("/master.m3u8"), store, Some(bus));

        let create_task =
            spawn(async move { Hls::<crate::test_pools::TestPools>::create(config).await });

        key_seen.notified().await;

        let mut loaded_event = None;
        while let Ok(envelope) = rx.try_recv() {
            if let HlsEvent::PlaylistsLoaded {
                duration,
                has_protected_content,
            } = envelope.event
            {
                loaded_event = Some((duration, has_protected_content));
                break;
            }
        }
        assert_eq!(
            loaded_event,
            Some((Some(Duration::from_millis(3500)), true)),
            "PlaylistsLoaded must fire before AES key prefetch resolves"
        );

        key_release.notify_one();
        let source = create_task
            .await
            .expect("create task joins")
            .expect("Hls::create succeeds once key prefetch releases");
        drop(source);
    }
}
