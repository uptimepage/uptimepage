//! Form-encoded URL component escaper. Single owner so the OAuth authorize
//! URL, the invitation accept/decline links, and the post-OAuth redirect
//! query string all agree on encoding (`+` for space, `%2F` for `/`, etc.).

use crate::domain::OrgId;

/// Percent-encodes per `application/x-www-form-urlencoded` rules. The byte
/// stream comes from `url::form_urlencoded::byte_serialize`, so spaces
/// become `+` (not `%20`) — matches what `Location` headers and GitHub's
/// OAuth flow expect.
pub fn url_encode(s: &str) -> String {
    use url::form_urlencoded::byte_serialize;
    byte_serialize(s.as_bytes()).collect()
}

/// Append `key=value` to a query-string buffer, inserting `&` before all but
/// the first pair and form-encoding the value. Single owner so the various
/// list-view link builders assemble query strings identically.
pub fn push_param(buf: &mut String, key: &str, value: &str) {
    if !buf.is_empty() {
        buf.push('&');
    }
    buf.push_str(key);
    buf.push('=');
    buf.push_str(&url_encode(value));
}

/// Assemble an `application/x-www-form-urlencoded` body (or query tail)
/// from key/value pairs — one owner for the OAuth token-exchange payloads.
pub fn form_body(pairs: &[(&str, &str)]) -> String {
    let mut buf = String::new();
    for (k, v) in pairs {
        push_param(&mut buf, k, v);
    }
    buf
}

/// Same-origin path predicate for `?redirect_after=` style query params.
/// Accepts `/foo`, `/foo/bar`, `/`; rejects `//evil.test`, `/\evil.test`,
/// `https://evil.test`, the empty string. Centralised so the login page link,
/// the OAuth callback final redirect, and any future redirect-honoring
/// surfaces agree on the policy.
pub fn safe_redirect_target(raw: &str) -> Option<&str> {
    let s = raw.trim();
    // Browsers strip ASCII tab and newline from anywhere in a URL, so a value
    // the leading-character checks below accept, `/\t/evil.test`, still
    // navigates to `//evil.test`. Refuse every control byte instead of trying
    // to pattern-match around them.
    if s.bytes().any(|b| b.is_ascii_control()) {
        return None;
    }
    if !s.starts_with('/') {
        return None;
    }
    let rest = &s[1..];
    if rest.starts_with('/') || rest.starts_with('\\') {
        return None;
    }
    Some(s)
}

/// The query parameter an operator page link names its org with, so a member
/// of several opens it in the org it is about.
pub const ORG_PARAM: &str = "org";

/// `<path>?org=<uuid>`: an operator page path that names its org.
pub fn org_path(path: &str, org: OrgId) -> String {
    format!("{path}?{ORG_PARAM}={}", org.0)
}

/// [`org_path`] on the app's base URL, for a link sent out of the app in an
/// alert or a mail. `None` when the base URL is unset, so no half-formed link
/// is sent.
pub fn org_link(base: &str, path: &str, org: OrgId) -> Option<String> {
    let base = base.trim_end_matches('/');
    (!base.is_empty()).then(|| format!("{base}{}", org_path(path, org)))
}

/// Build a tokenised action link `<base><path>?token=<urlencoded>`. `base` is
/// the configured public base URL (trailing slash tolerated); `path` is an
/// absolute path beginning with `/`. Single owner so the magic-link,
/// invitation, and account-recovery links all trim and encode identically.
pub fn token_link(base: &str, path: &str, token: &str) -> String {
    let base = base.trim_end_matches('/');
    format!("{base}{path}?token={}", url_encode(token))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_link_trims_base_and_encodes_token() {
        assert_eq!(
            token_link("https://x.test/", "/invitations/accept", "a b/c"),
            "https://x.test/invitations/accept?token=a+b%2Fc"
        );
        assert_eq!(
            token_link("https://x.test", "/auth/magic-link/verify", "tok"),
            "https://x.test/auth/magic-link/verify?token=tok"
        );
    }

    #[test]
    fn org_link_names_the_org_and_needs_a_base() {
        let org = OrgId(uuid::Uuid::from_u128(7));
        assert_eq!(
            org_link("https://x.test/", "/incidents/1", org).as_deref(),
            Some("https://x.test/incidents/1?org=00000000-0000-0000-0000-000000000007")
        );
        assert_eq!(org_link("", "/incidents/1", org), None);
        assert_eq!(org_link("/", "/incidents/1", org), None);
    }

    #[test]
    fn safe_redirect_target_accepts_same_origin_paths() {
        assert_eq!(safe_redirect_target("/"), Some("/"));
        assert_eq!(safe_redirect_target("/foo"), Some("/foo"));
        assert_eq!(safe_redirect_target("/foo/bar?x=1"), Some("/foo/bar?x=1"));
    }

    #[test]
    fn safe_redirect_target_rejects_scheme_and_protocol_relative() {
        assert!(safe_redirect_target("").is_none());
        assert!(safe_redirect_target("//evil.test").is_none());
        assert!(safe_redirect_target("/\\evil.test").is_none());
        assert!(safe_redirect_target("https://evil.test").is_none());
        assert!(safe_redirect_target("javascript:alert(1)").is_none());
    }

    /// A browser deletes these bytes before resolving the URL, so each of these
    /// reaches `//evil.test` while looking same-origin to a leading-byte check.
    #[test]
    fn safe_redirect_target_rejects_control_bytes_browsers_strip() {
        for raw in ["/\t/evil.test", "/\n/evil.test", "/\r/evil.test"] {
            assert!(safe_redirect_target(raw).is_none(), "{raw:?}");
        }
        assert!(safe_redirect_target("/foo\u{0}bar").is_none());
        // Surrounding whitespace is still trimmed, not a reason to refuse.
        assert_eq!(safe_redirect_target("  /foo  "), Some("/foo"));
    }
}
