//! What a lyrics report says about the recording heard: where in it the listener was, and on
//! request which encoded file that was. Nothing here reaches the network or keeps the media
//! alive, so evidence taken from a track that has since been dropped answers nothing.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use ring::digest;
use sound::stream::{Plain, Stream, WeakStream};

/// The largest file a version is taken of. A track past it is refused rather than read.
pub const MOST_ENCODED: u64 = 128 * 1024 * 1024;
/// How much of the file one read takes, so the spool's lock is never held for long.
const PIECE: usize = 256 * 1024;

/// The encoded bytes of the track being heard, as playback opened them. It holds only a weak
/// handle, so it never keeps a download alive past the play that made it.
#[derive(Clone)]
pub struct EncodedAudio(Arc<WeakStream<Plain>>);

/// The recording heard at one moment, for a lyrics report. Taking it reads nothing; only
/// [`AudioEvidence::version`] reads the file, and only when asked.
#[derive(Clone)]
pub struct AudioEvidence {
    position: Duration,
    audio: EncodedAudio,
}

impl EncodedAudio {
    /// The bytes of `stream`, which must hold the file as served, unaltered by its body.
    pub fn stream(stream: &Stream<Plain>) -> Self {
        Self(Arc::new(stream.downgrade()))
    }

    /// Evidence of these bytes heard at `position`.
    pub fn heard_at(&self, position: Duration) -> AudioEvidence {
        AudioEvidence {
            position,
            audio: self.clone(),
        }
    }
}

impl fmt::Debug for EncodedAudio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EncodedAudio(..)")
    }
}

impl AudioEvidence {
    /// Where in the recording the listener was when the evidence was taken.
    pub fn position(&self) -> Duration {
        self.position
    }

    /// Wait for the existing transfer without prolonging it. Bound the wait at the call
    /// site and always check the result with version(), which also detects failed transfers.
    pub async fn finished(&self) {
        if let Some(mut stream) = self.audio.0.upgrade().map(|stream| stream.downgrade()) {
            stream.finished().await;
        }
    }

    /// The plain SHA-256 of the complete encoded file heard, read a piece at a time. It blocks,
    /// so call it off the UI and audio threads. `None` when the file is not all there intact,
    /// is empty, runs past [`MOST_ENCODED`] or is no longer held by playback.
    pub fn version(&self) -> Option<[u8; 32]> {
        version(&self.audio)
    }
}

impl fmt::Debug for AudioEvidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioEvidence")
            .field("position", &self.position)
            .finish_non_exhaustive()
    }
}

impl EncodedAudio {
    fn whole(&self) -> Option<u64> {
        let stream = self.0.upgrade()?;
        if !stream.done() || stream.failed().is_some() {
            return None;
        }
        let total = stream.total()?;
        stream
            .with(|_, spool| {
                let len = spool.len() as u64;
                (spool.start() == 0 && len == total).then_some(len)
            })
            .flatten()
    }

    fn read(&self, at: u64, out: &mut [u8]) -> Option<()> {
        let stream = self.0.upgrade()?;
        let at = usize::try_from(at).ok()?;
        stream
            .with(|_, spool| spool.read_at(at, out).ok())
            .flatten()
    }
}

/// Hashes all of `audio`, refusing it unless it is whole, non-empty, within [`MOST_ENCODED`]
/// and the same length once read.
fn version(audio: &EncodedAudio) -> Option<[u8; 32]> {
    let len = audio.whole()?;
    if len == 0 || len > MOST_ENCODED {
        return None;
    }
    let mut context = digest::Context::new(&digest::SHA256);
    let mut piece = vec![0; usize::try_from(len).ok()?.min(PIECE)];
    let mut at = 0;
    while at < len {
        let size = usize::try_from(len - at).ok()?.min(PIECE);
        let out = &mut piece[..size];
        audio.read(at, out)?;
        context.update(out);
        at += size as u64;
    }
    if audio.whole()? != len {
        return None;
    }
    context.finish().as_ref().try_into().ok()
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use anyhow::{Result, bail};
    use bytes::Bytes;
    use sound::stream::Source;

    use super::*;

    /// Chunks handed out in order, then an end or an error.
    struct Chunks(VecDeque<Bytes>, bool);

    impl Source for Chunks {
        async fn chunk(&mut self) -> Result<Option<Bytes>> {
            match (self.0.pop_front(), self.1) {
                (Some(chunk), _) => Ok(Some(chunk)),
                (None, false) => Ok(None),
                (None, true) => bail!("the connection dropped"),
            }
        }
    }

    fn sha256(bytes: &[u8]) -> [u8; 32] {
        digest::digest(&digest::SHA256, bytes)
            .as_ref()
            .try_into()
            .unwrap()
    }

    /// Bytes that differ from one place to the next, across several pieces.
    fn file(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|at| (at as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    #[tokio::test]
    async fn a_spooled_stream_is_versioned_only_once_whole_and_while_held() {
        let bytes = file(PIECE + 9, 3);
        let chunks = bytes.chunks(4096).map(Bytes::copy_from_slice).collect();
        let stream = Stream::pulling(Chunks(chunks, false), Some(bytes.len() as u64), Plain);
        let heard = EncodedAudio::stream(&stream).heard_at(Duration::from_secs(1));
        assert_eq!(heard.position(), Duration::from_secs(1));
        assert!(!format!("{heard:?}").contains("audio"));
        heard.finished().await;
        let hashed = tokio::task::spawn_blocking({
            let heard = heard.clone();
            move || heard.version()
        });
        assert_eq!(hashed.await.unwrap(), Some(sha256(&bytes)));
        drop(stream);
        assert_eq!(heard.version(), None);
    }

    #[tokio::test]
    async fn a_spooled_stream_that_broke_or_fell_short_has_no_version() {
        let bytes = file(8192, 4);
        let broken = Stream::pulling(
            Chunks(VecDeque::from([Bytes::copy_from_slice(&bytes)]), true),
            None,
            Plain,
        );
        broken.finished().await;
        assert_eq!(
            EncodedAudio::stream(&broken)
                .heard_at(Duration::ZERO)
                .version(),
            None
        );

        let short = Stream::pulling(
            Chunks(VecDeque::from([Bytes::copy_from_slice(&bytes)]), false),
            Some(bytes.len() as u64 + 1),
            Plain,
        );
        short.finished().await;
        assert_eq!(
            EncodedAudio::stream(&short)
                .heard_at(Duration::ZERO)
                .version(),
            None
        );
    }
}
