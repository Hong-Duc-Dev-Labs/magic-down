//! Single source of truth for the download table grid.
//!
//! The column header and every row are built from [`table_layout`], so both get the same
//! horizontal inset, gap and per-column widths: a header can never drift off its cells again.
//! Fixed columns that do not fit are dropped in priority order (Added first, then ETA) instead of
//! starving the File column or clipping the action column.

/// Width of the sidebar rail beside the table (logical px).
pub const SIDEBAR_WIDTH: f32 = 228.0;
/// Horizontal inset of the list container (`px_2`).
pub const LIST_PAD_X: f32 = 8.0;
/// Horizontal inset of one row inside the list (`px_2p5`).
pub const ROW_PAD_X: f32 = 10.0;
/// Gap between columns.
pub const COLUMN_GAP: f32 = 8.0;
/// File-type tile in the Name cell plus its gap; the File header label is indented by this so it
/// sits over the filename instead of the icon.
pub const NAME_LEAD: f32 = 34.0 + 10.0;
/// Narrowest the File column may become before a droppable column is hidden.
pub const NAME_MIN: f32 = 140.0;
/// Hit target of one row action (pause/resume, open folder, delete).
pub const ACTION_TARGET: f32 = 24.0;
/// Number of row actions.
pub const ACTION_COUNT: usize = 3;
/// Gap between row actions.
pub const ACTION_GAP: f32 = 2.0;

