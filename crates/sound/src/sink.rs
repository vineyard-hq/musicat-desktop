//! The output queue every engine feeds. A decoder runs on its own thread and hands finished
//! samples to `Paced`, which appends them to the shared rodio output and blocks the writer once
//! enough is queued. Nothing here decodes or reaches the network, so the audio thread never
//! waits on either.

use std::num::NonZero;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::Result;
use ardftsrc::RealtimeResampler;
use rodio::{ChannelCount, SampleRate, Source};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::audio::{Chain, PublishedFormat};
use crate::equalizer;
use crate::output::{self, Output};

/// How many packets stay queued before a write blocks. This is what paces the decoder to real
/// time; deeper rides out network hiccups, but the decoder's position runs this far ahead of
/// what is heard.
const QUEUED_CHUNKS: usize = 26;
/// How many frames each piece of a flushed resampler tail is queued in.
const TAIL_FRAMES: usize = 1024;
/// How many played-out sample buffers are kept for the next packets. A clear retires the whole
/// queue at once, so this covers all of it and refilling after a seek allocates nothing.
const SPARES: usize = QUEUED_CHUNKS + 2;
/// How long a blocked write sleeps between looks at the queue.
const DRAIN_POLL: Duration = Duration::from_millis(10);
/// How often a watch looks for an output device to come back once none could be opened.
const WATCH_POLL: Duration = Duration::from_secs(1);
/// How many samples a chunk hands out before it adds them to the count of what was played. The
/// count is the position every report reads, so it lags by at most this, under a millisecond at
/// any rate a device runs at, for one atomic add where there was one per sample.
const REPORT_EVERY: u32 = 64;
/// How many bits of the played count hold the samples. The rest hold the generation they
/// belong to, as much of it as the published format carries.
const COUNT_BITS: u32 = 48;

/// What the cue does with the next write. It rides in an `AtomicU8`, so it converts at that
/// boundary and stays a type everywhere else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Admit {
    /// Writes pass through and nothing is reported.
    Open,
    /// A clear was asked for and the engine has not announced the new track or position yet,
    /// so every write is still the old one and is dropped.
    Cleared,
    /// The engine announced the new track or position; the next write is its first audio.
    Armed,
}

impl Admit {
    fn of(value: u8) -> Self {
        match value {
            1 => Self::Cleared,
            2 => Self::Armed,
            _ => Self::Open,
        }
    }
}

/// The output device went away, another one is wanted, or its rate changed. The engine reopens
/// rather than carrying on into silence or into a conversion.
#[derive(Debug)]
pub struct Gone;

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "audio output changed")
    }
}

impl std::error::Error for Gone {}

/// The queue's link to the event stream. `clear` retires every packet queued so far and refuses
/// the ones a decoder still writes from the old position, so the old audio stops when the user
/// acts. `arm` lets writes through again and has the first one reported, which is how a provider
/// marks audio from the new track or position rather than a decoder merely being ready.
#[derive(Clone)]
pub struct Cue {
    state: Arc<AtomicU8>,
    generation: Arc<AtomicU32>,
    /// Samples that have reached the output since the last clear, taken in batches of
    /// `REPORT_EVERY` and whatever a chunk has left when it ends. The generation they belong to
    /// sits above them in the same word, so whether a chunk may still add to the count is
    /// settled by the same update that adds. Read it through `played`, add to it through
    /// `credit`.
    played: Arc<AtomicU64>,
    written: UnboundedSender<u32>,
}

impl Cue {
    pub fn new() -> (Self, UnboundedReceiver<u32>) {
        let (written, receiver) = unbounded_channel();
        let cue = Self {
            state: Arc::default(),
            generation: Arc::default(),
            played: Arc::default(),
            written,
        };
        (cue, receiver)
    }

    /// Moves the queue on a generation. Every chunk from before ends at its next sample, and
    /// nothing here touches rodio's own bookkeeping, which does not survive a clear that races
    /// a chunk ending on its own. The refusal goes up before the generation moves, so a write
    /// that sees the new generation also sees that it is refused.
    pub fn clear(&self) {
        self.state.store(Admit::Cleared as u8, Ordering::Relaxed);
        let generation = self
            .generation
            .fetch_add(1, Ordering::Release)
            .wrapping_add(1);
        // Two clears can race, and the count has to end up under the later generation whichever
        // gets here last, so it only ever moves on.
        let _ = self
            .played
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |tally| {
                newer(generation, tally).then(|| no_samples(generation))
            });
    }

    /// Lets writes through again and has the next one reported.
    pub fn arm(&self) {
        self.state.store(Admit::Armed as u8, Ordering::Relaxed);
    }

    /// Paused output has no first write. Acknowledge the armed decoder once, without
    /// queuing samples or announcing it again when playback resumes.
    pub fn ready_while_paused(&self) {
        self.admit();
    }

    /// Whether a clear is still waiting for the engine to announce where it went.
    pub fn cleared(&self) -> bool {
        self.state() == Admit::Cleared
    }

    fn state(&self) -> Admit {
        Admit::of(self.state.load(Ordering::Relaxed))
    }

    /// Samples heard since the last clear, across every channel, short by fewer than
    /// `REPORT_EVERY` of the chunk playing. A chunk that has ended has handed in all of its own.
    pub fn played(&self) -> u64 {
        self.played.load(Ordering::Relaxed) & ((1 << COUNT_BITS) - 1)
    }

    /// Decides a write: refused after a clear, reported when armed, plain otherwise. A clear
    /// that lands during the armed write wins, since that packet predates the seek behind it.
    ///
    /// Returns the generation the write belongs to, read before the decision, so its chunks
    /// are retired by a clear that lands while the write is still being resampled and queued.
    fn admit(&self) -> Option<u32> {
        let born = self.generation();
        match self.state() {
            Admit::Cleared => None,
            Admit::Armed => {
                let armed = self
                    .state
                    .compare_exchange(
                        Admit::Armed as u8,
                        Admit::Open as u8,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    )
                    .is_ok();
                if armed {
                    self.written.send(born).ok();
                }
                armed.then_some(born)
            }
            Admit::Open => Some(born),
        }
    }

    /// The generation the queue is on. Earlier ready notifications are obsolete.
    pub fn generation(&self) -> u32 {
        self.generation.load(Ordering::Acquire)
    }
}

/// A packet of interleaved samples at one rate, ready for the queue.
pub struct Packet {
    samples: Vec<f32>,
    channels: ChannelCount,
    rate: SampleRate,
}

/// Sample buffers that have played out, handed back to the decoder for its next packets, so
/// steady playback reuses the same few buffers instead of allocating one per packet. The output
/// callback only ever tries the lock, so it never waits on the decoder.
#[derive(Clone)]
struct Spares(Arc<Mutex<Vec<Vec<f32>>>>);

impl Spares {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Vec::with_capacity(SPARES))))
    }

    /// An empty buffer with room for `wanted` samples, a spare one when there is one.
    fn take(&self, wanted: usize) -> Vec<f32> {
        let spare = self.0.lock().unwrap_or_else(PoisonError::into_inner).pop();
        let mut buffer = spare.unwrap_or_default();
        buffer.clear();
        buffer.reserve(wanted);
        buffer
    }

    /// Keeps `buffer` for a later packet. It is freed instead when the lock is busy or enough
    /// are kept already, and keeping one never allocates, because the list is sized up front.
    fn keep(&self, buffer: Vec<f32>) {
        if let Ok(mut spares) = self.0.try_lock()
            && spares.len() < SPARES
            && buffer.capacity() > 0
        {
            spares.push(buffer);
        }
    }
}

