//! YouTube Music, through ytmusic: the browser cookie sign-in, the library and catalog, radio,
//! lyrics, and streams fetched with the proof-of-origin token `music::potoken` hands over.

mod accounts;
mod ai;
mod auth;
mod cards;
mod cast;
mod client;
mod comments;
mod credits;
mod genres;
mod googlecast;
mod linked;
mod links;
mod lounge;
mod lyrics;
mod playback;
mod radio;
mod recordings;
mod releases;
mod search;
mod segments;
mod sponsorblock;
mod subscriptions;
mod uploads;
mod wire;

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use base64::Engine as _;
use music::features::{
    AiMarks, ArtistBios, CollectionRadio, Comments, Downloads, Keeps, ListCards, PlaylistArrival,
    PlaylistCovers, PlaylistOrder, PlaylistVisibility, PublicService, Qualities, Radio,
    RecordingSearch, ServiceIds, ShelfPicks, SkipSegments, SongArrival, SongDetails,
};
use music::{
    AccountChoices, AccountKind, Arrival, Features, InputSource, MusicApi, MusicProvider,
    PlaybackFactory, PromptSink, ProviderSession, RadioSeed, Shape, SignIn, SignInFailure,
    SignInProblem, SignInPrompt, UserProfile, WebSignIn, credentials,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use ytmusic::YtMusic;

pub use client::YouTubeClient;
pub use lyrics::YouTubeLyrics;

const GUEST_ID: &str = "youtube-guest";
/// Every collection YouTube Music starts a radio from itself.
const RADIO_SEEDS: &[RadioSeed] = &[RadioSeed::Playlist, RadioSeed::Album, RadioSeed::Artist];
/// Google's sign-in page, told to come back to YouTube Music once the account is in: the same url
/// YouTube Music's own Sign in button opens, `www.youtube.com/signin` hop included, so that the
/// second load the sign-in window falls back on runs exactly what that button would.
const SIGN_IN_URL: &str = "https://accounts.google.com/ServiceLogin?ltmpl=music&service=youtube&passive=true&continue=https%3A%2F%2Fwww.youtube.com%2Fsignin%3Faction_handle_signin%3Dtrue%26next%3Dhttps%253A%252F%252Fmusic.youtube.com%252F";
const LANDING: &str = "music.youtube.com";
const COOKIE_DOMAIN: &str = "youtube.com";
/// How often a signed-in session asks Google for fresh cookies, the cadence of an open YouTube tab.
const ROTATION: Duration = Duration::from_secs(10 * 60);
/// How often the rotation loop looks at the wall clock. A machine that slept past a rotation
/// catches up within this, since a monotonic timer stops while the system is suspended.
const ROTATION_CHECK: Duration = Duration::from_secs(60);

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Saved {
    Cookies {
        cookies: String,
        authuser: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timing_owner: Option<String>,
    },
    Guest,
}

impl Saved {
    /// Bind timing to the account picker once. The profile endpoint used on
    /// restore can return a different byline for the same channel.
    fn selected(cookies: &str, account: &accounts::Account) -> Self {
        let identity = &account.identity;
        let owner = match (&identity.page_id, &identity.profile.email) {
            (Some(page), _) => owner_key("page", page),
            (None, Some(handle)) if channel_handle(handle) => owner_key("handle", handle),
            _ => owner_key("slot", &fastrand::u128(..).to_string()),
        };
        Self::Cookies {
            cookies: cookies.to_owned(),
            authuser: account.index,
            page_id: identity.page_id.clone(),
            timing_owner: Some(owner),
        }
    }

    fn timing_owner(self) -> Option<String> {
        match self {
            Self::Cookies {
                page_id,
                timing_owner,
                ..
            } => {
                // Older sign-ins already retained the channel, when known.
                timing_owner.or_else(|| page_id.map(|page| owner_key("page", &page)))
            }
            Self::Guest => None,
        }
    }
}

/// The picker can supply an ordinary byline or email in the handle field.
fn channel_handle(value: &str) -> bool {
    let Some(name) = value.strip_prefix('@') else {
        return false;
    };
    name.chars().any(char::is_alphanumeric)
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Domain separation keeps a page id distinct from an identical handle.
fn owner_key(kind: &str, value: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"musicat-lyrics-owner-v1\0");
    hash.update(kind);
    hash.update([0]);
    hash.update(value);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash.finalize())
}

