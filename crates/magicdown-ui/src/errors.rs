//! Daemon error strings are API-shaped (`pass reset_progress=true to restart`) and must not
//! reach the user verbatim. This module maps the known shapes to a human sentence while
//! keeping the original text for the copy affordance and the Info tab.
//!
//! Unknown strings pass through unchanged: those are Magic Down's own validation messages
//! ("Please enter a download URL first"), which are already written for humans.

use crate::i18n::{Locale, TextKey, tr};

/// A follow-up the UI can offer for a mapped error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorAction {
    None,
    /// The remote file changed under a partial download; only a full restart can continue.
    RestartFromZero,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorExplanation {
    /// Human sentence shown in place of the raw daemon text.
    pub summary: String,
    /// Original daemon message, kept for copy / the Info tab.
    pub raw: String,
    pub action: ErrorAction,
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

/// Maps a daemon error string to a human sentence for the current locale.
pub fn explain_error(raw: &str, loc: Locale) -> ErrorExplanation {
    let lower = raw.to_lowercase();
    let (key, action) = if contains_any(
        &lower,
        &[
            "resource validator changed",
            "size mismatch",
            "reset_progress",
            "etag changed",
            "last-modified changed",
        ],
    ) {
        (TextKey::ErrFileChangedSummary, ErrorAction::RestartFromZero)
    } else if contains_any(
        &lower,
        &["no space left", "not enough space", "enospc", "disk full"],
    ) {
        (TextKey::ErrOutOfSpaceSummary, ErrorAction::None)
    } else if contains_any(
        &lower,
        &[
            "access is denied",
            "permission denied",
            "os error 5",
            "read-only file system",
        ],
    ) {
        (TextKey::ErrAccessDeniedSummary, ErrorAction::None)
    } else if contains_any(
        &lower,
        &[
            "timed out",
            "timeout",
            "connection refused",
            "connection reset",
            "dns",
            "network is unreachable",
            "failed to connect",
            "error sending request",
        ],
    ) {
        (TextKey::ErrNetworkSummary, ErrorAction::None)
    } else if contains_any(&lower, &["http 404", "status 404", "not found (404)"]) {
        (TextKey::ErrHttpNotFoundSummary, ErrorAction::None)
    } else if contains_any(
        &lower,
        &["http 401", "http 403", "status 401", "status 403", "unauthorized"],
    ) {
        (TextKey::ErrHttpAuthSummary, ErrorAction::None)
    } else {
        return ErrorExplanation {
            summary: raw.to_string(),
            raw: raw.to_string(),
            action: ErrorAction::None,
        };
    };
    ErrorExplanation {
        summary: tr(loc, key).to_string(),
        raw: raw.to_string(),
        action,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validator_mismatch_becomes_a_restart_prompt() {
        let raw = "resource validator changed or size mismatch (etag); pass reset_progress=true to restart";
        let explained = explain_error(raw, Locale::En);
        assert_eq!(explained.summary, tr(Locale::En, TextKey::ErrFileChangedSummary));
        assert_eq!(explained.action, ErrorAction::RestartFromZero);
        // The raw text is preserved for the copy affordance / Info tab.
        assert_eq!(explained.raw, raw);
    }

    #[test]
    fn known_failures_map_to_human_sentences() {
        let cases = [
            ("No space left on device (os error 28)", TextKey::ErrOutOfSpaceSummary),
            ("Access is denied. (os error 5)", TextKey::ErrAccessDeniedSummary),
            ("failed to connect: connection timed out", TextKey::ErrNetworkSummary),
            (
                "probe failed; http error: error sending request for url (https://proof.ovh.net/x)",
                TextKey::ErrNetworkSummary,
            ),
            ("server answered HTTP 404", TextKey::ErrHttpNotFoundSummary),
            ("server answered HTTP 403", TextKey::ErrHttpAuthSummary),
        ];
        for (raw, key) in cases {
            let explained = explain_error(raw, Locale::En);
            assert_eq!(explained.summary, tr(Locale::En, key), "{raw}");
            assert_eq!(explained.raw, raw);
            assert_eq!(explained.action, ErrorAction::None);
        }
    }

    #[test]
    fn our_own_validation_text_is_not_rewritten() {
        let raw = "Please enter a download URL first";
        let explained = explain_error(raw, Locale::En);
        assert_eq!(explained.summary, raw);
        assert_eq!(explained.action, ErrorAction::None);
    }

    #[test]
    fn vietnamese_locale_translates_the_mapped_sentence() {
        let raw = "No space left on device";
        let explained = explain_error(raw, Locale::Vi);
        assert_eq!(explained.summary, tr(Locale::Vi, TextKey::ErrOutOfSpaceSummary));
        assert_ne!(explained.summary, tr(Locale::En, TextKey::ErrOutOfSpaceSummary));
    }
}
