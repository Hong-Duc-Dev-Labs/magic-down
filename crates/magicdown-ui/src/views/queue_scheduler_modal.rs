use crate::a11y::{ControlExt, Surface};
use crate::i18n::{Locale, TextKey, tr};
use crate::icons::{AppIcon, ICON_SM, app_icon};
use crate::ipc_client::IpcClient;
use crate::state::AppState;
use crate::theme::{AppPalette, FONT_MONO, TypographyExt};
use crate::views::settings::prism_stepper;
use gpui::*;
use gpui_component::input::{Input, InputState};
use magicdown_protocol::{DaemonCommand, DownloadQueue, PostQueueAction, ScheduleRule};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn render_queue_scheduler_modal(
    state: &Entity<AppState>,
    queue_name_input: Option<&Entity<InputState>>,
    sched_start_input: Option<&Entity<InputState>>,
    sched_stop_input: Option<&Entity<InputState>>,
    ipc: &IpcClient,
    palette: AppPalette,
    cx: &App,
) -> Option<impl IntoElement> {
    let st = state.read(cx);
    if !st.show_queue_modal {
        return None;
    }
    let queue_name_input = queue_name_input?;
    let sched_start_input = sched_start_input?;
    let sched_stop_input = sched_stop_input?;

    let loc = st.locale();
    let queues = st.queues.clone();
    let schedules = st.schedules.clone();
    let edit_conc = st.queue_edit_max_concurrent;
    let edit_post = st.queue_edit_post_action;
    let sched_qid = st.sched_queue_id.clone();
    let sched_days = st.sched_days_mask;
    let delete_confirm = st.queue_delete_confirm.clone();
    let schedule_delete_confirm = st.schedule_delete_confirm.clone();
    let queue_saving = st.queue_save_submitting;
    let schedule_saving = st.schedule_submitting;

    let st_bg = state.clone();
    let st_x = state.clone();
    let st_close = state.clone();
    let st_m = state.clone();
    let st_p = state.clone();

    let post_actions = [
        (PostQueueAction::None, TextKey::PostActionNone),
        (PostQueueAction::ExitDaemon, TextKey::PostActionExit),
        (PostQueueAction::Sleep, TextKey::PostActionSleep),
        (PostQueueAction::Hibernate, TextKey::PostActionHibernate),
        (PostQueueAction::Shutdown, TextKey::PostActionShutdown),
    ];

    let mut post_pills = div().flex().flex_wrap().gap_1();
    for (act, key) in post_actions {
        let active = edit_post == act;
        let st_a = state.clone();
        post_pills = post_pills.child(
            div()
                .px_2()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .type_caption()
                .bg(if active { palette.accent } else { palette.bg })
                .border_1()
                .border_color(if active {
                    palette.accent_hover
                } else {
                    palette.border
                })
                .text_color(if active {
                    palette.on_accent
                } else {
                    palette.text_secondary
                })
                .a11y_dyn(
                    state,
                    cx,
                    palette,
                    SharedString::from(format!("q-post-{}", act.as_str())),
                    tr(loc, key).into(),
                    Surface::QueueDialog.base() + 300 + act as isize,
                    true,
                    move |_, cx| {
                        st_a.update(cx, |s, cx| {
                            s.queue_edit_post_action = act;
                            cx.notify();
                        });
                    },
                )
                .child(tr(loc, key)),
        );
    }

    let mut queue_list = div().flex().flex_col().gap_1p5();
    for q in &queues {
        let qid = q.id.clone();
        let qid_start = q.id.clone();
        let qid_stop = q.id.clone();
        let qid_arm = q.id.clone();
        let ipc_start = ipc.clone();
        let ipc_stop = ipc.clone();
        let is_builtin = qid == "main" || qid == "media";
        let armed = delete_confirm.as_deref() == Some(qid.as_str());
        let impact = st.queue_delete_impact(&qid);

        let start_stop = div()
            .flex()
            .items_center()
            .gap_1p5()
            .child(action_chip(
                state,
                cx,
                palette,
                SharedString::from(format!("q-start-{qid}")),
                tr(loc, TextKey::StartQueue).into(),
                Surface::QueueDialog.base(),
                false,
                move |_, _| {
                    ipc_start.send(DaemonCommand::StartQueue {
                        id: qid_start.clone(),
                    });
                },
            ))
            .child(action_chip(
                state,
                cx,
                palette,
                SharedString::from(format!("q-stop-{qid}")),
                tr(loc, TextKey::StopQueue).into(),
                Surface::QueueDialog.base() + 10,
                false,
                move |_, _| {
                    ipc_stop.send(DaemonCommand::StopQueue {
                        id: qid_stop.clone(),
                    });
                },
            ));

        // Destructive control: two steps, and never adjacent to Stop.
        let mut delete_chip = div();
        let mut confirm_block: Option<Div> = None;
        if !is_builtin {
            if armed {
                let st_keep = state.clone();
                let st_confirm = state.clone();
                let ipc_confirm = ipc.clone();
                let name = q.name.clone();
                let qid_confirm = qid.clone();
                confirm_block = Some(
                    div()
                        .w_full()
                        .flex()
                        .items_start()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .type_caption()
                                .text_color(palette.danger)
                                .child(queue_delete_warning(&name, impact, loc)),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .px_2()
                                .py_0p5()
                                .rounded_md()
                                .bg(palette.surface_elevated)
                                .border_1()
                                .border_color(palette.border)
                                .cursor_pointer()
                                .type_caption()
                                .text_color(palette.text)
                                .a11y_dyn(
                                    state,
                                    cx,
                                    palette,
                                    SharedString::from(format!("q-del-cancel-{qid}")),
                                    tr(loc, TextKey::Cancel).into(),
                                    Surface::QueueDialog.base() + 500,
                                    true,
                                    move |_, cx| {
                                        st_keep.update(cx, |s, cx| {
                                            s.cancel_queue_delete();
                                            cx.notify();
                                        });
                                    },
                                )
                                .child(tr(loc, TextKey::Cancel)),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .px_2()
                                .py_0p5()
                                .rounded_md()
                                .bg(palette.danger)
                                .cursor_pointer()
                                .type_caption()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.on_accent)
                                .a11y_dyn(
                                    state,
                                    cx,
                                    palette,
                                    SharedString::from(format!("q-del-confirm-{qid}")),
                                    tr(loc, TextKey::ConfirmBtn).into(),
                                    Surface::QueueDialog.base() + 510,
                                    true,
                                    move |_, cx| {
                                        ipc_confirm.send(DaemonCommand::DeleteQueue {
                                            id: qid_confirm.clone(),
                                        });
                                        st_confirm.update(cx, |s, cx| {
                                            s.cancel_queue_delete();
                                            cx.notify();
                                        });
                                    },
                                )
                                .child(tr(loc, TextKey::ConfirmBtn)),
                        ),
                );
            } else {
                let st_arm = state.clone();
                let arm_target = qid_arm.clone();
                delete_chip = div()
                    // Deliberate gap from Stop: a destructive click must not be a slip of the mouse.
                    .pl(px(16.))
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .bg(palette.surface_elevated)
                            .border_1()
                            .border_color(palette.border)
                            .cursor_pointer()
                            .type_caption()
                            .text_color(palette.danger)
                            .a11y_dyn(
                                state,
                                cx,
                                palette,
                                SharedString::from(format!("q-del-{qid}")),
                                tr(loc, TextKey::Delete).into(),
                                Surface::QueueDialog.base() + 500,
                                true,
                                move |_, cx| {
                                    st_arm.update(cx, |s, cx| {
                                        s.request_queue_delete(&arm_target);
                                        cx.notify();
                                    });
                                },
                            )
                            .child(tr(loc, TextKey::Delete)),
                    );
            }
        }

        queue_list = queue_list.child(
            div()
                .px_3()
                .py_2()
                .rounded_lg()
                .bg(palette.bg)
                .border_1()
                .border_color(palette.border_subtle)
                .flex()
                .flex_col()
                .gap_1p5()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .flex()
                                                            .flex_col()
                                                            .gap_0p5()
                                                            .child(
                                    div()
                                        .min_w_0()
                                        .type_caption()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(palette.text)
                                        .child(q.name.clone()),
                                )
                                .child(
                                    div()
                                        .font_family(FONT_MONO)
                                        .type_caption()
                                        .text_color(palette.readable_secondary())
                                        .child(queue_meta_text(
                                            loc,
                                            q.max_concurrent,
                                            q.post_action,
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .children((!armed).then_some(start_stop))
                                .child(delete_chip),
                        ),
                )
                .children(confirm_block),
        );
    }

    let mut sched_queue_pills = div().flex().flex_wrap().gap_1();
    for (queue_index, q) in queues.iter().enumerate() {
        let qid = q.id.clone();
        let active = sched_qid == qid;
        let st_sq = state.clone();
        sched_queue_pills = sched_queue_pills.child(
            div()
                .px_2()
                .py_0p5()
                .rounded_md()
                .cursor_pointer()
                .type_caption()
                .bg(if active {
                    palette.accent_soft
                } else {
                    palette.bg
                })
                .border_1()
                .border_color(if active {
                    palette.accent
                } else {
                    palette.border
                })
                .text_color(if active {
                    palette.accent_text
                } else {
                    palette.text_secondary
                })
                .a11y_dyn(
                    state,
                    cx,
                    palette,
                    SharedString::from(format!("sq-{qid}")),
                    q.name.clone().into(),
                    Surface::QueueDialog.base() + 400 + queue_index as isize,
                    true,
                    move |_, cx| {
                        st_sq.update(cx, |s, cx| {
                            s.sched_queue_id = qid.clone();
                            cx.notify();
                        });
                    },
                )
                .child(q.name.clone()),
        );
    }

    let days = ["M", "T", "W", "T", "F", "S", "S"];
    let mut day_pills = div().flex().items_center().gap_1();
    for (bit, label) in days.iter().enumerate() {
        let mask = 1u8 << bit;
        let active = (sched_days & mask) != 0;
        let st_d = state.clone();
        day_pills = day_pills.child(
            div()
                .w(px(24.))
                .h(px(24.))
                .rounded_md()
                .flex()
                .items_center()
                .justify_center()
                .type_caption()
                .bg(if active { palette.accent } else { palette.bg })
                .border_1()
                .border_color(if active {
                    palette.accent_hover
                } else {
                    palette.border
                })
                .text_color(if active {
                    palette.on_accent
                } else {
                    palette.text_muted
                })
                .a11y_dyn(
                    state,
                    cx,
                    palette,
                    SharedString::from(format!("sched-day-{bit}")),
                    tr(loc, TextKey::ScheduleDayA11y)
                        .replace("{}", label)
                        .into(),
                    Surface::QueueDialog.base() + 600 + bit as isize,
                    true,
                    move |_, cx| {
                        st_d.update(cx, |s, cx| {
                            s.sched_days_mask ^= mask;
                            cx.notify();
                        });
                    },
                )
                .child(*label),
        );
    }

    let mut sched_list = div().flex().flex_col().gap_1();
    for sch in &schedules {
        let sid = sch.id.clone();
        let sid_del = sch.id.clone();
        let sid_arm = sch.id.clone();
        let sch_toggle = sch.clone();
        let ipc_t = ipc.clone();
        let ipc_d = ipc.clone();
        let armed = schedule_delete_confirm.as_deref() == Some(sid.as_str());
        let queue_name = queues
            .iter()
            .find(|q| q.id == sch.queue_id)
            .map(|q| q.name.clone())
            .unwrap_or_else(|| sch.queue_id.clone());
        let delete_controls = if armed {
            let st_cancel = state.clone();
            let st_confirm = state.clone();
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .type_caption()
                        .text_color(palette.danger)
                        .child(tr(loc, TextKey::ScheduleDeleteConfirm)),
                )
                .child(action_chip(
                    state,
                    cx,
                    palette,
                    SharedString::from(format!("sch-del-cancel-{sid}")),
                    tr(loc, TextKey::Cancel).into(),
                    Surface::QueueDialog.base() + 120,
                    false,
                    move |_, cx| {
                        st_cancel.update(cx, |s, cx| {
                            s.cancel_schedule_delete();
                            cx.notify();
                        });
                    },
                ))
                .child(action_chip(
                    state,
                    cx,
                    palette,
                    SharedString::from(format!("sch-del-confirm-{sid}")),
                    tr(loc, TextKey::ConfirmBtn).into(),
                    Surface::QueueDialog.base() + 130,
                    true,
                    move |_, cx| {
                        ipc_d.send(DaemonCommand::DeleteSchedule {
                            id: sid_del.clone(),
                        });
                        st_confirm.update(cx, |s, cx| {
                            s.cancel_schedule_delete();
                            cx.notify();
                        });
                    },
                ))
                .into_any_element()
        } else {
            let st_arm = state.clone();
            action_chip(
                state,
                cx,
                palette,
                SharedString::from(format!("sch-del-{sid}")),
                tr(loc, TextKey::Delete).into(),
                Surface::QueueDialog.base() + 110,
                true,
                move |_, cx| {
                    let id = sid_arm.clone();
                    st_arm.update(cx, |s, cx| {
                        s.request_schedule_delete(&id);
                        cx.notify();
                    });
                },
            )
            .into_any_element()
        };
        sched_list = sched_list.child(
            div()
                .px_3()
                .py_1p5()
                .rounded_lg()
                .bg(palette.bg)
                .border_1()
                .border_color(if armed {
                    palette.danger
                } else {
                    palette.border_subtle
                })
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .type_caption()
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .font_family(FONT_MONO)
                        .text_color(palette.readable_secondary())
                        .child(schedule_summary(sch, &queue_name, loc)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(action_chip(
                            state,
                            cx,
                            palette,
                            SharedString::from(format!("sch-tog-{sid}")),
                            if sch.enabled {
                                tr(loc, TextKey::DisableSchedule).into()
                            } else {
                                tr(loc, TextKey::EnableSchedule).into()
                            },
                            Surface::QueueDialog.base() + 100,
                            false,
                            move |_, _| {
                                let mut next = sch_toggle.clone();
                                next.enabled = !next.enabled;
                                ipc_t.send(DaemonCommand::UpsertSchedule(next));
                            },
                        ))
                        .child(delete_controls),
                ),
        );
    }

    let qname_inp = queue_name_input.clone();
    let ipc_save_q = ipc.clone();
    let st_save_q = state.clone();

    let s_start_inp = sched_start_input.clone();
    let s_stop_inp = sched_stop_input.clone();
    let ipc_add_sch = ipc.clone();
    let st_add_sch = state.clone();

    Some(
        div()
            .id("queue-modal-backdrop")
            .absolute()
            .inset_0()
            .p_6()
            .bg(palette.scrim())
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                st_bg.update(cx, |s, cx| {
                    s.show_queue_modal = false;
                    s.cancel_queue_delete();
                    s.cancel_schedule_delete();
                    cx.notify();
                });
            })
            .child(
                div()
                    .id("queue-modal-card")
                    .w(px(680.))
                    .max_w_full()
                    .max_h(relative(1.))
                    .min_h_0()
                    .rounded_xl()
                    .bg(palette.surface)
                    .border_1()
                    .border_color(palette.border)
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .px_5()
                            .py_4()
                            .rounded_t_xl()
                            .border_b_1()
                            .border_color(palette.border_subtle)
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .type_body_strong()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(palette.text)
                                            .child(tr(loc, TextKey::QueueSchedulerTitle)),
                                    )
                                    .child(
                                        div()
                                            .type_caption()
                                            .text_color(palette.readable_secondary())
                                            .child(tr(loc, TextKey::QueueSchedulerSubtitle)),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(28.))
                                    .h(px(28.))
                                    .rounded_lg()
                                    .hover(move |s| s.bg(palette.surface_hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .a11y(state, cx, loc, palette, "close-queue-modal-x", true, move |_, cx| {
                                        st_x.update(cx, |s, cx| {
                                            s.show_queue_modal = false;
                                            s.cancel_queue_delete();
                                            s.cancel_schedule_delete();
                                            cx.notify();
                                        });
                                    })
                                    .child(app_icon(AppIcon::Close, ICON_SM, palette.text_muted)),
                            ),
                    )
                    .child(
                        div()
                            .id("queue-modal-body")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .p_5()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .child(queue_list)
                            .child(
                                div()
                                    .p_3()
                                    .rounded_xl()
                                    .bg(palette.bg)
                                    .border_1()
                                    .border_color(palette.border)
                                    .flex()
                                    .flex_col()
                                    .gap_2p5()
                                    .child(
                                        div()
                                            .type_caption()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(palette.text)
                                            .child(tr(loc, TextKey::CreateUpdateQueue)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                crate::a11y::input_frame(
                                                    cx,
                                                    palette,
                                                    queue_name_input,
                                                    div()
                                                        .flex_1()
                                                        .h(px(32.))
                                                        .px_2p5()
                                                        .rounded_lg()
                                                        .bg(palette.surface)
                                                        .border_1()
                                                        .border_color(palette.border)
                                                        .flex()
                                                        .items_center(),
                                                )
                                                .child(Input::new(queue_name_input).appearance(false)),
                                            )
                                            .child(
                                                div()
                                                    .type_caption()
                                                    .text_color(palette.readable_secondary())
                                                    .child(tr(loc, TextKey::MaxConcurrent)),
                                            )
                                            .child(prism_stepper(
                                                state,
                                                cx,
                                                loc,
                                                Surface::QueueDialog,
                                                "q-edit-conc",
                                                tr(loc, TextKey::MaxConcurrent),
                                                edit_conc,
                                                palette,
                                                move |_, cx| {
                                                    st_m.update(cx, |s, cx| {
                                                        s.queue_edit_max_concurrent =
                                                            s.queue_edit_max_concurrent.saturating_sub(1).max(1);
                                                        cx.notify();
                                                    });
                                                },
                                                move |_, cx| {
                                                    st_p.update(cx, |s, cx| {
                                                        s.queue_edit_max_concurrent =
                                                            (s.queue_edit_max_concurrent + 1).min(16);
                                                        cx.notify();
                                                    });
                                                },
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .type_caption()
                                                            .text_color(palette.readable_secondary())
                                                            .child(tr(loc, TextKey::PostQueueAction)),
                                                    )
                                                    .child(post_pills),
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .whitespace_nowrap()
                                                    .px_3()
                                                    .py_1p5()
                                                    .rounded_lg()
                                                    .bg(if queue_saving {
                                                        palette.disabled_bg()
                                                    } else {
                                                        palette.accent
                                                    })
                                                    .hover(move |s| s.bg(palette.accent_hover))
                                                    .cursor_pointer()
                                                    .type_caption()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(if queue_saving {
                                                        palette.disabled_fg()
                                                    } else {
                                                        palette.on_accent
                                                    })
                                                    .a11y(state, cx, loc, palette, "btn-save-queue", true, move |_, cx| {
                                                        if st_save_q.read(cx).queue_save_submitting {
                                                            return;
                                                        }
                                                        let raw_name = qname_inp.read(cx).value().trim().to_string();
                                                        if raw_name.is_empty() {
                                                            return;
                                                        }
                                                        let id = slugify_queue_id(&raw_name);
                                                        let (max_concurrent, post_action) = {
                                                            let s = st_save_q.read(cx);
                                                            (s.queue_edit_max_concurrent, s.queue_edit_post_action)
                                                        };
                                                        st_save_q.update(cx, |s, cx| {
                                                            s.queue_save_submitting = true;
                                                            cx.notify();
                                                        });
                                                        ipc_save_q.send(DaemonCommand::UpsertQueue(DownloadQueue {
                                                            id,
                                                            name: raw_name,
                                                            max_concurrent,
                                                            post_action,
                                                        }));
                                                    })
                                                    .child(tr(loc, TextKey::SaveQueue)),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .p_3()
                                    .rounded_xl()
                                    .bg(palette.bg)
                                    .border_1()
                                    .border_color(palette.border)
                                    .flex()
                                    .flex_col()
                                    .gap_2p5()
                                    .child(
                                        div()
                                            .type_caption()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(palette.text)
                                            .child(tr(loc, TextKey::SchedulerTitle)),
                                    )
                                    .child(sched_list)
                                    .child(sched_queue_pills)
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                crate::a11y::input_frame(
                                                    cx,
                                                    palette,
                                                    sched_start_input,
                                                    div()
                                                        .w(px(140.))
                                                        .h(px(30.))
                                                        .px_2()
                                                        .rounded_md()
                                                        .bg(palette.surface)
                                                        .border_1()
                                                        .border_color(palette.border)
                                                        .flex()
                                                        .items_center(),
                                                )
                                                .child(Input::new(sched_start_input).appearance(false)),
                                            )
                                            .child(
                                                crate::a11y::input_frame(
                                                    cx,
                                                    palette,
                                                    sched_stop_input,
                                                    div()
                                                        .w(px(140.))
                                                        .h(px(30.))
                                                        .px_2()
                                                        .rounded_md()
                                                        .bg(palette.surface)
                                                        .border_1()
                                                        .border_color(palette.border)
                                                        .flex()
                                                        .items_center(),
                                                )
                                                .child(Input::new(sched_stop_input).appearance(false)),
                                            )
                                            .child(day_pills)
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .whitespace_nowrap()
                                                    .px_3()
                                                    .py_1p5()
                                                    .rounded_lg()
                                                    .bg(if schedule_saving {
                                                        palette.disabled_bg()
                                                    } else {
                                                        palette.accent
                                                    })
                                                    .hover(move |s| s.bg(palette.accent_hover))
                                                    .cursor_pointer()
                                                    .type_caption()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(if schedule_saving {
                                                        palette.disabled_fg()
                                                    } else {
                                                        palette.on_accent
                                                    })
                                                    .a11y(state, cx, loc, palette, "btn-add-schedule", true, move |_, cx| {
                                                        if st_add_sch.read(cx).schedule_submitting {
                                                            return;
                                                        }
                                                        let start = s_start_inp.read(cx).value().trim().to_string();
                                                        let stop = s_stop_inp.read(cx).value().trim().to_string();
                                                        let start_valid = start.is_empty() || is_valid_hhmm(&start);
                                                        let stop_valid = stop.is_empty() || is_valid_hhmm(&stop);
                                                        if (start.is_empty() && stop.is_empty()) || !start_valid || !stop_valid {
                                                            st_add_sch.update(cx, |s, cx| {
                                                                let loc = s.locale();
                                                                s.push_toast(tr(loc, TextKey::InvalidScheduleToast).to_string());
                                                                cx.notify();
                                                            });
                                                            return;
                                                        }
                                                        let (queue_id, days_mask) = {
                                                            let s = st_add_sch.read(cx);
                                                            if s.schedule_submitting {
                                                                return;
                                                            }
                                                            (s.sched_queue_id.clone(), s.sched_days_mask)
                                                        };
                                                        st_add_sch.update(cx, |s, cx| {
                                                            s.schedule_submitting = true;
                                                            cx.notify();
                                                        });
                                                        let ts = SystemTime::now()
                                                            .duration_since(UNIX_EPOCH)
                                                            .map(|d| d.as_millis())
                                                            .unwrap_or(0);
                                                        ipc_add_sch.send(DaemonCommand::UpsertSchedule(ScheduleRule {
                                                            id: format!("sch-{ts}"),
                                                            queue_id,
                                                            start_hhmm: (!start.is_empty()).then_some(start),
                                                            stop_hhmm: (!stop.is_empty()).then_some(stop),
                                                            days_mask,
                                                            enabled: true,
                                                        }));
                                                    })
                                                    .child(tr(loc, TextKey::AddScheduleRule)),
                                            ),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .px_5()
                            .py_3()
                            .rounded_b_xl()
                            .border_t_1()
                            .border_color(palette.border_subtle)
                            .bg(palette.sidebar)
                            .flex()
                            .justify_end()
                            .child(
                                div()
                                    .px_3p5()
                                    .py_1p5()
                                    .rounded_lg()
                                    .bg(palette.surface_elevated)
                                    .border_1()
                                    .border_color(palette.border)
                                    .cursor_pointer()
                                    .type_caption()
                                    .text_color(palette.text)
                                    .a11y(state, cx, loc, palette, "btn-close-queue-modal", true, move |_, cx| {
                                        st_close.update(cx, |s, cx| {
                                            s.show_queue_modal = false;
                                            s.cancel_queue_delete();
                                            s.cancel_schedule_delete();
                                            cx.notify();
                                        });
                                    })
                                    .child(tr(loc, TextKey::Close)),
                            ),
                    ),
            ),
    )
}

