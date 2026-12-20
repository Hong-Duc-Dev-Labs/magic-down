use crate::a11y::{ControlExt, Surface};
use crate::errors::explain_error;
use crate::i18n::{Locale, TextKey, tr};
use crate::icons::{AppIcon, ICON_LG, ICON_MD, app_icon};
use crate::ipc_client::IpcClient;
use crate::shortcuts;
use crate::state::{AppState, SidebarSection, StatusFilter};
use crate::theme::{
    AppPalette, FONT_MONO, TypographyExt, category_label, category_visual, extract_domain,
    format_bytes, format_eta, format_percent, format_relative_time, format_speed,
    format_total_size, progress_fraction, status_label, status_visual,
};
use crate::views::download_columns::{
    ACTION_GAP, ACTION_TARGET, Align, COLUMN_GAP, Column, ColumnSpec, LIST_PAD_X, NAME_LEAD,
    ROW_PAD_X, TableLayout, content_inset, table_layout,
};
use gpui::*;
use gpui_component::tooltip::Tooltip;
use magicdown_protocol::{DaemonCommand, DownloadSnapshot, DownloadStatus};
use std::process::Command;

pub fn render_download_list(
    state: &Entity<AppState>,
    table_focus: &FocusHandle,
    ipc: &IpcClient,
    palette: AppPalette,
    table_width: f32,
    background_tab: bool,
    cx: &App,
) -> impl IntoElement {
    let st = state.read(cx);
    let loc = st.locale();
    let items = st.filtered_downloads();
    let layout = table_layout(table_width);
    let selected_id = st.selected_id.clone();
    // A selection re-pointed by a filter change is only what the inspector follows; the row is
    // not painted as picked, because Space/Delete and the toolbar delete will not act on it.
    let selection_explicit = st.selection_explicit;
    let current_filter = st.status_filter;
    let animation_phase = st.animation_phase;

    let heading = if let Some(cat) = st.category_filter {
        category_label(loc, cat)
    } else {
        match st.sidebar_section {
            SidebarSection::All => tr(loc, TextKey::AllDownloads),
            SidebarSection::Unfinished => tr(loc, TextKey::Unfinished),
            SidebarSection::Finished => tr(loc, TextKey::Finished),
        }
    };

    // Describes the rows on screen (the active count lives in the filter pill and status bar).
    let shown_bytes: u64 = items.iter().filter_map(|d| d.total_bytes).sum();
    let subtitle = if items.len() == st.downloads().len() {
        format!(
            "{} {} · {}",
            items.len(),
            tr(loc, TextKey::ItemsSuffix),
            format_bytes(shown_bytes)
        )
    } else {
        format!(
            "{} / {} {} · {}",
            items.len(),
            st.downloads().len(),
            tr(loc, TextKey::ItemsSuffix),
            format_bytes(shown_bytes)
        )
    };

    let filter_pills = [
        (
            "all",
            tr(loc, TextKey::FilterAll),
            StatusFilter::All,
            st.status_count(StatusFilter::All),
        ),
        (
            "active",
            tr(loc, TextKey::FilterActive),
            StatusFilter::Downloading,
            st.status_count(StatusFilter::Downloading),
        ),
        (
            "waiting",
            tr(loc, TextKey::FilterWaiting),
            StatusFilter::Waiting,
            st.status_count(StatusFilter::Waiting),
        ),
        (
            "completed",
            tr(loc, TextKey::FilterCompleted),
            StatusFilter::Completed,
            st.status_count(StatusFilter::Completed),
        ),
        (
            "failed",
            tr(loc, TextKey::FilterFailed),
            StatusFilter::Failed,
            st.status_count(StatusFilter::Failed),
        ),
    ];

    let mut pills_row = div()
        .p_0p5()
        .rounded_lg()
        .bg(palette.surface)
        .border_1()
        .border_color(palette.border)
        .flex()
        .items_center()
        .gap_0p5();

    for (pill_index, (slug, label, filter, count)) in filter_pills.into_iter().enumerate() {
        let active = current_filter == filter;
        let st_f = state.clone();
        pills_row = pills_row.child(
            div()
                .px_2p5()
                .py_1()
                .rounded_md()
                .flex()
                .items_center()
                .gap_1p5()
                .type_body()
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .bg(if active {
                    palette.surface_elevated
                } else {
                    hsla(0., 0., 0., 0.)
                })
                .text_color(if active {
                    palette.text
                } else {
                    palette.readable_secondary()
                })
                .hover(move |s| s.text_color(palette.text))
                .a11y_dyn(
                    state,
                    cx,
                    palette,
                    SharedString::from(format!("pill-{slug}")),
                    label.into(),
                    Surface::Filters.base() + pill_index as isize * 10,
                    background_tab,
                    move |_, cx| {
                        st_f.update(cx, |s, cx| {
                            // Repoints the selection so Space/Delete can never target a hidden row.
                            s.set_status_filter(filter);
                            cx.notify();
                        });
                    },
                )
                .child(label)
                .child(
                    div()
                        .type_body()
                        .text_color(if active {
                            palette.accent_text
                        } else {
                            palette.readable_secondary()
                        })
                        .child(count.to_string()),
                ),
        );
    }

    let body = if !st.has_snapshot && !st.daemon_unreachable {
        connecting_body(loc, palette)
    } else if !st.connected {
        offline_body(loc, palette, ipc.clone(), state, background_tab, cx)
    } else if items.is_empty() {
        // Distinguish a genuinely empty library from a filter/search hiding existing rows.
        let filtered_out = !st.downloads().is_empty();
        let (title, hint) = if filtered_out {
            (
                tr(loc, TextKey::NoDownloadsFilteredTitle),
                tr(loc, TextKey::NoDownloadsFilteredHint),
            )
        } else {
            (
                tr(loc, TextKey::NoDownloadsTitle),
                tr(loc, TextKey::NoDownloadsHint),
            )
        };
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2p5()
            .child(
                div()
                    .w(px(44.))
                    .h(px(44.))
                    .rounded_xl()
                    .bg(palette.surface)
                    .border_1()
                    .border_color(palette.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(app_icon(AppIcon::ArrowDown, ICON_LG, palette.accent_text)),
            )
            .child(
                div()
                    .type_body_strong()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text)
                    .child(title),
            )
            .child(
                div()
                    .type_body()
                    .text_color(palette.readable_secondary())
                    .child(hint),
            )
            .into_any_element()
    } else {
        let count = items.len();
        let state_entity = state.clone();
        let ipc_clone = ipc.clone();
        let row_layout = layout.clone();

        uniform_list("downloads-table-list", count, move |range, _window, _cx| {
            range
                .map(|ix| {
                    let dl: std::sync::Arc<DownloadSnapshot> = items[ix].clone();
                    let is_selected = selection_explicit
                        && selected_id.as_deref() == Some(dl.id.as_str());
                    render_table_row(
                        dl,
                        loc,
                        &row_layout,
                        is_selected,
                        ix,
                        state_entity.clone(),
                        ipc_clone.clone(),
                        palette,
                        background_tab,
                        animation_phase,
                        _cx,
                    )
                })
                .collect::<Vec<_>>()
        })
        .flex_1()
        .h_full()
        .px(px(LIST_PAD_X))
        .into_any_element()
    };

    div()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .flex_col()
        // The list owns Space/Delete through this key context; a focused text field does not
        // match it, and clicking anywhere in the list gives the shortcuts back. Clicking a row
        // focuses that row instead (playback: `prevent_default` in gpui's focus-on-mousedown).
        .track_focus(table_focus)
        .key_context(shortcuts::TABLE_CONTEXT)
        // Section Header + Segmented Filter Pills
        .child(
            div()
                .w_full()
                .px_5()
                .pt_4()
                .pb_3()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                .gap_4()
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .type_display()
                                .font_weight(FontWeight::BOLD)
                                .text_color(palette.text)
                                .whitespace_nowrap()
                                .child(heading),
                        )
                        .child(
                            div()
                                .type_body()
                                .text_color(palette.readable_secondary())
                                .whitespace_nowrap()
                                .child(subtitle),
                        ),
                )
                .child(div().flex_shrink_0().child(pills_row)),
        )
        // Table column headers: same inset, gap and widths as the rows (one spec).
        .child(render_column_header(&layout, loc, palette))
        .child(body)
}