/// One packet in the output queue, which ends once the cue moves on a generation and counts
/// itself out of `live` as it ends or drops. The last one out clears the published format, and
/// its buffer goes back to the spares when it drops.
///
/// It always ends on a whole frame. A clear can retire it between two samples of one, and the
/// chain behind the queue takes its samples frame by frame: the equalizer and the limiter keep a
/// state per channel, and the frame is what gets dealt out to the device's channels. So a chunk
/// cut inside a frame finishes it in silence rather than leave the chain half of one.
struct Chunk {
    samples: Vec<f32>,
    /// The next sample to hand out, counting the silence that finishes a frame cut short.
    at: usize,
    channels: ChannelCount,
    rate: SampleRate,
    /// Where the chunk announces its format to the chain as it starts playing.
    format: PublishedFormat,
    born: u32,
    generation: Arc<AtomicU32>,
    played: Arc<AtomicU64>,
    /// Samples handed out and not yet added to `played`.
    unreported: u32,
    live: Arc<AtomicUsize>,
    /// Whether the chunk still counts in `live`.
    queued: bool,
    spares: Spares,
    /// What the chunk is there to let out of the limiter, when it is silence queued for that
    /// rather than music.
    release: Option<Release>,
}

/// Why a chunk of silence was queued behind music: to push the last of that music out of the
/// limiter, which holds its lookahead back while it runs. Whether the limiter holds anything is
/// only known as the chunk starts to play, since the listener may switch the limiter while the
/// music ahead of it is still queued. So the chunk is always queued and stands down as it
/// starts when the limiter holds nothing, as if it had never been there.
enum Release {
    /// Behind the end of the queue. Its samples count as written and as played, however it
    /// ends, so whoever waits for the written samples to play waits until the end was heard and
    /// no longer when there was nothing to wait for. It also stands down once `followed`, when
    /// music of the same shape was queued behind it after all, which pushes the limiter itself.
    End { followed: Arc<AtomicBool> },
    /// Ahead of music with another channel count, which starts the limiter afresh. Its samples
    /// count as neither written nor played, so the music behind it starts where it was told to.
    Join,
}

impl Chunk {
    /// A chunk of `packet` for cue generation `born`, which a clear since retires.
    fn new(
        packet: Packet,
        born: u32,
        format: &PublishedFormat,
        cue: &Cue,
        live: &Arc<AtomicUsize>,
        spares: &Spares,
    ) -> Self {
        live.fetch_add(1, Ordering::Relaxed);
        Self {
            samples: packet.samples,
            at: 0,
            channels: packet.channels,
            rate: packet.rate,
            format: format.clone(),
            born,
            generation: cue.generation.clone(),
            played: cue.played.clone(),
            unreported: 0,
            live: live.clone(),
            queued: true,
            spares: spares.clone(),
            release: None,
        }
    }

    /// Whether a chunk of release silence has nothing to do: the limiter holds no music as the
    /// chunk starts, or music was queued behind the end it was to let out. That music may be
    /// queued while the chunk is playing, and the chunk then ends on a whole frame only. Nothing
    /// downstream fills up a frame cut short, so ending inside one would put every sample of the
    /// music behind it into the channel next to its own.
    fn stands_down(&self) -> bool {
        let idle = self.at == 0 && !self.format.held();
        match &self.release {
            None => false,
            Some(Release::End { followed }) => {
                let whole = self.at.is_multiple_of(usize::from(self.channels.get()));
                idle || (whole && followed.load(Ordering::Relaxed))
            }
            Some(Release::Join) => idle,
        }
    }

    /// How many samples of silence finish the frame the chunk is in, were it to end now. None
    /// on a whole frame.
    fn owed(&self) -> usize {
        let channels = usize::from(self.channels.get());
        self.at.next_multiple_of(channels) - self.at
    }

    /// How many samples of silence finish the last frame of a chunk that plays to its end,
    /// counted from wherever it is. None for a packet of whole frames, which every decoder and
    /// the resampler hand over.
    fn owed_at_the_end(&self) -> usize {
        let channels = usize::from(self.channels.get());
        let end = self.samples.len().max(self.at);
        end.next_multiple_of(channels) - end
    }

    /// Adds `samples` to the count of what was played, unless a clear has retired the chunk.
    /// The chunk's whole generation is compared first, since the count has room for sixteen bits
    /// of it only: a chunk left queued while the generation came all the way round would pass
    /// for current there. A clear that lands after this look and before the count is updated is
    /// what the count's own sixteen bits catch.
    fn hand_in(&self, samples: u64) {
        if self.generation.load(Ordering::Relaxed) == self.born {
            credit(&self.played, self.born, samples);
        }
    }

    /// Hands in what was played and counts the chunk out, once. What a retired chunk played
    /// belongs to the old position, whose count the clear has set back to zero, so it is dropped.
    fn end(&mut self) {
        let mut played = u64::from(std::mem::take(&mut self.unreported));
        let first = std::mem::replace(&mut self.queued, false);
        // the release behind the end counts in full, also the part of it that never played
        if first && matches!(self.release, Some(Release::End { .. })) {
            played += self.samples.len().saturating_sub(self.at) as u64;
        }
        if played > 0 {
            self.hand_in(played);
        }
        if first && self.live.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.format.clear();
        }
    }
}

impl Iterator for Chunk {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        let over = self.generation.load(Ordering::Relaxed) != self.born || self.stands_down();
        let Some(&sample) = self.samples.get(self.at).filter(|_| !over) else {
            if self.owed() > 0 {
                self.at += 1;
                return Some(0.);
            }
            self.end();
            return None;
        };
        if self.at == 0 {
            self.format.publish(self.rate, self.channels, self.born);
        }
        self.at += 1;
        if matches!(self.release, Some(Release::Join)) {
            return Some(sample);
        }
        self.unreported += 1;
        if self.unreported == REPORT_EVERY {
            self.unreported = 0;
            self.hand_in(u64::from(REPORT_EVERY));
        }
        Some(sample)
    }
}

impl Source for Chunk {
    /// What is left of the packet, and once a clear has retired it only what finishes the frame
    /// it was in. rodio reads the format again only where a span ends, so a span that ran on
    /// past this packet would play the next one in this one's channel count.
    ///
    /// Note a rodio bug: rodio's trait docs ask for the whole span, but its queue and mixer
    /// read this as what is left, so thats what we do here.
    ///
    /// TODO: When updating rodio, check if this behavior changed, and adjust this code accordingly.
    fn current_span_len(&self) -> Option<usize> {
        match self.generation.load(Ordering::Relaxed) == self.born && !self.stands_down() {
            true => Some(self.samples.len().saturating_sub(self.at) + self.owed_at_the_end()),
            false => Some(self.owed()),
        }
    }

    fn channels(&self) -> ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.rate
    }

    fn total_duration(&self) -> Option<Duration> {
        let nanos = 1_000_000_000u64.checked_mul(self.samples.len() as u64)?
            / u64::from(self.rate.get())
            / u64::from(self.channels.get());
        Some(Duration::from_nanos(nanos))
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        self.end();
        self.spares.keep(std::mem::take(&mut self.samples));
    }
}

/// The shared rodio output with a paced queue in front of it. A write blocks once enough is
/// queued, which keeps a decoder in step with playback. A write on an output that has to reopen
/// reports it gone; the output also says so on `changed` itself, playing or not.
pub struct Paced {
    output: Output,
    queue: Queue,
    changed: UnboundedSender<()>,
    transport: Arc<Mutex<Transport>>,
}

/// Pauses and plays a [`Paced`] output from another thread, at once, for a listener whose
/// pause cannot wait until the thread writing to it is free, as when that thread is blocked on
/// the network. Only the player stops, so what is queued stays queued and the count of what was
/// heard stands still. Each pause or play is numbered, and the writing thread applies one only
/// while it is still the latest, through [`Paced::pause_for`] and [`Paced::play_for`].
#[derive(Clone)]
pub struct Hush {
    player: Arc<rodio::Player>,
    transport: Arc<Mutex<Transport>>,
}

/// The listener's pauses and plays, as a [`Hush`] numbers them. Every change to the player that
/// depends on them happens under its lock, so an older command never undoes a newer one.
#[derive(Default)]
struct Transport {
    /// The number of the latest pause or play.
    issued: u64,
    /// Whether a pause holds the player that the writing thread has not taken over yet.
    hushed: bool,
    /// Whether the latest command was a pause.
    paused: bool,
}

