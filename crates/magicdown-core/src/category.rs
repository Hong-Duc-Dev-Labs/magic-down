use magicdown_protocol::{CategoryPattern, CategoryPatternField, CategoryRule, DownloadCategory};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Inputs available when evaluating category rules for one download.
#[derive(Debug, Clone, Copy)]
pub struct CategoryMatchInput<'a> {
    pub url: &'a str,
    pub page_url: Option<&'a str>,
    pub filename: &'a str,
}

/// Outcome of matching a rule list: the winning category plus an optional dedicated folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryDecision {
    pub category: DownloadCategory,
    pub folder: Option<PathBuf>,
    /// Id of the winning rule, or `None` when the extension fallback was used.
    pub rule_id: Option<String>,
}

/// Where the chosen save folder came from, in descending priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SaveDirSource {
    Request,
    Rule,
    Category,
    Default,
}

/// Decisions that must survive until the download probe so category/filename rules can be
/// re-evaluated with the probed filename (Content-Disposition, redirects).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleReEvalState {
    /// Caller chose a category that differs from the rule result: probe rules must not override it.
    pub category_pinned: bool,
    /// Caller supplied an explicit save folder: probe rules must not move it.
    pub save_dir_pinned: bool,
    /// Browser/MCP adds keep rule and category folders strictly under the download root.
    pub enforce_under_root: bool,
}

/// Filename inferred from the URL path (sanitized), falling back to `download.bin`.
pub fn infer_name_from_url(raw: &str) -> String {
    url::Url::parse(raw)
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut s| s.next_back())
                .filter(|s| !s.is_empty())
                .map(crate::probe::sanitize_windows_filename)
        })
        .unwrap_or_else(|| "download.bin".to_string())
}

/// Returns true when a pattern string is syntactically valid: non-empty after trimming and no
/// trailing unescaped backslash.
pub fn glob_is_valid(pattern: &str) -> bool {
    parse_glob(pattern.trim()).is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlobToken {
    AnySeq,
    AnyOne,
    Literal(char),
}

fn parse_glob(pattern: &str) -> Option<Vec<GlobToken>> {
    if pattern.is_empty() {
        return None;
    }
    let mut tokens = Vec::new();
    let lower = pattern.to_lowercase();
    let mut chars = lower.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '*' => tokens.push(GlobToken::AnySeq),
            '?' => tokens.push(GlobToken::AnyOne),
            '\\' => {
                // A trailing escape is invalid and must never be interpreted as a wildcard.
                let next = chars.next()?;
                tokens.push(GlobToken::Literal(next));
            }
            other => tokens.push(GlobToken::Literal(other)),
        }
    }
    Some(tokens)
}

/// Case-insensitive glob match with `*`/`?` wildcards and `\` escaping. Empty or invalid
/// patterns never match and never panic.
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    let Some(tokens) = parse_glob(pattern.trim()) else {
        return false;
    };
    let text: Vec<char> = text.to_lowercase().chars().collect();
    let mut p = 0usize;
    let mut t = 0usize;
    let mut star: Option<usize> = None;
    let mut star_text = 0usize;

    while t < text.len() {
        if p < tokens.len()
            && match tokens[p] {
                GlobToken::AnyOne => true,
                GlobToken::Literal(ch) => ch == text[t],
                GlobToken::AnySeq => false,
            }
        {
            p += 1;
            t += 1;
        } else if p < tokens.len() && tokens[p] == GlobToken::AnySeq {
            star = Some(p);
            star_text = t;
            p += 1;
        } else if let Some(star_pos) = star {
            p = star_pos + 1;
            star_text += 1;
            t = star_text;
        } else {
            return false;
        }
    }
    while p < tokens.len() && tokens[p] == GlobToken::AnySeq {
        p += 1;
    }
    p == tokens.len()
}

fn filename_extension(filename: &str) -> &str {
    Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
}

