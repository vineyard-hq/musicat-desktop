//! The WebSocket to the listen together server, run on tokio. Requests go in through a channel and
//! replies come out of another, so the entity never touches the socket itself. Both channels are
//! bounded: a server that floods the app, or an app that cannot keep up, loses the link and
//! reconnects to a fresh copy of the room rather than growing without end.

use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures::{SinkExt as _, StreamExt as _};
use tokio::sync::mpsc::{self, Receiver, Sender, error::TrySendError};
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use super::wire::{Reply, Request};
use crate::Io;

/// How often the server's clock is asked for. It also keeps the connection from going idle,
/// which the server hangs up on after a minute.
const PING: Duration = Duration::from_secs(5);
/// How many pings go out quickly once connected, so the clock is read well before playback is
/// first brought in step, and how far apart they are.
const BURST: u32 = 10;
const BURST_GAP: Duration = Duration::from_millis(150);
/// How long connecting may take before it counts as out of reach.
const CONNECT: Duration = Duration::from_secs(10);
/// How long the server may stay silent, pongs included, before the link counts as lost. Pings
/// go out every `PING`, so a live server is never this quiet.
const SILENCE: Duration = Duration::from_secs(20);
/// How long one write may take before the link counts as lost.
const WRITE: Duration = Duration::from_secs(10);
/// How many requests and how many replies may wait at once.
const REQUESTS: usize = 64;
const REPLIES: usize = 256;
/// How many leaves, ends, kicks and resyncs may wait at once. They have a lane of their own, so
/// commands backed up behind a stalled write never crowd them out.
const CONTROL: usize = 8;
/// The largest frame read from the server, as the shared contract names it. A whole room of the
/// longest songs with a full session of members fits in it.
pub(super) const MAX_FRAME: usize = 1 << 20;
/// How long what the app sent last, such as a leave or an end, may take to go out once the app
/// let go of the link.
const CLOSE: Duration = Duration::from_secs(2);

/// What the link hears.
pub(crate) enum Heard {
    Reply(Box<Reply>),
    /// The connection could not be made or dropped. Nothing more comes after it.
    Lost,
}

/// An open link. Dropping it closes the socket once the requests already sent are written, and
/// a link dropped before it connected sends nothing at all.
pub(crate) struct Link {
    requests: Sender<Request>,
    control: Sender<Request>,
    /// Dropped with the link, which tells a connection still being made to give up.
    _alive: oneshot::Sender<()>,
    /// Answers once the connection is done with, its last requests written or given up on.
    finished: oneshot::Receiver<()>,
}

/// The channels the connection reads from and writes to.
struct Lanes {
    outgoing: Receiver<Request>,
    control: Receiver<Request>,
    heard: Sender<Heard>,
}

impl Link {
    /// Connects to `url` on tokio, introduces this app with `ticket`, then sends `first`. What the
    /// server answers comes out of the receiver, which ends with `Heard::Lost` when the socket
    /// goes.
    pub fn open(io: &Io, url: String, ticket: String, first: Request) -> (Self, Receiver<Heard>) {
        let (requests, outgoing) = mpsc::channel(REQUESTS);
        let (control, controls) = mpsc::channel(CONTROL);
        let (heard, incoming) = mpsc::channel(REPLIES);
        let (alive, cancelled) = oneshot::channel();
        let (done, finished) = oneshot::channel::<()>();
        let lanes = Lanes {
            outgoing,
            control: controls,
            heard,
        };
        io.spawn(async move {
            run(url, ticket, first, lanes, cancelled).await;
            drop(done);
        });
        let link = Self {
            requests,
            control,
            _alive: alive,
            finished,
        };
        (link, incoming)
    }

