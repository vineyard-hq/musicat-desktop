use std::sync::Arc;

use futures::StreamExt as _;
use gpui::{Context, Task};
use music::features::{ArtistReleases, ReleasePages};
use music::{Album, ItemId};
use tokio::task::AbortHandle;

use super::ArtistDetail;
use crate::{Network, Shelf, join};

/// The artist's releases past those the overview listed, read a page at a time from a provider
/// that lists more than its overview holds.
#[derive(Default)]
pub(super) struct More {
    /// The rest of the listing, while it has pages not read yet. It is taken while a page is read.
    pages: Option<ReleasePages>,
    task: Option<Task<()>>,
    request: Option<AbortHandle>,
    /// Whether going offline cut a read short, so reconnecting reads on from where the page is.
    stopped: bool,
}

impl More {
    fn reading(&self) -> bool {
        self.task.is_some()
    }

    /// Stops a read that is out. The listing it held is gone with it, so `stopped` asks for it
    /// again from the releases already shown.
    fn stop(&mut self) {
        if self.reading() {
            self.stopped = true;
        }
        self.task = None;
        if let Some(request) = self.request.take() {
            request.abort();
        }
    }
}

impl ArtistDetail {
    /// Whether the artist has releases past those shown, or a page of them is on its way.
    pub fn has_more_releases(&self) -> bool {
        self.more.pages.is_some() || self.more.reading()
    }

    /// Reads the next page of the artist's releases, when there is one and none is on its way.
    pub fn more_releases(&mut self, cx: &mut Context<Self>) {
        if self.more.reading() {
            return;
        }
        let (Some(id), Some(pages)) = (self.id.clone(), self.more.pages.take()) else {
            return;
        };
        self.read_releases(id, Read::On(pages), cx);
    }

    /// Opens the artist's whole listing of releases, and reads its first page so the page knows
    /// whether there are more. Releases already shown are left out as they come again. A
    /// provider without the feature, or one that lists nothing past its overview, leaves the
    /// page as it is.
    pub(super) fn open_releases(&mut self, id: &ItemId, cx: &mut Context<Self>) {
        self.stop_releases();
        self.more = More::default();
        if id.is_local() {
            return;
        }
        let Some(releases) = self
            .session
            .read(cx)
            .features_of(Shelf::of(id))
            .get::<dyn ArtistReleases>()
        else {
            return;
        };
        self.read_releases(id.clone(), Read::Open(releases), cx);
    }