/// Human-readable, localized schedule row: queue name, time window, and day letters.
fn schedule_summary(
    schedule: &magicdown_protocol::ScheduleRule,
    queue_name: &str,
    loc: Locale,
) -> String {
    let start = schedule.start_hhmm.as_deref().unwrap_or("--:--");
    let stop = schedule.stop_hhmm.as_deref().unwrap_or("--:--");
    let days = if schedule.days_mask == 0x7f {
        tr(loc, TextKey::ScheduleEveryDay).to_string()
    } else {
        const LETTERS: [&str; 7] = ["M", "T", "W", "T", "F", "S", "S"];
        (0..7u8)
            .filter(|bit| schedule.days_mask & (1 << bit) != 0)
            .map(|bit| LETTERS[bit as usize])
            .collect::<Vec<_>>()
            .join(" ")
    };
    format!(
        "{} {} · {}–{} · {} {}",
        tr(loc, TextKey::ScheduleQueueLabel),
        queue_name,
        start,
        stop,
        tr(loc, TextKey::ScheduleDaysLabel),
        days
    )
}

/// Sentence the queue-delete confirm step shows, naming what the click would destroy.
pub fn queue_delete_warning(
    name: &str,
    impact: crate::state::QueueDeleteImpact,
    loc: Locale,
) -> String {
    format!(
        "{} \"{}\"? {} {} · {} {}",
        tr(loc, TextKey::QueueDeleteConfirmPrefix),
        name,
        impact.downloads_to_main,
        tr(loc, TextKey::QueueDeleteDownloadsMove),
        impact.schedules_removed,
        tr(loc, TextKey::QueueDeleteSchedulesRemoved),
    )
}

