//! `patchbay://session/<uuid>` deep-link parsing, strict validation, and URI formatting
//! (`pb-20261110-05`).

use url::Url;
use uuid::Uuid;

pub const SCHEME: &str = "patchbay";
pub const SESSION_HOST: &str = "session";

/// Parse and strictly validate a `patchbay://session/<uuid>` deep link, returning the
/// canonical lowercase hyphenated `code_sessions.id` UUID on success.
///
/// Rejects any other scheme or host, userinfo, ports, queries, fragments, extra path segments,
/// trailing slashes, percent-encoding, and non-canonical UUID forms (braced, URN, unhyphenated).
pub fn parse_session_url(url: &Url) -> Option<String> {
    if url.scheme() != SCHEME {
        return None;
    }
    if !url.host_str().is_some_and(|h| h.eq_ignore_ascii_case(SESSION_HOST)) {
        return None;
    }
    if url.port().is_some() || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let id = url.path().strip_prefix('/')?;
    parse_canonical_uuid(id)
}

/// Parse a raw URL string into a canonical `code_sessions.id` UUID if it is a valid
/// `patchbay://session/<uuid>` deep link.
#[cfg_attr(not(test), allow(dead_code))]
pub fn parse_session_str(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    parse_session_url(&url)
}

/// Validate a canonical 36-character hyphenated UUID (`8-4-4-4-12`), returning its lowercase
/// canonical string.
pub fn parse_canonical_uuid(raw: &str) -> Option<String> {
    if raw.len() != 36 || !raw.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return None;
    }
    let parsed = Uuid::parse_str(raw).ok()?;
    Some(parsed.hyphenated().to_string())
}

/// Build the canonical `patchbay://session/<uuid>` URI for a session ID, or `None` if `id`
/// is not a valid canonical UUID.
pub fn session_uri(id: &str) -> Option<String> {
    parse_canonical_uuid(id).map(|uuid| format!("{SCHEME}://{SESSION_HOST}/{uuid}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_session_deep_links() {
        let id = "00000000-0000-4000-8000-000000000001";
        assert_eq!(parse_session_str(&format!("patchbay://session/{id}")), Some(id.to_owned()));

        // Uppercase scheme, host, or hex digits normalize to lowercase canonical UUID.
        assert_eq!(
            parse_session_str("PATCHBAY://SESSION/00000000-0000-4000-8000-0000000000AB"),
            Some("00000000-0000-4000-8000-0000000000ab".to_owned())
        );

        // Non-v4 UUIDs (e.g. from synthetic fixtures or external v7/custom rows) are accepted
        // provided they are valid canonical 8-4-4-4-12 hyphenated UUIDs.
        let fixture_id = "e2a1b3c4-5d6e-7f8a-9b0c-1d2e3f4a5b6c";
        assert_eq!(parse_session_str(&format!("patchbay://session/{fixture_id}")), Some(fixture_id.to_owned()));
    }

    #[test]
    fn rejects_malformed_unknown_and_hostile_urls() {
        let id = "00000000-0000-4000-8000-000000000001";
        for bad in [
            "",
            "   ",
            "not a url",
            // Wrong scheme
            &format!("https://session/{id}"),
            &format!("http://session/{id}"),
            &format!("file://session/{id}"),
            &format!("javascript:alert(1)//{id}"),
            // Wrong or missing host/path
            &format!("patchbay://chat/{id}"),
            &format!("patchbay://settings/{id}"),
            &format!("patchbay:///session/{id}"),
            &format!("patchbay://{id}"),
            "patchbay://session",
            "patchbay://session/",
            // Extra path segments or trailing slash
            &format!("patchbay://session/{id}/"),
            &format!("patchbay://session/{id}/extra"),
            &format!("patchbay://session/prefix/{id}"),
            // Authority smuggling, ports, queries, fragments
            &format!("patchbay://user@session/{id}"),
            &format!("patchbay://user:pass@session/{id}"),
            &format!("patchbay://session:4420/{id}"),
            &format!("patchbay://session/{id}?action=exec"),
            &format!("patchbay://session/{id}#fragment"),
            // Non-canonical UUID encodings (braced, URN, unhyphenated, wrong hyphen placement)
            "patchbay://session/00000000000040008000000000000001",
            &format!("patchbay://session/{{{id}}}"),
            &format!("patchbay://session/urn:uuid:{id}"),
            "patchbay://session/000000000-0000-4000-8000-00000000001",
            // Traversal / injection / control chars / percent-encoding
            "patchbay://session/..%2f..%2fetc%2fpasswd",
            &format!("patchbay://session/{id}%00"),
            &format!("patchbay://session/%300000000-0000-4000-8000-00000000001"),
            "patchbay://session/'; DROP TABLE code_sessions;--",
            "patchbay://session/$(whoami)",
            "patchbay://session/not-a-uuid",
        ] {
            assert_eq!(parse_session_str(bad), None, "must reject {bad:?}");
        }
    }

    #[test]
    fn formats_session_uri_only_for_valid_canonical_uuids() {
        assert_eq!(
            session_uri("00000000-0000-4000-8000-000000000001").as_deref(),
            Some("patchbay://session/00000000-0000-4000-8000-000000000001")
        );
        assert_eq!(
            session_uri("00000000-0000-4000-8000-0000000000AB").as_deref(),
            Some("patchbay://session/00000000-0000-4000-8000-0000000000ab")
        );
        assert_eq!(session_uri("not-a-uuid"), None);
        assert_eq!(session_uri("00000000000040008000000000000001"), None);
    }
}