/// What one player is fed, all at the device's rate already, so a pause or a clear acts on it at
/// once. A packet at another rate goes through the resampler, and one at the device's rate goes in
/// as it is.
struct Queue {
    player: Arc<rodio::Player>,
    /// Where every chunk appended to `player` publishes its format.
    format: PublishedFormat,
    /// The rate the device runs at.
    rate: u32,
    cue: Cue,
    /// Chunks appended and not yet played out or retired.
    live: Arc<AtomicUsize>,
    spares: Spares,
    /// ardftsrc at its good preset, for every packet that is not at the device's rate.
    resampler: RealtimeResampler,
    /// The cue generation the audio the resampler holds belongs to.
    generation: u32,
    /// Whether the player runs while the output is paused, only to let retired chunks out.
    draining: bool,
    /// The channel count of the music queued last, while nothing was queued yet to let out what
    /// the limiter holds of it. `None` once that was, and after a clear, which retires the music.
    tail: Option<ChannelCount>,
    /// The release queued behind the last end, with the channel count of that end, so music of
    /// the same shape queued behind it after all can tell it to stand down.
    released: Option<(ChannelCount, Arc<AtomicBool>)>,
}

impl Paced {
    /// Claims the output device, paused until the caller starts it.
    pub fn open(cue: Cue, chain: Chain, changed: UnboundedSender<()>) -> Result<Self> {
        let output = Output::open(chain, changed.clone())?;
        output.sink().pause();
        let queue = Queue::new(
            output.sink().clone(),
            output.format().clone(),
            output.rate(),
            cue,
        );
        Ok(Self {
            output,
            queue,
            changed,
            transport: Arc::default(),
        })
    }

    /// A handle that pauses and plays this output from another thread.
    pub fn hush(&self) -> Hush {
        Hush {
            player: self.queue.player.clone(),
            transport: self.transport.clone(),
        }
    }

    /// Runs `end`, which would end the track, unless the listener's latest command was a pause,
    /// when it waits for them to play again. It runs under the transport's lock, so a pause
    /// asked for meanwhile comes either before the check or after `end` is done.
    pub fn unless_held<R>(&self, end: impl FnOnce() -> R) -> Option<R> {
        let transport = lock(&self.transport);
        (!transport.paused).then(end)
    }

    /// Applies pause `seq` from a [`Hush`], unless a later pause or play has been asked for
    /// since. `acknowledge` runs first, under the same lock, and declining leaves the output as
    /// it is. `None` when the pause was superseded, otherwise whether it was applied. A `seq` of
    /// `None` is a pause no [`Hush`] numbered, which is always current.
    pub fn pause_for(
        &mut self,
        seq: Option<u64>,
        acknowledge: impl FnOnce() -> bool,
    ) -> Option<bool> {
        let transport = self.transport.clone();
        let mut transport = lock(&transport);
        if !transport.current(seq) {
            return None;
        }
        if !acknowledge() {
            return Some(false);
        }
        transport.hushed = false;
        self.pause();
        Some(true)
    }

    /// Applies play `seq` from a [`Hush`], unless a later pause or play has been asked for since,
    /// and then runs `acknowledge` under the same lock. When it declines, the output pauses again
    /// unless `playing` says it was playing already. `None` when the play was superseded,
    /// otherwise whether it was acknowledged. A `seq` of `None` is a play no [`Hush`] numbered,
    /// which still leaves a pending pause in place.
    pub fn play_for(
        &mut self,
        seq: Option<u64>,
        playing: bool,
        acknowledge: impl FnOnce() -> bool,
    ) -> Result<Option<bool>, Gone> {
        let transport = self.transport.clone();
        let mut transport = lock(&transport);
        if !transport.current(seq) {
            return Ok(None);
        }
        if seq.is_some() {
            transport.hushed = false;
        }
        self.start(transport.hushed)?;
        if acknowledge() {
            return Ok(Some(true));
        }
        if !playing {
            self.pause();
        }
        Ok(Some(false))
    }

    /// Plays the output, except while a pause from a [`Hush`] that is newer than this play holds
    /// the player, which then stays paused for that pause to be taken over.
    pub fn play(&mut self) -> Result<(), Gone> {
        let transport = self.transport.clone();
        let transport = lock(&transport);
        self.start(transport.hushed)
    }

    /// Starts the output, or leaves it untouched when `hushed`, since the newer pause holding the
    /// player must not let a single queued sample out. Only a play no [`Hush`] numbered comes
    /// here hushed: a seamless resume, whose output already plays, or the start of a track that
    /// pause is about to rest again. The play that lifts the hush wakes the output in turn.
    fn start(&mut self, hushed: bool) -> Result<(), Gone> {
        if self.output.failed() {
            return Err(self.disconnected());
        }
        if hushed {
            return Ok(());
        }
        self.queue.draining = false;
        self.output.play();
        // a stream that paused on a device the system no longer plays on retires as it wakes
        if self.output.failed() {
            return Err(self.disconnected());
        }
        Ok(())
    }

    /// Holds the output silent until `play`. After a clear nothing queued can sound any more, so
    /// the player runs on to let the retired chunks out, and its chain idles rather than
    /// filtering the silence of a paused player for as long as another engine plays. The first
    /// chunk queued after that pauses the player again.
    pub fn pause(&mut self) {
        match self.queue.cue.cleared() {
            true => {
                self.output.rest();
                self.queue.drain();
            }
            false => self.output.pause(),
        }
    }

    pub fn set_volume(&self, gain: f32) {
        self.output.set_volume(gain);
    }

    /// An empty sample buffer with room for `wanted` samples, for the next packet. It is one
    /// that has played out when there is one, so filling the queue in step with the output
    /// allocates nothing.
    pub fn buffer(&self, wanted: usize) -> Vec<f32> {
        self.queue.spares.take(wanted)
    }

    /// Queues one packet. A packet the cue refuses is dropped, so a decoder that has been
    /// retired makes no sound while it winds down. This never blocks: a caller with nothing
    /// else to do waits through `drain`, one with commands to answer waits through `full`.
    ///
    /// Returns how many samples, at the device's rate, it added to the queue. Resampling holds
    /// some audio back until more is written or `flush` lets it out, so that is not always the
    /// packet's length.
    pub fn write(&mut self, packet: Packet) -> Result<usize, Gone> {
        if self.output.failed() {
            return Err(self.disconnected());
        }
        Ok(self.queue.write(packet))
    }

    /// Whether the queue holds all it should, so the next packet can wait.
    pub fn full(&self) -> bool {
        self.queue.full()
    }

    /// Flush the resampler. This ends the stream, so it is for when nothing follows: the end of
    /// the queue, or a writer that stops.
    pub fn flush(&mut self) -> usize {
        let born = self.queue.cue.generation();
        self.queue.flush(born)
    }

    /// Lets out what the limiter holds of the music, the last few milliseconds while it runs, by
    /// queuing that much silence behind it. It is for the end of the queue, after `flush`. What
    /// it returns counts as written, so a caller that waits for the written samples to play
    /// waits until the end was heard. The silence plays only if the limiter holds music when the
    /// queue gets there. When it does not, it counts as played at once and nothing is heard of
    /// it, and the same goes once music of the same shape is written behind it after all.
    pub fn release(&mut self) -> usize {
        let born = self.queue.cue.generation();
        self.queue.release(born)
    }

    /// Samples already written that the resampler has yet to queue, at the device's rate. Added
    /// to what the writes returned, it is where the next write starts, to within a frame.
    pub fn held_back(&self) -> usize {
        self.queue.held_back()
    }

    /// The rate the device runs at. A packet at any other rate is resampled before it is heard.
    pub fn rate(&self) -> u32 {
        self.output.rate()
    }

    /// Has a direct output run at the rate a track made at `rate` Hz plays best at, as the track
    /// starts being heard, when following each track's rate is on. Every packet is resampled to
    /// the device's rate either way, so a device that refuses, or a shared one, changes nothing.
    pub fn follow_rate(&self, rate: u32) {
        output::follow_track_rate(rate);
    }

    /// The short wait between looks at the queue, for a writer that has to see the moment a
    /// given sample is heard, as at a gapless join.
    pub const fn poll() -> Duration {
        DRAIN_POLL
    }

    /// Tells the engine the output is gone.
    pub fn disconnected(&self) -> Gone {
        self.changed.send(()).ok();
        Gone
    }
}