/// How long a track waits on a minting page that is already attested. Minting there takes
/// milliseconds and the rest is the app's polling, so a track usually starts on a real token.
const WARM_WAIT: Duration = Duration::from_secs(2);
/// How often a track waiting on a warm page looks for its token.
const WARM_POLL: Duration = Duration::from_millis(50);

/// Asks the app for the proof-of-origin token the client needs. Every answer comes out of
/// `music::potoken`. The client waits up to [`WARM_WAIT`] when the app has an attested page open,
/// and never on a page that still has to load.
struct Minter;

#[async_trait]
impl ytmusic::Minter for Minter {
    async fn mint(&self, binding: &str) -> Option<String> {
        if let Some(token) = music::potoken::token(binding) {
            return Some(token);
        }
        if !music::potoken::warm() {
            return None;
        }
        let deadline = std::time::Instant::now() + WARM_WAIT;
        while std::time::Instant::now() < deadline {
            tokio::time::sleep(WARM_POLL).await;
            if let Some(token) = music::potoken::minted(binding) {
                return Some(token);
            }
        }
        None
    }
}

pub struct YouTubeProvider {
    credentials: PathBuf,
    /// The cookie store ytmusic writes back to as Google rotates the session. The pasted
    /// header in the credential file seeds it when it is missing.
    cookies: PathBuf,
    resolved: PathBuf,
    player: PathBuf,
    /// The id this install binds to a cast screen with, kept so a new launch takes over its old
    /// place on the screen rather than leaving it there beside the new one.
    remote: PathBuf,
    /// The account connected beside another provider's, with a sign-in of its own that this
    /// provider's sign-in and sign-out never touch.
    linked: Arc<linked::Linked>,
}

impl YouTubeProvider {
    /// A smaller copy of a YouTube Music cover that still covers `edge` physical pixels, for the
    /// artwork cache. `None` for a url Google's image server did not hand out.
    pub fn thumbnail_at(cover: &str, edge: u32) -> Option<String> {
        wire::thumbnail_at(cover, edge)
    }

    pub fn new() -> Self {
        let account = credentials::dir("youtube");
        let cache = credentials::root().join("youtube");
        Self {
            credentials: account.join(credentials::FILE),
            cookies: account.join("cookies.json"),
            resolved: cache.join("resolved.json"),
            player: cache.join("player.json"),
            remote: cache.join("remote"),
            linked: Arc::new(linked::Linked::new()),
        }
    }

    /// A read-only session over the public catalog for another provider to compose, such as the
    /// Musicat account's catalog. It signs in nothing, stores no credentials or cookies beyond the
    /// shared player-script cache, starts no cast remote and offers no feature that writes,
    /// downloads or links to the service, so the composing provider owns the account and every
    /// write. It registers track radio but no collection radio, since a playlist radio would send
    /// the composing provider's own playlist ids to YouTube.
    pub fn public_session(&self) -> ProviderSession {
        let api = self.guest_client();
        let client = Arc::new(YouTubeClient::new(api.clone()));
        ProviderSession {
            profile: UserProfile {
                id: GUEST_ID.to_string(),
                display_name: "YouTube Music".to_string(),
                avatar: None,
            },
            features: Features::default()
                .fact(ArtistBios)
                .with::<dyn Radio>(client.clone())
                .with::<dyn SongDetails>(client.clone())
                .with::<dyn SkipSegments>(client.clone())
                .with::<dyn AiMarks>(Arc::new(ai::Marks::default()))
                .with::<dyn Comments>(Arc::new(comments::GuestComments(api.clone())))
                .with::<dyn RecordingSearch>(Arc::new(recordings::Recordings::new(client.clone())))
                .with::<dyn ListCards>(Arc::new(cards::Cards::new(client.clone())))
                .with::<dyn music::features::NewReleases>(releases::Releases::new(api.clone()))
                .fact(ShelfPicks)
                .fact(Qualities(playback::QUALITIES)),
            api: client,
            playback: playback::factory(api),
            shape: Shape::Saved,
            authenticated: false,
        }
    }