/// `QueueMetaFormat` has two ordered placeholders; `str::replace` would replace both with the
/// first argument, so substitute left-to-right with `replacen(..., 1)`.
pub fn queue_meta_text(loc: Locale, max_concurrent: u8, action: PostQueueAction) -> String {
    tr(loc, TextKey::QueueMetaFormat)
        .replacen("{}", &max_concurrent.to_string(), 1)
        .replacen("{}", post_action_label(loc, action), 1)
}

pub fn post_action_label(locale: Locale, act: PostQueueAction) -> &'static str {
    match act {
        PostQueueAction::None => tr(locale, TextKey::PostActionNone),
        PostQueueAction::ExitDaemon => tr(locale, TextKey::PostActionExit),
        PostQueueAction::Sleep => tr(locale, TextKey::PostActionSleep),
        PostQueueAction::Hibernate => tr(locale, TextKey::PostActionHibernate),
        PostQueueAction::Shutdown => tr(locale, TextKey::PostActionShutdown),
    }
}

fn action_chip(
    state: &Entity<AppState>,
    cx: &App,
    palette: AppPalette,
    id: SharedString,
    label: SharedString,
    tab_index: isize,
    danger: bool,
    on_activate: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .px_2()
        .py_0p5()
        .rounded_md()
        .bg(palette.surface_elevated)
        .border_1()
        .border_color(if danger {
            palette.danger
        } else {
            palette.border
        })
        .hover(move |s| s.bg(palette.surface_hover))
        .cursor_pointer()
        .type_caption()
        .text_color(if danger { palette.danger } else { palette.text })
        .a11y_dyn(
            state,
            cx,
            palette,
            id,
            label.clone(),
            tab_index,
            true,
            on_activate,
        )
        .child(label)
}