    /// Sends `request`, or says the link cannot take it, as when it is gone or backed up. A
    /// command waits behind the others; a leave, end, kick or resync goes on a lane of its own,
    /// ahead of them.
    pub fn send(&self, request: Request) -> bool {
        let lane = match request {
            Request::Command { .. } => &self.requests,
            _ => &self.control,
        };
        match lane.try_send(request) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                log::warn!("listening: requests are backed up");
                false
            }
            Err(TrySendError::Closed(_)) => false,
        }
    }

    /// Sends every command of `commands` or none of them: the lane takes the whole batch at once,
    /// or says it cannot, as when it is gone or has no room for all of them. A batch it refused
    /// never went out, so its edits are still the listener's to send.
    pub fn send_all(&self, commands: Vec<Request>) -> bool {
        if commands.is_empty() {
            return true;
        }
        match self.requests.try_reserve_many(commands.len()) {
            Ok(permits) => {
                for (permit, command) in permits.zip(commands) {
                    permit.send(command);
                }
                true
            }
            Err(TrySendError::Full(())) => {
                log::warn!("listening: requests are backed up");
                false
            }
            Err(TrySendError::Closed(())) => false,
        }
    }

    /// Lets go of the link and answers once what was sent last went out and the socket closed,
    /// or that was given up on.
    pub fn shut(self) -> impl Future<Output = ()> + use<> {
        let Self { finished, .. } = self;
        async move {
            finished.await.ok();
        }
    }
}

/// This client's clock in milliseconds since the Unix epoch. It is read once and runs on the
/// monotonic clock from there, so the system clock being set or slewed never moves it under the
/// offsets measured against the server.
pub(crate) fn now() -> u64 {
    static ORIGIN: OnceLock<(Instant, u64)> = OnceLock::new();
    let (start, epoch) = ORIGIN.get_or_init(|| {
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64);
        (Instant::now(), epoch)
    });
    epoch + start.elapsed().as_millis() as u64
}

/// Connects and serves the link, unless the app lets go of it first: a link dropped while it
/// connects, as on signing out, never sends its ticket or its first request.
async fn run(
    url: String,
    ticket: String,
    first: Request,
    lanes: Lanes,
    mut cancelled: oneshot::Receiver<()>,
) {
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME));
    let connect = tokio_tungstenite::connect_async_with_config(url.as_str(), Some(config), false);
    let connected = tokio::select! {
        biased;
        _ = &mut cancelled => return,
        connected = tokio::time::timeout(CONNECT, connect) => connected,
    };
    let socket = match connected {
        Ok(Ok((socket, _))) => socket,
        Ok(Err(error)) => {
            log::warn!("listening: cannot reach the server: {error}");
            lanes.heard.send(Heard::Lost).await.ok();
            return;
        }
        Err(_) => {
            log::warn!("listening: the server did not answer in time");
            lanes.heard.send(Heard::Lost).await.ok();
            return;
        }
    };
    let (mut sink, mut stream) = socket.split();
    if !matches!(
        cancelled.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ) {
        close(&mut sink, &mut stream).await;
        return;
    }
    let pending = vec![
        first,
        Request::Hello {
            version: super::wire::VERSION,
            ticket,
        },
    ];
    serve(sink, stream, pending, lanes).await;
}