    /// A guest playback engine for another provider to compose, scoped to `provider` and
    /// `account` in the vault so kept tracks and downloads stay apart from YouTube's own and from
    /// other accounts. Fully cached tracks play offline alongside downloads, and `left` fences
    /// late writes once the account signs out. With `online` false, no guest client is built and
    /// nothing reaches the network.
    pub fn scoped_guest_playback(
        &self,
        provider: &'static str,
        account: String,
        left: Arc<AtomicBool>,
        online: bool,
    ) -> Arc<dyn PlaybackFactory> {
        let api = online.then(|| self.guest_client());
        playback::scoped_factory(
            api,
            playback::Scope {
                provider,
                account: Some(account),
                cached_offline: true,
                left: Some(left),
            },
        )
    }

    fn save(&self, saved: &Saved) -> Result<()> {
        save(&self.credentials, saved)
    }

    fn saved(&self) -> Option<Saved> {
        let body = std::fs::read(&self.credentials).ok()?;
        match serde_json::from_slice(&body) {
            Ok(saved) => Some(saved),
            Err(error) => {
                log::warn!(
                    "youtube: cannot read stored credentials: {:?} at line {} column {}",
                    error.classify(),
                    error.line(),
                    error.column()
                );
                None
            }
        }
    }

    fn cookie_client(&self, cookies: &str, authuser: usize, page_id: Option<&str>) -> Arc<YtMusic> {
        let api = YtMusic::with_cookies(cookies).as_user(authuser);
        let api = match page_id {
            Some(page) => api.as_page(page),
            None => api,
        };
        Arc::new(
            api.persist_cookies(self.cookies.clone())
                .cache_resolutions(self.resolved.clone())
                .cache_player(self.player.clone())
                .mint_po_tokens(Arc::new(Minter)),
        )
    }

    fn guest_client(&self) -> Arc<YtMusic> {
        Arc::new(
            YtMusic::anonymous()
                .cache_player(self.player.clone())
                .mint_po_tokens(Arc::new(Minter)),
        )
    }

    /// A signed-in session over `api`. It starts the loop that keeps the cookies rotated, so it
    /// must be called on the tokio runtime.
    fn authenticated_session(
        &self,
        api: Arc<YtMusic>,
        profile: UserProfile,
        cookies: &str,
    ) -> ProviderSession {
        let since = self.rotated_at().unwrap_or_else(SystemTime::now);
        keep_fresh(Arc::downgrade(&api), since);
        let client = YouTubeClient::new(api.clone())
            .owned_by(profile.display_name.clone())
            .with_remote(cast::start(
                self.remote_id(),
                Some(lounge::Account {
                    cookies: self.cookies.clone(),
                    signed_in: cookies.to_owned(),
                    authuser: api.authuser(),
                }),
            ));
        let client = Arc::new(client);
        ProviderSession {
            profile,
            playback: playback::factory(api),
            shape: Shape::Saved,
            authenticated: true,
            // Your own playlists carry no dates, and add a song at the bottom unless set
            // otherwise.
            features: features(&client)
                .with::<dyn PlaylistCovers>(client.clone())
                .with::<dyn PlaylistOrder>(client.clone())
                .fact(PlaylistArrival(Arrival::OldestFirst)),
            api: client,
        }
    }

    fn guest_session(&self, api: Arc<YtMusic>) -> ProviderSession {
        let client = Arc::new(
            YouTubeClient::new(api.clone()).with_remote(cast::start(self.remote_id(), None)),
        );
        ProviderSession {
            profile: UserProfile {
                id: GUEST_ID.to_string(),
                display_name: "YouTube Music".to_string(),
                avatar: None,
            },
            // a guest has no cookies, so the comments are read as anyone would read them
            features: features(&client)
                .with::<dyn Comments>(Arc::new(comments::GuestComments(api.clone()))),
            api: client,
            playback: playback::factory(api),
            shape: Shape::Saved,
            authenticated: false,
        }
    }

