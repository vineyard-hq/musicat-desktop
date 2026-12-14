//! The WebSocket to the listen together server, run on tokio. Requests go in through a channel and
//! replies come out of another, so the entity never touches the socket itself. Both channels are
//! bounded: a server that floods the app, or an app that cannot keep up, loses the link and
//! reconnects to a fresh copy of the room rather than growing without end.

use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures::{SinkExt as _, StreamExt as _};
use tokio::sync::mpsc::{self, Receiver, Sender, error::TrySendError};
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
/// The largest frame read from the server. A whole room with a full queue stays well under it.
const MAX_FRAME: usize = 512 << 10;

/// What the link hears.
pub(crate) enum Heard {
    Reply(Box<Reply>),
    /// The connection could not be made or dropped. Nothing more comes after it.
    Lost,
}

/// An open link. Dropping it closes the socket once the requests already sent are written.
pub(crate) struct Link {
    requests: Sender<Request>,
}

impl Link {
    /// Connects to `url` on tokio, introduces this app with `ticket`, then sends `first`. What the
    /// server answers comes out of the receiver, which ends with `Heard::Lost` when the socket
    /// goes.
    pub fn open(io: &Io, url: String, ticket: String, first: Request) -> (Self, Receiver<Heard>) {
        let (requests, outgoing) = mpsc::channel(REQUESTS);
        let (heard, incoming) = mpsc::channel(REPLIES);
        io.spawn(run(url, ticket, first, outgoing, heard));
        (Self { requests }, incoming)
    }

    /// Sends `request`, or says the link cannot take it, as when it is gone or backed up.
    pub fn send(&self, request: Request) -> bool {
        match self.requests.try_send(request) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                log::warn!("listening: requests are backed up, dropping the link");
                false
            }
            Err(TrySendError::Closed(_)) => false,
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

async fn run(
    url: String,
    ticket: String,
    first: Request,
    mut outgoing: Receiver<Request>,
    heard: Sender<Heard>,
) {
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME));
    let connect = tokio_tungstenite::connect_async_with_config(url.as_str(), Some(config), false);
    let socket = match tokio::time::timeout(CONNECT, connect).await {
        Ok(Ok((socket, _))) => socket,
        Ok(Err(error)) => {
            log::warn!("listening: cannot reach the server: {error}");
            heard.send(Heard::Lost).await.ok();
            return;
        }
        Err(_) => {
            log::warn!("listening: the server did not answer in time");
            heard.send(Heard::Lost).await.ok();
            return;
        }
    };
    let (mut sink, mut stream) = socket.split();
    let mut ping = tokio::time::interval(BURST_GAP);
    let mut pinged = 0;
    let mut pending = vec![
        first,
        Request::Hello {
            version: super::wire::VERSION,
            ticket,
        },
    ];
    let silence = tokio::time::sleep(SILENCE);
    tokio::pin!(silence);

    loop {
        let request = match pending.pop() {
            Some(request) => Some(request),
            None => tokio::select! {
                request = outgoing.recv() => match request {
                    Some(request) => Some(request),
                    None => {
                        sink.close().await.ok();
                        return;
                    }
                },
                message = stream.next() => {
                    silence.as_mut().reset(tokio::time::Instant::now() + SILENCE);
                    match message {
                        Some(Ok(Message::Text(text))) => match serde_json::from_str(&text) {
                            Ok(reply) => {
                                // a full channel means the app cannot keep up, and the room is
                                // read afresh on reconnecting
                                if heard.try_send(Heard::Reply(Box::new(reply))).is_err() {
                                    log::warn!("listening: replies are backed up");
                                    heard.send(Heard::Lost).await.ok();
                                    return;
                                }
                            }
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
