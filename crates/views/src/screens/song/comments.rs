//! The first comments on a song, as its page shows them ahead of the panel that lists them all.

use std::rc::Rc;
use std::time::Duration;

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{AnyElement, App, ClickEvent, FontWeight, Pixels, SharedString, Window, div, relative};
use i18n::t;
use music::Comment;
use state::SongDetail;
use ui::InSet as _;
use ui::{ActiveTheme as _, Button, Skeleton, Text, clock, tabular};

use crate::chrome::comments::{age, author_face, inline, like_count};
use crate::shared::format;
use crate::shared::shelves::PagedHead;

/// How many lines of a comment show on the page. The panel shows all of it.
const LINES: usize = 3;
/// How much of the column the name and the words of each skeleton take while the first
/// comments are read.
const PENDING_NAME: f32 = 0.25;
const PENDING_WORDS: [f32; 3] = [0.6, 0.45, 0.7];
/// How much of its line a skeleton of text fills, as the letters of a line do.
const INK: f32 = 0.6;

type OnOpen = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;
type OnMoment = Rc<dyn Fn(Duration, &mut App)>;

/// The first comments on a song: who wrote each, at which moment of the song and how long ago,
/// how many liked it, and what it says. The button beside the title opens the comments panel
/// with all of them, where that panel can show this song's.
#[derive(IntoElement)]
pub(crate) struct CommentsPreview {
    /// The comments, none of them while they are still being read and skeletons hold their
    /// place.
    comments: Rc<Vec<Comment>>,
    /// How many comments the song has in all, once its provider counted them.
    total: Option<u64>,
    on_open: Option<OnOpen>,
    on_moment: Option<OnMoment>,
}

impl CommentsPreview {
    /// The comments of the song `detail` has open, their skeletons while they are still being
    /// read, or `None` once it is known that nobody left one or the provider keeps none.
    pub(crate) fn of(detail: &SongDetail) -> Option<Self> {
        let comments = detail.comments().clone();
        if comments.is_empty() && !detail.comments_loading() {
            return None;
        }
        Some(Self {
            comments,
            total: detail.notes().and_then(|notes| notes.comments),
            on_open: None,
            on_moment: None,
        })
    }

    /// Offers the button that shows every comment, which `on_open` does.
    pub(crate) fn on_open(
        mut self,
        on_open: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_open = Some(Box::new(on_open));
        self
    }

    /// Makes the moment a comment was left at play the song from there, through `on_moment`.
    pub(crate) fn on_moment(mut self, on_moment: impl Fn(Duration, &mut App) + 'static) -> Self {
        self.on_moment = Some(Rc::new(on_moment));
        self
    }
}

impl RenderOnce for CommentsPreview {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let count = self.comments.len();
        let pending = self.comments.is_empty();
        let rows: Vec<AnyElement> = match pending {
            true => PENDING_WORDS
                .into_iter()
                .map(|words| pending_row(words, window, cx))
                .collect(),
            false => self
                .comments
                .iter()
                .enumerate()
                .map(|(index, comment)| row(comment, index, self.on_moment.clone(), cx))
                .collect(),
        };
        let title = match self.total {
            Some(total) => {
                let shown = format::count(total);
                t!("song-comments-title", count = total, shown = shown.as_ref())
            }
            None => t!("comments-title"),
        };
        let open = self.on_open.filter(|_| !pending).map(|on_open| {
            Button::new("song-comments-all")
                .reachable()
                .label(t!("common-show-all"))
                .trailing("icons/chevron-right.svg")
                .small()
                .ghost()
                .on_click(on_open)
        });

        div()
            .id("song-comments")
            .role(Role::Group)
            .aria_label(t!("comments-title"))
            .flex()
            .flex_col()
            .min_w_0()
            .child(PagedHead::new("song-comments", title).action(open).pb_3())
            .child(
                div()
                    .id("song-comments-list")
                    .role(Role::List)
                    .when(!pending, |this| this.set_size(count))
                    .flex()
                    .flex_col()
                    .gap_4()
                    .children(rows),
            )
    }
}

/// The skeleton of one comment while the first ones are read: a face, a name and one line of
/// words filling `words` of the column, each as tall as the line it stands in for.
fn pending_row(words: f32, window: &Window, cx: &App) -> AnyElement {
    let theme = *cx.theme();
    let line = |size: Pixels, share: f32| {
        let tall = window
            .text_style()
            .line_height
            .to_pixels(size.into(), window.rem_size());
        div()
            .flex()
            .items_center()
            .h(window.pixel_snap(tall))
            .child(Skeleton::new().h(size * INK).w(relative(share)))
    };
    div()
        .flex()
        .gap_3()
        .min_w_0()
        .child(
            Skeleton::new()
                .circle()
                .flex_none()
                .size(theme.metrics.control_small),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(line(theme.text(Text::Small), PENDING_NAME))
                .child(line(theme.text(Text::Body), words)),
        )
        .into_any_element()
}

/// One comment, item `index` of the list: the face and name of whoever wrote it, the moment it
/// was left at, which plays the song from there, how long ago, and the start of what it says.
fn row(comment: &Comment, index: usize, on_moment: Option<OnMoment>, cx: &App) -> AnyElement {
    let theme = *cx.theme();
    let name = SharedString::from(comment.author.name.clone());
    let key = comment.id.as_str();
    let label = match comment.at.map(clock) {
        Some(time) => t!(
            "comments-row-at",
            name = name.as_str(),
            time = time.as_ref(),
            text = comment.body.as_str()
        ),
        None => t!(
            "comments-row",
            name = name.as_str(),
            text = comment.body.as_str()
        ),
    };
    let moment = comment.at.map(|at| {
        let time = clock(at);
        let id = SharedString::from(format!("song-comment-at-{key}"));
        match on_moment {
            Some(on_moment) => inline(
                Button::new(id)
                    .reachable()
                    .name(t!("comments-play-from", time = time.as_ref()))
                    .label(time)
                    .on_click(move |_, _, cx| on_moment(at, cx)),
                cx,
            )
            .into_any_element(),
            None => div()
                .flex_none()
                .font_features(tabular())
                .child(time)
                .into_any_element(),
        }
    });
    let written = age(comment.posted);

    div()
        .id(SharedString::from(format!("song-comment-{key}")))
        .role(Role::ListItem)
        .aria_label(label)
        .set_index(index)
        .flex()
        .gap_3()
        .min_w_0()
        .child(
            div()
                .flex_none()
                .child(author_face(comment, theme.metrics.control_small, cx)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .min_w_0()
                        .text_size(theme.text(Text::Small))
                        .text_color(theme.muted_foreground)
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(name),
                        )
                        .children(moment)
                        .when(!written.is_empty(), |this| {
                            this.child(div().flex_none().child(written))
                        })
                        .children(like_count(comment, cx)),
                )
                .child(
                    div()
                        .min_w_0()
                        .line_clamp(LINES)
                        .text_ellipsis()
                        .child(SharedString::from(comment.body.clone())),
                ),
        )
        .into_any_element()
}