    async fn connect(
        &self,
        cookies: &str,
        prompt: &PromptSink,
        input: &mut InputSource,
    ) -> Result<ProviderSession> {
        let cookies = auth::header(cookies)?;

        let found = accounts::list(&cookies).await;
        let account = match found.len() {
            0 => anyhow::bail!("cookies were not accepted; sign in to the browser first"),
            1 => &found[0],
            _ => pick(&found, prompt, input).await?,
        };

        let page_id = account.identity.page_id.clone();
        let profile = wire::profile(account.identity.profile.clone());
        credentials::remove(&self.cookies);
        let api = self.cookie_client(&cookies, account.index, page_id.as_deref());
        self.save(&Saved::selected(&cookies, account))
            .context("cannot store youtube cookies")?;
        log::debug!("youtube: cookie sign-in succeeded");
        Ok(self.authenticated_session(api, profile, &cookies))
    }

    /// The session the stored cookies still hold, or nothing when YouTube refused them. A
    /// failure that only says the host was unreachable is handed back instead, so a run without
    /// a network never reads as an account that went bad.
    async fn restore_cookies(
        &self,
        cookies: &str,
        authuser: usize,
        page_id: Option<&str>,
    ) -> Result<Option<ProviderSession>> {
        let api = self.cookie_client(cookies, authuser, page_id);
        let fresh = self
            .rotated_at()
            .is_some_and(|at| at.elapsed().is_ok_and(|elapsed| elapsed < ROTATION));
        if !fresh && let Err(error) = api.rotate_cookies().await {
            log::warn!(
                "youtube: cannot rotate the stored cookies: {}",
                music::trouble::log_category(error)
            );
        }
        match api.profile().await {
            Ok(profile) => {
                log::debug!("youtube: restored the session");
                Ok(Some(self.authenticated_session(
                    api,
                    wire::profile(profile),
                    cookies,
                )))
            }
            Err(error) if music::trouble::offline(&format!("{error:#}")) => Err(error),
            Err(error) if error.is::<ytmusic::NetworkBlocked>() => {
                Err(error.context(SignInFailure(SignInProblem::Blocked)))
            }
            Err(error) => {
                log::warn!(
                    "youtube: the cached cookies are no longer usable: {}",
                    music::trouble::log_category(error)
                );
                Ok(None)
            }
        }
    }

    /// The id this install's remote binds with, made and stored the first time. A screen keeps
    /// a remote listed for a while after it leaves, and a speaker that lists a guest beside the
    /// signed-in user plays nothing, so every launch has to come back as the same remote.
    fn remote_id(&self) -> String {
        if let Ok(id) = std::fs::read_to_string(&self.remote)
            && !id.trim().is_empty()
        {
            return id.trim().to_owned();
        }
        let id = format!("{:032x}", fastrand::u128(..));
        let stored = self
            .remote
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&self.remote, &id));
        if let Err(error) = stored {
            log::warn!("youtube: cannot keep the cast remote id: {error}");
        }
        id
    }

    /// When the cookie store was last written, which is when Google last rotated the session.
    /// Nothing when there is no store yet, as after a fresh sign-in or on an older install.
    fn rotated_at(&self) -> Option<SystemTime> {
        std::fs::metadata(&self.cookies)
            .and_then(|meta| meta.modified())
            .ok()
    }

    /// Records that the user chose to listen as a guest, so the next launch restores that
    /// instead of asking again. The rotating cookie store goes with it, since a guest client
    /// never reads one.
    fn store_guest(&self) {
        credentials::remove(&self.cookies);
        if let Err(error) = self.save(&Saved::Guest) {
            log::warn!(
                "youtube: cannot remember the guest session: {}",
                music::trouble::log_category(error)
            );
        }
    }
}

