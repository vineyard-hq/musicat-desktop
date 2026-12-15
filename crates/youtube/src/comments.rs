//! The comments under a song's video, read through the guest web client's watch page a page at a
//! time, with no account. A comment that links to a moment of its own video is pinned there, the
//! way the timed comments of a SoundCloud track are. Nothing is written, liked or kept.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::StreamExt as _;
use music::features::{CommentPages, Comments};
use music::{Comment, Contributor, Page, Track};
use serde_json::{Value, json};
use ytmusic::parse::find_renderers;
use ytmusic::{Client, YtMusic};

/// How many pages of about twenty a listing reads at most.
const PAGES: usize = 50;
/// Where the watch page keeps its comments.
const SECTION: &str = "comment-item-section";

/// Reads the comments under a song's video through the guest client, which carries no account.
pub(crate) struct GuestComments(pub(crate) Arc<YtMusic>);

/// What asks the guest web client for a watch page or a page of comments, which a test stands
/// in for.
#[async_trait]
trait Ask: Send + Sync {
    async fn next(&self, body: Value) -> Result<Value>;
}

#[async_trait]
impl Ask for YtMusic {
    async fn next(&self, body: Value) -> Result<Value> {
        self.execute("next", Client::Web, body).await
    }
}

#[async_trait]
impl Comments for GuestComments {
    async fn comments(&self, track: &Track) -> Result<CommentPages> {
        comments(self.0.clone(), video(track)?).await
    }

    async fn comment_replies(&self, track: &Track, thread: &str) -> Result<CommentPages> {
        Ok(pages(
            self.0.clone(),
            Some(thread.to_owned()),
            video(track)?,
        ))
    }
}

/// The id of the video `track` plays from.
fn video(track: &Track) -> Result<String> {
    track
        .provider_id()
        .map(str::to_owned)
        .context("the track has no youtube id")
}

/// The comments on `video`, in the order YouTube ranks them. A video with its comments turned
/// off answers an empty listing.
async fn comments(api: Arc<dyn Ask>, video: String) -> Result<CommentPages> {
    let watch = api.next(json!({ "videoId": video })).await?;
    Ok(pages(api, section(&watch), video))
}

/// A listing of comments or replies from the continuation `first` on, each page asking for the
/// next with the continuation the one before it ended on. A page is asked for only when the
/// reader awaits it, so nothing is read ahead, and dropping the listing drops the request on its
/// way.
fn pages(api: Arc<dyn Ask>, first: Option<String>, video: String) -> CommentPages {
    futures::stream::unfold((first, 0), move |(token, asked)| {
        let (api, video) = (api.clone(), video.clone());
        async move {
            let from = token.filter(|_| asked < PAGES)?;
            match api.next(json!({ "continuation": from })).await {
                Ok(page) => {
                    let items = read(&page, &video);
                    Some((Ok(Page { total: None, items }), (further(&page), asked + 1)))
                }
                // nothing more comes after the page a listing broke on
                Err(error) => Some((Err(error), (None, asked + 1))),
            }
        }
    })
    .boxed()
}

/// The continuation that opens the comments of a watch page, when they are on.
fn section(watch: &Value) -> Option<String> {
    find_renderers(watch, "itemSectionRenderer")
        .into_iter()
        .filter(|section| section["sectionIdentifier"] == SECTION)
        .flat_map(|section| rows(&section["contents"]))
        .find_map(token)
}

/// The continuation that reads the page after this one.
fn further(page: &Value) -> Option<String> {
    items(page).last().and_then(|row| token(row))
}

/// The continuation a `continuationItemRenderer` row carries, as an endpoint or behind a button.
fn token(row: &Value) -> Option<String> {
    let renderer = &row["continuationItemRenderer"];
    [
        &renderer["continuationEndpoint"]["continuationCommand"]["token"],
        &renderer["button"]["buttonRenderer"]["command"]["continuationCommand"]["token"],
    ]
    .into_iter()
    .find_map(Value::as_str)
    .map(str::to_owned)
}