impl Transport {
    /// Whether the pause or play numbered `seq` is still the latest. One no [`Hush`] numbered
    /// always is.
    fn current(&self, seq: Option<u64>) -> bool {
        seq.is_none_or(|seq| seq == self.issued)
    }
}

impl Hush {
    /// Pauses the player now, and answers the number the writing thread applies it under.
    pub fn hush(&self) -> u64 {
        let mut transport = lock(&self.transport);
        transport.issued += 1;
        transport.hushed = true;
        transport.paused = true;
        self.player.pause();
        transport.issued
    }

    /// Plays the player again if a pause the writing thread has not taken over still holds it,
    /// and answers the number the writing thread applies the play under. Once that thread has
    /// taken a pause over, the output is that thread's to resume.
    pub fn lift(&self) -> u64 {
        let mut transport = lock(&self.transport);
        transport.issued += 1;
        transport.paused = false;
        if std::mem::take(&mut transport.hushed) {
            self.player.play();
        }
        transport.issued
    }

    /// Lets go of every pause and play so far, for a stop or a new track, which the writing
    /// thread pauses or plays on its own. A pause or play still queued no longer applies.
    pub fn forget(&self) {
        let mut transport = lock(&self.transport);
        transport.issued += 1;
        transport.hushed = false;
        transport.paused = false;
    }

    /// A hush over a player no output plays, for a test of what pauses it.
    #[doc(hidden)]
    pub fn detached() -> Self {
        Self {
            player: Arc::new(rodio::Player::new().0),
            transport: Arc::default(),
        }
    }

    /// Whether the player is paused, for a test.
    #[doc(hidden)]
    pub fn paused(&self) -> bool {
        self.player.is_paused()
    }
}

impl Queue {
    /// A queue for `player`, whose chunks publish into `format`, on a device that runs at `rate`.
    fn new(player: Arc<rodio::Player>, format: PublishedFormat, rate: u32, cue: Cue) -> Self {
        // the input format is a placeholder: each packet starts a span in its own
        let config = ardftsrc::PRESET_GOOD
            .with_input_rate(rate as usize)
            .with_output_rate(rate as usize)
            .with_channels(2);
        // rodio refuses a zero rate when the output opens, so the config is always valid
        let resampler = RealtimeResampler::new(config)
            .expect("PRESET_GOOD at the device's non-zero rate, in stereo, is a valid config");
        let generation = cue.generation.load(Ordering::Relaxed);
        Self {
            player,
            format,
            rate,
            cue,
            live: Arc::default(),
            spares: Spares::new(),
            resampler,
            generation,
            draining: false,
            tail: None,
            released: None,
        }
    }

    /// Lets the player run while the output is paused, so the chunks a clear retired play out
    /// and the chain idles. The next chunk appended pauses it again, to wait for `play`.
    fn drain(&mut self) {
        self.player.play();
        self.draining = true;
    }

    /// `Paced::write` past the check on the output.
    fn write(&mut self, packet: Packet) -> usize {
        let Some(born) = self.cue.admit() else {
            self.spares.keep(packet.samples);
            return 0;
        };

        self.forget_cleared(born);
        let device = self.rate;
        let rate = packet.rate.get();
        if rate == device {
            // What the resampler holds of another rate goes first, as the span this packet
            // would have started lets it out, and then the packet itself, as it is.
            let tail = self.flush(born);
            return tail + self.append(packet, born);
        }
        let resampler = &mut self.resampler;
        let channels = usize::from(packet.channels.get());

        // pieces about as long as the packet, so a resampled queue paces like the packets did
        let frames = packet.samples.len() / channels;
        let piece = (frames as u64 * u64::from(device)).div_ceil(u64::from(rate)) as usize;
        let written = resampler.write_span(
            rate as usize,
            channels,
            packet.samples.iter().map(|&sample| f64::from(sample)),
        );
        // the resampler has copied what it needs, so the buffer goes round for the next packet
        self.spares.keep(packet.samples);
        if let Err(error) = written {
            log::error!("sink: cannot resample a packet: {error}");
            resampler.reset();
            return 0;
        }
        self.queue_ready(piece, born)
    }

    fn full(&self) -> bool {
        self.live.load(Ordering::Relaxed) > QUEUED_CHUNKS
    }

    /// `Paced::release`, for audio written in cue generation `born`: queues the silence that
    /// pushes the end of the music out of the limiter and returns how many samples that added.
    /// Without it the chain idles on an empty queue with the last few milliseconds still inside
    /// the limiter. Nothing is queued when no music was queued since the last time, or after a
    /// clear, which retired that music.
    fn release(&mut self, born: u32) -> usize {
        let Some(channels) = self.tail.take() else {
            return 0;
        };
        if self.cue.cleared() {
            return 0;
        }
        let followed = Arc::new(AtomicBool::new(false));
        let queued = self.silence(
            channels,
            born,
            Release::End {
                followed: followed.clone(),
            },
        );
        self.released = (queued > 0).then_some((channels, followed));
        queued
    }

    /// Queues the limiter's lookahead in silence with `channels` channels, as a chunk that plays
    /// only if the limiter holds music when its turn comes, and returns how many samples it is.
    fn silence(&mut self, channels: ChannelCount, born: u32, release: Release) -> usize {
        let wanted = equalizer::lookahead(self.rate) * usize::from(channels.get());
        let mut silence = self.spares.take(wanted);
        silence.resize(wanted, 0.);
        match packet(silence, channels.get(), self.rate) {
            Some(packet) => self.enqueue(packet, born, Some(release)),
            None => 0,
        }
    }

    /// `Paced::flush`, for audio written in cue generation `born`.
    fn flush(&mut self, born: u32) -> usize {
        self.forget_cleared(born);
        let resampler = &mut self.resampler;
        if resampler.is_empty() {
            return 0;
        }
        if self.cue.cleared() {
            resampler.reset();
            return 0;
        }
        if let Err(error) = resampler.finalize() {
            log::error!("sink: cannot flush the resampler: {error}");
            resampler.reset();
            return 0;
        }
        self.queue_ready(TAIL_FRAMES, born)
    }

    fn held_back(&self) -> usize {
        self.resampler.samples_outstanding()
    }

    /// Queues what the resampler has ready in pieces of `frames` frames, as audio of cue
    /// generation `born`, and returns how many samples that added. A partial piece waits for the
    /// next write (except the tail of a span, which is queued as it is).
    fn queue_ready(&mut self, frames: usize, born: u32) -> usize {
        let mut queued = 0;
        loop {
            let Some(span) = self.resampler.read_span(frames) else {
                return queued;
            };
            let (channels, rate) = (span.channels() as u16, span.sample_rate() as u32);
            let mut samples = self.spares.take(span.len());
            samples.extend(span.map(|sample| sample as f32));
            let Some(packet) = packet(samples, channels, rate) else {
                continue;
            };
            queued += self.append(packet, born);
        }
    }

    /// Puts `packet` on the player as one chunk of cue generation `born`, and returns how many
    /// samples it holds. Music with the channel count of the end before it pushes the limiter
    /// itself, so the release queued behind that end stands down. Music with another channel
    /// count than the chunk before it starts the limiter afresh, so what the limiter holds of
    /// that chunk is let out first, by silence that counts for nothing.
    fn append(&mut self, packet: Packet, born: u32) -> usize {
        if packet.samples.is_empty() {
            self.spares.keep(packet.samples);
            return 0;
        }
        if let Some((channels, followed)) = self.released.take()
            && channels == packet.channels
        {
            followed.store(true, Ordering::Relaxed);
        }
        if let Some(tail) = self.tail.filter(|tail| *tail != packet.channels) {
            self.silence(tail, born, Release::Join);
        }
        self.tail = Some(packet.channels);
        self.enqueue(packet, born, None)
    }

    /// Puts `packet` on the player as one chunk of cue generation `born`, music or the silence
    /// of a `release`, and returns how many samples it holds.
    fn enqueue(&mut self, packet: Packet, born: u32, release: Option<Release>) -> usize {
        let queued = packet.samples.len();
        if queued == 0 {
            self.spares.keep(packet.samples);
            return 0;
        }
        if std::mem::take(&mut self.draining) {
            self.player.pause();
        }
        let mut chunk = Chunk::new(
            packet,
            born,
            &self.format,
            &self.cue,
            &self.live,
            &self.spares,
        );
        chunk.release = release;
        self.player.append(chunk);
        queued
    }