/// What a YouTube session offers whether or not it is signed in. Liked music carries no dates,
/// but it lists the latest like first.
fn features(client: &Arc<YouTubeClient>) -> Features {
    Features::default()
        .fact(ArtistBios)
        .with::<dyn Radio>(client.clone())
        .with::<dyn CollectionRadio>(client.clone())
        .with::<dyn SongDetails>(client.clone())
        .with::<dyn PlaylistVisibility>(client.clone())
        .with::<dyn SkipSegments>(client.clone())
        .with::<dyn AiMarks>(Arc::new(ai::Marks::default()))
        .with::<dyn RecordingSearch>(Arc::new(recordings::Recordings::new(client.clone())))
        .with::<dyn ListCards>(Arc::new(cards::Cards::new(client.clone())))
        .fact(Keeps)
        .fact(Downloads)
        .fact(Qualities(playback::QUALITIES))
        .fact(SongArrival(Arrival::NewestFirst))
        .fact(PublicService {
            domain: "music.youtube.com",
            ids: ServiceIds::YouTube,
        })
}

/// Rotates the session cookies every `ROTATION` of wall-clock time, counted from `since`, for as
/// long as the client lives, the way an open YouTube tab does. The loop ends once the session
/// drops the client.
fn keep_fresh(api: Weak<YtMusic>, since: SystemTime) {
    tokio::spawn(async move {
        let mut rotated = since;
        loop {
            tokio::time::sleep(ROTATION_CHECK).await;
            let Some(api) = api.upgrade() else {
                return;
            };
            if rotated.elapsed().is_ok_and(|elapsed| elapsed < ROTATION) {
                continue;
            }
            match api.rotate_cookies().await {
                Ok(()) => log::debug!("youtube: rotated the session cookies"),
                Err(error) => log::warn!(
                    "youtube: cannot rotate the session cookies: {}",
                    music::trouble::log_category(error)
                ),
            }
            rotated = SystemTime::now();
        }
    });
}

/// The cookie sign-in as the app's browser window runs it, for this provider's own sign-in and
/// for the account connected beside another's.
fn web_sign_in() -> WebSignIn {
    WebSignIn {
        url: SIGN_IN_URL,
        landing: LANDING,
        domain: COOKIE_DOMAIN,
        proof: auth::PROOF,
        agent: None,
    }
}

fn save(file: &std::path::Path, saved: &Saved) -> Result<()> {
    let body = serde_json::to_vec_pretty(saved).context("cannot encode youtube credentials")?;
    credentials::write(file, &body)
}

async fn pick<'a>(
    found: &'a [accounts::Account],
    prompt: &PromptSink,
    input: &mut InputSource,
) -> Result<&'a accounts::Account> {
    prompt(SignInPrompt::Accounts(AccountChoices {
        kind: AccountKind::Session,
        accounts: found.iter().map(accounts::Account::choice).collect(),
    }));
    let picked = input.recv().await.context("sign-in was cancelled")?;
    found
        .iter()
        .find(|account| account.id() == picked.trim())
        .context("that account is no longer signed in")
}

