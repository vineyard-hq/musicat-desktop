//! A second account connected beside the one the app runs on, such as a YouTube account beside
//! the Musicat account. Its library is read and never written: the trait has no method that
//! changes anything on the service, so a connection cannot like, edit or add.

use anyhow::Result;
use async_trait::async_trait;

use crate::{InputSource, PromptSink, SignIn, UserProfile, WebSignIn};

/// What a connection keeps on disk, read with no network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stored {
    /// The id of the app's own account that made the connection. No other account may use it.
    pub owner: String,
    /// The connected account's name as it was when the connection was made.
    pub name: String,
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

    /// Connects an account for `owner`, the id of the app's own account, and keeps it on disk for
    /// that owner alone. It asks through `prompt` and reads the answers from `input` as a
    /// provider's sign-in does, and takes the place of a connection already there. Must run on
    /// the tokio runtime.
    async fn connect(
        &self,
        owner: &str,
        method: SignIn,
        prompt: PromptSink,
        input: InputSource,
    ) -> Result<UserProfile>;

    /// Gives up the connect in flight, so that whatever it finds afterwards is not kept.
    fn abandon(&self);

    /// Tries the connection stored for `owner`. One stored for another owner answers
    /// [`Link::Absent`] and is left as it is. An error means the service could not be reached,
    /// which says nothing about the connection. Must run on the tokio runtime.
    async fn restore(&self, owner: &str) -> Result<Link>;

    /// Lets go of the live connection and keeps what is stored, as when the app's own account
    /// signs out or goes offline. [`LinkedLibrary::restore`] brings it back.
    fn release(&self);

    /// Ends the connection and removes everything it stored. Nothing on the service changes.
    fn disconnect(&self);

    /// What is stored, whether or not it is live. `None` when nothing is connected.
    fn stored(&self) -> Option<Stored>;
}