/// One fixed-width cell of the grid; header and rows both go through here.
fn grid_cell(spec: &ColumnSpec) -> Div {
    let cell = div().w(px(spec.width)).flex_shrink_0().min_w_0();
    match spec.align {
        Align::Left => cell,
        Align::Right => cell.text_right(),
    }
}

fn column_title(loc: Locale, column: Column) -> &'static str {
    match column {
        Column::Size => tr(loc, TextKey::ColSize),
        Column::Status => tr(loc, TextKey::ColStatus),
        Column::Progress => tr(loc, TextKey::ColProgress),
        Column::Speed => tr(loc, TextKey::ColSpeed),
        Column::Eta => tr(loc, TextKey::ColEta),
        Column::Added => tr(loc, TextKey::ColAdded),
        Column::Actions => "",
    }
}

fn render_column_header(
    layout: &TableLayout,
    loc: Locale,
    palette: AppPalette,
) -> impl IntoElement {
    let mut header = div()
        .w_full()
        .h(px(30.))
        .px(px(content_inset()))
        .border_b_1()
        .border_color(palette.border)
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(COLUMN_GAP))
        .type_caption()
        .font_weight(FontWeight::MEDIUM)
        .text_color(palette.readable_secondary())
        // Indented by the icon tile so "File" labels the filename, not the icon.
        .child(
            div()
                .flex_1()
                .min_w_0()
                .pl(px(NAME_LEAD))
                .truncate()
                .child(tr(loc, TextKey::ColName)),
        );
    for spec in &layout.columns {
        header = header.child(
            grid_cell(spec)
                .truncate()
                .child(column_title(loc, spec.column)),
        );
    }
    header
}

