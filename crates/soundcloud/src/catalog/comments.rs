//! A public track's comments, read through the same guest api-v2 requests the web player makes
//! for a listener who is not signed in. Nothing is written, liked or kept.
//!
//! api-v2 keeps no link from a reply to the comment it answers. Its threaded listing puts a reply
//! right after that comment at the same moment of the track, and the web player threads them by
//! that, which is what this does too, keeping to replies that name someone.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::StreamExt as _;
use music::features::{CommentPages, Comments};
use music::{Comment, Contributor, Page, Track, calendar};
use serde_json::Value;

use super::{Transport, WireCollection, fetch, links, wire};
use crate::Client;

/// How many comments a page of the listing holds. A short page puts the first comments up
/// quickly, and the next one is read only as the listener scrolls near the end.
const COMMENT_PAGE: &str = "50";
/// How many pages a listing reads at most.
const PAGES: usize = 50;
/// How many of a track's comments its waveform carries, as many as the web player pins on it.
const WAVEFORM: &str = "200";

/// The thread the last comment read belongs to: its moment and the id of the comment that
/// opened it.
type Opened = Option<(Duration, String)>;

/// Where a listing of a track's comments has got to, between the pages its reader asks for.
struct Listing<T: ?Sized> {
    transport: Arc<T>,
    path: String,
    artist: Option<String>,
    /// The page to ask for next: `None` before the first, then the cursor the last one ended on.
    next: Option<String>,
    opened: Opened,
    /// The cursors read so far, so one that comes back ends the listing.
    cursors: HashSet<String>,
    read: usize,
    done: bool,
}

#[async_trait]
impl Comments for Client {
    async fn comments(&self, track: &Track) -> Result<CommentPages> {
        let (id, artist) = target(track)?;
        Ok(comment_pages(Arc::new(self.clone()), id, artist))
    }

    async fn timed_comments(&self, track: &Track) -> Result<Option<Vec<Comment>>> {
        let (id, artist) = target(track)?;
        Ok(Some(waveform_comments(self, id, artist.as_deref()).await?))
    }
}

/// The SoundCloud track number of `track`, an outside song of SoundCloud, and the id of the
/// account that uploaded it, whose comments stand out.
fn target(track: &Track) -> Result<(u64, Option<String>)> {
    let id = track
        .id
        .as_ref()
        .filter(|id| id.service() == Some(music::SOUNDCLOUD))
        .and_then(|id| id.inside())
        .and_then(|id| id.into_provider())
        .and_then(|id| music::soundcloud_track(&id))
        .context("the track has no soundcloud id")?;
    let artist = track
        .artist_refs
        .iter()
        .find_map(|artist| artist.id.as_ref()?.soundcloud_id().map(str::to_owned));
    Ok((id, artist))
}

/// The comments on `track`, newest first, a reply after the comment it answers. A page is read
/// only when the reader asks for it, so nothing is fetched ahead, and dropping the listing drops
/// the request on its way. `artist` is whoever uploaded it.
fn comment_pages<T: Transport + ?Sized + 'static>(
    transport: Arc<T>,
    track: u64,
    artist: Option<String>,
) -> CommentPages {
    let listing = Listing {
        transport,
        path: format!("/tracks/{track}/comments"),
        artist,
        next: None,
        opened: None,
        cursors: HashSet::new(),
        read: 0,
        done: false,
    };
    futures::stream::unfold(listing, |mut listing| async move {
        let page = listing.page().await?;
        Some((page, listing))
    })
    .boxed()
}

impl<T: Transport + ?Sized> Listing<T> {
    /// Reads the next page, or `None` once the listing ended or broke.
    async fn page(&mut self) -> Option<Result<Page<Comment>>> {
        if self.done || self.read >= PAGES {
            return None;
        }
        self.read += 1;
        let query = [
            ("threaded", "1"),
            ("filter_replies", "0"),
            ("sort", "newest"),
            ("limit", COMMENT_PAGE),
            ("linked_partitioning", "1"),
        ];
        let answer = match self.next.as_deref() {
            None => fetch::<WireCollection>(self.transport.as_ref(), &self.path, &query).await,
            Some(next) => fetch::<WireCollection>(self.transport.as_ref(), next, &[]).await,
        };
        let page = match answer {
            Ok(page) => page,
            Err(error) => {
                self.done = true;
                return Some(Err(error));
            }
        };
        let mut items: Vec<Comment> = page.collection.iter().filter_map(comment).collect();
        thread(&mut items, &mut self.opened);
        mark_artist(&mut items, self.artist.as_deref());
        // a cursor that leaves the listing, or comes back to one already read, ends it
        self.next = page
            .next_href
            .as_deref()
            .and_then(|href| links::validate_next_href(href, &self.path))
            .filter(|next| self.cursors.insert(next.clone()));
        self.done = self.next.is_none();
        Some(Ok(Page { total: None, items }))
    }
}

