//! The Members panel of the right sidebar: who is in the listen-together session the listener is in, with
//! the session's code, the way out of it, and the faces drawn for session members.
//! `state::Listening` answers everything, and this only draws it.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Div, ElementId, Entity, FontWeight, Hsla, Pixels, Render,
    SharedString, Window, div, px, rgb, svg,
};
use i18n::t;
use music::Contributor;
use router::{Destination, Link as _};
use state::{Listening, Musicat, RoomMember};
use ui::{
    ActiveTheme as _, Avatar, Button, Glowing as _, Label, Perch, Text, Theme, Tipped as _, snapped,
};

use crate::chrome::session;

/// How many faces the summary shows before it counts the rest.
const FACES: usize = 6;
/// The ring round the face of whoever queued the song playing now, and the gap between it and
/// the face. Every face keeps the room for one, so the names line up whoever is ringed.
const PICK_RING: Pixels = px(1.5);
const PICK_GAP: Pixels = px(1.5);
/// How much of a face the next one covers in a row, and the gap before the overflow count, both
/// as parts of a face's width.
const FACE_OVERLAP: f32 = 0.5;
const FACE_GAP: f32 = 0.15;
/// The ring round each face that parts it from the one it covers.
const RING: Pixels = px(1.);
/// The colours a person without a picture is drawn in, picked by their id. A person keeps their
/// colour whatever the theme is, so these are literals and never theme tokens.
const FACE_COLORS: [u32; 8] = [
    0x509bf5, 0xaf2896, 0xe8115b, 0xff6437, 0xf59b23, 0x27856a, 0x8d67ab, 0x1e90a0,
];
/// How much of a placeholder the person glyph fills, and how far darker than the colour it is.
const GLYPH: f32 = 0.6;
const GLYPH_SHADE: f32 = 0.45;
/// How tall a placeholder's initial stands, as a part of the face, and its colour, white on
/// every face colour whatever the theme is, so a literal like `FACE_COLORS`.
const INITIAL: f32 = 0.45;
const INITIAL_COLOR: u32 = 0xffffff;
/// How wide the face of whoever queued the playing song stands on the cover's corner, as a part
/// of the cover, how far past the corner it reaches, as a part of the face, and the ring in the
/// surface's colour that parts it from the cover.
const STAMP: f32 = 0.5;
const STAMP_REACH: f32 = 0.2;
const STAMP_RING: Pixels = px(1.5);

pub(crate) struct Members {
    listening: Entity<Listening>,
}

impl Members {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let listening = Musicat::global(cx).listening.clone();
        cx.observe(&listening, |_, _, cx| cx.notify()).detach();
        // the face of whoever queued the song playing now is ringed, so a new song redraws
        let playback = Musicat::global(cx).playback.clone();
        cx.observe(&playback, |_, _, cx| cx.notify()).detach();
        Self { listening }
    }

    /// The buttons under the faces: the session's code to copy and the way out.
    fn actions(&self, code: String, hosting: bool) -> Vec<Button> {
        let action = |id, icon, label| Button::new(id).ghost().small().icon(icon).label(label);
        let listening = self.listening.clone();
        vec![
            // the code itself stays off screen, where anyone looking could read it
            action("members-code", "icons/copy.svg", t!("devices-session-copy"))
                .on_click(move |_, _, cx| session::copy_code(&code, cx)),
            action(
                "members-leave",
                "icons/log-out.svg",
                match hosting {
                    true => t!("devices-session-end"),
                    false => t!("devices-session-leave"),
                },
            )
            .on_click(move |_, _, cx| listening.update(cx, |listening, cx| listening.leave(cx))),
        ]
    }
}

impl Render for Members {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.theme();
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .h(snapped(theme.metrics.header, window))
            // The title starts where the queue's section labels do.
            .pl_4()
            .pr_2()
            .child(Label::new(t!("members-title")).eyebrow());
        let root = div()
            .id("members")
            .role(Role::Complementary)
            .aria_label(t!("members-title"))
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .min_w_0()
            .child(header);

        let Some(room) = self.listening.read(cx).room().cloned() else {
            return root.child(
                Label::new(t!("members-empty"))
                    .vacant()
                    .spoken("members-empty")
                    .flex_1(),
            );
        };
        let reconnecting = self.listening.read(cx).reconnecting();
        let people = session::people(&room);
        let count = people.len();
        let status = match reconnecting {
            true => t!("devices-session-reconnecting"),
            false => t!("devices-session-people", count = count),
        };
        // whoever started the session may send anyone else out of it
        let hosting = room.hosting();
        let actions = self.actions(room.code.clone(), hosting);