/// Cold start / daemon not yet heard from: placeholder rows, so the window never claims the
/// library is empty before the first snapshot arrives.
fn connecting_body(loc: Locale, palette: AppPalette) -> AnyElement {
    let mut rows = div().flex().flex_col().gap_2();
    for _ in 0..6 {
        rows = rows.child(
            div()
                .h(px(54.))
                .w_full()
                .px_2p5()
                .rounded_lg()
                .bg(palette.surface)
                .flex()
                .items_center()
                .gap_2p5()
                .child(
                    div()
                        .w(px(34.))
                        .h(px(34.))
                        .rounded_lg()
                        .bg(palette.surface_elevated),
                )
                .child(
                    div()
                        .flex_1()
                        .h(px(10.))
                        .rounded_full()
                        .bg(palette.surface_elevated),
                )
                .child(
                    div()
                        .w(px(68.))
                        .h(px(10.))
                        .rounded_full()
                        .bg(palette.surface_elevated),
                ),
        );
    }
    div()
        .flex_1()
        .px_2()
        .pt(px(8.))
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .type_body()
                .text_color(palette.readable_secondary())
                .child(tr(loc, TextKey::ListConnecting)),
        )
        .child(rows)
        .into_any_element()
}

/// Daemon unreachable after a disconnect: never fall through to the empty-library copy.
fn offline_body(
    loc: Locale,
    palette: AppPalette,
    ipc: IpcClient,
    state: &Entity<AppState>,
    background_tab: bool,
    cx: &App,
) -> AnyElement {
    div()
        .flex_1()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2p5()
        .child(
            div()
                .w(px(44.))
                .h(px(44.))
                .rounded_xl()
                .bg(palette.surface)
                .border_1()
                .border_color(palette.border)
                .flex()
                .items_center()
                .justify_center()
                .child(app_icon(AppIcon::Info, ICON_LG, palette.danger)),
        )
        .child(
            div()
                .type_body_strong()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.text)
                .child(tr(loc, TextKey::DaemonOffline)),
        )
        .child(
            div()
                .max_w(px(320.))
                .type_body()
                .text_center()
                .text_color(palette.readable_secondary())
                .child(tr(loc, TextKey::ListOfflineHint)),
        )
        .child(
            div()
                .mt_2()
                .px_3()
                .py_1p5()
                .rounded_lg()
                .bg(palette.surface)
                .border_1()
                .border_color(palette.border)
                .type_body()
                .text_color(palette.text)
                .hover(move |s| s.bg(palette.surface_hover))
                .a11y(
                    state,
                    cx,
                    loc,
                    palette,
                    "btn-daemon-retry",
                    background_tab,
                    move |_, _| {
                        // The IPC loop already reconnects every 250 ms; this re-requests the snapshot
                        // immediately once the pipe is back.
                        ipc.send(DaemonCommand::GetSnapshot);
                        ipc.send(DaemonCommand::GetBridgeInfo);
                    },
                )
                .child(tr(loc, TextKey::RetryBtn)),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_table_row(
    dl: std::sync::Arc<DownloadSnapshot>,
    loc: Locale,
    layout: &TableLayout,
    selected: bool,
    row_index: usize,
    state: Entity<AppState>,
    ipc: IpcClient,
    palette: AppPalette,
    background_tab: bool,
    animation_phase: u32,
    cx: &App,
) -> Stateful<Div> {
    let dl_id = dl.id.clone();
    let dl_id_select = dl.id.clone();
    let ipc_select = ipc.clone();
    let state_select = state.clone();

    let (cat_icon, cat_color, cat_soft, _) = category_visual(dl.category, palette);
    let cat_label = category_label(loc, dl.category);
    let allocating = dl.allocating_bytes.is_some();
    let (status_icon, status_color, _) = status_visual(dl.status, palette);
    let (status_icon, status_color) = if allocating {
        (AppIcon::LoaderCircle, palette.cyan_text)
    } else {
        (status_icon, status_color)
    };
    let status_label = if allocating {
        tr(loc, TextKey::StatusAllocating)
    } else {
        status_label(loc, dl.status)
    };

    let fraction = progress_fraction(dl.downloaded_bytes, dl.total_bytes);
    let is_completed = dl.status == DownloadStatus::Completed;

    let bar_color = match dl.status {
        DownloadStatus::Completed => palette.ok,
        DownloadStatus::Paused => palette.warn,
        DownloadStatus::Failed | DownloadStatus::Cancelled => palette.danger,
        DownloadStatus::Merging | DownloadStatus::Probing => palette.cyan,
        _ if allocating => palette.cyan,
        _ => palette.accent_hover,
    };

    let size_col = format_total_size(dl.total_bytes);
    let size_tooltip = match dl.total_bytes {
        Some(total) => format!("{size_col} ({total} B)"),
        None => format!("— · {}", format_bytes(dl.downloaded_bytes)),
    };
    // Progress shows the percent and the downloaded amount only; the total lives in Size, so the
    // cell never truncates a "downloaded / total" pair mid-number.
    let percent = format_percent(dl.downloaded_bytes, dl.total_bytes, is_completed);
    let progress_sub = format_bytes(if is_completed {
        dl.total_bytes.unwrap_or(dl.downloaded_bytes)
    } else {
        dl.downloaded_bytes
    });
    let status_tooltip = match dl.error.as_deref() {
        Some(error) if !error.is_empty() => format!("{status_label}: {error}"),
        _ => status_label.to_string(),
    };
    // Taken by the Progress cell (the only column that draws the bar).
    let mut bar_fill = Some(match fraction {
        Some(fraction) => div()
            .h_full()
            .rounded_full()
            .bg(bar_color)
            .w(relative(if is_completed { 1.0 } else { fraction }))
            .into_any_element(),
        // Unknown total: a moving indeterminate sweep only for active statuses; a paused or
        // failed row must not look like it is still making progress.
        None if is_completed => div()
            .h_full()
            .rounded_full()
            .bg(bar_color)
            .w(relative(1.0))
            .into_any_element(),
        None if matches!(
            dl.status,
            DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Merging
        ) => crate::views::indeterminate_fill(bar_color, animation_phase).into_any_element(),
        None => div().h_full().into_any_element(),
    });
    let speed_col = if dl.status == DownloadStatus::Downloading {
        format_speed(dl.speed_bps)
    } else {
        "—".to_string()
    };
    let eta_col = if dl.status == DownloadStatus::Downloading {
        format_eta(dl.eta_secs, loc)
    } else {
        "—".to_string()
    };
    let added_col = format_relative_time(dl.created_at_ms, loc);
    let domain = extract_domain(&dl.url);
    let filename_tip = dl.filename.clone();

    let is_active = matches!(
        dl.status,
        DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Queued
    );
    let save_dir = dl.save_dir.clone();
    let full_file_path = dl.save_dir.join(&dl.filename);
    let ipc_toggle = ipc.clone();
    let dl_id_toggle = dl.id.clone();
    let ipc_remove = ipc;
    let dl_id_remove = dl.id.clone();

    let mut row = div()
        .relative()
        .w_full()
        .h(px(54.))
        .px(px(ROW_PAD_X))
        .rounded_lg()
        .border_b_1()
        .border_color(palette.border_subtle)
        // Selection token is `surface_selected` + a 2 px `accent` edge; hover is only
        // `surface_hover`, and keyboard focus adds the ring drawn by `a11y_dyn`.
        .bg(if selected {
            palette.surface_selected
        } else {
            hsla(0., 0., 0., 0.)
        })
        .hover(move |s| {
            s.bg(if selected {
                palette.surface_selected
            } else {
                palette.surface_hover
            })
        })
        .a11y_dyn(
            &state,
            cx,
            palette,
            SharedString::from(format!("row-{dl_id}")),
            format!("{} — {}", dl.filename, status_label).into(),
            Surface::Table.base() + 10 + row_index as isize * 4,
            background_tab,
            move |_, cx| {
                state_select.update(cx, |s, cx| {
                    // A click is the user's explicit pick: arms Space/Delete for this row only.
                    s.select_download(dl_id_select.clone());
                    cx.notify();
                });
                ipc_select.send(DaemonCommand::GetDownloadDetails {
                    id: dl_id_select.clone(),
                });
            },
        )
        .flex()
        .items_center()
        .gap(px(COLUMN_GAP))
        // Name column: 34x34 tinted file icon tile + 2-line metadata
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap_2p5()
                .child(
                    div()
                        .w(px(34.))
                        .h(px(34.))
                        .rounded_lg()
                        .bg(cat_soft)
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(app_icon(cat_icon, ICON_MD, cat_color)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .id(SharedString::from(format!("name-{dl_id}")))
                                .type_body_strong()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.text)
                                .truncate()
                                .tooltip(move |window, cx| {
                                    Tooltip::new(filename_tip.clone()).build(window, cx)
                                })
                                .child(dl.filename.clone()),
                        )
                        .child(
                            div()
                                .type_body()
                                .text_color(if dl.error.is_some() {
                                    palette.danger
                                } else {
                                    palette.text_muted
                                })
                                .truncate()
                                .child(match dl.error.as_deref() {
                                    // Raw daemon text stays in the Info tab; the row shows a
                                    // sentence that says what happened.
                                    Some(error) if !error.is_empty() => {
                                        explain_error(error, loc).summary
                                    }
                                    _ => match dl.note.as_deref() {
                                        Some(note) if !note.is_empty() => {
                                            format!("{domain} · {cat_label} · {note}")
                                        }
                                        _ => format!("{domain} · {cat_label}"),
                                    },
                                }),
                        ),
                ),
        );

    for spec in &layout.columns {
        let cell = grid_cell(spec);
        let cell = match spec.column {
            // Size: ellipsis instead of a clipped number; the exact value is on hover.
            Column::Size => {
                let tip = size_tooltip.clone();
                cell.id(SharedString::from(format!("size-{dl_id}")))
                    .font_family(FONT_MONO)
                    .type_body()
                    .text_color(palette.readable_secondary())
                    .truncate()
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .child(size_col.clone())
                    .into_any_element()
            }
            // Status: one line with an ellipsis (VI labels never wrap the row); full label and
            // any error on hover.
            Column::Status => {
                let tip = status_tooltip.clone();
                cell.id(SharedString::from(format!("status-{dl_id}")))
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .type_body()
                    .text_color(status_color)
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .child(
                        div()
                            .flex_shrink_0()
                            .child(crate::views::spin_if_loader(
                                status_icon,
                                13.0,
                                status_color,
                                animation_phase,
                            )),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(status_label))
                    .into_any_element()
            }
            // Progress: percent + downloaded amount over a slim 4px bar.
            Column::Progress => cell
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .font_family(FONT_MONO)
                        .type_body()
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.text)
                                .child(percent.clone()),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .text_color(palette.readable_secondary())
                                .truncate()
                                .child(progress_sub.clone()),
                        ),
                )
                .child(
                    div()
                        .relative()
                        .w_full()
                        .h(px(4.))
                        .rounded_full()
                        .bg(palette.track)
                        .overflow_hidden()
                        .children(bar_fill.take()),
                )
                .into_any_element(),
            Column::Speed => {
                let tip = speed_col.clone();
                cell.id(SharedString::from(format!("speed-{dl_id}")))
                    .font_family(FONT_MONO)
                    .type_body()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if dl.speed_bps > 0 {
                        palette.text
                    } else {
                        palette.text_muted
                    })
                    .truncate()
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .child(speed_col.clone())
                    .into_any_element()
            }
            Column::Eta => {
                let tip = eta_col.clone();
                cell.id(SharedString::from(format!("eta-{dl_id}")))
                    .font_family(FONT_MONO)
                    .type_body()
                    .text_color(palette.readable_secondary())
                    .truncate()
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .child(eta_col.clone())
                    .into_any_element()
            }
            Column::Added => {
                let tip = added_col.clone();
                cell.id(SharedString::from(format!("added-{dl_id}")))
                    .font_family(FONT_MONO)
                    .type_body()
                    .text_color(palette.readable_secondary())
                    .truncate()
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .child(added_col.clone())
                    .into_any_element()
            }
            // Reserved width: three full 24px hit targets, so the first action never clips.
            Column::Actions => {
                let ipc_toggle = ipc_toggle.clone();
                let dl_id_toggle = dl_id_toggle.clone();
                let full_file_path = full_file_path.clone();
                let save_dir = save_dir.clone();
                let ipc_remove = ipc_remove.clone();
                let dl_id_remove = dl_id_remove.clone();
                let toggle_name: SharedString = if is_completed {
                    tr(loc, TextKey::RevealFile).into()
                } else if is_active {
                    tr(loc, TextKey::PauseDownload).into()
                } else {
                    tr(loc, TextKey::ResumeDownload).into()
                };
                cell.flex()
                    .items_center()
                    .justify_end()
                    .gap(px(ACTION_GAP))
                    .child(
                        row_action(format!("act-toggle-{dl_id}"), palette)
                            .a11y_dyn(
                                &state,
                                cx,
                                palette,
                                SharedString::from(format!("act-toggle-{dl_id}")),
                                toggle_name,
                                Surface::Table.base() + 11 + row_index as isize * 4,
                                background_tab,
                                move |_, cx| {
                                    cx.stop_propagation();
                                    if is_completed {
                                        let _ = Command::new("explorer")
                                            .arg(format!("/select,{}", full_file_path.display()))
                                            .spawn();
                                        return;
                                    }
                                    if is_active {
                                        ipc_toggle.send(DaemonCommand::Pause {
                                            id: dl_id_toggle.clone(),
                                        });
                                    } else {
                                        ipc_toggle.send(DaemonCommand::Resume {
                                            id: dl_id_toggle.clone(),
                                        });
                                    }
                                },
                            )
                            .child(app_icon(
                                if is_completed {
                                    AppIcon::Check
                                } else if is_active {
                                    AppIcon::Minus
                                } else {
                                    AppIcon::ArrowDown
                                },
                                13.0,
                                if is_completed {
                                    palette.ok_text
                                } else {
                                    palette.text_secondary
                                },
                            )),
                    )
                    .child(
                        row_action(format!("act-dir-{dl_id}"), palette)
                            .a11y_dyn(
                                &state,
                                cx,
                                palette,
                                SharedString::from(format!("act-dir-{dl_id}")),
                                tr(loc, TextKey::OpenFolder).into(),
                                Surface::Table.base() + 12 + row_index as isize * 4,
                                background_tab,
                                move |_, cx| {
                                    cx.stop_propagation();
                                    let _ = Command::new("explorer").arg(&save_dir).spawn();
                                },
                            )
                            .child(app_icon(AppIcon::FolderOpen, 13.0, palette.text_muted)),
                    )
                    .child(
                        row_action(format!("act-del-{dl_id}"), palette)
                            .a11y_dyn(
                                &state,
                                cx,
                                palette,
                                SharedString::from(format!("act-del-{dl_id}")),
                                tr(loc, TextKey::DeleteDownload).into(),
                                Surface::Table.base() + 13 + row_index as isize * 4,
                                background_tab,
                                move |_, cx| {
                                    cx.stop_propagation();
                                    ipc_remove.send(DaemonCommand::Remove {
                                        id: dl_id_remove.clone(),
                                        delete_file: false,
                                    });
                                },
                            )
                            .child(app_icon(AppIcon::Delete, 13.0, palette.text_muted)),
                    )
                    .into_any_element()
            }
        };
        row = row.child(cell);
    }
    if selected {
        // 2 px accent edge: selection reads differently from hover (`surface_hover`) and from
        // the active filter pill (`surface_elevated`).
        row = row.child(
            div()
                .absolute()
                .left(px(3.))
                .top(px(10.))
                .bottom(px(10.))
                .w(px(2.))
                .rounded_full()
                .bg(palette.accent),
        );
    }
    row
}

/// One 24x24 row action hit target.
fn row_action(id: String, palette: AppPalette) -> Stateful<Div> {
    div()
        .id(SharedString::from(id))
        .w(px(ACTION_TARGET))
        .h(px(ACTION_TARGET))
        .flex_shrink_0()
        .rounded_md()
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .hover(move |s| s.bg(palette.surface_elevated))
}
