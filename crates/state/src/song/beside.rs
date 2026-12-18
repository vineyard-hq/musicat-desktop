//! What a song's own page on its service shows beside the song: what its uploader wrote, its
//! waveform with the comments pinned along it, its first comments and its top fans. None of it
//! is part of the page the catalog keeps, since it changes with every listen and comment, so it
//! is read each time the page opens. A part that fails leaves the rest of the page as it is.

use std::rc::Rc;
use std::sync::Arc;

use futures::StreamExt as _;
use gpui::Context;
use music::features::{CommentPages, Comments, GuestCatalog, SongPages};
use music::{Comment, Fans, SongNotes, Track, TrackId};

use super::{Reading, SongDetail};
use crate::{Network, Shelf};

/// How many of the song's comments the page shows ahead of the panel that lists them all.
const COMMENTS_SHOWN: usize = 3;
/// How many pages of comments the page reads at the most to find them, since replies fill a
/// page too.
const COMMENT_PAGES: usize = 3;

/// What the page shows beside the song, with the reads still out for it.
#[derive(Default)]
pub(super) struct Beside {
    notes: Option<SongNotes>,
    fans: Option<Fans>,
    waveform: Option<Rc<Vec<f32>>>,
    /// The comments pinned along the waveform, in the song's order.
    pinned: Rc<Vec<Comment>>,
    /// The first comments on the song, without their replies.
    comments: Rc<Vec<Comment>>,
    /// The read of the notes and the fans, which stand or fall apart within it.
    notes_read: Option<Reading>,
    /// The read of the waveform and of the comments pinned along it.
    waveform_read: Option<Reading>,
    comments_read: Option<Reading>,
    /// Whether hiding the page or going offline stopped a read, so it is read again on the way
    /// back.
    stopped: bool,
}

impl Beside {
    /// Whether any read is still out.
    fn reading(&self) -> bool {
        self.notes_read.is_some() || self.waveform_read.is_some() || self.comments_read.is_some()
    }

    /// Stops every read, its work on tokio included.
    fn stop(&mut self) {
        self.notes_read = None;
        self.waveform_read = None;
        self.comments_read = None;
    }
}

/// What reads the song's page on its service: its page and, where the service keeps them, its
/// comments.
struct Readers {
    pages: Arc<dyn SongPages>,
    comments: Option<Arc<dyn Comments>>,
}

impl SongDetail {
    /// What the song's uploader wrote about it, its tags and how many comments it has, once its
    /// service answered.
    pub fn notes(&self) -> Option<&SongNotes> {
        self.beside.notes.as_ref()
    }

    /// Who played the song the most, where its service ranks fans and its artist shows them.
    pub fn fans(&self) -> Option<&Fans> {
        self.beside.fans.as_ref()
    }

    /// How loud the open song is at evenly spaced moments from its start to its end, each from
    /// 0 to 1, where its service draws a waveform.
    pub fn waveform(&self) -> Option<&Rc<Vec<f32>>> {
        self.beside.waveform.as_ref()
    }

    /// Whether the open song's waveform is still being read, which only happens where its
    /// service draws one.
    pub fn waveform_loading(&self) -> bool {
        self.beside.waveform_read.is_some()
    }

    /// The comments pinned along the open song's waveform, in the song's order.
    pub fn pinned(&self) -> &Rc<Vec<Comment>> {
        &self.beside.pinned
    }

    /// The first comments on the open song, in the order its service ranks them and without
    /// their replies. Empty until they are read and where the service keeps no comments.
    pub fn comments(&self) -> &Rc<Vec<Comment>> {
        &self.beside.comments
    }

    /// Whether the first comments on the open song are still being read, which only happens
    /// where its service keeps comments.
    pub fn comments_loading(&self) -> bool {
        self.beside.comments_read.is_some()
    }

    /// What reads the open song's own page on its service: the public catalogue's, for an
    /// outside song of that service. A song of the account, a file or a station has none.
    fn readers(&self, cx: &Context<Self>) -> Option<Readers> {
        let Some(TrackId::Outside(song)) = self.id.as_ref() else {
            return None;
        };
        let guest = self
            .session
            .read(cx)
            .features_of(Shelf::Streaming)
            .get::<dyn GuestCatalog>()
            .filter(|guest| guest.service() == song.service)?;
        Some(Readers {
            pages: guest.song_pages()?,
            comments: guest.comments(),
        })
    }