        let listening = self.listening.clone();
        let picker = picked_by(cx).map(|added| added.id.clone());
        let ring = snapped(PICK_RING, window);
        let ring_gap = snapped(PICK_GAP, window);
        let rows = people.iter().enumerate().map(|(index, member)| {
            let picked = picker.as_deref() == Some(member.id.as_str());
            let you = room.is_you(member);
            let id = member.id.clone();
            // the listener reads as "You"
            let shown: SharedString = match you {
                true => t!("devices-jam-you"),
                false => SharedString::from(name(member).to_owned()),
            };
            let listening = listening.clone();
            div()
                .id(SharedString::from(format!("member-{}", member.id)))
                .role(Role::ListItem)
                .aria_label(shown.clone())
                .aria_position_in_set(index + 1)
                .aria_size_of_set(count)
                .when(picked, |this| this.aria_description(t!("members-picked")))
                .flex()
                .items_center()
                .gap_2()
                .h(theme.metrics.row)
                .px_2()
                .rounded(theme.radius)
                .child(
                    div()
                        .flex_none()
                        .p(ring_gap)
                        .rounded_full()
                        .border(ring)
                        .border_color(match picked {
                            true => theme.primary,
                            false => gpui::transparent_black(),
                        })
                        .child(face(member, theme.metrics.control_small)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(ui::ClippedText::new("name", shown)),
                )
                .when(picked, |this| {
                    this.child(
                        svg()
                            .flex_none()
                            .path(icons::path("icons/music.svg"))
                            .size(theme.text(Text::Small))
                            .text_color(theme.primary),
                    )
                })
                .when(member.host, |this| {
                    this.child(badge(
                        ("member-host", index),
                        t!("devices-jam-host"),
                        &theme,
                    ))
                })
                .when(hosting && !member.host && !you, |this| {
                    this.child(
                        // keyed under the member's own row, so the keyboard leaves with them
                        Button::new("member-remove")
                            .small()
                            .name(t!("devices-jam-remove-member", name = name(member)))
                            .label(t!("devices-jam-remove"))
                            .on_click(move |_, _, cx| {
                                listening.update(cx, |listening, cx| listening.kick(&id, cx))
                            }),
                    )
                })
                .glowed(theme.secondary_hover)
        });

        root.child(
            div()
                .flex()
                .flex_col()
                .flex_none()
                .items_center()
                .gap_2()
                .p_3()
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .id("members-faces")
                        .role(Role::Label)
                        .aria_value(status.clone())
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_1()
                        .max_w_full()
                        .child(faces(&people, FACES, theme.metrics.control, window, &theme))
                        .child(
                            div()
                                .max_w_full()
                                .truncate()
                                .text_size(theme.text(Text::Small))
                                .text_color(theme.muted_foreground)
                                .child(ui::ClippedText::new("status", status)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_center()
                        .gap_1()
                        .children(actions),
                ),
        )
        .child(
            div()
                .id("members-list")
                .role(Role::List)
                .aria_label(t!("members-title"))
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p_2()
                .children(rows),
        )
    }
}

/// The people in the listen-together session the listener is in, the host first, or none.
pub(crate) fn gathered(cx: &App) -> Vec<RoomMember> {
    Musicat::global(cx)
        .listening
        .read(cx)
        .room()
        .map(session::people)
        .unwrap_or_default()
}

/// Who queued the song playing now, while the listener shares playback with someone else in a
/// listen-together session. Alone, the song is always the listener's own and names nobody.
pub(crate) fn picked_by(cx: &App) -> Option<Arc<Contributor>> {
    if gathered(cx).len() < 2 {
        return None;
    }
    Musicat::global(cx).playback.read(cx).shown_adder(cx)
}

/// The face of whoever queued a song, drawn as `face` draws them in the list of members, so the
/// same person keeps the same picture or colour everywhere.
pub(crate) fn adder_face(added: &Contributor, size: Pixels) -> AnyElement {
    portrait(&added.id, &added.name, added.avatar.as_ref(), size)
}

/// The face of whoever queued the playing song, on the bottom right corner of a cover `cover`
/// wide, ringed in `ring` so it stands apart from the art. It links to their profile and names
/// them on hover. The cover's box has to be `relative`.
pub(crate) fn stamp(
    id: &'static str,
    added: &Contributor,
    cover: Pixels,
    ring: Hsla,
    focus: Hsla,
    window: &Window,
) -> AnyElement {
    let face = snapped(cover * STAMP, window);
    let ring_width = snapped(STAMP_RING, window);
    let outer = face + ring_width * 2.;
    let reach = -snapped(face * STAMP_REACH, window);
    let name = t!("queue-added-by", name = added.name.as_str());
    div()
        .id(id)
        .absolute()
        .right(reach)
        .bottom(reach)
        .size(outer)
        .rounded_full()
        .border(ring_width)
        .border_color(ring)
        .focusable()
        .tab_stop(true)
        .focus_visible(move |style| style.border_color(focus))
        .bg(ring)
        .aria_label(name.clone())
        .link(Destination::User(added.id.clone().into()))
        .tip_label(name, Perch::Above)
        .child(adder_face(added, face))
        .into_any_element()
}

/// The first `limit` members' faces in a row at `size`, with how many more there are after them.
/// Each face half covers the one before it. The faces are placed by hand inside a box as wide as
/// they reach, since flex layout does not count a negative margin into its width and would let
/// the next element cover them. They stand from the box's left edge and step by one snapped
/// distance, so no face rounds to a different pixel than its neighbours.
pub(crate) fn faces(
    members: &[RoomMember],
    limit: usize,
    size: Pixels,
    window: &Window,
    theme: &Theme,
) -> Div {
    let shown = members.len().min(limit);
    let more = members.len().saturating_sub(limit);
    // every length is a whole number of device pixels, so the layout rounds nothing unevenly
    let size = snapped(size, window);
    let ring = snapped(RING, window);
    let outer = size + ring * 2.;
    let pitch = snapped(outer - size * FACE_OVERLAP, window);
    let last = shown.saturating_sub(1);
    let width = outer + pitch * last as f32;
    // a ring in the strip's colour keeps a face apart from the one it covers
    let ringed = |at: usize, face: AnyElement| {
        div()
            .absolute()
            .top_0()
            .left(pitch * at as f32)
            .size(outer)
            .rounded_full()
            .border(ring)
            .border_color(theme.popover)
            .child(face)
    };

    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(size * FACE_GAP)
        .child(
            div().relative().flex_none().w(width).h(outer).children(
                members
                    .iter()
                    .take(limit)
                    .enumerate()
                    .map(|(at, member)| ringed(at, face(member, size))),
            ),
        )
        .when(more > 0, |this| {
            this.child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .h(size)
                    .min_w(size)
                    .px_1()
                    .rounded_full()
                    .bg(theme.secondary)
                    .text_size(theme.text(Text::Tiny))
                    .text_color(theme.muted_foreground)
                    .child(t!("common-more-count", count = more)),
            )
        })
}

