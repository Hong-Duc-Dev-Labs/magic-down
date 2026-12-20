use magicdown_protocol::{DownloadListFormat, ExportedDownloadItem};
use thiserror::Error;

/// Maximum number of URLs produced by a single batch pattern expansion.
pub const MAX_BATCH_URLS: usize = 5_000;

#[derive(Debug, Error)]
pub enum BatchError {
    #[error("invalid batch pattern: {0}")]
    InvalidPattern(String),
    #[error("batch expansion exceeds limit of {MAX_BATCH_URLS} URLs")]
    TooManyUrls,
    #[error("invalid import data: {0}")]
    InvalidImport(String),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
}

/// Expands IDM-style range patterns such as:
/// - `https://ex.com/f_[01..20].zip` (zero-padded)
/// - `https://ex.com/f_[1..100:step=2].zip`
/// - `https://ex.com/part_[a..z].tar.gz`
/// Multiple `[...]` placeholders in a single URL produce a Cartesian product.
pub fn expand_batch_pattern(pattern: &str) -> Result<Vec<String>, BatchError> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Err(BatchError::InvalidPattern("empty pattern".into()));
    }

    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut rest = trimmed;

    while let Some(open) = rest.find('[') {
        let (prefix, after_open) = rest.split_at(open);
        if !prefix.is_empty() {
            segments.push(vec![prefix.to_string()]);
        }
        let Some(close) = after_open.find(']') else {
            return Err(BatchError::InvalidPattern("unclosed '['".into()));
        };
        let spec = &after_open[1..close];
        if spec.contains("..") {
            segments.push(expand_range_spec(spec)?);
        } else {
            // Preserve non-range bracket literals (e.g., IPv6 or query params).
            segments.push(vec![format!("[{spec}]")]);
        }
        rest = &after_open[close + 1..];
    }

    if !rest.is_empty() {
        segments.push(vec![rest.to_string()]);
    }

    let mut acc = vec![String::new()];
    for choices in segments {
        let next_len = acc.len().saturating_mul(choices.len());
        if next_len > MAX_BATCH_URLS {
            return Err(BatchError::TooManyUrls);
        }
        let mut next = Vec::with_capacity(next_len);
        for base in &acc {
            for choice in &choices {
                let mut s = String::with_capacity(base.len() + choice.len());
                s.push_str(base);
                s.push_str(choice);
                next.push(s);
            }
        }
        acc = next;
    }

    Ok(acc)
}

fn expand_range_spec(spec: &str) -> Result<Vec<String>, BatchError> {
    let (range_part, step_part) = match spec.split_once(':') {
        Some((r, s)) => (r.trim(), Some(s.trim())),
        None => (spec.trim(), None),
    };
    let Some((start_raw, end_raw)) = range_part.split_once("..") else {
        return Err(BatchError::InvalidPattern(format!("missing '..' in '{spec}'")));
    };
    let start_s = start_raw.trim();
    let end_s = end_raw.trim();
    if start_s.is_empty() || end_s.is_empty() {
        return Err(BatchError::InvalidPattern(format!("empty bound in '{spec}'")));
    }

    let step: usize = match step_part {
        Some(s) => {
            let val = s
                .strip_prefix("step=")
                .ok_or_else(|| BatchError::InvalidPattern(format!("invalid modifier '{s}'")))?;
            let n: usize = val
                .parse()
                .map_err(|_| BatchError::InvalidPattern(format!("invalid step '{val}'")))?;
            if n == 0 || n > i64::MAX as usize {
                return Err(BatchError::InvalidPattern(
                    "step must be between 1 and i64::MAX".into(),
                ));
            }
            n
        }
        None => 1,
    };

    // Single ASCII alphabetic character range: [a..z] or [A..Z]
    if start_s.len() == 1 && end_s.len() == 1 {
        let a = start_s.as_bytes()[0];
        let b = end_s.as_bytes()[0];
        if (a.is_ascii_lowercase() && b.is_ascii_lowercase())
            || (a.is_ascii_uppercase() && b.is_ascii_uppercase())
        {
            let mut out = Vec::new();
            if a <= b {
                let mut cur = a as usize;
                while cur <= b as usize {
                    out.push(((cur as u8) as char).to_string());
                    if out.len() > MAX_BATCH_URLS {
                        return Err(BatchError::TooManyUrls);
                    }
                    cur += step;
                }
            } else {
                let mut cur = a as isize;
                while cur >= b as isize {
                    out.push(((cur as u8) as char).to_string());
                    if out.len() > MAX_BATCH_URLS {
                        return Err(BatchError::TooManyUrls);
                    }
                    cur -= step as isize;
                }
            }
            return Ok(out);
        }
    }

    // Numeric range (with optional zero-padding from start_s or end_s)
    let start: i64 = start_s
        .parse()
        .map_err(|_| BatchError::InvalidPattern(format!("invalid start '{start_s}'")))?;
    let end: i64 = end_s
        .parse()
        .map_err(|_| BatchError::InvalidPattern(format!("invalid end '{end_s}'")))?;

    let pad_width = if (start_s.starts_with('0') && start_s.len() > 1)
        || (end_s.starts_with('0') && end_s.len() > 1)
    {
        start_s.len().max(end_s.len())
    } else {
        0
    };

    let mut out = Vec::new();
    let step_i64 = i64::try_from(step)
        .map_err(|_| BatchError::InvalidPattern("step exceeds i64::MAX".into()))?;
    if start <= end {
        let mut cur = start;
        while cur <= end {
            out.push(format_num(cur, pad_width));
            if out.len() > MAX_BATCH_URLS {
                return Err(BatchError::TooManyUrls);
            }
            let Some(next) = cur.checked_add(step_i64) else {
                break;
            };
            cur = next;
        }
    } else {
        let mut cur = start;
        while cur >= end {
            out.push(format_num(cur, pad_width));
            if out.len() > MAX_BATCH_URLS {
                return Err(BatchError::TooManyUrls);
            }
            let Some(next) = cur.checked_sub(step_i64) else {
                break;
            };
            cur = next;
        }
    }

    Ok(out)
}