/// The comments the web player pins along `track`'s waveform, the newest few hundred, read at
/// once the way it reads them. Replies stay in their threads.
async fn waveform_comments(
    transport: &(impl Transport + ?Sized),
    track: u64,
    artist: Option<&str>,
) -> Result<Vec<Comment>> {
    let path = format!("/tracks/{track}/comments");
    let query = [
        ("threaded", "0"),
        ("filter_replies", "1"),
        ("limit", WAVEFORM),
    ];
    let page: WireCollection = fetch(transport, &path, &query)
        .await
        .context("cannot load the waveform's comments")?;
    let mut comments: Vec<Comment> = page.collection.iter().filter_map(comment).collect();
    comments.retain(|comment| comment.at.is_some() && !comment.body.starts_with('@'));
    mark_artist(&mut comments, artist);
    Ok(comments)
}

/// One comment on a track. One with nothing to read is left out.
fn comment(value: &Value) -> Option<Comment> {
    let body = value["body"].as_str()?.trim();
    if body.is_empty() {
        return None;
    }
    let user = &value["user"];
    let permalink = wire::trimmed(user["permalink"].as_str());
    Some(Comment {
        id: value["id"].as_u64()?.to_string(),
        author: Contributor {
            id: user["id"]
                .as_u64()
                .map(|id| id.to_string())
                .unwrap_or_default(),
            name: wire::trimmed(user["username"].as_str())
                .unwrap_or_default()
                .to_owned(),
            avatar: wire::artwork_url(user["avatar_url"].as_str()),
        },
        body: body.to_owned(),
        at: value["timestamp"].as_u64().map(Duration::from_millis),
        posted: value["created_at"].as_str().and_then(calendar::seconds),
        mention: permalink.map(|permalink| format!("@{permalink}")),
        ..Comment::default()
    })
}

/// Marks the comments the account that uploaded the track wrote.
fn mark_artist(comments: &mut [Comment], artist: Option<&str>) {
    let Some(artist) = artist else {
        return;
    };
    for comment in comments {
        comment.by_artist = comment.author.id == artist;
    }
}