fn pattern_matches(pattern: &CategoryPattern, input: &CategoryMatchInput<'_>) -> bool {
    let field_value = match pattern.field {
        CategoryPatternField::Url => input.url,
        CategoryPatternField::PageUrl => input.page_url.unwrap_or(""),
        CategoryPatternField::Filename => input.filename,
        CategoryPatternField::Extension => filename_extension(input.filename),
    };
    let raw = pattern.pattern.trim();
    if raw.is_empty() {
        return false;
    }
    // Extension patterns are written without the leading dot; accepting `.zip` as a convenience
    // keeps hand-edited settings working without changing the canonical form.
    let glob = if pattern.field == CategoryPatternField::Extension {
        raw.strip_prefix('.').unwrap_or(raw)
    } else {
        raw
    };
    glob_matches(glob, field_value)
}

/// True when a rule is enabled, has patterns, and satisfies its Any/All match mode.
/// Empty pattern lists and invalid patterns never match.
pub fn rule_matches(rule: &CategoryRule, input: &CategoryMatchInput<'_>) -> bool {
    if !rule.enabled || rule.patterns.is_empty() {
        return false;
    }
    if rule.match_all {
        rule.patterns.iter().all(|p| pattern_matches(p, input))
    } else {
        rule.patterns.iter().any(|p| pattern_matches(p, input))
    }
}

/// Evaluates ordered category rules; the first matching enabled rule wins. Falls back to the
/// extension-based [`categorize_filename`] when no rule matches.
pub fn resolve_category(rules: &[CategoryRule], input: &CategoryMatchInput<'_>) -> CategoryDecision {
    for rule in rules {
        if rule_matches(rule, input) {
            return CategoryDecision {
                category: rule.category,
                folder: rule.folder.clone(),
                rule_id: Some(rule.id.clone()),
            };
        }
    }
    CategoryDecision {
        category: categorize_filename(input.filename),
        folder: None,
        rule_id: None,
    }
}

/// Resolves the destination folder with explicit precedence:
/// request dir > matched rule folder > remembered category dir > default download dir.
/// Remembered category dirs are settings-wide, so they also apply to CLI, aria2 RPC and batch
/// adds that do not pass an explicit save folder.
pub fn resolve_save_dir(
    explicit: Option<&Path>,
    rule_folder: Option<&Path>,
    category_dirs: &BTreeMap<String, PathBuf>,
    category: DownloadCategory,
    default_dir: &Path,
) -> (PathBuf, SaveDirSource) {
    if let Some(dir) = explicit {
        return (dir.to_path_buf(), SaveDirSource::Request);
    }
    if let Some(dir) = rule_folder {
        return (dir.to_path_buf(), SaveDirSource::Rule);
    }
    if let Some(dir) = category_dirs.get(category.as_str()) {
        return (dir.clone(), SaveDirSource::Category);
    }
    (default_dir.to_path_buf(), SaveDirSource::Default)
}

/// Infers a `DownloadCategory` from a filename's extension.
pub fn categorize_filename(filename: &str) -> DownloadCategory {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    match ext.as_str() {
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "flv" | "wmv" | "m4v" | "ts" => {
            DownloadCategory::Videos
        }
        "mp3" | "flac" | "wav" | "aac" | "ogg" | "m4a" | "opus" | "wma" => DownloadCategory::Music,
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "epub"
        | "csv" | "rtf" => DownloadCategory::Documents,
        "zip" | "7z" | "rar" | "tar" | "gz" | "xz" | "bz2" | "zst" | "iso" => {
            DownloadCategory::Archives
        }
        "exe" | "msi" | "msix" | "appx" | "bat" | "cmd" | "ps1" | "apk" | "dmg" | "deb"
        | "rpm" => DownloadCategory::Programs,
        _ => DownloadCategory::Other,
    }
}