    /// Reads what the open song's page on its service shows beside it. Reads still out are
    /// stopped first, and while the page is hidden or offline nothing is asked until it shows
    /// and the network is back.
    pub(super) fn read_beside(&mut self, cx: &mut Context<Self>) {
        self.beside.stop();
        let (Some(id), Some(track)) = (self.id.clone(), self.track().cloned()) else {
            return;
        };
        let Some(readers) = self.readers(cx) else {
            return;
        };
        if !self.gate.shown || Network::lost(cx) {
            self.beside.stopped = true;
            return;
        }
        self.beside.stopped = false;
        self.read_notes(&id, &track, readers.pages.clone(), cx);
        self.read_waveform(&id, &track, readers.pages, readers.comments.clone(), cx);
        if let Some(comments) = readers.comments {
            self.read_comments(&id, &track, comments, cx);
        }
        cx.notify();
    }

    /// Reads again what hiding the page or going offline cut short, once the page shows and the
    /// network is back.
    pub(super) fn resume_beside(&mut self, cx: &mut Context<Self>) {
        if self.gate.shown && self.page.is_some() && self.beside.stopped && !self.beside.reading() {
            self.read_beside(cx);
        }
    }

    /// Stops the reads still out, marking them to be read again.
    pub(super) fn stop_beside(&mut self, cx: &mut Context<Self>) {
        if self.beside.reading() {
            self.beside.stop();
            self.beside.stopped = true;
            cx.notify();
        }
    }

    /// Lets go of everything read beside the song, as leaving it does.
    pub(super) fn clear_beside(&mut self) {
        self.beside = Beside::default();
    }

    fn read_notes(
        &mut self,
        id: &TrackId,
        track: &Track,
        pages: Arc<dyn SongPages>,
        cx: &mut Context<Self>,
    ) {
        let (held, song) = (id.clone(), track.clone());
        self.beside.notes_read = Some(Reading::start(
            &self.io,
            async move { tokio::join!(pages.notes(&song), pages.fans(&song)) },
            move |this: &mut Self, (notes, fans), cx| {
                if this.id.as_ref() != Some(&held) {
                    return;
                }
                this.beside.notes_read = None;
                match notes {
                    Ok(notes) => this.beside.notes = Some(notes),
                    Err(error) => this.beside_failed("the song's notes", &error, cx),
                }
                match fans {
                    Ok(fans) => this.beside.fans = fans.filter(|fans| !fans.is_empty()),
                    Err(error) => this.beside_failed("the song's fans", &error, cx),
                }
                cx.notify();
            },
            cx,
        ));
    }

    fn read_waveform(
        &mut self,
        id: &TrackId,
        track: &Track,
        pages: Arc<dyn SongPages>,
        comments: Option<Arc<dyn Comments>>,
        cx: &mut Context<Self>,
    ) {
        let (held, song) = (id.clone(), track.clone());
        self.beside.waveform_read = Some(Reading::start(
            &self.io,
            async move {
                let pinned = async {
                    match comments {
                        Some(comments) => comments.timed_comments(&song).await,
                        None => Ok(None),
                    }
                };
                tokio::join!(pages.waveform(&song), pinned)
            },
            move |this: &mut Self, (levels, pinned), cx| {
                if this.id.as_ref() != Some(&held) {
                    return;
                }
                this.beside.waveform_read = None;
                match levels {
                    Ok(levels) => this.beside.waveform = levels.map(Rc::new),
                    Err(error) => this.beside_failed("the song's waveform", &error, cx),
                }
                match pinned {
                    Ok(pinned) => this.beside.pinned = Rc::new(pinned_along(pinned)),
                    Err(error) => this.beside_failed("the waveform's comments", &error, cx),
                }
                cx.notify();
            },
            cx,
        ));
    }

    fn read_comments(
        &mut self,
        id: &TrackId,
        track: &Track,
        comments: Arc<dyn Comments>,
        cx: &mut Context<Self>,
    ) {
        let (held, song) = (id.clone(), track.clone());
        self.beside.comments_read = Some(Reading::start(
            &self.io,
            async move {
                let pages = comments.comments(&song).await?;
                first_comments(pages).await
            },
            move |this: &mut Self, first, cx| {
                if this.id.as_ref() != Some(&held) {
                    return;
                }
                this.beside.comments_read = None;
                match first {
                    Ok(first) => this.beside.comments = Rc::new(first),
                    Err(error) => this.beside_failed("the song's comments", &error, cx),
                }
                cx.notify();
            },
            cx,
        ));
    }