impl Default for YouTubeProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl MusicProvider for YouTubeProvider {
    fn name(&self) -> &'static str {
        "YouTube Music"
    }

    fn slug(&self) -> &'static str {
        "youtube"
    }

    fn link(&self, link: &str) -> Option<music::link::Linked> {
        links::read(link)
    }

    fn reach(&self) -> Option<String> {
        Some("music.youtube.com".to_owned())
    }

    fn public_art(&self) -> bool {
        true
    }

    fn sign_in_options(&self) -> Vec<SignIn> {
        vec![SignIn::Anonymous, SignIn::Secret]
    }

    /// A guest client over the public catalog. It stores no guest session and starts no cast
    /// remote, so asking it leaves the signed-in account and the stored sign-ins alone.
    fn catalog(&self) -> Option<Arc<dyn MusicApi>> {
        Some(Arc::new(YouTubeClient::new(self.guest_client())))
    }

    /// The guest engine over the public catalog, the one guest mode plays through. Like
    /// `catalog`, it stores no guest session, so the signed-in account and the stored sign-ins
    /// stay as they are.
    fn catalog_playback(&self) -> Option<Arc<dyn PlaybackFactory>> {
        Some(playback::factory(self.guest_client()))
    }

    fn stored(&self) -> bool {
        self.credentials.exists()
    }

    fn stored_guest(&self) -> bool {
        matches!(self.saved(), Some(Saved::Guest))
    }

    fn stored_timing_owner(&self) -> Option<String> {
        self.saved()?.timing_owner()
    }

    fn offline_playback(&self) -> Option<Arc<dyn PlaybackFactory>> {
        self.saved()?;
        Some(playback::offline_factory())
    }

    async fn restore(&self) -> Result<Option<ProviderSession>> {
        match self.saved() {
            Some(Saved::Cookies {
                cookies,
                authuser,
                page_id,
                ..
            }) => {
                self.restore_cookies(&cookies, authuser, page_id.as_deref())
                    .await
            }
            Some(Saved::Guest) => {
                log::debug!("youtube: restoring guest session");
                Ok(Some(self.guest_session(self.guest_client())))
            }
            None => Ok(None),
        }
    }

    async fn sign_in(
        &self,
        method: SignIn,
        prompt: music::PromptSink,
        mut input: InputSource,
    ) -> Result<ProviderSession> {
        match method {
            SignIn::Anonymous | SignIn::Default => {
                self.store_guest();
                Ok(self.guest_session(self.guest_client()))
            }
            SignIn::Secret => {
                prompt(SignInPrompt::Secret);
                let cookies = input.recv().await.context("sign-in was cancelled")?;
                self.connect(&cookies, &prompt, &mut input).await
            }
            SignIn::Path(_) => Err(anyhow::anyhow!(
                "youtube does not sign in with a folder path"
            )),
            SignIn::Credentials { .. } => Err(anyhow::anyhow!(
                "youtube does not sign in with a server address"
            )),
        }
    }

    fn sign_out(&self) {
        credentials::remove(&self.credentials);
        credentials::remove(&self.cookies);
    }

    fn web_sign_in(&self) -> Option<WebSignIn> {
        Some(web_sign_in())
    }

    /// The YouTube account connected beside the account the app runs on. It reads that account's
    /// library and nothing else: guest playback and this provider's own sign-in stay as they are.
    fn linked(&self) -> Option<Arc<dyn music::linked::LinkedLibrary>> {
        Some(self.linked.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_timing_follows_the_selection_across_restarts_and_profile_changes() {
        let mut account = accounts::Account {
            index: 0,
            identity: ytmusic::Identity {
                profile: ytmusic::Profile {
                    name: "Same name".into(),
                    email: Some("same byline".into()),
                    thumbnails: vec![],
                },
                page_id: Some("first".into()),
            },
        };
        let saved = |account: &accounts::Account| Saved::selected("", account);
        let first = saved(&account).timing_owner().unwrap();
        account.identity.page_id = Some("second".into());
        assert_ne!(saved(&account).timing_owner(), Some(first.clone()));
        account.identity.page_id = Some("first".into());
        account.identity.profile.email = None;
        assert_eq!(saved(&account).timing_owner(), Some(first.clone()));
        let older: Saved = serde_json::from_str(
            r#"{"kind":"cookies","cookies":"","authuser":0,"page_id":"first"}"#,
        )
        .unwrap();
        assert_eq!(older.timing_owner(), Some(first));

        account.identity.page_id = None;
        account.identity.profile.email = Some("@channel".into());
        assert_eq!(
            saved(&account).timing_owner(),
            saved(&account).timing_owner()
        );
        account.identity.profile.email = Some("same byline".into());
        let selected = saved(&account);
        let bytes = serde_json::to_vec(&selected).unwrap();
        let restored: Saved = serde_json::from_slice(&bytes).unwrap();
        let owner = selected.timing_owner().unwrap();
        assert_eq!(restored.timing_owner().as_ref(), Some(&owner));
        assert_ne!(saved(&account).timing_owner().as_ref(), Some(&owner));
        assert!(Saved::Guest.timing_owner().is_none());
    }
}
