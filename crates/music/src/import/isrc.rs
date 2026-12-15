//! The International Standard Recording Code, checked for shape when it is read.

use std::fmt;

use serde::{Deserialize, Serialize};

/// An ISRC in its compact form, such as `GBUM72205415`: a country code of two letters, a
/// registrant of three letters or digits, and seven digits. Only the shape is checked, so a
/// well-formed code can still name another recording than the one it came with.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Isrc(String);

impl Isrc {
    /// Reads a code written with or without hyphens or spaces and in either case, such as
    /// `gb-um7-22-05415`. `None` when it does not have an ISRC's shape.
    pub fn new(text: &str) -> Option<Self> {
        let code: String = text
            .trim()
            .chars()
            .filter(|c| !matches!(c, '-' | ' '))
            .map(|c| c.to_ascii_uppercase())
            .collect();
        let bytes = code.as_bytes();
        let shaped = bytes.len() == 12
            && bytes[..2].iter().all(u8::is_ascii_uppercase)
            && bytes[2..5]
                .iter()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
            && bytes[5..].iter().all(u8::is_ascii_digit);
        shaped.then_some(Self(code))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Isrc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for Isrc {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::new(&text).ok_or_else(|| format!("not an ISRC: {text}"))
    }
}

impl From<Isrc> for String {
    fn from(isrc: Isrc) -> Self {
        isrc.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_is_read_in_any_spelling_and_refused_out_of_shape() {
        assert_eq!(Isrc::new("GBUM72205415").unwrap().as_str(), "GBUM72205415");
        assert_eq!(
            Isrc::new(" gb-um7-22-05415 ").unwrap().as_str(),
            "GBUM72205415"
        );
        assert!(Isrc::new("GBUM7220541").is_none());
        assert!(Isrc::new("1BUM72205415").is_none());
        assert!(Isrc::new("GBUM7220541X").is_none());
        assert!(Isrc::new("").is_none());
        assert!(serde_json::from_str::<Isrc>("\"nope\"").is_err());
    }
}