    /// Notes that the read of `what` failed. A lost connection reads it again once the network
    /// is back, while a refusal from the service leaves that part out.
    fn beside_failed(&mut self, what: &str, error: &anyhow::Error, cx: &mut Context<Self>) {
        let reason = format!("{error:#}");
        log::warn!(
            "song: cannot read {what}: {}",
            music::trouble::log_category(error)
        );
        if music::trouble::offline(&reason) {
            self.beside.stopped = true;
            Network::failed(&reason, cx);
        }
    }
}

/// The first `COMMENTS_SHOWN` comments of `pages` that answer none, read from at most
/// `COMMENT_PAGES` pages. A later page that fails leaves what the earlier ones gave.
async fn first_comments(mut pages: CommentPages) -> anyhow::Result<Vec<Comment>> {
    let mut shown = Vec::new();
    for _ in 0..COMMENT_PAGES {
        let page = match pages.next().await {
            Some(Ok(page)) => page,
            None => break,
            Some(Err(error)) if !shown.is_empty() => {
                log::warn!(
                    "song: cannot read more of the song's comments: {}",
                    music::trouble::log_category(&error)
                );
                break;
            }
            Some(Err(error)) => return Err(error),
        };
        shown.extend(
            page.items
                .into_iter()
                .filter(|comment| comment.parent.is_none()),
        );
        if shown.len() >= COMMENTS_SHOWN {
            break;
        }
    }
    shown.truncate(COMMENTS_SHOWN);
    Ok(shown)
}

/// The comments a service pins along a song, those left at a moment in the song's order.
fn pinned_along(pinned: Option<Vec<Comment>>) -> Vec<Comment> {
    let mut pinned = pinned.unwrap_or_default();
    pinned.retain(|comment| comment.at.is_some());
    pinned.sort_by_key(|comment| comment.at);
    pinned
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use anyhow::anyhow;
    use music::Page;

    use super::*;

    fn comment(id: &str, parent: Option<&str>) -> Comment {
        Comment {
            id: id.to_owned(),
            parent: parent.map(str::to_owned),
            ..Comment::default()
        }
    }

    fn pages(read: Vec<anyhow::Result<Vec<Comment>>>) -> CommentPages {
        futures::stream::iter(
            read.into_iter()
                .map(|page| page.map(|items| Page { total: None, items })),
        )
        .boxed()
    }

    #[tokio::test]
    async fn the_first_comments_skip_replies_and_read_on_past_them() {
        let read = pages(vec![
            Ok(vec![comment("a", None), comment("a1", Some("a"))]),
            Ok(vec![comment("a2", Some("a"))]),
            Ok(vec![
                comment("b", None),
                comment("c", None),
                comment("d", None),
            ]),
            Ok(vec![comment("never", None)]),
        ]);
        let first = first_comments(read).await.unwrap();
        let ids: Vec<&str> = first.iter().map(|comment| comment.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
    }

    #[tokio::test]
    async fn a_later_page_that_fails_keeps_the_comments_read() {
        let read = pages(vec![Ok(vec![comment("a", None)]), Err(anyhow!("busy"))]);
        assert_eq!(first_comments(read).await.unwrap().len(), 1);
        let broken = pages(vec![Err(anyhow!("busy"))]);
        assert!(first_comments(broken).await.is_err());
        assert!(first_comments(pages(Vec::new())).await.unwrap().is_empty());
    }

    #[test]
    fn pinned_comments_keep_their_moments_in_order() {
        let at = |id: &str, seconds: Option<u64>| Comment {
            id: id.to_owned(),
            at: seconds.map(Duration::from_secs),
            ..Comment::default()
        };
        let pinned = pinned_along(Some(vec![
            at("late", Some(90)),
            at("none", None),
            at("early", Some(3)),
        ]));
        let ids: Vec<&str> = pinned.iter().map(|comment| comment.id.as_str()).collect();
        assert_eq!(ids, ["early", "late"]);
        assert!(pinned_along(None).is_empty());
    }
}