/// Threads a page the way the web player does: a comment at the moment of the one before it that
/// names someone answers the comment that opened that moment's thread. `opened` carries the
/// thread over from the page before.
fn thread(comments: &mut [Comment], opened: &mut Opened) {
    for comment in comments.iter_mut() {
        let reply = comment.body.starts_with('@');
        match (comment.at, opened.as_ref()) {
            (Some(at), Some((moment, first))) if reply && at == *moment => {
                comment.parent = Some(first.clone());
            }
            (Some(at), _) => *opened = Some((at, comment.id.clone())),
            (None, _) => *opened = None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use anyhow::anyhow;
    use music::{ArtistRef, ItemId, TrackId};
    use reqwest::Url;
    use serde_json::json;

    use super::super::ShareKey;
    use super::*;

    /// What a stub answers a request for a path and query with.
    type Answer = Box<dyn Fn(&str, &[(&str, &str)]) -> Result<Value> + Send + Sync>;

    /// Answers each request with what `answer` makes of its path and query.
    struct Answers {
        answer: Answer,
        asked: Mutex<Vec<String>>,
    }

    impl Answers {
        fn new(
            answer: impl Fn(&str, &[(&str, &str)]) -> Result<Value> + Send + Sync + 'static,
        ) -> Self {
            Self {
                answer: Box::new(answer),
                asked: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl Transport for Answers {
        async fn get_json(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
            self.asked.lock().unwrap().push(path.to_owned());
            (self.answer)(path, query)
        }

        async fn expand_short_url(&self, url: Url) -> Result<Url> {
            Err(anyhow!("unexpected expand: {url}"))
        }

        fn remember_share_url(&self, _key: ShareKey, _url: String) {}
    }

    fn row(id: u64, user: u64, body: &str, at: Option<u64>) -> Value {
        json!({
            "id": id,
            "body": body,
            "timestamp": at,
            "created_at": "2024-01-02T03:04:05Z",
            "user": {
                "id": user,
                "username": format!("listener {user}"),
                "permalink": format!("listener-{user}"),
                "avatar_url": "https://i1.sndcdn.com/avatars-abc-large.jpg",
            },
        })
    }

    fn song(id: &str, artist: Option<&str>) -> Track {
        Track {
            id: Some(TrackId::outside(music::SOUNDCLOUD, id)),
            artist_refs: artist
                .map(|artist| {
                    vec![ArtistRef {
                        name: "artist".into(),
                        id: Some(ItemId::soundcloud(artist)),
                        channel: false,
                    }]
                })
                .unwrap_or_default()
                .into(),
            ..Track::default()
        }
    }

    async fn drain(mut pages: CommentPages) -> Vec<Result<Vec<Comment>>> {
        let mut read = Vec::new();
        while let Some(page) = pages.next().await {
            read.push(page.map(|page| page.items));
        }
        read
    }

    #[test]
    fn reads_a_comment_and_leaves_out_an_empty_one() {
        let read = comment(&row(7, 3, "  nice drop  ", Some(61_500))).unwrap();
        assert_eq!(read.id, "7");
        assert_eq!(read.body, "nice drop");
        assert_eq!(read.at, Some(Duration::from_millis(61_500)));
        assert_eq!(read.author.id, "3");
        assert_eq!(read.mention.as_deref(), Some("@listener-3"));
        assert!(read.posted.is_some());
        assert!(comment(&row(8, 3, "   ", None)).is_none());
        assert!(comment(&json!({ "body": "no id" })).is_none());
    }

    #[test]
    fn refuses_an_avatar_off_soundclouds_cdn() {
        let mut value = row(7, 3, "hi", None);
        value["user"]["avatar_url"] = json!("https://tracker.example/pixel.png");
        assert_eq!(comment(&value).unwrap().author.avatar, None);
    }

    #[test]
    fn threads_replies_under_the_comment_at_their_moment() {
        let mut page = vec![
            comment(&row(1, 1, "first", Some(5_000))).unwrap(),
            comment(&row(2, 2, "@listener-1 agreed", Some(5_000))).unwrap(),
            comment(&row(3, 3, "@listener-1 elsewhere", Some(9_000))).unwrap(),
            comment(&row(4, 4, "untimed", None)).unwrap(),
        ];
        let mut opened = None;
        thread(&mut page, &mut opened);
        assert_eq!(page[1].parent.as_deref(), Some("1"));
        assert_eq!(page[2].parent, None);
        assert_eq!(page[3].parent, None);
        assert_eq!(opened, None);
    }

    #[test]
    fn reads_the_id_off_an_outside_song_only() {
        assert_eq!(
            target(&song("soundcloud:tracks:42", Some("9"))).unwrap(),
            (42, Some("9".to_owned()))
        );
        assert_eq!(target(&song("42", None)).unwrap(), (42, None));
        let youtube = Track {
            id: Some(TrackId::Provider("dQw4w9WgXcQ".into())),
            ..Track::default()
        };
        assert!(target(&youtube).is_err());
        assert!(target(&song("not-a-number", None)).is_err());
    }

    #[tokio::test]
    async fn reads_pages_until_the_listing_ends_and_marks_the_artist() {
        let transport = Arc::new(Answers::new(|path, query| match (path, query.is_empty()) {
            ("/tracks/42/comments", false) => Ok(json!({
                "collection": [row(1, 9, "from the artist", Some(1_000)), row(2, 5, "fan", None)],
                "next_href": "https://api-v2.soundcloud.com/tracks/42/comments?cursor=2",
            })),
            (next, true) if next.contains("cursor=2") => Ok(json!({
                "collection": [row(3, 5, "later", Some(2_000))],
                "next_href": null,
            })),
            other => Err(anyhow!("unexpected request: {other:?}")),
        }));
        let read = drain(comment_pages(transport.clone(), 42, Some("9".into()))).await;
        let read: Vec<Vec<Comment>> = read.into_iter().map(Result::unwrap).collect();
        assert_eq!(read.len(), 2);
        assert!(read[0][0].by_artist);
        assert!(!read[0][1].by_artist);
        assert_eq!(read[1][0].id, "3");
        assert_eq!(transport.asked.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn stops_at_a_cursor_that_leaves_the_track_or_comes_back() {
        let transport = Arc::new(Answers::new(|path, _| match path {
            "/tracks/42/comments" => Ok(json!({
                "collection": [row(1, 5, "one", None)],
                "next_href": "https://evil.example/tracks/42/comments?cursor=2",
            })),
            other => Err(anyhow!("unexpected request: {other}")),
        }));
        let read = drain(comment_pages(transport.clone(), 42, None)).await;
        assert_eq!(read.len(), 1);
        assert_eq!(transport.asked.lock().unwrap().len(), 1);

        let looping = Arc::new(Answers::new(|_, _| {
            Ok(json!({
                "collection": [row(1, 5, "again", None)],
                "next_href": "https://api-v2.soundcloud.com/tracks/42/comments?cursor=same",
            }))
        }));
        let read = drain(comment_pages(looping.clone(), 42, None)).await;
        assert_eq!(read.len(), 2);
        assert_eq!(looping.asked.lock().unwrap().len(), 2);
    }

    /// Answers the first page with a cursor to a second, and holds every later request open
    /// until it is dropped, which it notes.
    struct Stalled {
        asked: std::sync::atomic::AtomicUsize,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    /// Notes that a request it travels with was dropped before it was answered.
    struct Dropped(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl Transport for Stalled {
        async fn get_json(&self, _path: &str, query: &[(&str, &str)]) -> Result<Value> {
            self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if !query.is_empty() {
                return Ok(json!({
                    "collection": [row(1, 5, "one", None)],
                    "next_href": "https://api-v2.soundcloud.com/tracks/42/comments?cursor=2",
                }));
            }
            let _held = Dropped(self.dropped.clone());
            futures::future::pending::<()>().await;
            unreachable!()
        }

        async fn expand_short_url(&self, url: Url) -> Result<Url> {
            Err(anyhow!("unexpected expand: {url}"))
        }

        fn remember_share_url(&self, _key: ShareKey, _url: String) {}
    }

    #[tokio::test]
    async fn reads_only_the_pages_asked_for_and_stops_a_dropped_request() {
        use std::sync::atomic::Ordering::SeqCst;
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let transport = Arc::new(Stalled {
            asked: Default::default(),
            dropped: dropped.clone(),
        });
        let mut pages = comment_pages(transport.clone(), 42, None);
        settle().await;
        assert_eq!(
            transport.asked.load(SeqCst),
            0,
            "nothing is read before it is asked"
        );
        assert!(pages.next().await.unwrap().is_ok());
        settle().await;
        assert_eq!(transport.asked.load(SeqCst), 1, "no page is read ahead");

        // the reader goes away while the second page is on its way
        let reading = tokio::spawn(async move { pages.next().await.map(|page| page.is_ok()) });
        while transport.asked.load(SeqCst) < 2 {
            settle().await;
        }
        reading.abort();
        assert!(reading.await.unwrap_err().is_cancelled());
        assert!(dropped.load(SeqCst), "the request on its way is dropped");
        settle().await;
        assert_eq!(transport.asked.load(SeqCst), 2, "nothing more is asked");
    }

    /// Lets every task that can run do so.
    async fn settle() {
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn hands_on_the_error_a_page_broke_on() {
        let transport = Arc::new(Answers::new(|_, _| Err(anyhow!("busy"))));
        let read = drain(comment_pages(transport, 42, None)).await;
        assert_eq!(read.len(), 1);
        assert!(read[0].is_err());
    }

    #[tokio::test]
    async fn pins_only_timed_comments_that_answer_nobody() {
        let transport = Answers::new(|path, query| {
            assert_eq!(path, "/tracks/42/comments");
            assert!(query.contains(&("filter_replies", "1")));
            Ok(json!({
                "collection": [
                    row(1, 5, "timed", Some(3_000)),
                    row(2, 5, "untimed", None),
                    row(3, 5, "@listener-1 reply", Some(3_000)),
                ],
            }))
        });
        let pinned = waveform_comments(&transport, 42, None).await.unwrap();
        assert_eq!(pinned.len(), 1);
        assert_eq!(pinned[0].id, "1");
    }
}