fn is_valid_hhmm(s: &str) -> bool {
    let Some((h_str, m_str)) = s.trim().split_once(':') else {
        return false;
    };
    if h_str.len() != 2 || m_str.len() != 2 {
        return false;
    }
    matches!((h_str.parse::<u8>(), m_str.parse::<u8>()), (Ok(hh), Ok(mm)) if hh <= 23 && mm <= 59)
}

fn fold_vietnamese_ascii(c: char) -> char {
    match c {
        'à' | 'á' | 'ạ' | 'ả' | 'ã' | 'â' | 'ầ' | 'ấ' | 'ậ' | 'ẩ' | 'ẫ' | 'ă' | 'ằ' | 'ắ' | 'ặ'
        | 'ẳ' | 'ẵ' | 'À' | 'Á' | 'Ạ' | 'Ả' | 'Ã' | 'Â' | 'Ầ' | 'Ấ' | 'Ậ' | 'Ẩ' | 'Ẫ' | 'Ă'
        | 'Ằ' | 'Ắ' | 'Ặ' | 'Ẳ' | 'Ẵ' => 'a',
        'è' | 'é' | 'ẹ' | 'ẻ' | 'ẽ' | 'ê' | 'ề' | 'ế' | 'ệ' | 'ể' | 'ễ' | 'È' | 'É' | 'Ẹ' | 'Ẻ'
        | 'Ẽ' | 'Ê' | 'Ề' | 'Ế' | 'Ệ' | 'Ể' | 'Ễ' => 'e',
        'ì' | 'í' | 'ị' | 'ỉ' | 'ĩ' | 'Ì' | 'Í' | 'Ị' | 'Ỉ' | 'Ĩ' => 'i',
        'ò' | 'ó' | 'ọ' | 'ỏ' | 'õ' | 'ô' | 'ồ' | 'ố' | 'ộ' | 'ổ' | 'ỗ' | 'ơ' | 'ờ' | 'ớ' | 'ợ'
        | 'ở' | 'ỡ' | 'Ò' | 'Ó' | 'Ọ' | 'Ỏ' | 'Õ' | 'Ô' | 'Ồ' | 'Ố' | 'Ộ' | 'Ổ' | 'Ỗ' | 'Ơ'
        | 'Ờ' | 'Ớ' | 'Ợ' | 'Ở' | 'Ỡ' => 'o',
        'ù' | 'ú' | 'ụ' | 'ủ' | 'ũ' | 'ư' | 'ừ' | 'ứ' | 'ự' | 'ử' | 'ữ' | 'Ù' | 'Ú' | 'Ụ' | 'Ủ'
        | 'Ũ' | 'Ư' | 'Ừ' | 'Ứ' | 'Ự' | 'Ử' | 'Ữ' => 'u',
        'ỳ' | 'ý' | 'ỵ' | 'ỷ' | 'ỹ' | 'Ỳ' | 'Ý' | 'Ỵ' | 'Ỷ' | 'Ỹ' => 'y',
        'đ' | 'Đ' => 'd',
        other => other.to_ascii_lowercase(),
    }
}

