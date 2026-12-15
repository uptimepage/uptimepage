//! Shape of a `sm_live_` API token: its public prefix and how much of it may
//! be stored in plaintext.

/// Public prefix that triggers Bearer authentication. Both halves are checked:
/// `Authorization: Bearer <s>` with `s.starts_with(TOKEN_PREFIX)` routes to
/// the API-token path; everything else falls through to session auth.
pub const TOKEN_PREFIX: &str = "sm_live_";

/// Minimum acceptable value of `prefix_visible_chars`. Below this, the prefix
/// supplies fewer than 48 bits of entropy and the bounded-row-set guarantee
/// behind "lookup is fast and never 500s on collision" breaks down.
pub const MIN_PREFIX_VISIBLE_CHARS: usize = 16;

/// Maximum acceptable value of `prefix_visible_chars`: `sm_live_` plus 21
/// random chars. The prefix is stored in plaintext, so every char it shows is
/// six bits a leaked `token_sha256` no longer hides. At this cap 130 of the
/// 256 random bits stay hidden, which keeps the digest out of reach of a
/// search.
pub const MAX_PREFIX_VISIBLE_CHARS: usize = TOKEN_PREFIX.len() + 21;