    /// Drops what the resampler holds once audio of another cue generation, `born`, is written,
    /// since what it holds is then the old position, which is not heard. It goes by the write's
    /// own generation, so a write a clear overtakes leaves its audio to the next one to drop.
    fn forget_cleared(&mut self, born: u32) {
        if born == self.generation {
            return;
        }
        self.generation = born;
        self.resampler.reset();
        self.tail = None;
        self.released = None;
    }
}

/// Waits for an output device to come back and then tells `notify`, which the engine takes the
/// way it takes the device changing: it reopens the output and reloads where it was.
/// This is what an engine that could not open a device at all waits on. A machine whose only
/// device has gone, a Bluetooth headset that dropped its link, has nothing to reopen on and
/// nothing else asks the system again, so without the watch playback stays silent until the app
/// restarts. The watch ends when the engine listening on `notify` is gone, so the caller has to
/// keep that engine alive while it waits, and an engine's audio thread does that by staying up.
///
/// A device that is present is not enough: ALSA always names a default one, and without the
/// sound server's plugin it never opens. Reporting it anyway would restart the engine every poll,
/// so the watch waits until a stream actually opens.
pub fn watch_for_output(notify: UnboundedSender<()>) {
    std::thread::spawn(move || {
        while !notify.is_closed() {
            std::thread::sleep(WATCH_POLL);
            if !output::output_openable() {
                continue;
            }
            log::info!("sink: an output device is available again, reopening");
            notify.send(()).ok();
            return;
        }
    });
}

/// A packet of interleaved samples at one rate, ready for the queue. It takes the buffer over
/// rather than copying it, so a buffer from [`Paced::buffer`] goes round without allocating.
pub fn packet(samples: Vec<f32>, channels: u16, rate: u32) -> Option<Packet> {
    Some(Packet {
        samples,
        channels: NonZero::new(channels)?,
        rate: NonZero::new(rate)?,
    })
}

/// The played count of `generation` with nothing played yet.
fn no_samples(generation: u32) -> u64 {
    u64::from(generation as u16) << COUNT_BITS
}

/// Whether `generation` comes after the one the played count `tally` is kept under.
fn newer(generation: u32, tally: u64) -> bool {
    (generation as u16).wrapping_sub((tally >> COUNT_BITS) as u16) as i16 > 0
}

/// Adds `samples` to the `played` count on behalf of a chunk born in generation `born`, unless
/// a clear has moved the count on to another generation by now. The count is replaced only if
/// it is still the one that was looked at, so a clear that lands in between cannot have what
/// the old position played counted into the new one. The update is tried again when the count
/// changed meanwhile, which a competing clear ends at once by changing the generation. It takes
/// no lock: the audio thread calls it.
fn credit(played: &AtomicU64, born: u32, samples: u64) {
    let _ = played.try_update(Ordering::Relaxed, Ordering::Relaxed, |tally| {
        (tally >> COUNT_BITS == u64::from(born as u16)).then(|| tally + samples)
    });
}