/// Returns the subfolder name associated with a category.
pub fn category_subfolder(category: DownloadCategory) -> &'static str {
    match category {
        DownloadCategory::Videos => "Videos",
        DownloadCategory::Music => "Music",
        DownloadCategory::Documents => "Documents",
        DownloadCategory::Archives => "Archives",
        DownloadCategory::Programs => "Programs",
        DownloadCategory::Other => "Other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(id: &str, category: DownloadCategory, patterns: Vec<CategoryPattern>, match_all: bool) -> CategoryRule {
        CategoryRule {
            id: id.into(),
            name: id.into(),
            patterns,
            match_all,
            category,
            folder: None,
            enabled: true,
        }
    }

    fn pat(field: CategoryPatternField, pattern: &str) -> CategoryPattern {
        CategoryPattern {
            field,
            pattern: pattern.into(),
        }
    }

    fn input<'a>(url: &'a str, page_url: Option<&'a str>, filename: &'a str) -> CategoryMatchInput<'a> {
        CategoryMatchInput { url, page_url, filename }
    }

    #[test]
    fn glob_wildcards_escaping_case_and_unicode() {
        assert!(glob_matches("*.MP4", "clip.mp4"));
        assert!(glob_matches("https://*.example.com/*", "HTTPS://CDN.Example.COM/a.zip"));
        assert!(glob_matches("a?c", "abc"));
        assert!(!glob_matches("a?c", "ac"));
        assert!(glob_matches("file\\*name", "file*name"));
        assert!(!glob_matches("file\\*name", "fileXname"));
        assert!(glob_matches("a\\\\b", "a\\b"));
        // `?` consumes one Unicode scalar, not one byte.
        assert!(glob_matches("t?i", "tải"));
        assert!(glob_matches("*xuống*", "TẢI_XUỐNG.mp4"));
        assert!(glob_matches("**", "anything"));
        assert!(!glob_matches("", "anything"));
        assert!(!glob_matches("   ", "anything"));
        assert!(!glob_matches("abc\\", "abc"));
        assert!(!glob_is_valid("abc\\"));
        assert!(glob_is_valid("abc\\\\"));
    }

    #[test]
    fn rules_support_any_all_disabled_and_priority() {
        let rules = vec![
            CategoryRule { enabled: false, ..rule("off", DownloadCategory::Videos, vec![pat(CategoryPatternField::Url, "*")], false) },
            rule("first", DownloadCategory::Documents, vec![pat(CategoryPatternField::Url, "https://docs.example/*")], false),
            rule("second", DownloadCategory::Videos, vec![pat(CategoryPatternField::Url, "*")], false),
        ];
        let decision = resolve_category(&rules, &input("https://docs.example/a.bin", None, "a.bin"));
        assert_eq!(decision.category, DownloadCategory::Documents);
        assert_eq!(decision.rule_id.as_deref(), Some("first"));

        // Disabled rule is skipped; next matching rule wins.
        let decision = resolve_category(&rules, &input("https://other.example/a.bin", None, "a.bin"));
        assert_eq!(decision.category, DownloadCategory::Videos);
        assert_eq!(decision.rule_id.as_deref(), Some("second"));
    }

    #[test]
    fn any_and_all_semantics_and_empty_or_invalid_patterns() {
        let all = rule(
            "all",
            DownloadCategory::Music,
            vec![
                pat(CategoryPatternField::Url, "*music.example*"),
                pat(CategoryPatternField::Filename, "*.flac"),
            ],
            true,
        );
        assert!(rule_matches(&all, &input("https://music.example/x", None, "song.flac")));
        assert!(!rule_matches(&all, &input("https://music.example/x", None, "song.mp4")));

        let any = rule(
            "any",
            DownloadCategory::Music,
            vec![
                pat(CategoryPatternField::Url, "*music.example*"),
                pat(CategoryPatternField::Filename, "*.flac"),
            ],
            false,
        );
        assert!(rule_matches(&any, &input("https://other.example/x", None, "song.flac")));

        // Empty pattern list never matches, even with match_all (no vacuous truth).
        let empty = rule("empty", DownloadCategory::Other, vec![], true);
        assert!(!rule_matches(&empty, &input("https://a.example/x", None, "x.zip")));

        // Empty and trailing-backslash patterns are treated as non-matching, never panic.
        let invalid = rule(
            "invalid",
            DownloadCategory::Programs,
            vec![
                pat(CategoryPatternField::Url, ""),
                pat(CategoryPatternField::Filename, "bad\\"),
                pat(CategoryPatternField::Extension, "  "),
            ],
            false,
        );
        assert!(!rule_matches(&invalid, &input("https://a.example/x", None, "x.exe")));
        let invalid_all = CategoryRule { match_all: true, ..invalid.clone() };
        assert!(!rule_matches(&invalid_all, &input("https://a.example/x", None, "x.exe")));
    }

    #[test]
    fn fields_match_url_page_url_filename_and_extension_without_dot() {
        let cases = [
            (CategoryPatternField::Url, "https://cdn.example/*", Some("https://cdn.example/archive.tar.gz")),
            (CategoryPatternField::PageUrl, "*forums.example/thread/*", None),
            (CategoryPatternField::Filename, "report-??.pdf", Some("https://cdn.example/other")),
            (CategoryPatternField::Extension, "PDF", Some("https://cdn.example/report-01.PDF")),
            (CategoryPatternField::Extension, ".pdf", Some("https://cdn.example/report-01.pdf")),
        ];
        for (field, pattern, url) in cases {
            let rule = rule("r", DownloadCategory::Documents, vec![pat(field, pattern)], false);
            let default_url = "https://cdn.example/files/report-01.pdf";
            let decision = resolve_category(
                &[rule],
                &input(
                    url.unwrap_or(default_url),
                    Some("https://forums.example/thread/42"),
                    "report-01.pdf",
                ),
            );
            assert_eq!(decision.rule_id.as_deref(), Some("r"), "field {field:?} pattern {pattern}");
        }

        // Extension "pdf" must not match a URL/name that merely contains pdf in the stem.
        let ext_rule = rule(
            "ext",
            DownloadCategory::Documents,
            vec![pat(CategoryPatternField::Extension, "zip")],
            false,
        );
        assert!(rule_matches(
            &ext_rule,
            &input("https://cdn.example/a", None, "archive.ZIP")
        ));
        assert!(!rule_matches(
            &ext_rule,
            &input("https://cdn.example/a", None, "zip-notes.txt")
        ));
    }

    #[test]
    fn fallback_uses_extension_category_and_no_folder() {
        let rules = vec![rule("r", DownloadCategory::Videos, vec![pat(CategoryPatternField::Url, "*.nomatch/*")], false)];
        let decision = resolve_category(&rules, &input("https://example.com/a.pdf", None, "a.pdf"));
        assert_eq!(decision.category, DownloadCategory::Documents);
        assert!(decision.folder.is_none());
        assert!(decision.rule_id.is_none());
    }

    #[test]
    fn folder_precedence_request_then_rule_then_category_then_default() {
        let mut dirs = BTreeMap::new();
        dirs.insert("videos".to_string(), PathBuf::from(r"C:\Remembered\Videos"));
        let default = Path::new(r"C:\Default");
        let rule_dir = Path::new(r"C:\Rules\Videos");
        let request_dir = Path::new(r"C:\Requested");

        assert_eq!(
            resolve_save_dir(Some(request_dir), Some(rule_dir), &dirs, DownloadCategory::Videos, default),
            (request_dir.to_path_buf(), SaveDirSource::Request)
        );
        assert_eq!(
            resolve_save_dir(None, Some(rule_dir), &dirs, DownloadCategory::Videos, default),
            (rule_dir.to_path_buf(), SaveDirSource::Rule)
        );
        assert_eq!(
            resolve_save_dir(None, None, &dirs, DownloadCategory::Videos, default),
            (PathBuf::from(r"C:\Remembered\Videos"), SaveDirSource::Category)
        );
        assert_eq!(
            resolve_save_dir(None, None, &dirs, DownloadCategory::Music, default),
            (default.to_path_buf(), SaveDirSource::Default)
        );
    }
}
