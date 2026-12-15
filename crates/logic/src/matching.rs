//! Finding the playable song an imported recording names: a pure decision over named evidence,
//! and an async search ladder that asks a narrow [`Catalog`] for candidates.
//!
//! The desktop app implements [`Catalog`] over the signed-in session, the benchmark over recorded
//! answers and the Android app over its own client. Nothing here holds a score the caller sees:
//! an [`Outcome`] says only whether a pick is confident, and a [`Doubt`] says why it is not.

mod artists;
mod catalog;
mod decide;
mod evidence;
mod form;
mod ladder;
mod memory;
mod normalise;
mod policy;
#[cfg(any(test, feature = "bench"))]
pub mod recorded;
mod script;

pub use catalog::{Candidate, Catalog, Endpoint, Lookup, Request, RequestKey, Upload};
pub use decide::{Doubt, Outcome, decide, held_back_by_length};
#[cfg(any(test, feature = "bench"))]
pub use evidence::{
    AlbumMatch, ArtistMatch, Evidence, ExplicitMatch, Featured, IsrcMatch, Length, QualifierMatch,
    TitleMatch, VersionMatch, YearMatch, observe,
};
pub use ladder::{Import, Matched, Verdict, every_search};
pub use memory::Memory;
pub use policy::{Policy, Weights};

/// The version of the matcher's rules, stored with every automatic result, which is reused only
/// while the version is equal. Bump it whenever a change could decide a recording differently,
/// above all one that could turn a no-match into a match: a new tier, a new band or weight in
/// [`Policy::default`], or a new way to read a title or an artist.
pub const MATCHER: u32 = 8;

#[cfg(test)]
mod tests {
    mod replay;
}
