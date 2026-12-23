use anyhow::{Result, bail};

/// The cookies that tell a signed-in header from a guest one.
pub(crate) const PROOF: &[&str] = &["SAPISID", "__Secure-3PAPISID"];

/// Normalizes a `Cookie` header value to `name=value` pairs joined by `; ` and refuses one that
/// carries no proof of a signed-in account. A proof cookie with nothing in it proves nothing.
pub fn header(input: &str) -> Result<String> {
    let pairs: Vec<&str> = input
        .split(';')
        .map(str::trim)
        .filter(|pair| pair.contains('=') && !pair.contains(char::is_whitespace))
        .collect();
    let signed_in = pairs
        .iter()
        .filter_map(|pair| pair.split_once('='))
        .any(|(name, value)| PROOF.contains(&name) && !value.is_empty());
    if !signed_in {
        bail!("the cookies carry no SAPISID or __Secure-3PAPISID");
    }
    Ok(pairs.join("; "))
}

/// Whether a failed request says Google no longer accepts the cookies, rather than that it was
/// busy, broken or out of reach. The pinned `ytmusic` reports a failure as text, so this reads
/// the two things in it that mean a refusal: an HTTP 401, and a cookie store that has lost the
/// cookie requests are signed with.
pub(crate) fn rejected(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let said = cause.to_string();
        said == NO_SIGNING_COOKIE || status(&said).is_some_and(|status| status.starts_with("401"))
    })
}

/// What the pinned `ytmusic` fails a request with when the cookie store holds no SAPISID.
const NO_SIGNING_COOKIE: &str = "cookies have no SAPISID";

/// The HTTP status in one of the pinned `ytmusic`'s request failures, read from the place the
/// client writes it. Google's own message follows it in the same text and may name any status,
/// so nothing after that place is read.
fn status(said: &str) -> Option<&str> {
    if let Some((_, rest)) = said.split_once(" failed (") {
        return rest.split_once(')').map(|(status, _)| status);
    }
    said.split_once(" failed with status ")
        .or_else(|| said.split_once(" returned non-json response with status "))
        .map(|(_, status)| status)
}

#[cfg(test)]
mod tests {
    use super::{header, rejected};

    #[test]
    fn only_a_401_or_a_lost_signing_cookie_is_a_refusal() {
        for refusal in [
            "account/account_menu failed (401 Unauthorized): Request is missing required authentication credential.",
            "account/account_menu failed with status 401 Unauthorized",
            "account/account_menu returned non-json response with status 401 Unauthorized",
            "cookies have no SAPISID",
        ] {
            assert!(rejected(&anyhow::anyhow!(refusal)), "{refusal}");
            // the refusal is found under whatever a caller wrapped it in
            assert!(rejected(
                &anyhow::anyhow!(refusal).context("cannot read the library")
            ));
        }
        for other in [
            // Google's own words after the status may name any status at all
            "account/account_menu failed (503 Service Unavailable): upstream answered status 401",
            "account/account_menu failed (500 Internal Server Error): backend failed (401 Unauthorized)",
            "browse failed with status 503 Service Unavailable",
            "the listener has no SAPISID left to give",
            "account/account_menu failed (429 Too Many Requests): Resource has been exhausted",
            "account/account_menu failed (403 Forbidden): The caller does not have permission",
            "account/account_menu failed with status 500 Internal Server Error",
            "account/account_menu failed with status 503 Service Unavailable",
            "account/account_menu returned non-json response with status 502 Bad Gateway",
            "cannot reach account/account_menu",
            "account menu has no active account",
        ] {
            assert!(!rejected(&anyhow::anyhow!(other)), "{other}");
        }
    }

    #[test]
    fn keeps_a_signed_in_header() {
        let value = header("VISITOR_INFO1_LIVE=abc;  SAPISID=xyz; PREF=f1").unwrap();
        assert_eq!(value, "VISITOR_INFO1_LIVE=abc; SAPISID=xyz; PREF=f1");
    }

    #[test]
    fn accepts_the_secure_variant_alone() {
        assert!(header("__Secure-3PAPISID=xyz").is_ok());
    }

    #[test]
    fn rejects_a_signed_out_header() {
        assert!(header("VISITOR_INFO1_LIVE=abc; PREF=f1").is_err());
    }

    #[test]
    fn rejects_a_proof_cookie_with_no_value() {
        assert!(header("SAPISID=; PREF=f1").is_err());
        assert!(header("__Secure-3PAPISID=").is_err());
        assert!(header("SAPISID=; __Secure-3PAPISID=xyz").is_ok());
    }

    #[test]
    fn rejects_an_empty_header() {
        assert!(header("   ").is_err());
    }
}
