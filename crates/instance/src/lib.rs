//! Which Musicat this process is: the person's own, or a named instance with folders, an
//! instance pipe and a keychain entry of its own, so a test build never reads or writes the
//! person's queue, settings, sign-ins or vault key.

use std::fmt;
use std::sync::OnceLock;

/// The environment variable that names the instance, such as `MUSICAT_INSTANCE=review`.
pub const VARIABLE: &str = "MUSICAT_INSTANCE";
/// The name every folder, the pipe and the keychain entry of the person's own Musicat go by.
const OWN: &str = "musicat";
/// What [`VARIABLE`] says to use the person's own Musicat, for a debug build that should.
const OWN_WORD: &str = "default";
/// The instance a debug build is when [`VARIABLE`] is unset, so a build from a checkout never
/// lands on the person's own data by accident.
const DEBUG: &str = "dev";
/// The name every folder of the person's own Musicat went by before the rename. An instance
/// named after it would open that data, so names starting with it are refused.
const RETIRED: &str = "prototype";
/// The longest instance name, so folder and pipe names stay short.
const LONGEST: usize = 32;

/// One Musicat instance: the folder name under each platform folder, the instance pipe and the
/// keychain entry, all derived from one name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instance {
    name: String,
    own: bool,
}

/// Why [`VARIABLE`] names no instance.
#[derive(Debug, PartialEq, Eq)]
pub struct Refused(String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{VARIABLE}={:?} is not an instance name: use 1 to {LONGEST} lowercase letters, \
             digits or dashes, starting with a letter or digit and not with \"{RETIRED}\", or \"{OWN_WORD}\"",
            self.0
        )
    }
}

impl std::error::Error for Refused {}

impl Instance {
    /// The instance this process is, read from [`VARIABLE`] once. A name that is not valid
    /// stops the process with a message rather than falling back to the person's own data.
    pub fn current() -> &'static Instance {
        static CURRENT: OnceLock<Instance> = OnceLock::new();
        CURRENT.get_or_init(|| {
            let value = std::env::var(VARIABLE).ok();
            match Self::named(value.as_deref(), cfg!(debug_assertions)) {
                Ok(instance) => instance,
                Err(refused) => {
                    eprintln!("musicat: {refused}");
                    std::process::exit(2);
                }
            }
        })
    }

    /// The instance `value` names. Unset means the person's own Musicat for a release build
    /// and [`DEBUG`] for a debug one.
    pub fn named(value: Option<&str>, debug: bool) -> Result<Instance, Refused> {
        let own = || Instance {
            name: OWN.to_owned(),
            own: true,
        };
        let suffix = match value.map(str::trim) {
            None | Some("") => match debug {
                true => DEBUG,
                false => return Ok(own()),
            },
            Some(OWN_WORD) => return Ok(own()),
            Some(name) => name,
        };
        let valid = suffix.len() <= LONGEST
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            && suffix
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_alphanumeric())
            && !suffix.starts_with(RETIRED);
        match valid {
            true => Ok(Instance {
                name: format!("{OWN}-{suffix}"),
                own: false,
            }),
            false => Err(Refused(suffix.to_owned())),
        }
    }

    /// The folder this instance keeps under each platform folder (cache, data, config, state).
    pub fn folder(&self) -> &str {
        &self.name
    }

    /// The name of the pipe or socket a second launch of this instance hands over through.
    pub fn pipe(&self) -> String {
        format!("{}.sock", self.name)
    }

    /// The keychain entry, as its URL and user, that the vault's master key is kept under.
    pub fn keychain(&self) -> (String, String) {
        (format!("{}://kept-tracks", self.name), self.name.clone())
    }

    /// Whether this is the person's own Musicat. Only that one may change system-wide state,
    /// such as the entry that launches Musicat at login.
    pub fn is_own(&self) -> bool {
        self.own
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn unset_is_the_person_own_musicat_only_in_a_release_build() {
        let release = Instance::named(None, false).unwrap();
        assert!(release.is_own());
        assert_eq!(release.pipe(), "musicat.sock");
        let debug = Instance::named(None, true).unwrap();
        assert!(!debug.is_own());
        assert_eq!(debug.folder(), "musicat-dev");
        assert_eq!(debug.pipe(), "musicat-dev.sock");
        assert!(Instance::named(Some("default"), true).unwrap().is_own());
    }

    #[test]
    fn a_named_instance_gets_its_own_folder_pipe_and_keychain() {
        let review = Instance::named(Some("review-2"), false).unwrap();
        assert!(!review.is_own());
        assert_eq!(review.folder(), "musicat-review-2");
        assert_eq!(review.pipe(), "musicat-review-2.sock");
        assert_eq!(
            review.keychain(),
            (
                "musicat-review-2://kept-tracks".to_owned(),
                "musicat-review-2".to_owned()
            )
        );
    }

    #[test]
    fn a_name_that_could_reach_another_folder_is_refused() {
        for bad in [
            "../x",
            "a/b",
            "Big",
            "-dash",
            "a b",
            "x".repeat(33).as_str(),
            "prototype",
            "prototype-dev",
        ] {
            assert!(
                Instance::named(Some(bad), false).is_err(),
                "{bad} was taken"
            );
        }
    }

    /// Every folder, pipe and keychain name comes from [`Instance`], so a new one cannot land
    /// in the person's own data while a test instance runs.
    #[test]
    fn no_other_crate_names_the_musicat_folder() {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut found = Vec::new();
        visit(&crates, &mut found);
        assert!(
            found.is_empty(),
            "spell these through instance::Instance: {found:?}"
        );
    }

    /// The folder shares its name with the command, the link scheme and user agents, so only
    /// the spellings a path, pipe or keychain entry would use count.
    fn spells_a_folder(text: &str) -> bool {
        [
            format!("join(\"{OWN}\")"),
            format!("\"{OWN}-dev"),
            format!("\"{OWN}.sock"),
            format!("\"{OWN}://kept-tracks"),
        ]
        .iter()
        .any(|needle| text.contains(needle.as_str()))
    }

    fn visit(dir: &Path, found: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            if path.is_dir() {
                if name != "target" && name != "instance" {
                    visit(&path, found);
                }
            } else if path.extension().is_some_and(|ext| ext == "rs")
                && std::fs::read_to_string(&path).is_ok_and(|text| spells_a_folder(&text))
            {
                found.push(path.display().to_string());
            }
        }
    }
}