pub fn slugify_queue_id(name: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in name.chars().map(fold_vietnamese_ascii) {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "custom-queue".to_string()
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::{is_valid_hhmm, queue_delete_warning, slugify_queue_id};
    use crate::i18n::Locale;
    use crate::state::QueueDeleteImpact;

    #[test]
    fn slugify_handles_vietnamese_and_punctuation() {
        assert_eq!(slugify_queue_id("Tải đêm"), "tai-dem");
        assert_eq!(
            slugify_queue_id("  Nightly   Downloads! "),
            "nightly-downloads"
        );
        assert_eq!(slugify_queue_id("!!!"), "custom-queue");
    }

    #[test]
    fn queue_delete_warning_names_counts() {
        let impact = QueueDeleteImpact {
            downloads_to_main: 3,
            schedules_removed: 2,
        };
        let text = queue_delete_warning("Night", impact, Locale::En);
        assert!(text.contains("Night"), "{text}");
        assert!(text.contains("3 downloads move to Main"), "{text}");
        assert!(text.contains("2 schedule rules are removed"), "{text}");
        // Zero counts still read as a sentence, never as a silent delete.
        let empty = queue_delete_warning("Empty", QueueDeleteImpact::default(), Locale::En);
        assert!(empty.contains("0 downloads move to Main"), "{empty}");
    }

    #[test]
    fn hhmm_validation_checks_bounds() {
        assert!(is_valid_hhmm("00:00"));
        assert!(is_valid_hhmm("23:59"));
        assert!(!is_valid_hhmm("24:00"));
        assert!(!is_valid_hhmm("9:00"));
        assert!(!is_valid_hhmm("12:60"));
        assert!(!is_valid_hhmm("abc"));
    }

    #[test]
    fn queue_meta_format_substitutes_both_placeholders_in_order() {
        use super::queue_meta_text;
        use crate::i18n::Locale;
        use magicdown_protocol::PostQueueAction;
        let en = queue_meta_text(Locale::En, 3, PostQueueAction::Sleep);
        assert_eq!(en, "max=3 · post=Sleep");
        let vi = queue_meta_text(Locale::Vi, 7, PostQueueAction::Shutdown);
        assert_eq!(vi, "tối đa=7 · sau đó=Tắt máy");
    }
}
