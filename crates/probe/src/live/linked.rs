use anyhow::{Context as _, Result, bail};
use music::MusicProvider as _;
use music::linked::Link;
use youtube::YouTubeProvider;

/// Tries the YouTube account connected in Settings, as the Musicat account that connected it and
/// as another one. Connect an account in the app first, under the same `MUSICAT_INSTANCE`. It
/// reads the connection and changes nothing on YouTube.
#[tokio::test]
#[ignore = "reads the YouTube account connected beside the Musicat account in this instance"]
async fn youtube_connection_answers_its_owner_alone() -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let linked = YouTubeProvider::new()
        .linked()
        .context("youtube offers no account to connect")?;
    let stored = linked
        .stored()
        .context("no YouTube account is connected in this instance")?;

    let another = linked.restore("another-musicat-account", linked.epoch());
    if another.await? != Link::Absent {
        bail!("another Musicat account was handed the connection");
    }
    match linked.restore(&stored.owner, linked.epoch()).await? {
        Link::Connected(_) => Ok(()),
        Link::Stale => bail!("YouTube no longer accepts the stored connection"),
        Link::Absent => bail!("the connection was not found for the account that made it"),
    }
}