/// Smallest main window that keeps every mandatory column readable (File at its minimum plus
/// Size, Status, Progress, Speed and the reserved action column).
pub const MIN_WINDOW_WIDTH: f32 = 960.0;
/// Smallest main window height: toolbar, a few rows and the pinned sidebar footer.
pub const MIN_WINDOW_HEIGHT: f32 = 600.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Column {
    Size,
    Status,
    Progress,
    Speed,
    Eta,
    Added,
    Actions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColumnSpec {
    pub column: Column,
    pub width: f32,
    pub align: Align,
    /// `None` = always shown; lower numbers are dropped first when space runs out.
    pub drop_order: Option<u8>,
}

/// Every fixed column, left to right. Widths are sized for the longest Vietnamese label at the
/// body size (12 px): "Trong hàng đợi" + its 13 px icon fits the 112 px Status cell.
pub const COLUMNS: [ColumnSpec; 7] = [
    ColumnSpec { column: Column::Size, width: 72.0, align: Align::Right, drop_order: None },
    ColumnSpec { column: Column::Status, width: 112.0, align: Align::Left, drop_order: None },
    ColumnSpec { column: Column::Progress, width: 132.0, align: Align::Left, drop_order: None },
    // Sized for "100.0 MB/s" at the 12 px Geist Mono body advance.
    ColumnSpec { column: Column::Speed, width: 86.0, align: Align::Right, drop_order: None },
    // Sized for VI "1 ngày 02g" at the 12 px Geist Mono body advance.
    ColumnSpec { column: Column::Eta, width: 84.0, align: Align::Right, drop_order: Some(1) },
    // Sized for VI "3 ngày trước" at the 12 px Geist Mono body advance.
    ColumnSpec { column: Column::Added, width: 100.0, align: Align::Right, drop_order: Some(0) },
    ColumnSpec {
        column: Column::Actions,
        width: ACTION_TARGET * ACTION_COUNT as f32 + ACTION_GAP * (ACTION_COUNT as f32 - 1.0),
        align: Align::Right,
        drop_order: None,
    },
];

/// Left/right inset shared by the header strip and the row contents (list pad + row pad).
pub const fn content_inset() -> f32 {
    LIST_PAD_X + ROW_PAD_X
}

/// Resolved grid for one table width.
#[derive(Debug, Clone, PartialEq)]
pub struct TableLayout {
    pub columns: Vec<ColumnSpec>,
    /// Width left for the flexible File column.
    pub name_width: f32,
}

impl TableLayout {
    pub fn shows(&self, column: Column) -> bool {
        self.columns.iter().any(|c| c.column == column)
    }

    /// x offset (from the table's left edge) and width of each cell, File first.
    pub fn cell_offsets(&self) -> Vec<(Option<Column>, f32, f32)> {
        let mut x = content_inset();
        let mut cells = vec![(None, x, self.name_width)];
        x += self.name_width;
        for spec in &self.columns {
            x += COLUMN_GAP;
            cells.push((Some(spec.column), x, spec.width));
            x += spec.width;
        }
        cells
    }
}

/// Columns that fit `table_width` (the workspace width right of the sidebar). Droppable columns
/// go in `drop_order` until the File column keeps at least [`NAME_MIN`]; mandatory columns and
/// the action column always stay.
pub fn table_layout(table_width: f32) -> TableLayout {
    let mut columns: Vec<ColumnSpec> = COLUMNS.to_vec();
    let mut droppable: Vec<ColumnSpec> =
        COLUMNS.iter().copied().filter(|c| c.drop_order.is_some()).collect();
    droppable.sort_by_key(|c| c.drop_order);
    let name_width = |cols: &[ColumnSpec]| {
        let fixed: f32 = cols.iter().map(|c| c.width + COLUMN_GAP).sum();
        table_width - 2.0 * content_inset() - fixed
    };
    for candidate in droppable {
        if name_width(&columns) >= NAME_MIN {
            break;
        }
        columns.retain(|c| c.column != candidate.column);
    }
    let name_width = name_width(&columns).max(0.0);
    TableLayout { columns, name_width }
}

/// Table width for a window width (the sidebar is a fixed rail).
pub fn table_width_for_window(window_width: f32) -> f32 {
    (window_width - SIDEBAR_WIDTH).max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_and_rows_share_one_inset_and_grid() {
        // Header strip and rows both start at the same inset and walk the same spec, so every
        // header label's x equals its cell's x (no more 2 px drift).
        let layout = table_layout(table_width_for_window(1280.0));
        let header = layout.cell_offsets();
        let rows = table_layout(table_width_for_window(1280.0)).cell_offsets();
        assert_eq!(header, rows);
        assert_eq!(header[0].1, LIST_PAD_X + ROW_PAD_X);
        // The File label sits over the filename, not over the icon tile.
        assert_eq!(header[0].1 + NAME_LEAD, content_inset() + 44.0);
    }

    #[test]
    fn every_column_fits_at_1280() {
        let width = table_width_for_window(1280.0);
        let layout = table_layout(width);
        assert_eq!(layout.columns.len(), COLUMNS.len());
        let (_, last_x, last_w) = *layout.cell_offsets().last().unwrap();
        assert!(last_x + last_w + content_inset() <= width + 0.01);
        assert!(layout.name_width >= NAME_MIN);
    }

    #[test]
    fn narrow_windows_drop_added_then_eta_never_actions() {
        // 946 px used to clip the first action; now the action column is reserved.
        for window in [946.0, 1024.0, MIN_WINDOW_WIDTH] {
            let width = table_width_for_window(window);
            let layout = table_layout(width);
            assert!(layout.shows(Column::Actions), "{window}");
            assert!(layout.shows(Column::Status) && layout.shows(Column::Progress));
            assert!(layout.name_width >= NAME_MIN, "{window}: {}", layout.name_width);
            let (_, last_x, last_w) = *layout.cell_offsets().last().unwrap();
            assert!(last_x + last_w + content_inset() <= width + 0.01, "{window}");
        }
        let at_1024 = table_layout(table_width_for_window(1024.0));
        assert!(!at_1024.shows(Column::Added));
        assert!(at_1024.shows(Column::Eta));
        let at_min = table_layout(table_width_for_window(MIN_WINDOW_WIDTH));
        assert!(!at_min.shows(Column::Eta) && !at_min.shows(Column::Added));
    }

    #[test]
    fn action_column_holds_three_full_targets() {
        let actions = COLUMNS.iter().find(|c| c.column == Column::Actions).unwrap();
        assert!(actions.width >= ACTION_TARGET * 3.0);
    }

    #[test]
    fn speed_eta_and_added_fit_their_widest_visible_values() {
        use crate::text_metrics::wrapped_lines;
        let col_width = |column: Column| {
            COLUMNS
                .iter()
                .find(|c| c.column == column)
                .expect("column")
                .width
        };
        for (column, label, text) in [
            (Column::Speed, "speed", "100.0 MB/s"),
            (Column::Speed, "speed", "999.9 KB/s"),
            (Column::Eta, "eta VI", "1 ngày 02g"),
            (Column::Eta, "eta VI", "3 ngày 04g"),
            (Column::Eta, "eta EN", "12h 05m"),
            (Column::Added, "added VI", "3 ngày trước"),
            (Column::Added, "added VI", "59ph trước"),
            (Column::Added, "added EN", "3d ago"),
            (Column::Added, "added EN", "Just now"),
        ] {
            let width = col_width(column);
            assert_eq!(
                wrapped_lines(text, width, crate::text_metrics::MONO_ADVANCE),
                1,
                "{label} {text:?} clips in {width}px"
            );
        }
    }
}
