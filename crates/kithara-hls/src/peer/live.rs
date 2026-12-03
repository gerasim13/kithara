use std::{
    io,
    task::{Context, Poll},
};

use futures::{FutureExt, future::try_join_all};
use kithara_assets::AssetsError;
use kithara_bufpool::HasPool;
use kithara_platform::{
    time::{self, Duration},
    tokio::task::{JoinHandle, spawn},
};

use crate::{
    HlsError, HlsResult,
    playlist::{
        KeyStore, MediaPlaylist, ParsedMaster, resolve_variant_decrypt_contexts,
        variant_playlist::VariantPlaylist,
    },
    stream::HlsCoord,
    variant::PlanCtx,
};

pub(super) enum RefreshProgress {
    Updated,
    Complete,
}

pub(crate) struct LiveRefresh<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    loaders: Vec<(usize, VariantPlaylist<S>)>,
    master: ParsedMaster,
    keys: KeyStore<S>,
    pending: Option<JoinHandle<HlsResult<Vec<MediaPlaylist>>>>,
    delay: Duration,
}

impl<S> LiveRefresh<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) fn new(
        loaders: Vec<VariantPlaylist<S>>,
        master: ParsedMaster,
        keys: KeyStore<S>,
        media: &[MediaPlaylist],
    ) -> Option<Self> {
        let delay = Self::interval(media)?;
        let loaders = loaders
            .into_iter()
            .zip(media)
            .enumerate()
            .filter_map(|(index, (loader, playlist))| {
                (!playlist.has_end_list).then_some((index, loader))
            })
            .collect();
        Some(Self {
            loaders,
            master,
            keys,
            pending: None,
            delay,
        })
    }

    fn interval(media: &[MediaPlaylist]) -> Option<Duration> {
        media
            .iter()
            .filter(|playlist| !playlist.has_end_list)
            .map(|playlist| playlist.target_duration / 2)
            .min()
    }

    fn request(
        loaders: Vec<(usize, VariantPlaylist<S>)>,
        keys: KeyStore<S>,
        delay: Duration,
    ) -> JoinHandle<HlsResult<Vec<MediaPlaylist>>> {
        spawn(async move {
            time::sleep(delay).await;
            let media = try_join_all(loaders.iter().map(|(_, loader)| loader.refresh())).await?;
            keys.prefetch_aes128_keys(&media).await?;
            Ok(media)
        })
    }

    pub(super) fn poll(
        &mut self,
        cx: &mut Context<'_>,
        coord: &HlsCoord<S>,
        ctx: &PlanCtx<S>,
        reader: u32,
    ) -> Poll<HlsResult<RefreshProgress>> {
        // Initialize JS-backed timers on the downloader worker that polls this peer.
        let pending = self.pending.get_or_insert_with(|| {
            Self::request(self.loaders.clone(), self.keys.clone(), self.delay)
        });
        let media = match pending.poll_unpin(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(result) => result.map_err(|error| {
                if error.is_cancelled() {
                    HlsError::Cancelled
                } else {
                    HlsError::Assets(AssetsError::Io(io::Error::other(error)))
                }
            })??,
        };
        for ((index, _), playlist) in self.loaders.iter().zip(&media) {
            let decrypt = resolve_variant_decrypt_contexts(&self.keys, playlist);
            coord.variants[*index].refresh_playlist(
                playlist,
                &self.master.variants[*index],
                &decrypt,
                ctx,
                reader,
            )?;
        }
        coord
            .playhead_write()
            .set_duration(coord.active().duration_if_complete());
        if let Some(delay) = Self::interval(&media) {
            self.loaders = std::mem::take(&mut self.loaders)
                .into_iter()
                .zip(media)
                .filter_map(|(loader, playlist)| (!playlist.has_end_list).then_some(loader))
                .collect();
            self.pending = None;
            self.delay = delay;
            cx.waker().wake_by_ref();
            Poll::Ready(Ok(RefreshProgress::Updated))
        } else {
            Poll::Ready(Ok(RefreshProgress::Complete))
        }
    }
}

impl<S> Drop for LiveRefresh<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn drop(&mut self) {
        if let Some(pending) = &self.pending {
            pending.abort();
        }
    }
}
