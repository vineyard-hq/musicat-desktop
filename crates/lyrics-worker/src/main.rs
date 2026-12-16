//! A private headless worker that asks every lyrics source about one song and streams each
//! answer back as it lands. It listens on loopback only by default; api.musicat.studio proxies
//! `POST /lyrics` to it.

mod cache;
mod conditional;
mod flights;
mod handles;
mod lookup;
mod server;
mod slots;
mod snapshot;
mod store;
mod studio;

use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use lookup::{Schedule, Source, Sources};
use music::LyricsProvider;

/// Where the worker listens unless `MUSICAT_LYRICS_BIND` says otherwise.
const DEFAULT_BIND: &str = "127.0.0.1:8789";
/// The variable that moves the listening address.
const BIND_VARIABLE: &str = "MUSICAT_LYRICS_BIND";
/// How long a source may take to open a connection to its server, as on the desktop.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[tokio::main]
async fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    // reqwest is built without a crypto provider, so a client built before this line panics.
    // It must also come before the first `music::tls` client, which takes the installed one.
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    match serve().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log::error!("lyrics-worker: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Binds the listening address and answers lookups until the process is told to stop.
async fn serve() -> anyhow::Result<()> {
    let address = bind_address()?;
    if !address.ip().is_loopback() {
        log::warn!("lyrics-worker: listening beyond loopback on {address}");
    }
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .with_context(|| format!("cannot listen on {address}"))?;
    log::info!("lyrics-worker: listening on {address}");
    // Persistent guest results belong only in a private, explicitly chosen directory.
    let store = std::env::var_os("MUSICAT_LYRICS_CACHE")
        .filter(|path| !path.is_empty())
        .and_then(|path| {
            store::Store::open(std::path::Path::new(&path))
                .inspect_err(|_| log::warn!("lyrics-worker: cache unavailable, using live lookups"))
                .ok()
        });
    let worker = server::Worker::new(sources()?, server::MAX_LOOKUPS, store);
    axum::serve(listener, server::router(worker))
        .with_graceful_shutdown(stopped())
        .await
        .context("cannot serve")
}

/// The address from `MUSICAT_LYRICS_BIND`, or loopback port 8789.
fn bind_address() -> anyhow::Result<SocketAddr> {
    let text = std::env::var(BIND_VARIABLE).unwrap_or_else(|_| DEFAULT_BIND.to_string());
    text.trim()
        .parse()
        .with_context(|| format!("cannot read {BIND_VARIABLE} as an address and port"))
}

/// The sources the worker asks: the timed ones straight away, the plain fallbacks a moment later.
fn sources() -> anyhow::Result<Sources> {
    // Catalogue entries provide sheet URLs. Never follow a redirect beyond the checked origin.
    let catalogue = music::tls::preconfigure(reqwest::Client::builder())
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("cannot build the lyrics catalogue client")?;
    let builder = reqwest::Client::builder().connect_timeout(CONNECT_TIMEOUT);
    let http = music::tls::preconfigure(builder)
        .build()
        .unwrap_or_else(|_| music::tls::client());
    let trial = match std::env::var("MUSICAT_LYRICS_TRIAL").as_deref() {
        Ok("1") => vec![
            Source::with_slots(
                Arc::new(lyric_sources::kuwo::Kuwo::new(catalogue.clone())),
                4,
            ),
            Source::with_slots(
                Arc::new(lyric_sources::qqmusic::QqMusic::new(catalogue.clone())),
                4,
            ),
        ],
        Ok("0" | "") | Err(std::env::VarError::NotPresent) => Vec::new(),
        _ => anyhow::bail!("MUSICAT_LYRICS_TRIAL must be 0 or 1"),
    };
    let rich: Vec<Arc<dyn LyricsProvider>> = vec![
        Arc::new(lyric_sources::lrcred::LrcRed::new(catalogue)),
        Arc::new(lyric_sources::kugou::Kugou::new(http.clone())),
        Arc::new(lyric_sources::netease::NetEase::new(http.clone())),
    ];
    let fallback: Vec<Arc<dyn LyricsProvider>> = vec![
        Arc::new(lyric_sources::lrclib::LrcLib::new(http)),
        Arc::new(youtube::YouTubeLyrics::new()),
    ];
    Ok(Sources::new(
        rich.into_iter().map(Source::new).collect(),
        fallback.into_iter().map(Source::new).collect(),
        Schedule::default(),
    )
    .with_trial(trial))
}

/// Resolves on Ctrl-C, or on SIGTERM where there is one, so a container stop drains lookups.
async fn stopped() {
    let interrupt = async {
        tokio::signal::ctrl_c().await.ok();
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
    log::info!("lyrics-worker: stopping");
}