/// Runs an open connection: writes `pending` from the back, then what the app sends, its
/// control requests first, and the pings, and hands what the server says to `heard` until either
/// side lets go.
async fn serve<W, R, E>(mut sink: W, mut stream: R, mut pending: Vec<Request>, lanes: Lanes)
where
    W: futures::Sink<Message> + Unpin,
    R: futures::Stream<Item = Result<Message, E>> + Unpin,
{
    let Lanes {
        mut outgoing,
        mut control,
        heard,
    } = lanes;
    let mut controlling = true;
    let mut ping = tokio::time::interval(BURST_GAP);
    let mut pinged = 0;
    let silence = tokio::time::sleep(SILENCE);
    tokio::pin!(silence);

    loop {
        let request = match pending.pop() {
            Some(request) => Some(request),
            None => tokio::select! {
                // what the app sends goes first, so a leave or an end is never lost to a frame
                // arriving at the same moment
                biased;
                request = control.recv(), if controlling => {
                    controlling = request.is_some();
                    request
                }
                request = outgoing.recv() => match request {
                    Some(request) => Some(request),
                    None => {
                        close(&mut sink, &mut stream).await;
                        return;
                    }
                },
                message = stream.next() => {
                    silence.as_mut().reset(tokio::time::Instant::now() + SILENCE);
                    match message {
                        Some(Ok(Message::Text(text))) => match serde_json::from_str(&text) {
                            Ok(reply) => match heard.try_send(Heard::Reply(Box::new(reply))) {
                                Ok(()) => {}
                                // the app let go of the link, and only what it sent last is
                                // left to deliver
                                Err(TrySendError::Closed(_)) => {
                                    let lanes = (&mut outgoing, &mut control);
                                    return finish(&mut sink, &mut stream, lanes).await;
                                }
                                // a full channel means the app cannot keep up, and the room is
                                // read afresh on reconnecting. The app may let go of the link
                                // while the loss waits to be heard, and what it sent last still
                                // goes out then.
                                Err(TrySendError::Full(_)) => {
                                    log::warn!("listening: replies are backed up");
                                    if heard.send(Heard::Lost).await.is_err() {
                                        let lanes = (&mut outgoing, &mut control);
                                        return finish(&mut sink, &mut stream, lanes).await;
                                    }
                                    return;
                                }
                            },
                            Err(error) => log::warn!("listening: unreadable reply: {error}"),
                        },
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                            heard.send(Heard::Lost).await.ok();
                            return;
                        }
                        Some(Ok(_)) => {}
                    }
                    None
                }
                () = &mut silence => {
                    log::warn!("listening: the server went quiet");
                    heard.send(Heard::Lost).await.ok();
                    return;
                }
                _ = ping.tick() => Some(Request::Ping { t: now() }),
            },
        };
        let Some(request) = request else {
            continue;
        };
        if matches!(request, Request::Ping { .. }) {
            pinged += 1;
            if pinged == BURST {
                ping = tokio::time::interval_at(tokio::time::Instant::now() + PING, PING);
            }
        }
        let text = match serde_json::to_string(&request) {
            Ok(text) => text,
            Err(error) => {
                log::error!("listening: cannot encode a request: {error}");
                continue;
            }
        };
        let sent = tokio::time::timeout(WRITE, sink.send(Message::Text(text.into()))).await;
        if !matches!(sent, Ok(Ok(()))) {
            log::warn!("listening: cannot send to the server");
            heard.send(Heard::Lost).await.ok();
            return;
        }
    }
}

/// Writes the requests still waiting, a leave or an end first, and closes the socket, all
/// within `CLOSE`, once nobody listens for replies any more.
async fn finish<W, R, E>(
    sink: &mut W,
    stream: &mut R,
    (outgoing, control): (&mut Receiver<Request>, &mut Receiver<Request>),
) where
    W: futures::Sink<Message> + Unpin,
    R: futures::Stream<Item = Result<Message, E>> + Unpin,
{
    let deliver = async {
        loop {
            let request = tokio::select! {
                biased;
                Some(request) = control.recv() => request,
                Some(request) = outgoing.recv() => request,
                else => break,
            };
            let Ok(text) = serde_json::to_string(&request) else {
                continue;
            };
            if sink.send(Message::Text(text.into())).await.is_err() {
                return;
            }
        }
    };
    tokio::time::timeout(CLOSE, deliver).await.ok();
    close(sink, stream).await;
}