fn format_num(n: i64, pad_width: usize) -> String {
    if pad_width > 0 && n >= 0 {
        format!("{n:0pad_width$}")
    } else {
        n.to_string()
    }
}

/// Parses `.txt`, `.json`, or IDM `.ef2` download list content into portable items.
pub fn parse_import_list(
    format: DownloadListFormat,
    content: &str,
) -> Result<Vec<ExportedDownloadItem>, BatchError> {
    let items = match format {
        DownloadListFormat::Txt => content
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|url| ExportedDownloadItem {
                url: url.to_string(),
                filename: None,
                save_dir: None,
                category: None,
                queue_id: None,
                expected_sha256: None,
            })
            .collect(),
        DownloadListFormat::Json => {
            if let Ok(items) = serde_json::from_str::<Vec<ExportedDownloadItem>>(content) {
                items
            } else {
                let urls = serde_json::from_str::<Vec<String>>(content).map_err(|e| {
                    BatchError::InvalidImport(format!("expected JSON array of items or URLs: {e}"))
                })?;
                urls.into_iter()
                    .map(|url| ExportedDownloadItem {
                        url,
                        filename: None,
                        save_dir: None,
                        category: None,
                        queue_id: None,
                        expected_sha256: None,
                    })
                    .collect()
            }
        }
        DownloadListFormat::Ef2 => parse_ef2_list(content)?,
    };
    if items.len() > MAX_BATCH_URLS {
        return Err(BatchError::TooManyUrls);
    }
    Ok(items)
}

fn parse_ef2_list(content: &str) -> Result<Vec<ExportedDownloadItem>, BatchError> {
    let mut items = Vec::new();
    let mut in_block = false;
    let mut current_url: Option<String> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "<" {
            in_block = true;
            current_url = None;
            continue;
        }
        if line == ">" {
            if let Some(url) = current_url.take() {
                items.push(ExportedDownloadItem {
                    url,
                    filename: None,
                    save_dir: None,
                    category: None,
                    queue_id: None,
                    expected_sha256: None,
                });
            }
            in_block = false;
            continue;
        }
        if in_block {
            if current_url.is_none()
                && (line.starts_with("http://")
                    || line.starts_with("https://")
                    || line.starts_with("ftp://")
                    || line.starts_with("ftps://"))
            {
                current_url = Some(line.to_string());
            }
        } else if line.starts_with("http://")
            || line.starts_with("https://")
            || line.starts_with("ftp://")
            || line.starts_with("ftps://")
        {
            items.push(ExportedDownloadItem {
                url: line.to_string(),
                filename: None,
                save_dir: None,
                category: None,
                queue_id: None,
                expected_sha256: None,
            });
        }
    }

    if let Some(url) = current_url {
        items.push(ExportedDownloadItem {
            url,
            filename: None,
            save_dir: None,
            category: None,
            queue_id: None,
            expected_sha256: None,
        });
    }

    Ok(items)
}