/// The rows a page of comments lists, the first page or a later one.
fn items(page: &Value) -> Vec<&Value> {
    rows(&page["onResponseReceivedEndpoints"])
        .into_iter()
        .flat_map(|endpoint| {
            let reload = &endpoint["reloadContinuationItemsCommand"]["continuationItems"];
            let append = &endpoint["appendContinuationItemsAction"]["continuationItems"];
            rows(reload).into_iter().chain(rows(append))
        })
        .collect()
}

/// The comments of a page in the order it lists them. A row names its comment by key, and the
/// page's entity updates carry what the comment says. A comment's row also carries the
/// continuation of its replies, and a page of replies lists them bare.
fn read(page: &Value, video: &str) -> Vec<Comment> {
    let mutations = rows(&page["frameworkUpdates"]["entityBatchUpdate"]["mutations"]);
    let keyed = |kind: &str| -> HashMap<&str, &Value> {
        mutations
            .iter()
            .filter_map(|mutation| {
                let entity = &mutation["payload"][kind];
                entity
                    .is_object()
                    .then_some((mutation["entityKey"].as_str()?, entity))
            })
            .collect()
    };
    let entities = keyed("commentEntityPayload");
    items(page)
        .into_iter()
        .filter_map(|row| {
            let thread = &row["commentThreadRenderer"];
            let model = match thread.is_object() {
                true => &thread["commentViewModel"]["commentViewModel"],
                false => &row["commentViewModel"],
            };
            let entity = entities.get(model["commentKey"].as_str()?)?;
            let mut comment = comment(entity, video)?;
            comment.thread = rows(&thread["replies"]["commentRepliesRenderer"]["contents"])
                .into_iter()
                .find_map(token);
            if comment.thread.is_none() {
                comment.reply_count = 0;
            }
            Some(comment)
        })
        .collect()
}

/// One comment. One with nothing to read is left out.
fn comment(entity: &Value, video: &str) -> Option<Comment> {
    let properties = &entity["properties"];
    let content = &properties["content"];
    let body = content["content"].as_str()?.trim();
    if body.is_empty() {
        return None;
    }
    let author = &entity["author"];
    let toolbar = &entity["toolbar"];
    Some(Comment {
        id: properties["commentId"].as_str()?.to_owned(),
        author: Contributor {
            id: author["channelId"].as_str().unwrap_or_default().to_owned(),
            name: author["displayName"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            avatar: author["avatarThumbnailUrl"]
                .as_str()
                .filter(|url| url.starts_with("https://"))
                .map(str::to_owned),
        },
        body: body.to_owned(),
        at: moment(content, video),
        posted: properties["publishedTime"].as_str().and_then(posted),
        likes: Some(
            toolbar["likeCountNotliked"]
                .as_str()
                .and_then(count)
                .unwrap_or(0),
        ),
        by_artist: author["isCreator"].as_bool().unwrap_or(false),
        reply_count: toolbar["replyCount"]
            .as_str()
            .and_then(count)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0),
        ..Comment::default()
    })
}

/// A count as YouTube shortens it, such as "16", "8.1K" or "1.2M". It is as rough as what was
/// shown, which is all anyone sees of it.
fn count(shown: &str) -> Option<u64> {
    let shown = shown.trim();
    let (number, scale) = match shown.chars().last()? {
        'K' => (&shown[..shown.len() - 1], 1_000.),
        'M' => (&shown[..shown.len() - 1], 1_000_000.),
        'B' => (&shown[..shown.len() - 1], 1_000_000_000.),
        _ => (shown, 1.),
    };
    let number: f64 = number.replace(',', "").parse().ok()?;
    Some((number * scale).round() as u64)
}

