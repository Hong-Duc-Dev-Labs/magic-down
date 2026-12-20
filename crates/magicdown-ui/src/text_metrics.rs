//! Deterministic wrapped-text line estimates for popup sizing.
//!
//! GPUI lays text out with real font metrics, which need a window; the shell sizes popup
//! windows from state without a window. These estimates use a deliberately generous average
//! advance (real Geist text is narrower) so the computed height is never shorter than the
//! rendered wrapped text. If the window is capped by the work area, the body scrolls instead.

/// Conservative average glyph advance (logical px) for 13 px Geist semibold filenames.
pub const BODY_STRONG_ADVANCE: f32 = 8.0;
/// Conservative average glyph advance for 12 px Geist body text (errors, labels).
pub const BODY_ADVANCE: f32 = 7.2;
/// Conservative glyph advance for 12 px Geist Mono (0.6 em = 7.2 px, +8% safety).
pub const MONO_ADVANCE: f32 = 7.8;

/// True for Unicode combining marks / format controls that add no advance of their own
/// (Vietnamese decomposed marks, variation selectors, ZWJ).
fn is_zero_width(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06DC
            | 0x0E31
            | 0x0E34..=0x0E3A
            | 0x0E47..=0x0E4E
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x20D0..=0x20FF
            | 0x3099..=0x309A
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0xE0100..=0xE01EF
    )
}

/// True for CJK / full-width / emoji glyphs, which render at roughly one em instead of the
/// Latin average advance.
fn is_wide(ch: char) -> bool {
    matches!(
        ch as u32,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA000..=0xA4CF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F1E6..=0x1F1FF
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    )
}

/// Conservative advance for one code point: Latin keeps `advance`, wide/emoji cost ~1.6×
/// that (about one em at the 12–13 px body sizes), combining marks cost nothing.
fn char_advance(ch: char, advance: f32) -> f32 {
    if is_zero_width(ch) {
        0.0
    } else if is_wide(ch) {
        advance * 1.65
    } else {
        advance
    }
}

/// Number of rendered lines `text` occupies when wrapped to `width` logical pixels, using
/// `advance` as the Latin per-character width. Wide glyphs (CJK, full-width, emoji) cost
/// about one em and combining marks zero, keeping the estimate conservative so popup windows
/// are never shorter than the rendered text. Explicit newlines always start a new line.
pub fn wrapped_lines(text: &str, width: f32, advance: f32) -> usize {
    let width = width.max(1.0);
    let advance = advance.max(1.0);
    let mut lines = 0usize;
    for paragraph in text.split('\n') {
        let mut paragraph_lines = 1usize;
        let mut used = 0.0f32;
        for ch in paragraph.chars() {
            let w = char_advance(ch, advance);
            if w > 0.0 && used > 0.0 && used + w > width + f32::EPSILON {
                paragraph_lines += 1;
                used = 0.0;
            }
            used += w;
        }
        lines += paragraph_lines;
    }
    lines.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_empty_short_and_long_paragraphs() {
        assert_eq!(wrapped_lines("", 400.0, 8.0), 1);
        assert_eq!(wrapped_lines("short", 400.0, 8.0), 1);
        // 400 / 8 = 50 chars per line: 51 chars spills onto a second line.
        assert_eq!(wrapped_lines(&"a".repeat(50), 400.0, 8.0), 1);
        assert_eq!(wrapped_lines(&"a".repeat(51), 400.0, 8.0), 2);
        assert_eq!(wrapped_lines(&"a".repeat(101), 400.0, 8.0), 3);
        // Newlines stack their own wrapped paragraphs.
        assert_eq!(wrapped_lines("one\ntwo", 400.0, 8.0), 2);
    }

    #[test]
    fn long_unbroken_names_wrap_at_character_boundaries() {
        let name = "A_very_long_descriptive_archive_filename_for_testing_the_capture_confirmation_modal_2026-12-18.zip";
        // 426 px at 8 px/char = 53 chars per line -> the 104-char name takes two lines.
        assert_eq!(wrapped_lines(name, 426.0, BODY_STRONG_ADVANCE), 2);
    }

    #[test]
    fn cjk_and_emoji_cost_about_one_em_and_wrap_conservatively() {
        // 40 CJK chars at 13 px (8 * 1.65 = 13.2) in 426 px: 32 fit per line -> 2 lines,
        // not the 1 line a fixed 8 px advance would wrongly report.
        let cjk = "下载文件名".repeat(8);
        assert_eq!(wrapped_lines(&cjk, 426.0, BODY_STRONG_ADVANCE), 2);
        assert_eq!(wrapped_lines(&"下".repeat(32), 426.0, BODY_STRONG_ADVANCE), 1);
        assert_eq!(wrapped_lines(&"下".repeat(33), 426.0, BODY_STRONG_ADVANCE), 2);
        // Emoji render at emoji advance; 40 x 11.88 px in 300 px fits 25 -> 2 lines.
        let emoji = "😀".repeat(40);
        assert_eq!(wrapped_lines(&emoji, 300.0, BODY_ADVANCE), 2);
        // Wide full-width punctuation is covered too.
        assert_eq!(wrapped_lines(&"！".repeat(20), 200.0, BODY_ADVANCE), 2);
    }

    #[test]
    fn combining_marks_are_zero_width_so_decomposed_vietnamese_matches_precomposed() {
        // "Tiếng Việt" decomposed (base + combining marks) must not cost extra width/lines.
        let decomposed = "Tie\u{0302}\u{0301}ng Vie\u{0323}\u{0302}t";
        let precomposed = "Tiếng Việt";
        assert!(decomposed.chars().count() > precomposed.chars().count());
        let narrow = 60.0;
        assert_eq!(
            wrapped_lines(decomposed, narrow, BODY_ADVANCE),
            wrapped_lines(precomposed, narrow, BODY_ADVANCE)
        );
        // A single base + marks never spills into a second line just because of the marks.
        assert_eq!(wrapped_lines("e\u{0301}", 8.0, BODY_ADVANCE), 1);
        assert_eq!(wrapped_lines("e\u{0301}\u{0302}\u{0323}", 8.0, BODY_ADVANCE), 1);
    }
}