/// Starts the closing handshake and reads until the server answers it, within `CLOSE` each.
/// Dropping a socket with frames still unread resets the connection, and a reset can throw
/// away what the server has not read yet, such as the leave written just before.
async fn close<W, R, E>(sink: &mut W, stream: &mut R)
where
    W: futures::Sink<Message> + Unpin,
    R: futures::Stream<Item = Result<Message, E>> + Unpin,
{
    if !matches!(tokio::time::timeout(CLOSE, sink.close()).await, Ok(Ok(()))) {
        return;
    }
    let drain = async {
        while let Some(Ok(message)) = stream.next().await {
            if matches!(message, Message::Close(_)) {
                return;
            }
        }
    };
    tokio::time::timeout(CLOSE, drain).await.ok();
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;

    const PONG: &str = r#"{"type":"pong","t":0,"now":0}"#;

    /// A link's lanes, with the ends the app holds: commands, control requests and replies.
    fn lanes(replies: usize) -> (Sender<Request>, Sender<Request>, Lanes, Receiver<Heard>) {
        let (requests, outgoing) = mpsc::channel(REQUESTS);
        let (control, controls) = mpsc::channel(CONTROL);
        let (heard, incoming) = mpsc::channel(replies);
        let lanes = Lanes {
            outgoing,
            control: controls,
            heard,
        };
        (requests, control, lanes, incoming)
    }

    /// The kinds of the requests in `frames`, pings left out.
    fn kinds(frames: &[Message]) -> Vec<String> {
        frames
            .iter()
            .filter_map(|frame| match frame {
                Message::Text(text) => {
                    let value: serde_json::Value = serde_json::from_str(text).unwrap();
                    Some(value["type"].as_str().unwrap().to_owned())
                }
                _ => None,
            })
            .filter(|kind| kind != "ping")
            .collect()
    }

    /// A leave the app sends only after the link found nobody listening still goes out, followed
    /// by the closing handshake. The clock is paused, so the sleep ends only once the link has
    /// read the frame nobody hears and is waiting on what the app sends last.
    #[tokio::test(start_paused = true)]
    async fn a_leave_sent_after_the_app_stops_listening_goes_out() {
        let (sink, mut written) = futures::channel::mpsc::unbounded::<Message>();
        let (frames, stream) = futures::channel::mpsc::unbounded::<Result<Message, ()>>();
        let (requests, control, lanes, mut incoming) = lanes(REPLIES);
        let hello = Request::Hello {
            version: super::super::wire::VERSION,
            ticket: "t".into(),
        };
        let link = tokio::spawn(serve(sink, stream, vec![Request::Resync, hello], lanes));
        frames
            .unbounded_send(Ok(Message::Text(PONG.into())))
            .unwrap();
        assert!(matches!(incoming.recv().await, Some(Heard::Reply(_))));
        drop(incoming);
        frames
            .unbounded_send(Ok(Message::Text(PONG.into())))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(!link.is_finished());
        control.try_send(Request::Leave).unwrap();
        drop((requests, control));
        let mut sent = Vec::new();
        while let Some(frame) = tokio::time::timeout(CLOSE, written.next()).await.unwrap() {
            sent.push(frame);
        }
        assert_eq!(kinds(&sent), ["hello", "resync", "leave"]);
        // the link waits for the server to answer its close before it lets go of the socket
        assert!(!link.is_finished());
        frames.unbounded_send(Ok(Message::Close(None))).unwrap();
        tokio::time::timeout(Duration::from_millis(1), link)
            .await
            .unwrap()
            .unwrap();
    }

    /// Leaving while a real server is still talking delivers the leave and closes with a
    /// handshake rather than a reset that could throw the leave away unread.
    #[test]
    fn a_leave_goes_out_while_frames_keep_coming() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let (mut sink, mut stream) = socket.split();
                // keep talking until the socket goes, apart from reading what comes in
                let talker = tokio::spawn(async move {
                    while sink.send(Message::Text(PONG.into())).await.is_ok() {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                });
                let mut frames = Vec::new();
                let closed = loop {
                    match stream.next().await {
                        Some(Ok(Message::Close(_))) => break true,
                        Some(Ok(frame)) => frames.push(frame),
                        Some(Err(_)) | None => break false,
                    }
                };
                talker.abort();
                (frames, closed)
            });
            let (requests, control, lanes, mut incoming) = lanes(REPLIES);
            let (_alive, cancelled) = oneshot::channel();
            let client = tokio::spawn(run(url, "t".into(), Request::Resync, lanes, cancelled));
            let wait = Duration::from_secs(5);
            let reply = tokio::time::timeout(wait, incoming.recv()).await.unwrap();
            assert!(matches!(reply, Some(Heard::Reply(_))));
            drop(incoming);
            control.try_send(Request::Leave).unwrap();
            drop((requests, control));
            let (frames, closed) = tokio::time::timeout(wait, server).await.unwrap().unwrap();
            assert_eq!(kinds(&frames), ["hello", "resync", "leave"]);
            assert!(closed, "the link reset the socket instead of closing it");
            tokio::time::timeout(wait, client).await.unwrap().unwrap();
        });
    }

    /// A link the app lets go of before it connected, as on signing out, never sends its ticket
    /// or its first request, so nothing acts for an account that left.
    #[tokio::test]
    async fn a_link_let_go_while_connecting_sends_nothing() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (_requests, _control, lanes, _incoming) = lanes(REPLIES);
        let (alive, cancelled) = oneshot::channel::<()>();
        drop(alive);
        run(url, "t".into(), Request::Resync, lanes, cancelled).await;
        let accepted = tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
        assert!(accepted.is_err(), "the link connected after it was let go");
    }

    /// A batch of commands the lane has no room for is refused whole, so nothing of it goes out
    /// and the edits it carried are still unsent, while one that fits goes out whole.
    #[tokio::test]
    async fn a_batch_of_commands_goes_out_whole_or_not_at_all() {
        let (requests, mut outgoing) = mpsc::channel(REQUESTS);
        let (control, _controls) = mpsc::channel(CONTROL);
        let (_alive, _) = oneshot::channel();
        let (_done, finished) = oneshot::channel();
        let link = Link {
            requests,
            control,
            _alive,
            finished,
        };
        let command = |id| Request::Command {
            id,
            op: super::super::wire::Op::Remove {
                entries: vec!["e1".into()],
            },
        };
        for id in 0..REQUESTS as u64 - 1 {
            assert!(link.send(command(id)));
        }
        assert!(!link.send_all(vec![command(100), command(101)]));
        let mut queued = 0;
        while outgoing.try_recv().is_ok() {
            queued += 1;
        }
        assert_eq!(queued, REQUESTS - 1, "part of a refused batch went out");
        assert!(link.send_all(vec![command(100), command(101)]));
        assert!(matches!(
            outgoing.try_recv(),
            Ok(Request::Command { id: 100, .. })
        ));
        assert!(matches!(
            outgoing.try_recv(),
            Ok(Request::Command { id: 101, .. })
        ));
        drop(outgoing);
        assert!(!link.send_all(vec![command(102)]));
    }

    /// An end the app sends while the link waits to say it cannot keep up still goes out when
    /// the app lets go of the link meanwhile, ahead of the commands backed up before it.
    #[tokio::test(start_paused = true)]
    async fn an_end_goes_out_when_the_app_lets_go_during_an_overload() {
        let (sink, mut written) = futures::channel::mpsc::unbounded::<Message>();
        let (frames, stream) = futures::channel::mpsc::unbounded::<Result<Message, ()>>();
        let (requests, control, lanes, incoming) = lanes(1);
        let link = tokio::spawn(serve(sink, stream, Vec::new(), lanes));
        for _ in 0..2 {
            frames
                .unbounded_send(Ok(Message::Text(PONG.into())))
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(!link.is_finished(), "the link waits to report the overload");
        let pause = super::super::wire::Op::Set {
            from: "e1".into(),
            playing: false,
            position: 0,
        };
        requests
            .try_send(Request::Command { id: 1, op: pause })
            .unwrap();
        control.try_send(Request::End).unwrap();
        drop((requests, control, incoming));
        frames.unbounded_send(Ok(Message::Close(None))).unwrap();
        let mut sent = Vec::new();
        while let Some(frame) = tokio::time::timeout(CLOSE, written.next()).await.unwrap() {
            sent.push(frame);
        }
        assert_eq!(kinds(&sent), ["end", "command"]);
        link.await.unwrap();
    }
}