    fn read_releases(&mut self, id: ItemId, read: Read, cx: &mut Context<Self>) {
        let request = self.io.spawn({
            let id = id.clone();
            async move {
                let pages = match read {
                    Read::On(pages) => pages,
                    Read::Open(releases) => match releases.artist_releases(&id).await? {
                        Some(pages) => pages,
                        None => return anyhow::Ok((None, Vec::new())),
                    },
                };
                next_page(pages).await
            }
        });
        self.more.request = Some(request.abort_handle());
        self.more.task = Some(cx.spawn(async move |this, cx| {
            let read = join(request).await;
            this.update(cx, |this, cx| {
                if this.id.as_ref() != Some(&id) {
                    return;
                }
                this.more.task = None;
                this.more.request = None;
                match read {
                    Ok((pages, albums)) => {
                        this.more.pages = pages;
                        this.add_releases(albums);
                        // a page with no releases up has no section to read more from, so it
                        // reads on itself until one comes or the listing ends
                        if this.albums().is_empty() && this.more.pages.is_some() {
                            this.more_releases(cx);
                        }
                    }
                    Err(error) => {
                        let reason = format!("{error:#}");
                        log::warn!(
                            "artist: cannot read more releases: {}",
                            music::trouble::log_category(&error)
                        );
                        if music::trouble::offline(&reason) {
                            this.more.stopped = true;
                            Network::failed(&reason, cx);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Puts releases after those shown, leaving out any already there.
    fn add_releases(&mut self, albums: Vec<Album>) {
        let Some(artist) = self.artist.as_mut() else {
            return;
        };
        if albums.is_empty() {
            return;
        }
        let artist = Arc::make_mut(artist);
        for album in albums {
            if !artist.albums.iter().any(|shown| shown.id == album.id) {
                artist.albums.push(album);
            }
        }
    }

    /// Stops a read of more releases, as going offline does.
    pub(super) fn stop_releases(&mut self) {
        self.more.stop();
    }

    /// Reads on after a read going offline cut short, from the releases already shown.
    pub(super) fn resume_releases(&mut self, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.more.stopped) {
            return;
        }
        if let Some(id) = self.id.clone() {
            self.open_releases(&id, cx);
        }
    }

    /// Drops the listing and any read of it.
    pub(super) fn clear_releases(&mut self) {
        self.more.stop();
        self.more = More::default();
    }
}

/// Where a read of releases starts: a listing to open from its first release, or one already
/// open.
enum Read {
    Open(Arc<dyn ArtistReleases>),
    On(ReleasePages),
}

/// The next page of `pages` that holds any release, and the listing to read on from, which is
/// gone once it ended. A provider may filter a page bare, so after a few empty pages in a row it
/// answers none and keeps the listing for the next read.
async fn next_page(mut pages: ReleasePages) -> anyhow::Result<(Option<ReleasePages>, Vec<Album>)> {
    const BARREN: usize = 3;
    for _ in 0..BARREN {
        match pages.next().await.transpose()? {
            None => return Ok((None, Vec::new())),
            Some(page) if page.items.is_empty() => {}
            Some(page) => return Ok((Some(pages), page.items)),
        }
    }
    Ok((Some(pages), Vec::new()))
}

#[cfg(test)]
mod tests {
    use futures::stream;
    use music::Page;

    use super::*;

    fn album(id: &str) -> Album {
        Album {
            id: ItemId::soundcloud(id),
            ..Album::default()
        }
    }

    fn pages(pages: Vec<anyhow::Result<Vec<Album>>>) -> ReleasePages {
        stream::iter(
            pages
                .into_iter()
                .map(|page| page.map(|items| Page { total: None, items })),
        )
        .boxed()
    }

    #[test]
    fn a_page_of_releases_keeps_the_listing_open() {
        let (rest, albums) = futures::executor::block_on(next_page(pages(vec![
            Ok(vec![album("1")]),
            Ok(vec![album("2")]),
        ])))
        .unwrap();
        assert_eq!(albums.len(), 1);
        assert!(rest.is_some());
    }

    #[test]
    fn empty_pages_are_read_past_and_end_the_listing_at_its_end() {
        let (rest, albums) = futures::executor::block_on(next_page(pages(vec![
            Ok(Vec::new()),
            Ok(vec![album("3")]),
        ])))
        .unwrap();
        assert_eq!(albums[0].id, ItemId::soundcloud("3"));
        assert!(rest.is_some());

        let (rest, albums) =
            futures::executor::block_on(next_page(pages(vec![Ok(Vec::new())]))).unwrap();
        assert!(albums.is_empty());
        assert!(rest.is_none());
    }

    #[test]
    fn a_run_of_empty_pages_keeps_the_listing_for_the_next_read() {
        let (rest, albums) = futures::executor::block_on(next_page(pages(vec![
            Ok(Vec::new()),
            Ok(Vec::new()),
            Ok(Vec::new()),
            Ok(vec![album("4")]),
        ])))
        .unwrap();
        assert!(albums.is_empty());
        let (rest, albums) = futures::executor::block_on(next_page(rest.unwrap())).unwrap();
        assert_eq!(albums[0].id, ItemId::soundcloud("4"));
        assert!(rest.is_some());
    }

    #[test]
    fn a_broken_page_answers_its_error() {
        let read =
            futures::executor::block_on(next_page(pages(vec![Err(anyhow::anyhow!("broken"))])));
        assert!(read.is_err());
    }
}
