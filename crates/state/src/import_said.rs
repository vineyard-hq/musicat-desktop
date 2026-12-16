//! What each import's progress line last announced, so a line drawn anew stays quiet.

use std::collections::HashMap;

use gpui::{App, AppContext as _, Context, Entity, EntityId, Global, SharedString};
use music::ItemId;

use crate::{Musicat, SessionEvent};

/// The stage each import under way last announced to screen readers, and the line that said
/// it. Every progress line is a live node that announces as it appears, so without this a line
/// drawn again, as the library switches between Grid and List or the playlist's page opens,
/// would say the same stage once more. An import's record goes when the import does, and every
/// record when the account signs out.
#[derive(Default)]
pub struct ImportSaid {
    said: HashMap<ItemId, Said>,
}

/// The words a line announced for an import, and which line it was.
struct Said {
    words: SharedString,
    by: EntityId,
}

/// Holds the one `ImportSaid` of the app, made the first time a line asks for it.
struct GlobalImportSaid(Entity<ImportSaid>);

impl Global for GlobalImportSaid {}

impl ImportSaid {
    /// The app's record, made on first use, after which it forgets every import that ends.
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(said) = cx.try_global::<GlobalImportSaid>() {
            return said.0.clone();
        }
        let imports = Musicat::global(cx).imports.clone();
        let session = Musicat::global(cx).session.clone();
        let said = cx.new(|cx: &mut Context<Self>| {
            cx.subscribe(&session, |said: &mut Self, _, event, _| {
                if matches!(event, SessionEvent::SignedOut) {
                    said.said.clear();
                }
            })
            .detach();
            cx.observe(&imports, |said: &mut Self, imports, cx| {
                let imports = imports.read(cx);
                said.said
                    .retain(|playlist, _| imports.progress(playlist).is_some());
            })
            .detach();
            Self::default()
        });
        cx.set_global(GlobalImportSaid(said.clone()));
        said
    }

    /// Whether the line `by` announces `words` for the import into `playlist`: the first line to
    /// say a stage does, and keeps doing while it shows, and any other line showing that stage
    /// stays quiet. A new stage is announced once, by whichever line comes to it first.
    pub fn speaks(&mut self, playlist: &ItemId, words: &SharedString, by: EntityId) -> bool {
        match self.said.get(playlist) {
            Some(said) if said.words == *words => said.by == by,
            _ => {
                self.said.insert(
                    playlist.clone(),
                    Said {
                        words: words.clone(),
                        by,
                    },
                );
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(id: u64) -> EntityId {
        EntityId::from(id)
    }

    #[test]
    fn a_line_drawn_anew_keeps_quiet_about_a_stage_already_said() {
        let mut said = ImportSaid::default();
        let playlist = ItemId::provider("road-trip");
        let importing = SharedString::from("Importing songs");

        // the tile's line says it, and goes on drawing live while it shows
        assert!(said.speaks(&playlist, &importing, line(1)));
        assert!(said.speaks(&playlist, &importing, line(1)));
        // the row drawn after a switch to List view, or the playlist's page, does not
        assert!(!said.speaks(&playlist, &importing, line(2)));
    }

    #[test]
    fn a_new_stage_is_said_once_by_the_line_showing() {
        let mut said = ImportSaid::default();
        let playlist = ItemId::provider("road-trip");
        let importing = SharedString::from("Importing songs");
        let waiting = SharedString::from("Waiting for another import to finish");

        assert!(said.speaks(&playlist, &importing, line(1)));
        assert!(said.speaks(&playlist, &waiting, line(2)));
        assert!(!said.speaks(&playlist, &waiting, line(1)));
        // another import keeps its own record
        let other = ItemId::provider("gym");
        assert!(said.speaks(&other, &waiting, line(1)));
    }
}
