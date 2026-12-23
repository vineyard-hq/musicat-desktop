//! A second account connected beside the one the app runs on, such as a YouTube account beside
//! the Musicat account. Its library is read and never written: the trait has no method that
//! changes anything on the service, so a connection cannot like, edit or add.

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::mpsc::Sender;

use crate::{
    Album, InputSource, Playlist, PlaylistDetail, PlaylistPreview, PromptSink, SignIn, UserProfile,
    WebSignIn,
};

/// What a connection keeps on disk, read with no network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stored {
    /// The id of the app's own account that made the connection. No other account may use it.
    pub owner: String,
    /// The connected account's name as it was when the connection was made.
    pub name: String,
    /// A name for this connection alone: new with every sign-in, and the same for as long as
    /// the connection is stored. It is no secret. Whatever is saved on this device of what was
    /// read through a connection carries it, so that nothing saved under one is ever shown
    /// under another, whatever else went wrong between the two.
    pub connection: String,
}

/// Where a stored connection stands once it has been tried.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Link {
    /// Nothing is stored for the owner that asked.
    Absent,
    /// The service accepted what is stored, as this account.
    Connected(UserProfile),
    /// The service no longer accepts what is stored, so the user has to sign in again. What is
    /// stored stays until they do, or until they disconnect.
    Stale,
}

/// Found in the error of a [`LinkedLibrary::disconnect`] that could neither remove what is
/// stored nor make sure it is never read again, as when its folder can be read and not written.
/// The connection is over for this run, and a later run may bring it back, so whoever finds
/// this says so rather than that the sign-in is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CouldReturn;

impl CouldReturn {
    /// Whether `error` is, or was caused by, a removal that left the sign-in readable.
    pub fn of(error: &anyhow::Error) -> bool {
        error.downcast_ref::<Self>().is_some()
    }
}

impl std::fmt::Display for CouldReturn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the stored sign-in could be read again")
    }
}

impl std::error::Error for CouldReturn {}

/// A read asked of an account that is not connected for the app's own account, or whose
/// connection the service no longer accepts. Whoever finds this in the error's chain offers to
/// connect again, rather than treating the item as gone or the network as lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotConnected;

impl NotConnected {
    /// Whether `error` is, or was caused by, a read with no usable connection behind it.
    pub fn of(error: &anyhow::Error) -> bool {
        error.downcast_ref::<Self>().is_some()
    }
}

impl std::fmt::Display for NotConnected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the connected account is not signed in")
    }
}

impl std::error::Error for NotConnected {}

/// An account connected beside the one the app runs on. The provider that has one hands it out
/// through [`crate::MusicProvider::linked`] before any session exists, and the same handle
/// serves every account the app signs in to, one owner at a time.
#[async_trait]
pub trait LinkedLibrary: Send + Sync {
    /// The ways the account can be connected. Cookies are [`SignIn::Secret`].
    fn sign_in_options(&self) -> Vec<SignIn>;

    /// How to run [`SignIn::Secret`] in a browser window, when the service signs in with cookies.
    fn web_sign_in(&self) -> Option<WebSignIn> {
        None
    }

    /// Signs an account in for `owner`, the id of the app's own account. It asks through
    /// `prompt` and reads the answers from `input` as a provider's sign-in does. What it finds
    /// is only held in memory: nothing is stored, and a connection already there is untouched,
    /// until [`LinkedLibrary::keep`] takes it. A failure carries a [`crate::SignInFailure`]
    /// that says why. Must run on the tokio runtime.
    async fn connect(
        &self,
        owner: &str,
        method: SignIn,
        prompt: PromptSink,
        input: InputSource,
    ) -> Result<UserProfile>;

    /// Stores the account the last [`LinkedLibrary::connect`] found and goes live on it, in
    /// place of a connection already there. The app calls it as it takes the connect's answer,
    /// so a cancel can never land between the two. It fails, storing nothing, when the connect
    /// was given up meanwhile. Must be called inside the tokio runtime.
    fn keep(&self) -> Result<()>;

    /// Gives up the connect in flight or not yet kept, so that nothing it found is stored.
    fn abandon(&self);

    /// Where the connection stands in its own history. Every sign-in, sign-out, release and
    /// disconnect moves it on, so work that was asked for at one epoch can tell that it has been
    /// overtaken before it asks the service anything.
    fn epoch(&self) -> u64;

    /// Tries the connection stored for `owner`, as asked at `epoch`, which the caller reads
    /// with [`LinkedLibrary::epoch`] before it hands the work to another thread. Once the
    /// connection has moved on from that epoch this asks the service nothing and answers
    /// [`Link::Absent`], as it does for a connection stored for another owner, which is left as
    /// it is. An error means the service could not be reached or was busy, which says nothing
    /// about the connection. Must run on the tokio runtime.
    async fn restore(&self, owner: &str, epoch: u64) -> Result<Link>;

    /// Lets go of the live connection and keeps what is stored, as when the app's own account
    /// signs out or goes offline. [`LinkedLibrary::restore`] brings it back.
    fn release(&self);

    /// Ends the connection and removes everything it stored. Nothing on the service changes.
    /// The connection is over for this run either way. An error means something it stored could
    /// not be removed: it is then marked so that no later run brings it back, and calling this
    /// again tries the removal again. An error that carries [`CouldReturn`] means even that
    /// mark could not be made.
    fn disconnect(&self) -> Result<()>;

    /// What is stored, whether or not it is live. `None` when nothing is connected.
    fn stored(&self) -> Option<Stored>;

    /// The connected account's playlists in the service's own order, the one of its liked songs
    /// first. Each carries an [`crate::ItemId::linked`] id, belongs to nobody the app can edit as
    /// and is read-only, so no screen offers to change it.
    ///
    /// Every read names `owner`, the app's own account it is made for, and answers
    /// [`NotConnected`] in its error's chain when no usable connection is live for that owner,
    /// so one account never reads through a connection another made.
    async fn playlists(&self, owner: &str) -> Result<Vec<Playlist>>;

    /// The albums the connected account saved. They are albums of the public catalog, under the
    /// ids that catalog knows them by, and open as any album does.
    async fn albums(&self, owner: &str) -> Result<Vec<Album>>;

    /// The whole playlist the connected account knows as `id`, which is the
    /// [`crate::ItemId::linked_id`] of the id it was listed under, read a page at a time and
    /// answered with no page left to ask for.
    ///
    /// It lists only songs of the public catalog: a row that already is one, or a video a guest
    /// matched to one. They are what a guest's search would answer and play as any other. A row
    /// nothing public plays, as a file the account uploaded or a video with no such song, never
    /// becomes a track: nothing of it is listed, and [`Playlist::left_out`] counts how many
    /// there were. A video whose song could not be looked up is neither listed nor counted, and
    /// the answer then says it is [`Playlist::incomplete`], as it does when the read stopped
    /// short. With `preview` the rows go out in order as they are matched, before the whole
    /// list is answered, and the read stops once nobody listens to them.
    async fn playlist(
        &self,
        owner: &str,
        id: &str,
        preview: Option<Sender<PlaylistPreview>>,
    ) -> Result<PlaylistDetail>;
}