/// The first moment of its own video a comment links to.
fn moment(content: &Value, video: &str) -> Option<Duration> {
    rows(&content["commandRuns"]).into_iter().find_map(|run| {
        let watch = &run["onTap"]["innertubeCommand"]["watchEndpoint"];
        (watch["videoId"] == video)
            .then(|| watch["startTimeSeconds"].as_u64())
            .flatten()
            .map(Duration::from_secs)
    })
}

/// When a comment was written, worked out from the age YouTube shows, such as "7 years ago" or
/// "2 days ago (edited)". The web client is asked in English, so the age always reads so. It is
/// as rough as the age itself, which is all the list shows of it.
fn posted(age: &str) -> Option<i64> {
    let mut words = age.split_whitespace();
    let count: i64 = words.next()?.parse().ok()?;
    let unit = words.next()?.trim_end_matches('s');
    let seconds = match unit {
        "second" => 1,
        "minute" => 60,
        "hour" => 3_600,
        "day" => 86_400,
        "week" => 7 * 86_400,
        "month" => 30 * 86_400,
        "year" => 365 * 86_400,
        _ => return None,
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(i64::try_from(now).ok()? - count * seconds)
}

/// The elements of an array, or none.
fn rows(value: &Value) -> Vec<&Value> {
    value
        .as_array()
        .map(|rows| rows.iter().collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A first page of comments as the web client answers it: one comment with a moment of its
    /// own video, its replies behind a continuation, and one that links to another video.
    fn page() -> Value {
        json!({
            "onResponseReceivedEndpoints": [{
                "reloadContinuationItemsCommand": { "continuationItems": [
                    { "commentThreadRenderer": {
                        "commentViewModel": { "commentViewModel": { "commentKey": "k1" } },
                        "replies": { "commentRepliesRenderer": { "contents": [
                            { "continuationItemRenderer": { "continuationEndpoint": {
                                "continuationCommand": { "token": "replies-1" } } } }
                        ] } }
                    } },
                    { "commentThreadRenderer": {
                        "commentViewModel": { "commentViewModel": { "commentKey": "k2" } }
                    } },
                    { "continuationItemRenderer": { "continuationEndpoint": {
                        "continuationCommand": { "token": "page-2" } } } }
                ] }
            }],
            "frameworkUpdates": { "entityBatchUpdate": { "mutations": [
                { "entityKey": "k1", "payload": { "commentEntityPayload": {
                    "properties": {
                        "commentId": "c1",
                        "publishedTime": "2 days ago (edited)",
                        "content": {
                            "content": "1:05 the best part",
                            "commandRuns": [{ "onTap": { "innertubeCommand": {
                                "watchEndpoint": { "videoId": "vid", "startTimeSeconds": 65 }
                            } } }]
                        }
                    },
                    "author": {
                        "channelId": "UC1",
                        "displayName": "@someone",
                        "avatarThumbnailUrl": "https://yt3.ggpht.com/face",
                        "isCreator": true
                    },
                    "toolbar": { "likeCountNotliked": "8.1K", "replyCount": "3" }
                } } },
                { "entityKey": "k2", "payload": { "commentEntityPayload": {
                    "properties": {
                        "commentId": "c2",
                        "content": {
                            "content": "see the other one",
                            "commandRuns": [{ "onTap": { "innertubeCommand": {
                                "watchEndpoint": { "videoId": "other", "startTimeSeconds": 12 }
                            } } }]
                        }
                    },
                    "author": { "displayName": "@else", "avatarThumbnailUrl": "http://plain" },
                    "toolbar": { "replyCount": "2" }
                } } }
            ] } }
        })
    }

    #[test]
    fn reads_a_page_of_comments() {
        let read = read(&page(), "vid");
        assert_eq!(read.len(), 2);
        let first = &read[0];
        assert_eq!(first.id, "c1");
        assert_eq!(first.author.name, "@someone");
        assert_eq!(first.at, Some(Duration::from_secs(65)));
        assert_eq!(first.likes, Some(8_100));
        assert!(first.by_artist);
        assert_eq!(first.reply_count, 3);
        assert_eq!(first.thread.as_deref(), Some("replies-1"));
        assert!(first.posted.is_some());
        // a moment of another video is no moment of this song, and a reply count with no way
        // to read the replies counts none
        let second = &read[1];
        assert_eq!(second.at, None);
        assert_eq!(second.reply_count, 0);
        assert_eq!(second.author.avatar, None);
        assert_eq!(further(&page()).as_deref(), Some("page-2"));
    }

    #[test]
    fn finds_where_the_comments_start() {
        let watch = json!({ "contents": { "itemSectionRenderer": {
            "sectionIdentifier": SECTION,
            "contents": [{ "continuationItemRenderer": { "continuationEndpoint": {
                "continuationCommand": { "token": "first" } } } }]
        } } });
        assert_eq!(section(&watch).as_deref(), Some("first"));
        assert_eq!(section(&json!({})), None);
    }

    /// Answers the watch page and the first page of comments as the web client does, and holds
    /// the request for any later page open until it is dropped, which it notes.
    struct Stalled {
        asked: std::sync::Mutex<Vec<Value>>,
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
    impl Ask for Stalled {
        async fn next(&self, body: Value) -> Result<Value> {
            self.asked.lock().unwrap().push(body.clone());
            if body["videoId"] == "vid" {
                return Ok(json!({ "contents": { "itemSectionRenderer": {
                    "sectionIdentifier": SECTION,
                    "contents": [{ "continuationItemRenderer": { "continuationEndpoint": {
                        "continuationCommand": { "token": "first" } } } }]
                } } }));
            }
            if body["continuation"] == "first" {
                return Ok(page());
            }
            let _held = Dropped(self.dropped.clone());
            futures::future::pending::<()>().await;
            unreachable!()
        }
    }

    impl Stalled {
        fn asked(&self) -> usize {
            self.asked.lock().unwrap().len()
        }
    }

    /// Lets every task that can run do so.
    async fn settle() {
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn reads_only_the_pages_asked_for_and_stops_a_dropped_request() {
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let api = Arc::new(Stalled {
            asked: Default::default(),
            dropped: dropped.clone(),
        });
        let mut pages = comments(api.clone(), "vid".into()).await.unwrap();
        settle().await;
        assert_eq!(
            api.asked(),
            1,
            "only the watch page is read before a page is asked"
        );
        let first = pages.next().await.unwrap().unwrap();
        assert_eq!(first.items.len(), 2);
        settle().await;
        assert_eq!(api.asked(), 2, "no page is read ahead");

        // the reader goes away while the second page is on its way
        let reading = tokio::spawn(async move { pages.next().await.map(|page| page.is_ok()) });
        while api.asked() < 3 {
            settle().await;
        }
        assert_eq!(api.asked.lock().unwrap()[2]["continuation"], "page-2");
        reading.abort();
        assert!(reading.await.unwrap_err().is_cancelled());
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
        settle().await;
        assert_eq!(api.asked(), 3, "nothing more is asked");
    }

    #[tokio::test]
    async fn replies_wait_for_their_reader_too() {
        let api = Arc::new(Stalled {
            asked: Default::default(),
            dropped: Default::default(),
        });
        let mut replies = pages(api.clone(), Some("first".into()), "vid".into());
        settle().await;
        assert_eq!(api.asked(), 0);
        assert!(replies.next().await.unwrap().is_ok());
        settle().await;
        assert_eq!(api.asked(), 1);
        drop(replies);
        settle().await;
        assert_eq!(api.asked(), 1);
    }

    #[test]
    fn reads_shortened_counts_and_ages() {
        assert_eq!(count("16"), Some(16));
        assert_eq!(count("1.2M"), Some(1_200_000));
        assert_eq!(count("1,234"), Some(1_234));
        assert_eq!(count(""), None);
        assert!(posted("7 years ago").is_some());
        assert_eq!(posted("yesterday"), None);
    }
}