/// Locks a mutex whose guarded value is still sound after a panic elsewhere.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{Meter, Volume};
    use crate::equalizer::{Curve, EqualizerWriter};
    use crate::spectrum::{Analyzer, Spectrum};

    /// A hush pauses the player at once and a lift plays it again, but only while the writing
    /// thread has not taken the pause over. Each command supersedes the ones before it, so the
    /// writing thread skips an older one rather than undo a newer one, and a stop or a new track
    /// supersedes them all.
    #[test]
    fn only_the_latest_pause_or_play_moves_the_player() {
        let hush = Hush::detached();
        hush.player.play();
        let paused = hush.hush();
        assert!(hush.paused());
        let played = hush.lift();
        assert!(!hush.paused());
        let transport = || lock(&hush.transport);
        assert!(!transport().current(Some(paused)));
        assert!(transport().current(Some(played)));
        assert!(transport().current(None));

        let paused = hush.hush();
        assert!(transport().paused);
        // the writing thread takes this pause over, so the output is its to resume
        transport().hushed = false;
        hush.lift();
        assert!(hush.paused());

        hush.forget();
        assert!(!transport().current(Some(paused)));
        assert!(!transport().paused);
    }

    /// A stereo track comes out the same whichever way the mono one before it stopped: on its
    /// own, or cut short by a skip with more of its packets still queued. A sample counted into
    /// the wrong frame carries the mono track's filter state into the stereo one.
    #[test]
    fn a_new_track_starts_on_a_fresh_frame() {
        let (cue, _) = Cue::new();
        let (live, spares) = (Arc::default(), Spares::new());
        let append =
            |player: &rodio::Player, format: &PublishedFormat, samples: &[f32], channels| {
                let packet = packet(samples.to_vec(), channels, 48_000).unwrap();
                player.append(Chunk::new(
                    packet,
                    cue.generation(),
                    format,
                    &cue,
                    &live,
                    &spares,
                ));
            };
        let tone = |i: usize| (i as f32 * 0.05).sin();
        let mono: Vec<f32> = (0..256).map(tone).collect();
        let stereo: Vec<f32> = (1..1_025).flat_map(|i| [tone(i), 0.]).collect();

        let (player, chain, format) = open();
        append(&player, &format, &stereo, 2);
        let alone: Vec<f32> = chain.take(stereo.len()).collect();

        let (player, chain, format) = open();
        append(&player, &format, &mono[..3], 1);
        append(&player, &format, &stereo, 2);
        // each of the three mono samples plays on both of the device's channels
        let ended: Vec<f32> = chain.skip(2 * 3).take(stereo.len()).collect();

        let (player, mut chain, format) = open();
        for _ in 0..3 {
            append(&player, &format, &mono, 1);
        }
        chain.by_ref().take(32).for_each(drop);
        cue.clear();
        append(&player, &format, &stereo, 2);
        let skipped: Vec<f32> = chain.take(stereo.len()).collect();

        for (case, heard) in [("ended", ended), ("skipped", skipped)] {
            assert!(
                heard == alone,
                "{case}: {:?} for {:?}",
                &heard[..6],
                &alone[..6]
            );
        }
    }

    #[test]
    fn a_late_first_write_cannot_confirm_a_newly_armed_seek() {
        let (cue, mut ready) = Cue::new();
        cue.arm();
        cue.admit();
        cue.clear();
        cue.arm();
        assert_ne!(ready.try_recv().unwrap(), cue.generation());
        cue.ready_while_paused();
        assert_eq!(ready.try_recv().unwrap(), cue.generation());
        cue.admit();
        assert!(ready.try_recv().is_err());
    }

    /// A track armed while the output is paused stays silent until it plays, even though the
    /// player runs on to let out what the clear retired, as it does while another output keeps
    /// the shared stream pulling.
    #[test]
    fn a_track_armed_while_paused_waits_for_play() {
        let (cue, _) = Cue::new();
        let (player, mut chain, format) = open();
        let player = Arc::new(player);
        let mut queue = Queue::new(player.clone(), format, 48_000, cue.clone());
        cue.clear();
        queue.drain();
        cue.arm();
        let tone: Vec<f32> = (1..=512)
            .flat_map(|i| [(i as f32 * 0.05).sin(); 2])
            .collect();
        queue.write(packet(tone, 2, 48_000).unwrap());

        let paused: Vec<f32> = chain.by_ref().take(256).collect();
        assert!(
            paused.iter().all(|sample| *sample == 0.),
            "heard {:?} while paused",
            &paused[..6]
        );
        player.play();
        assert!(chain.take(256).any(|sample| sample != 0.));
    }

    /// The end of the music comes out whole with the limiter on: the release queued behind it
    /// plays as silence that pushes it out of the lookahead, and whoever waits for the written
    /// samples to play waits until the end was heard.
    #[test]
    fn a_release_lets_out_the_end_the_limiter_held_back() {
        let (cue, mut queue, mut chain, _writer) = playing(true);
        let music = ending_on_a_click(1_000, 2);

        let written = queue.write(packet(music.clone(), 2, 48_000).unwrap())
            + queue.release(cue.generation());
        assert_eq!(written, music.len() + HELD);
        assert_eq!(queue.release(cue.generation()), 0);

        let heard: Vec<f32> = chain.by_ref().take(written).collect();
        assert!(heard[..HELD].iter().all(|sample| *sample == 0.));
        assert!(heard[HELD..] == music, "the end was lost");
        assert!(cue.played() < written as u64);
        assert!(chain.take(64).all(|sample| sample == 0.));
        assert_eq!(cue.played(), written as u64);
    }

    /// With the limiter off the release stands down as its turn comes: nothing is heard of it,
    /// and it counts as played on the sample after the music, as the end did before there was
    /// a limiter.
    #[test]
    fn a_release_adds_nothing_while_the_limiter_is_off() {
        let (cue, mut queue, mut chain, _writer) = playing(false);
        let music = ending_on_a_click(1_000, 2);

        let written = queue.write(packet(music.clone(), 2, 48_000).unwrap())
            + queue.release(cue.generation());
        let heard: Vec<f32> = chain.by_ref().take(music.len()).collect();
        assert!(heard == music);
        assert_eq!(chain.next(), Some(0.));
        assert_eq!(cue.played(), written as u64);
    }

    /// The listener switches the limiter on after the last of the music was written and its
    /// release queued, while that music is still waiting to play. The release goes by what the
    /// limiter holds when its turn comes, so the end still comes out.
    #[test]
    fn a_limiter_switched_on_after_the_last_write_still_lets_out_the_end() {
        let (cue, mut queue, mut chain, mut writer) = playing(false);
        let music = ending_on_a_click(4_800, 2);
        let written = queue.write(packet(music.clone(), 2, 48_000).unwrap())
            + queue.release(cue.generation());

        let early: Vec<f32> = chain.by_ref().take(2 * 1_000).collect();
        assert!(early == music[..2 * 1_000]);
        writer.set_limiter(true);
        let heard: Vec<f32> = chain.by_ref().take(written - 2 * 1_000).collect();
        // Once the fade over to the limiter is done, the music plays one lookahead late.
        let late = &heard[2 * 1_000..];
        assert!(late == &music[4 * 1_000 - HELD..], "the end was lost");
        assert_eq!(heard[heard.len() - 2..], [0.75, -0.75]);
    }

    /// The other way round: the limiter is switched off while the music it would have held is
    /// still queued. By the end it holds nothing, so the release stands down.
    #[test]
    fn a_limiter_switched_off_after_the_last_write_adds_no_silence() {
        let (cue, mut queue, mut chain, mut writer) = playing(true);
        let music = ending_on_a_click(4_800, 2);
        let written = queue.write(packet(music.clone(), 2, 48_000).unwrap())
            + queue.release(cue.generation());

        chain.by_ref().take(2 * 1_000).for_each(drop);
        writer.set_limiter(false);
        let heard: Vec<f32> = chain.by_ref().take(music.len() - 2 * 1_000).collect();
        // Fading back to the dry signal skips the lookahead, so the music ends where it would
        // without a limiter.
        assert_eq!(heard[heard.len() - 2..], [0.75, -0.75]);
        assert_eq!(chain.next(), Some(0.));
        assert_eq!(cue.played(), written as u64);
    }

    /// An end louder than full scale is turned down, not dropped.
    #[test]
    fn a_loud_end_is_limited_rather_than_lost() {
        let (cue, mut queue, chain, _writer) = playing(true);
        let mut music = ending_on_a_click(1_000, 2);
        let burst = music.len() - 2 * 48;
        for (at, sample) in music[burst..].iter_mut().enumerate() {
            *sample = if at % 4 < 2 { 2. } else { -2. };
        }

        let written = queue.write(packet(music.clone(), 2, 48_000).unwrap())
            + queue.release(cue.generation());
        let heard: Vec<f32> = chain.take(written).collect();
        let end = &heard[written - 2 * 48..];
        assert!(
            end.iter().all(|sample| (0.9..1.).contains(&sample.abs())),
            "{end:?}"
        );
    }

    /// A track with another channel count starts the limiter afresh, so what the limiter held
    /// of the track before it is let out first, by silence that counts for nothing: the new
    /// track is credited from its own first sample.
    #[test]
    fn a_change_of_channels_lets_out_the_end_of_the_track_before() {
        let (cue, mut queue, mut chain, _writer) = playing(true);
        let mono = ending_on_a_click(1_000, 1);
        let stereo = ending_on_a_click(1_000, 2);

        let joined = queue.write(packet(mono.clone(), 1, 48_000).unwrap())
            + queue.write(packet(stereo.clone(), 2, 48_000).unwrap());
        assert_eq!(joined, mono.len() + stereo.len());
        let written = joined + queue.release(cue.generation());

        // The mono track plays on both of the device's channels, so it takes twice its samples.
        let first: Vec<f32> = chain.by_ref().take(HELD + 2 * mono.len()).collect();
        assert!(first[HELD..] == on_both(&mono), "the mono end was lost");
        // The first of the stereo track is where the mono track's samples end.
        let second: Vec<f32> = chain.by_ref().take(HELD + stereo.len()).collect();
        assert!(second[..HELD].iter().all(|sample| *sample == 0.));
        assert!(second[HELD..] == stereo, "the stereo end was lost");
        chain.next();
        assert_eq!(cue.played(), written as u64);
    }

    /// With the limiter off a change of channels is as it was: nothing between the tracks.
    #[test]
    fn a_change_of_channels_adds_nothing_while_the_limiter_is_off() {
        let (cue, mut queue, mut chain, _writer) = playing(false);
        let mono = ending_on_a_click(1_000, 1);
        let stereo = ending_on_a_click(1_000, 2);
        queue.write(packet(mono.clone(), 1, 48_000).unwrap());
        queue.write(packet(stereo.clone(), 2, 48_000).unwrap());

        let heard: Vec<f32> = chain.by_ref().take(2 * mono.len() + 64).collect();
        assert!(heard[..2 * mono.len()] == on_both(&mono));
        assert!(heard[2 * mono.len()..] == stereo[..64]);
        assert_eq!(cue.played(), (mono.len() + 64) as u64);
    }

    /// Music of the same shape written behind an end after all pushes the limiter itself, so
    /// the release queued behind that end stands down and the two play without a gap.
    #[test]
    fn music_behind_an_end_plays_on_without_the_release() {
        let (cue, mut queue, mut chain, _writer) = playing(true);
        let (one, two) = (ending_on_a_click(1_000, 2), ending_on_a_click(700, 2));

        let written = queue.write(packet(one.clone(), 2, 48_000).unwrap())
            + queue.release(cue.generation())
            + queue.write(packet(two.clone(), 2, 48_000).unwrap())
            + queue.release(cue.generation());
        assert_eq!(written, one.len() + HELD + two.len() + HELD);

        let heard: Vec<f32> = chain.by_ref().take(HELD + one.len() + two.len()).collect();
        assert!(heard[HELD..HELD + one.len()] == one);
        assert!(
            heard[HELD + one.len()..] == two,
            "a gap behind the first end"
        );
        chain.next();
        assert_eq!(cue.played(), written as u64);
    }

    /// Music may be written behind an end while that end's release is already playing, between
    /// two samples of one frame. The release then finishes the frame before it stands down, so
    /// every channel of the music behind it stays in its own place.
    #[test]
    fn music_behind_a_release_under_way_keeps_its_channels() {
        for (channels, played) in [(2, 1), (2, 2), (6, 1), (6, 4), (6, 5)] {
            let held = 240 * channels;
            let (cue, mut queue, mut chain, _writer) = playing_to(true, channels as u16);
            let one = ending_on_a_click(1_000, channels);
            // Every channel plays at a level of its own, so a sample in the wrong one shows.
            let two: Vec<f32> = (1..=700)
                .flat_map(|i| {
                    let tone = (i as f32 * 0.05).sin();
                    (1..=channels).map(move |channel| tone * channel as f32 / 10.)
                })
                .collect();

            let mut written = queue.write(packet(one.clone(), channels as u16, 48_000).unwrap())
                + queue.release(cue.generation());
            // The whole of the first track and `played` samples of its release are pulled.
            let mut heard: Vec<f32> = chain.by_ref().take(one.len() + played).collect();
            written += queue.write(packet(two.clone(), channels as u16, 48_000).unwrap())
                + queue.release(cue.generation());
            heard.extend(chain.by_ref().take(written));

            // The release went on to the end of the frame it was in, and no further.
            let silence = played.next_multiple_of(channels);
            let start = held + one.len() + silence;
            assert!(heard[held..held + one.len()] == one);
            assert!(
                heard[start..start + two.len()] == two,
                "{channels} channels, {played} played: {:?} for {:?}",
                &heard[start..start + channels],
                &two[..channels]
            );
            assert_eq!(cue.played(), written as u64);
        }
    }

    /// A track ends with the limiter on, the listener switches it off while nothing plays, and
    /// another track starts. Nothing was going out to fade over from, so the new track plays as
    /// it is from its first sample.
    #[test]
    fn a_limiter_switched_off_while_idle_leaves_the_next_track_alone() {
        for cleared in [true, false] {
            let (cue, mut queue, mut chain, mut writer) = playing(true);
            let written = queue.write(packet(ending_on_a_click(1_000, 2), 2, 48_000).unwrap())
                + queue.release(cue.generation());
            chain.by_ref().take(written + 64).for_each(drop);

            writer.set_limiter(false);
            if cleared {
                cue.clear();
                cue.arm();
            }
            let next = ending_on_a_click(1_000, 2);
            queue.write(packet(next.clone(), 2, 48_000).unwrap());
            let heard: Vec<f32> = chain.by_ref().take(next.len()).collect();
            assert!(
                heard == next,
                "cleared {cleared}: {:?} for {:?}",
                &heard[..4],
                &next[..4]
            );
        }
    }

    /// And switched on while nothing plays, the next track starts limited, one lookahead late.
    #[test]
    fn a_limiter_switched_on_while_idle_limits_the_next_track_from_its_start() {
        for cleared in [true, false] {
            let (cue, mut queue, mut chain, mut writer) = playing(false);
            let written = queue.write(packet(ending_on_a_click(1_000, 2), 2, 48_000).unwrap())
                + queue.release(cue.generation());
            chain.by_ref().take(written + 64).for_each(drop);

            writer.set_limiter(true);
            if cleared {
                cue.clear();
                cue.arm();
            }
            let next = ending_on_a_click(1_000, 2);
            queue.write(packet(next.clone(), 2, 48_000).unwrap());
            let heard: Vec<f32> = chain.by_ref().take(next.len()).collect();
            assert!(heard[..HELD].iter().all(|sample| *sample == 0.));
            assert!(
                heard[HELD..] == next[..next.len() - HELD],
                "cleared {cleared}"
            );
        }
    }

    /// A clear retires what was queued, and with it what the limiter held, so a release after
    /// it adds no silence in front of the new position.
    #[test]
    fn a_clear_leaves_nothing_for_the_limiter_to_let_out() {
        let (cue, mut queue, _chain, _writer) = playing(true);
        queue.write(packet(ending_on_a_click(1_000, 2), 2, 48_000).unwrap());
        cue.clear();
        assert_eq!(queue.release(cue.generation()), 0);
        cue.arm();
        let next = ending_on_a_click(500, 2);
        assert_eq!(
            queue.write(packet(next.clone(), 2, 48_000).unwrap()),
            next.len()
        );
    }

    /// The samples of five milliseconds of stereo at 48 kHz, the limiter's lookahead.
    const HELD: usize = 2 * 240;

    /// A queue at 48 kHz and the chain it plays through at full volume, with a flat equalizer
    /// that is on and its limiter as given, and the writer that switches the limiter.
    fn playing(limiter: bool) -> (Cue, Queue, impl Iterator<Item = f32>, EqualizerWriter) {
        playing_to(limiter, 2)
    }

    /// The same to a device of `channels` channels.
    fn playing_to(
        limiter: bool,
        channels: u16,
    ) -> (Cue, Queue, impl Iterator<Item = f32>, EqualizerWriter) {
        let writer = EqualizerWriter::new(true, limiter, Curve::bands(&[]));
        let (cue, _) = Cue::new();
        let (player, chain, format) = through_to(writer.reader(), 1., channels);
        let queue = Queue::new(Arc::new(player), format, 48_000, cue.clone());
        (cue, queue, chain, writer)
    }

    /// A mono track as a stereo device plays it, every sample on both channels.
    fn on_both(mono: &[f32]) -> Vec<f32> {
        mono.iter().flat_map(|sample| [*sample; 2]).collect()
    }

    /// `frames` of a quiet tone in `channels` channels whose last frame is a click, the
    /// distinctive end a limiter that kept its lookahead would swallow.
    fn ending_on_a_click(frames: usize, channels: usize) -> Vec<f32> {
        let mut music: Vec<f32> = (1..=frames)
            .flat_map(|i| std::iter::repeat_n(0.25 * (i as f32 * 0.05).sin(), channels))
            .collect();
        let last = music.len() - channels;
        for (channel, sample) in music[last..].iter_mut().enumerate() {
            *sample = if channel % 2 == 0 { 0.75 } else { -0.75 };
        }
        music
    }

    /// A seek clears the cue whenever the listener acts, which can be while the audio thread is
    /// between the two samples of a frame. The audio after the seek still starts on a whole
    /// frame, every channel of it in its own place on a device with as many.
    #[test]
    fn a_clear_inside_a_frame_keeps_what_follows_in_its_channels() {
        for (channels, pulled) in [(2, 101), (2, 100), (6, 13), (6, 17), (6, 18)] {
            let (cue, _) = Cue::new();
            let (mut queue, mut device) = mixed(&cue, channels);
            // Every channel plays at a level of its own, so a sample in the wrong one shows.
            let music: Vec<f32> = (1..=2_000)
                .flat_map(|i| {
                    let tone = (i as f32 * 0.05).sin();
                    (1..=channels).map(move |channel| tone * f32::from(channel) / 8.)
                })
                .collect();

            queue.write(packet(music.clone(), channels, 48_000).unwrap());
            let mut heard: Vec<f32> = device.by_ref().take(pulled).collect();
            cue.clear();
            cue.arm();
            queue.write(packet(music.clone(), channels, 48_000).unwrap());
            heard.extend(device.by_ref().take(music.len()));

            // The frame the clear cut is finished in silence, and the new audio starts on the
            // next one, sample for sample.
            let after = pulled.next_multiple_of(usize::from(channels));
            assert!(heard[..pulled] == music[..pulled]);
            assert!(heard[pulled..after].iter().all(|sample| *sample == 0.));
            assert!(
                heard[after..] == music[..heard.len() - after],
                "{channels} channels, cleared after {pulled} samples"
            );
            // That silence counts for nothing: the position after the seek is the samples of
            // the new audio that played, reported in batches.
            let played = (heard.len() - after) as u64;
            assert!(cue.played() <= played && played - cue.played() < u64::from(REPORT_EVERY));
        }
    }

    /// The count of what was played keeps sixteen bits of the generation, so a chunk that sat
    /// in the queue while the generation came all the way round would look current to it. The
    /// chunk compares its whole generation before it hands anything in.
    #[test]
    fn a_chunk_from_a_whole_turn_of_generations_ago_adds_nothing() {
        let (cue, _) = Cue::new();
        let (live, spares) = (Arc::default(), Spares::new());
        let format = PublishedFormat::default();
        let samples = packet(vec![0.25; 256], 2, 48_000).unwrap();
        let mut chunk = Chunk::new(samples, cue.generation(), &format, &cue, &live, &spares);
        chunk.by_ref().take(10).for_each(drop);

        for _ in 0..=u32::from(u16::MAX) {
            cue.clear();
        }
        assert_eq!(cue.played.load(Ordering::Relaxed), no_samples(0));
        drop(chunk);
        assert_eq!(cue.played(), 0);
    }

    /// A stereo track that follows a mono one, with no seek in between, plays in its own
    /// channels. The mixer used to convert the mono track itself and lost its place in the frame
    /// when the stereo one took over, which played that track's left channel on the right.
    #[test]
    fn a_stereo_track_after_a_mono_one_keeps_its_channels() {
        for mono_frames in [255, 256, 300] {
            let (cue, _) = Cue::new();
            let (mut queue, mut device) = mixed(&cue, 2);
            queue.write(packet(vec![0.25; mono_frames], 1, 48_000).unwrap());
            let left_only: Vec<f32> = (0..2_048).flat_map(|_| [0.5, 0.]).collect();
            queue.write(packet(left_only.clone(), 2, 48_000).unwrap());

            let heard: Vec<f32> = device
                .by_ref()
                .take(2 * mono_frames + left_only.len())
                .collect();
            let (mono, stereo) = heard.split_at(2 * mono_frames);
            assert!(
                mono.chunks(2)
                    .all(|frame| frame[0] != 0. && frame[0] == frame[1])
            );
            assert!(
                stereo
                    .chunks(2)
                    .all(|frame| frame[0] != 0. && frame[1] == 0.),
                "after {mono_frames} mono frames"
            );
        }
    }

    /// A seek or skip can land between tracks of different channel counts, at any sample. What
    /// follows still plays in its own channels: the chain deals every frame out to the device
    /// itself, so the mixer never has a shape to get wrong.
    #[test]
    fn a_clear_between_channel_counts_keeps_what_follows_in_its_own() {
        // (device channels, old channels, new channels, samples the device pulled before the clear)
        for (device_channels, old, new, pulled) in [
            (2, 1, 2, 102),
            (2, 1, 2, 101),
            (6, 2, 6, 101),
            (2, 2, 1, 37),
            (2, 6, 2, 51),
            (2, 2, 6, 33),
        ] {
            let (cue, _) = Cue::new();
            let (mut queue, mut device) = mixed(&cue, device_channels);
            queue.write(packet(vec![0.25; 4_096 * usize::from(old)], old, 48_000).unwrap());
            let mut heard: Vec<f32> = device.by_ref().take(pulled).collect();
            cue.clear();
            cue.arm();
            // Sound in the first channel only, so a sample dealt to another one shows.
            let first_only: Vec<f32> = (0..2_048)
                .flat_map(|_| (0..new).map(|channel| if channel == 0 { 0.5 } else { 0. }))
                .collect();
            for _ in 0..4 {
                queue.write(packet(first_only.clone(), new, 48_000).unwrap());
            }

            // Framed from the device's first sample, as the device frames it.
            heard.extend(
                device
                    .by_ref()
                    .take(5 * 2_048 * usize::from(device_channels) - pulled),
            );
            let frames: Vec<&[f32]> = heard.chunks(usize::from(device_channels)).collect();
            // The old track plays at a quarter of full scale and the new one at half.
            let start = frames
                .iter()
                .position(|frame| frame.contains(&0.5))
                .expect("the new track plays");
            // A mono track plays on the device's first two channels, any other in its own.
            let sounding = match new {
                1 => 2,
                _ => 1,
            };
            let wrong = frames[start..start + 4 * 2_048].iter().position(|frame| {
                frame[..sounding].contains(&0.) || frame[sounding..].iter().any(|s| *s != 0.)
            });
            assert_eq!(
                wrong.map(|at| frames[start + at]),
                None,
                "{old} to {new} channels on {device_channels}, cleared after {pulled} samples"
            );
            assert!(
                heard[(start + 4 * 2_048) * usize::from(device_channels)..]
                    .iter()
                    .all(|sample| *sample == 0.)
            );
        }
    }

    /// A track at another rate than the device's is resampled as it is written, so the queue
    /// holds one rate only, also across a clear, and the track lasts as long as it should.
    #[test]
    fn a_clear_between_rates_keeps_what_follows_at_its_own() {
        let (cue, _) = Cue::new();
        let (mut queue, mut device) = mixed(&cue, 2);
        queue.write(packet(vec![0.; 2 * 4_096], 2, 48_000).unwrap());
        let mut heard: Vec<f32> = device.by_ref().take(101).collect();
        cue.clear();
        cue.arm();
        let frames = 8_192;
        let left_only: Vec<f32> = (0..frames).flat_map(|_| [0.5, 0.]).collect();
        let born = cue.generation();
        let written = queue.write(packet(left_only, 2, 24_000).unwrap()) + queue.flush(born);

        heard.extend(device.by_ref().take(2 * 3 * frames - 101));
        assert!(heard.chunks(2).all(|frame| frame[1] == 0.));
        // Half the rate lasts twice as long on the device, give or take the resampler's edges.
        let sounding = heard
            .chunks(2)
            .filter(|frame| frame[0].abs() > 0.01)
            .count();
        assert!(sounding.abs_diff(2 * frames) < 64, "{sounding} frames");
        assert!(
            (written / 2).abs_diff(2 * frames) < 64,
            "{written} samples written"
        );
    }

    /// The audio thread checks that its chunk is current and then hands in what it played. A
    /// clear that lands between the two has moved the count on, and the late batch is dropped
    /// rather than counted into the new position.
    #[test]
    fn a_count_from_before_a_clear_is_not_taken_for_the_new_position() {
        let (cue, _) = Cue::new();
        let born = cue.generation();
        credit(&cue.played, born, 64);
        assert_eq!(cue.played(), 64);

        cue.clear();
        credit(&cue.played, born, 64);
        assert_eq!(cue.played(), 0);
        credit(&cue.played, cue.generation(), 10);
        assert_eq!(cue.played(), 10);

        // Of two clears that race, the later generation keeps the count whichever lands last.
        let later = cue.generation() + 2;
        cue.played.store(no_samples(later), Ordering::Relaxed);
        assert!(!newer(later - 1, cue.played.load(Ordering::Relaxed)));
        assert!(newer(later + 1, cue.played.load(Ordering::Relaxed)));
        // The generation is kept as sixteen bits, and stays in order where they wrap round.
        assert!(newer(0x1_0000, no_samples(0xffff)));
        assert!(!newer(0xffff, no_samples(0x1_0000)));
    }

    /// A queue at 48 kHz, playing a flat chain at full volume into the mixer of a device with
    /// `channels` channels, and what that device is handed.
    fn mixed(cue: &Cue, channels: u16) -> (Queue, impl Iterator<Item = f32>) {
        let writer = EqualizerWriter::new(false, false, Curve::bands(&[]));
        let (player, chain, format) = through_to(writer.reader(), 1., channels);
        let rate = SampleRate::new(48_000).unwrap();
        let (mixer, device) = rodio::mixer::mixer(ChannelCount::new(channels).unwrap(), rate);
        mixer.add(chain);
        let queue = Queue::new(Arc::new(player), format, 48_000, cue.clone());
        (queue, device)
    }

    /// A player and the chain its queue plays through, as an output opens them.
    fn open() -> (
        rodio::Player,
        impl Source<Item = f32> + Send + 'static,
        PublishedFormat,
    ) {
        let writer = EqualizerWriter::new(true, false, Curve::bands(&[12.; 10]));
        through(writer.reader(), 0.5)
    }

    /// A player and the chain its queue plays through at `volume` to a stereo device, playing
    /// `equalizer`.
    fn through(
        equalizer: equalizer::Equalizer,
        volume: f32,
    ) -> (
        rodio::Player,
        impl Source<Item = f32> + Send + 'static,
        PublishedFormat,
    ) {
        through_to(equalizer, volume, 2)
    }

    /// A player and the chain its queue plays through at `volume` to a device of `channels`
    /// channels, playing `equalizer`.
    fn through_to(
        equalizer: equalizer::Equalizer,
        volume: f32,
        channels: u16,
    ) -> (
        rodio::Player,
        impl Source<Item = f32> + Send + 'static,
        PublishedFormat,
    ) {
        let (player, queue) = rodio::Player::new();
        let format = PublishedFormat::default();
        let chain = Chain {
            volume: Volume::new(volume),
            equalizer,
            spectrum: Spectrum::new(),
            meter: Meter::default(),
            analyzer: Analyzer::default(),
        };
        (
            player,
            chain.apply(
                queue,
                format.clone(),
                48_000,
                ChannelCount::new(channels).unwrap(),
                false,
            ),
            format,
        )
    }
}
