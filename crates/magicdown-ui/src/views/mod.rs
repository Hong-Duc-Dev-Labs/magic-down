pub mod add_modal;
pub mod capture_popup;
pub mod completion_popup;
pub mod download_columns;
pub mod download_list;
pub mod form_fields;
pub mod popup_header;
pub mod grabber_modal;
pub mod inspector;
pub mod progress_popup;
pub mod queue_scheduler_modal;
pub mod settings;
pub mod sidebar;
pub mod status_bar;
pub mod edit_modal;

use crate::icons::{AppIcon, app_icon};
use gpui::*;

/// Phase tick interval driven by the shell timer (5 Hz) instead of a per-frame animation, so
/// an animating row never re-renders the whole app tree at display refresh rate.
pub const ANIMATION_TICK: std::time::Duration = std::time::Duration::from_millis(200);

/// Rotation fraction for the loader glyph at `phase`, matching the old 900 ms linear spin.
pub fn spin_turns(phase: u32) -> f32 {
    (phase as f32 * (ANIMATION_TICK.as_secs_f32() / 0.9)) % 1.0
}

/// Sweep position (0..1) for the indeterminate fill at `phase`, matching the old 1100 ms
/// ease-in-out animation.
pub fn indeterminate_position(phase: u32) -> f32 {
    let t = (phase as f32 * (ANIMATION_TICK.as_secs_f32() / 1.1)) % 1.0;
    // Smoothstep is the same ease-in-out shape as gpui's `ease_in_out`.
    let eased = t * t * (3.0 - 2.0 * t);
    eased * 0.68 + 0.02
}

/// Status/action icon that rotates when it is the Keyline loader glyph, so "Connecting"
/// and "Finalizing" visibly animate instead of freezing on a static spinner.
pub fn spin_if_loader(icon: AppIcon, size: f32, color: Hsla, phase: u32) -> AnyElement {
    let base = app_icon(icon, size, color);
    if icon == AppIcon::LoaderCircle {
        base.transform(Transformation::rotate(percentage(spin_turns(phase))))
            .into_any_element()
    } else {
        base.into_any_element()
    }
}

/// Indeterminate progress fill for downloads with no known total size: a slim bar sweeping
/// inside a track. The caller supplies the track container (h/rounded/bg/overflow_hidden).
pub fn indeterminate_fill(color: Hsla, phase: u32) -> AnyElement {
    div()
        .absolute()
        .top_0()
        .h_full()
        .w(relative(0.32))
        .rounded_full()
        .bg(color)
        .left(relative(indeterminate_position(phase)))
        .into_any_element()
}

/// First `max_chars` characters of `s`, never splitting a UTF-8 code point.
pub fn truncate_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// Last `max_chars` characters of `s`, never splitting a UTF-8 code point.
pub fn tail_chars(s: &str, max_chars: usize) -> &str {
    let count = s.chars().count();
    if count <= max_chars {
        return s;
    }
    match s.char_indices().nth(count - max_chars) {
        Some((idx, _)) => &s[idx..],
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ANIMATION_TICK, indeterminate_position, spin_turns, tail_chars, truncate_chars,
    };

    #[test]
    fn truncation_never_splits_multibyte_characters() {
        // 2-byte and 3-byte code points: byte slicing at 16 would panic or split them.
        let two_byte = "é".repeat(64);
        assert_eq!(truncate_chars(&two_byte, 16).chars().count(), 16);
        let three_byte = "日本語のハッシュ値です日本語のハッシュ値です";
        assert_eq!(truncate_chars(three_byte, 16).chars().count(), 16);
        assert!(three_byte.starts_with(truncate_chars(three_byte, 16)));

        let short = "abc";
        assert_eq!(truncate_chars(short, 16), "abc");
        assert_eq!(tail_chars(short, 4), "abc");

        let mixed = "aé日z";
        assert_eq!(tail_chars(mixed, 2), "日z");
        assert_eq!(tail_chars(mixed, 6), mixed);
        assert_eq!(truncate_chars(mixed, 0), "");
    }

    #[test]
    fn animation_phase_advances_at_the_state_tick_rate() {
        // One 200 ms tick moves the spinner 22% of a turn and the sweep into its first leg.
        assert!((spin_turns(1) - 0.2 / 0.9).abs() < 1e-6);
        assert!(indeterminate_position(0) >= 0.02);
        assert!(indeterminate_position(1) > indeterminate_position(0));
        // After a full period the motion wraps instead of reaching a fixed endpoint.
        let spin_period = (0.9 / ANIMATION_TICK.as_secs_f32()).round() as u32;
        assert!(spin_turns(spin_period) < spin_turns(spin_period / 2));
    }
}
