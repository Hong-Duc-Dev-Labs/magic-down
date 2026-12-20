//! Pure decision layer for the downloads-table keyboard shortcuts.
//!
//! `space` and `delete` are bound with the `DownloadTable` key context, so GPUI only
//! dispatches them while the list itself owns focus. These helpers spell the rule out
//! (and make it testable): a focused text field always wins over the list, and an open
//! modal suspends the shortcuts entirely, whichever row happens to be selected.

/// Key context attached to the downloads list container.
pub const TABLE_CONTEXT: &str = "DownloadTable";

/// Keymap predicate for the table shortcuts: a focused control inside the table subtree
/// (a row action, the row itself) carries [`CONTROL_CONTEXT`] and must keep Space/Enter for
/// its own activation instead of mutating the selected download behind the user's back.
pub const TABLE_BINDING_CONTEXT: &str = "DownloadTable && !Control";

/// Key context gpui-component's `Input` registers on its focusable element.
pub const TEXT_INPUT_CONTEXT: &str = "Input";

/// Key context this app attaches to every keyboard-reachable control that is not a text
/// field. `space`/`enter` activate that control; the table bindings exclude it.
pub const CONTROL_CONTEXT: &str = "Control";

/// True when the keystroke is the platform's activation gesture for a focused control
/// (WCAG 2.1.1: every pointer action has a keyboard equivalent).
pub fn is_activation_key(key: &str) -> bool {
    matches!(key, "space" | "enter")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableShortcut {
    TogglePause,
    Remove,
}

/// Resolves a keystroke against the focused element's key-context stack.
///
/// `contexts` is the dispatch path of the focused node: the search box, note field, URL
/// field and every gpui-component `Input` contribute `TEXT_INPUT_CONTEXT`, which vetoes the
/// table shortcut even when the list is also an ancestor (an input nested in the list would
/// otherwise turn typing into a pause).
pub fn table_shortcut(contexts: &[&str], key: &str, modal_open: bool) -> Option<TableShortcut> {
    if modal_open {
        return None;
    }
    if contexts.contains(&TEXT_INPUT_CONTEXT) {
        return None;
    }
    // A focused control (button, row, row action) owns Space/Enter; the table shortcut must
    // not also fire, even though the control sits inside the table's key context.
    if contexts.contains(&CONTROL_CONTEXT) {
        return None;
    }
    if !contexts.contains(&TABLE_CONTEXT) {
        return None;
    }
    match key {
        "space" => Some(TableShortcut::TogglePause),
        "delete" => Some(TableShortcut::Remove),
        _ => None,
    }
}

/// The contexts that matter, extracted from a live window dispatch path.
pub fn relevant_contexts(
    node_has_table: bool,
    node_has_text_input: bool,
    node_has_control: bool,
) -> Vec<&'static str> {
    let mut contexts = Vec::new();
    if node_has_table {
        contexts.push(TABLE_CONTEXT);
    }
    if node_has_text_input {
        contexts.push(TEXT_INPUT_CONTEXT);
    }
    if node_has_control {
        contexts.push(CONTROL_CONTEXT);
    }
    contexts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn space_and_delete_act_only_while_the_table_owns_focus() {
        let table = [TABLE_CONTEXT];
        assert_eq!(
            table_shortcut(&table, "space", false),
            Some(TableShortcut::TogglePause)
        );
        assert_eq!(
            table_shortcut(&table, "delete", false),
            Some(TableShortcut::Remove)
        );
        assert_eq!(table_shortcut(&table, "enter", false), None);
    }

    #[test]
    fn a_focused_text_field_never_pauses_or_removes() {
        // The search box, capture note/URL and every gpui-component Input report "Input".
        let input = [TEXT_INPUT_CONTEXT];
        assert_eq!(table_shortcut(&input, "space", false), None);
        assert_eq!(table_shortcut(&input, "delete", false), None);

        // Even an input nested inside the table subtree must win over the ancestor context.
        let nested = [TABLE_CONTEXT, TEXT_INPUT_CONTEXT];
        assert_eq!(table_shortcut(&nested, "space", false), None);
        assert_eq!(table_shortcut(&nested, "delete", false), None);
    }

    #[test]
    fn shortcuts_are_suspended_while_a_modal_is_open() {
        assert_eq!(table_shortcut(&[TABLE_CONTEXT], "space", true), None);
        assert_eq!(table_shortcut(&[TABLE_CONTEXT], "delete", true), None);
    }

    #[test]
    fn a_focused_control_owns_space_and_enter() {
        assert!(is_activation_key("space"));
        assert!(is_activation_key("enter"));
        assert!(!is_activation_key("delete"));
        // Inside the table subtree the control must still win: no pause/remove leak.
        let row_action = [TABLE_CONTEXT, CONTROL_CONTEXT];
        assert_eq!(table_shortcut(&row_action, "space", false), None);
        assert_eq!(table_shortcut(&row_action, "delete", false), None);
        // The table itself (no control context) keeps its shortcuts.
        assert_eq!(
            table_shortcut(&[TABLE_CONTEXT], "space", false),
            Some(TableShortcut::TogglePause)
        );
    }

    #[test]
    fn unrelated_focus_and_unbound_keys_do_nothing() {
        assert_eq!(table_shortcut(&[], "space", false), None);
        assert_eq!(table_shortcut(&["Sidebar"], "delete", false), None);
        assert_eq!(table_shortcut(&[TABLE_CONTEXT], "a", false), None);
        assert_eq!(relevant_contexts(false, false, false), Vec::<&str>::new());
        assert_eq!(
            relevant_contexts(true, true, false),
            vec![TABLE_CONTEXT, TEXT_INPUT_CONTEXT]
        );
        assert_eq!(
            relevant_contexts(true, false, true),
            vec![TABLE_CONTEXT, CONTROL_CONTEXT]
        );
    }
}