/// Serializes download items into `.txt`, `.json`, or IDM `.ef2` format.
pub fn export_download_list(
    format: DownloadListFormat,
    items: &[ExportedDownloadItem],
) -> Result<String, BatchError> {
    match format {
        DownloadListFormat::Txt => {
            let mut out = String::new();
            for item in items {
                out.push_str(&item.url);
                out.push('\n');
            }
            Ok(out)
        }
        DownloadListFormat::Json => Ok(serde_json::to_string_pretty(items)?),
        DownloadListFormat::Ef2 => {
            let mut out = String::new();
            for item in items {
                out.push_str("<\r\n");
                out.push_str(&item.url);
                out.push_str("\r\n>\r\n");
            }
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use magicdown_protocol::DownloadCategory;
    use std::path::PathBuf;

    #[test]
    fn expand_numeric_padded_step_and_alpha_patterns() {
        let padded = expand_batch_pattern("https://ex.com/f_[01..05].zip").unwrap();
        assert_eq!(
            padded,
            vec![
                "https://ex.com/f_01.zip",
                "https://ex.com/f_02.zip",
                "https://ex.com/f_03.zip",
                "https://ex.com/f_04.zip",
                "https://ex.com/f_05.zip",
            ]
        );

        let stepped = expand_batch_pattern("https://ex.com/p_[1..7:step=2].bin").unwrap();
        assert_eq!(
            stepped,
            vec![
                "https://ex.com/p_1.bin",
                "https://ex.com/p_3.bin",
                "https://ex.com/p_5.bin",
                "https://ex.com/p_7.bin",
            ]
        );

        let alpha = expand_batch_pattern("https://ex.com/[a..c]/[1..2].txt").unwrap();
        assert_eq!(
            alpha,
            vec![
                "https://ex.com/a/1.txt",
                "https://ex.com/a/2.txt",
                "https://ex.com/b/1.txt",
                "https://ex.com/b/2.txt",
                "https://ex.com/c/1.txt",
                "https://ex.com/c/2.txt",
            ]
        );
    }

    #[test]
    fn import_export_txt_json_and_ef2_round_trip() {
        let items = vec![
            ExportedDownloadItem {
                url: "https://example.com/a.zip".into(),
                filename: Some("a.zip".into()),
                save_dir: Some(PathBuf::from(r"C:\Downloads")),
                category: Some(DownloadCategory::Archives),
                queue_id: Some("main".into()),
                expected_sha256: Some("abc".into()),
            },
            ExportedDownloadItem {
                url: "https://example.com/b.mp4".into(),
                filename: Some("b.mp4".into()),
                save_dir: None,
                category: Some(DownloadCategory::Videos),
                queue_id: Some("media".into()),
                expected_sha256: None,
            },
        ];

        let json_str = export_download_list(DownloadListFormat::Json, &items).unwrap();
        let parsed_json = parse_import_list(DownloadListFormat::Json, &json_str).unwrap();
        assert_eq!(parsed_json, items);

        let txt_str = export_download_list(DownloadListFormat::Txt, &items).unwrap();
        let parsed_txt = parse_import_list(DownloadListFormat::Txt, &txt_str).unwrap();
        assert_eq!(parsed_txt.len(), 2);
        assert_eq!(parsed_txt[0].url, "https://example.com/a.zip");

        let ef2_str = export_download_list(DownloadListFormat::Ef2, &items).unwrap();
        let parsed_ef2 = parse_import_list(DownloadListFormat::Ef2, &ef2_str).unwrap();
        assert_eq!(parsed_ef2.len(), 2);
        assert_eq!(parsed_ef2[1].url, "https://example.com/b.mp4");
    }

    #[test]
    fn batch_step_overflow_i64_max_and_import_cap_handled_safely() {
        // step > i64::MAX must be rejected cleanly
        let huge_step = format!("https://ex.com/[1..10:step={}].bin", (i64::MAX as u128) + 1);
        assert!(matches!(
            expand_batch_pattern(&huge_step),
            Err(BatchError::InvalidPattern(_))
        ));

        // end == i64::MAX must terminate after emitting i64::MAX without repeating
        let max_pat = format!("https://ex.com/[{}..{}].bin", i64::MAX - 1, i64::MAX);
        let expanded = expand_batch_pattern(&max_pat).unwrap();
        assert_eq!(expanded.len(), 2);

        // parse_import_list enforces MAX_BATCH_URLS cap
        let mut big_txt = String::new();
        for i in 0..=MAX_BATCH_URLS {
            big_txt.push_str(&format!("https://ex.com/f{i}.bin\n"));
        }
        assert!(matches!(
            parse_import_list(DownloadListFormat::Txt, &big_txt),
            Err(BatchError::TooManyUrls)
        ));
    }
}
