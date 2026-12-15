//! The dialog that edits who the profile says the listener is: the picture, the name, the handle
//! and the bio. Each field says what is wrong with it as soon as it is, and Save keeps the draft
//! on this computer for the account, since Musicat has nowhere else to store it yet.

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Focusable as _, PathPromptOptions, Pixels, Window, div};
use i18n::t;
use logic::profile::{BIO_MAX, Draft, DraftError, HANDLE_LEN, NAME_MAX};
use ui::{
    ActiveTheme as _, Avatar, Button, Field, Form, Initials, Label, Modal, SpokenLabel, Text,
};

use super::{Editing, ProfileView};

/// How wide the dialog stands, in covers.
const WIDTH: f32 = 3.2;
/// How large the picture stands in the dialog, in covers.
const PICTURE: f32 = 0.46;

impl ProfileView {
    /// The draft the editor's fields and picture hold now.
    fn draft(&self, cx: &App) -> Draft {
        Draft {
            name: self.name.read(cx).text().to_owned(),
            handle: self.handle.read(cx).text().to_owned(),
            bio: self.bio.read(cx).text().to_owned(),
            picture: self
                .editing
                .as_ref()
                .and_then(|editing| editing.picture.clone()),
        }
    }

    /// Opens the editor on what the account kept, or on its own name and picture.
    pub(super) fn start_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(account) = self.account(cx) else {
            return;
        };
        let draft = self.kept(cx).saved.unwrap_or_else(|| Draft {
            name: account.display_name.clone(),
            handle: String::new(),
            bio: String::new(),
            picture: account.avatar,
        });
        for (input, text) in [
            (&self.name, draft.name),
            (&self.handle, draft.handle),
            (&self.bio, draft.bio),
        ] {
            input.update(cx, |input, cx| input.set_text(text, cx));
        }
        self.editing = Some(Editing {
            picture: draft.picture,
        });
        self.popovers.close();
        let target = self.name.read(cx).focus_handle(cx);
        self.focus.take(&target, window, cx);
        cx.notify();
    }

    fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing = None;
        self.picking = None;
        self.focus.release(window, cx);
        cx.notify();
    }

    /// Keeps the draft on this computer for the account, once every field is right.
    fn save_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.is_none() {
            return;
        }
        let draft = self.draft(cx);
        // Save stands disabled while a field is wrong, and the field says why, so Enter does
        // nothing more
        if !draft.errors().is_empty() {
            return;
        }
        let draft = draft.tidied();
        self.keep(cx, |kept| kept.saved = Some(draft));
        self.cancel_edit(window, cx);
    }

    /// Asks for a picture on this computer for the editor's draft.
    fn choose_picture(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            ..Default::default()
        });
        self.picking = Some(cx.spawn(async move |this, cx| {
            let picked = match receiver.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                _ => None,
            };
            this.update(cx, |this, cx| {
                if let (Some(path), Some(editing)) = (picked, this.editing.as_mut()) {
                    editing.picture = Some(format!("file://{}", path.display()));
                }
                this.picking = None;
                cx.notify();
            })
            .ok();
        }));
    }

    /// The editor's dialog while it is open: the picture with the buttons that change it, the
    /// fields with how much of each is used and what is wrong with it, then Cancel and Save.
    pub(super) fn editor(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.editing.is_none() {
            // a visit that started afresh put the editor away without a handler to hand focus back
            self.focus.leave(window, cx);
            return div().into_any_element();
        }
        let theme = *cx.theme();
        let draft = self.draft(cx);
        // every field says what is wrong with it as soon as it is, a blank name included, so a
        // disabled Save always has its reason in view
        let errors = draft.errors();
        let has = |error: DraftError| errors.contains(&error);
        let name_error = match (has(DraftError::NameEmpty), has(DraftError::NameLong)) {
            (true, _) => Some(t!("profile-edit-name-empty")),
            (_, true) => Some(t!("profile-edit-name-long", max = NAME_MAX)),
            _ => None,
        };
        let handle_error =
            has(DraftError::HandleInvalid).then(|| t!("profile-edit-handle-invalid"));
        let bio_error =
            has(DraftError::BioLong).then(|| t!("profile-edit-bio-long", max = BIO_MAX));

        let picture = div()
            .flex()
            .items_center()
            .gap(theme.metrics.pad * 2.)
            .child(portrait(&draft, theme.metrics.cover * PICTURE, cx))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        Button::new("profile-edit-picture")
                            .outline()
                            .small()
                            .icon("icons/image.svg")
                            .label(t!("profile-edit-picture"))
                            .disabled(self.picking.is_some())
                            .on_click(cx.listener(|this, _, _, cx| this.choose_picture(cx))),
                    )
                    .child(
                        Button::new("profile-edit-picture-remove")
                            .ghost()
                            .small()
                            .label(t!("profile-edit-picture-remove"))
                            .disabled(draft.picture.is_none())
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(editing) = this.editing.as_mut() {
                                    editing.picture = None;
                                }
                                cx.notify();
                            })),
                    ),
            );

        Modal::new("profile-edit-dialog", t!("profile-edit-title"))
            .focus(self.focus.handle())
            .w(theme.metrics.cover * WIDTH)
            .detail(t!("profile-edit-local-note"))
            .close_button()
            .child(picture)
            .child(
                Form::new("profile-form")
                    .field(
                        Field::new(&self.name, cx)
                            .label(t!("profile-edit-name"))
                            .aside(used(
                                "profile-edit-name-count",
                                draft.name.trim().chars().count(),
                                NAME_MAX,
                                cx,
                            ))
                            .error(name_error),
                    )
                    .field(
                        Field::new(&self.handle, cx)
                            .label(t!("profile-edit-handle"))
                            // counted as the draft keeps it, so it agrees with what is wrong
                            .aside(used(
                                "profile-edit-handle-count",
                                draft.tidied().handle.chars().count(),
                                *HANDLE_LEN.end(),
                                cx,
                            ))
                            .error(handle_error),
                    )
                    .field(
                        Field::new(&self.bio, cx)
                            .label(t!("profile-edit-bio"))
                            .aside(used(
                                "profile-edit-bio-count",
                                draft.bio.trim().chars().count(),
                                BIO_MAX,
                                cx,
                            ))
                            .error(bio_error),
                    ),
            )
            .action(
                Button::new("profile-edit-cancel")
                    .ghost()
                    .label(t!("common-cancel"))
                    .on_click(cx.listener(|this, _, window, cx| this.cancel_edit(window, cx))),
            )
            .action(
                Button::new("profile-edit-save")
                    .primary()
                    .label(t!("profile-edit-save"))
                    .disabled(!errors.is_empty())
                    .on_click(cx.listener(|this, _, window, cx| this.save_edit(window, cx))),
            )
            .on_dismiss(cx.listener(|this, _, window, cx| this.cancel_edit(window, cx)))
            .on_submit(cx.listener(|this, _, window, cx| this.save_edit(window, cx)))
            .into_any_element()
    }
}

/// The draft's picture, or the letters of its name until it has one.
fn portrait(draft: &Draft, size: Pixels, cx: &App) -> AnyElement {
    match &draft.picture {
        Some(picture) => Avatar::new(Some(picture.clone()))
            .size(size)
            .into_any_element(),
        None => Initials::new(draft.name.clone(), size)
            .text_color(cx.theme().foreground)
            .into_any_element(),
    }
}

/// How much of a field is used, at the end of its label's line.
fn used(id: &'static str, count: usize, max: usize, cx: &App) -> SpokenLabel {
    let theme = cx.theme();
    Label::new(t!("profile-edit-count", count = count, max = max))
        .spoken(id)
        .text_color(theme.muted_foreground)
        .text_size(theme.text(Text::Small))
}