/// What to call `member`: their name, or the id the server knows them by when it gave none.
fn name(member: &RoomMember) -> &str {
    match member.name.is_empty() {
        true => &member.id,
        false => &member.name,
    }
}

/// A member's round picture at `size`, or while they have none the first letter of their name
/// on the colour their id picks, so two people without pictures still tell apart. A name with no
/// letter to show gets a person glyph instead.
fn face(member: &RoomMember, size: Pixels) -> AnyElement {
    portrait(&member.id, name(member), member.image.as_ref(), size)
}

/// The round picture behind `face` and `adder_face`, for the person `id` names.
fn portrait(id: &str, name: &str, image: Option<&String>, size: Pixels) -> AnyElement {
    if let Some(image) = image {
        return Avatar::new(Some(image.clone()))
            .size(size)
            .into_any_element();
    }
    let color = color_of(id);
    let glyph = Hsla {
        l: color.l * GLYPH_SHADE,
        ..color
    };
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(size)
        .rounded_full()
        .bg(color)
        .map(|this| match initial(name) {
            Some(letter) => this
                .text_size(size * INITIAL)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(INITIAL_COLOR))
                .child(letter),
            None => this.child(
                svg()
                    .path(icons::path("icons/user.svg"))
                    .size(size * GLYPH)
                    .text_color(glyph),
            ),
        })
        .into_any_element()
}

/// The capital of the first letter or digit in `name`, if it has one.
fn initial(name: &str) -> Option<SharedString> {
    let first = name.chars().find(|c| c.is_alphanumeric())?;
    Some(first.to_uppercase().collect::<String>().into())
}

/// The placeholder colour for the person `id` names, the same one on every launch.
fn color_of(id: &str) -> Hsla {
    let mut hasher = DefaultHasher::new();
    id.hash(&mut hasher);
    let at = (hasher.finish() % FACE_COLORS.len() as u64) as usize;
    rgb(FACE_COLORS[at]).into()
}

/// A small tag beside a member's name, which screen readers reach under `id`.
fn badge(id: impl Into<ElementId>, label: SharedString, theme: &Theme) -> impl IntoElement {
    Label::new(label)
        .spoken(id)
        .flex_none()
        .px_2()
        .py_0p5()
        .rounded_full()
        .bg(theme.muted)
        .text_size(theme.text(Text::Tiny))
        .text_color(theme.muted_foreground)
}
