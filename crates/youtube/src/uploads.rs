//! Keeps the listener's own uploads out of `ytmusic`'s swap of videos for catalogue songs and
//! out of its folding of one song's rows into one.

use std::collections::HashMap;

use ytmusic::dedup;

use crate::wire;

/// The listener's uploads taken out of a list, each with its place, while the rest of the list
/// goes through `YtMusic::swap_playable` or `YtMusic::resolve_videos`. `ytmusic` files an upload
/// as a video and would otherwise play a public recording with the same title and artist in its
/// place.
pub(crate) struct Uploads {
    kept: Vec<(usize, ytmusic::Track)>,
    len: usize,
}

impl Uploads {
    /// Takes the uploads out of `tracks` and returns them with the rows left to swap, in order.
    pub(crate) fn split(tracks: Vec<ytmusic::Track>) -> (Self, Vec<ytmusic::Track>) {
        let len = tracks.len();
        let mut kept = Vec::new();
        let mut rest = Vec::with_capacity(len);
        for (index, track) in tracks.into_iter().enumerate() {
            match wire::uploaded(&track) {
                true => kept.push((index, track)),
                false => rest.push(track),
            }
        }
        (Self { kept, len }, rest)
    }

    /// Puts the uploads back in their places among `swapped`, the rows `split` returned after
    /// the swap. A row the swap lost is left out, as the swap itself would.
    pub(crate) fn merge(self, swapped: Vec<ytmusic::Track>) -> Vec<ytmusic::Track> {
        let mut swapped = swapped.into_iter();
        let mut kept = self.kept.into_iter().peekable();
        let mut tracks = Vec::with_capacity(self.len);
        for index in 0..self.len {
            match kept.next_if(|(at, _)| *at == index) {
                Some((_, track)) => tracks.push(track),
                None => tracks.extend(swapped.next()),
            }
        }
        tracks
    }
}

/// `dedup::collapse` that leaves the listener's uploads in their places, since an upload is the
/// listener's own file and not another copy of the public song with its title and artist. Only a
/// repeat of the same upload folds into it. Each upload goes through the collapse as a stand-in
/// whose title spells its video id, which no other row shares, and comes back after it.
pub(crate) fn collapse(tracks: Vec<ytmusic::Track>) -> Vec<ytmusic::Track> {
    let mut uploads = HashMap::new();
    let tracks = tracks
        .into_iter()
        .map(|track| {
            let Some(id) = track.video_id.clone().filter(|_| wire::uploaded(&track)) else {
                return track;
            };
            let stand_in = ytmusic::Track {
                video_id: Some(id.clone()),
                // spelled in lowercase hex, since the collapse ignores case and ids do not
                title: id.bytes().map(|byte| format!("{byte:02x}")).collect(),
                ..ytmusic::Track::default()
            };
            uploads.entry(id).or_insert(track);
            stand_in
        })
        .collect();
    dedup::collapse(tracks)
        .into_iter()
        .map(
            |track| match track.video_id.as_ref().and_then(|id| uploads.remove(id)) {
                Some(upload) => upload,
                None => track,
            },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, artist_id: &str) -> ytmusic::Track {
        ytmusic::Track {
            video_id: Some(id.to_owned()),
            title: "Song".to_owned(),
            artists: vec![ytmusic::ArtistRef {
                name: "Artist".to_owned(),
                id: Some(artist_id.to_owned()),
                channel: false,
            }],
            kind: ytmusic::TrackKind::Video,
            ..ytmusic::Track::default()
        }
    }

    #[test]
    fn collapse_keeps_an_upload_beside_the_song_it_shares_a_name_with() {
        let upload = row("up1", "FEmusic_library_privately_owned_artist_detailb_abc");
        let song = ytmusic::Track {
            kind: ytmusic::TrackKind::Song,
            ..row("song1", "UC1")
        };
        let video = row("vid1", "UC1");
        let tracks = vec![video, upload.clone(), song, upload];

        let ids: Vec<_> = collapse(tracks)
            .into_iter()
            .map(|track| track.video_id)
            .collect();
        assert_eq!(ids, [Some("song1".to_owned()), Some("up1".to_owned())]);
    }

    #[test]
    fn uploads_skip_the_swap_and_keep_their_place() {
        let upload = row("up1", "FEmusic_library_privately_owned_artist_detailb_abc");
        let tracks = vec![row("vid1", "UC1"), upload, row("vid2", "UC2")];

        let (uploads, rest) = Uploads::split(tracks);
        let ids: Vec<_> = rest.iter().map(|track| track.video_id.clone()).collect();
        assert_eq!(ids, [Some("vid1".to_owned()), Some("vid2".to_owned())]);

        let swapped = rest
            .into_iter()
            .map(|track| ytmusic::Track {
                video_id: track.video_id.map(|id| format!("song-{id}")),
                kind: ytmusic::TrackKind::Song,
                ..track
            })
            .collect();
        let merged: Vec<_> = uploads
            .merge(swapped)
            .into_iter()
            .map(|track| track.video_id)
            .collect();
        assert_eq!(
            merged,
            [
                Some("song-vid1".to_owned()),
                Some("up1".to_owned()),
                Some("song-vid2".to_owned()),
            ]
        );
    }
}
