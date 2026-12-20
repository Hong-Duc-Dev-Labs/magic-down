use crate::single_instance::pipe_name_for_current_user;
use crate::state::{AppState, EventFollowUp, RequestKind, encode_request_id};
use gpui::{App, WeakEntity};
use magicdown_protocol::{ClientKind, DaemonCommand, DaemonMessage, RpcRequest};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::ClientOptions;
use tokio::sync::{mpsc, watch};

const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_PIPE_BUSY: i32 = 231;

static NEXT_REQ_ID: AtomicU64 = AtomicU64::new(1);

enum InboundIpc {
    Disconnected,
    Message(DaemonMessage),
}

/// Handle for sending commands from GPUI views to `magicdown-daemon` and tearing down cleanly.
#[derive(Clone)]
pub struct IpcClient {
    cmd_tx: mpsc::UnboundedSender<RpcRequest>,
    shutdown_tx: watch::Sender<bool>,
}

impl IpcClient {
    /// Defers spawning the background IPC thread and Tokio runtime until after the first frame
    /// so UI cold-start is never blocked by pipe/daemon startup.
    pub fn start_deferred(
        state: WeakEntity<AppState>,
        cx: &mut App,
        initial_pending_add: Option<String>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<RpcRequest>();
        let (inbound_tx, mut inbound_rx) = mpsc::unbounded_channel::<InboundIpc>();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let client = Self {
            cmd_tx: cmd_tx.clone(),
            shutdown_tx,
        };

        let self_tx_fg = cmd_tx.clone();
        cx.spawn(async move |cx| {
            // Yield once so first frame renders before spawning Tokio IPC thread
            cx.background_executor()
                .timer(Duration::from_millis(5))
                .await;

            std::thread::Builder::new()
                .name("magicdown-ui-ipc".into())
                .spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("build ui ipc tokio runtime");
                    rt.block_on(run_ipc_loop(
                        inbound_tx,
                        cmd_rx,
                        shutdown_rx,
                        initial_pending_add,
                    ));
                })
                .expect("spawn ui ipc thread");

            while let Some(ev) = inbound_rx.recv().await {
                let mut follow_up = EventFollowUp::default();
                let updated = state.update(cx, |st, cx| {
                    match ev {
                        InboundIpc::Disconnected => {
                            st.mark_disconnected();
                        }
                        InboundIpc::Message(DaemonMessage::Response(resp)) => {
                            follow_up = st.apply_rpc_result(&resp.id, resp.result);
                        }
                        InboundIpc::Message(DaemonMessage::Event(ev)) => {
                            follow_up = st.apply_event(ev);
                        }
                        InboundIpc::Message(DaemonMessage::Pong) => {}
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
                if let Some(pid) = follow_up.pending_add_id {
                    let id = format!("ui-{}", NEXT_REQ_ID.fetch_add(1, Ordering::Relaxed));
                    let _ = self_tx_fg.send(RpcRequest {
                        id,
                        command: DaemonCommand::GetPendingAdd {
                            pending_add_id: pid,
                        },
                    });
                }
                if let Some(details_id) = follow_up.refresh_details_id {
                    let id = format!("ui-{}", NEXT_REQ_ID.fetch_add(1, Ordering::Relaxed));
                    let _ = self_tx_fg.send(RpcRequest {
                        id,
                        command: DaemonCommand::GetDownloadDetails { id: details_id },
                    });
                }
            }
        })
        .detach();

        client
    }

    /// Spawns a slim 1-worker Tokio runtime on a background thread and bridges inbound messages
    /// to GPUI's foreground executor via `WeakEntity<AppState>`.
    #[allow(dead_code)]
    pub fn start(
        state: WeakEntity<AppState>,
        cx: &mut App,
        initial_pending_add: Option<String>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<RpcRequest>();
        let (inbound_tx, mut inbound_rx) = mpsc::unbounded_channel::<InboundIpc>();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let client = Self {
            cmd_tx: cmd_tx.clone(),
            shutdown_tx,
        };

        // Foreground GPUI task draining inbound daemon frames into `WeakEntity<AppState>`.
        let self_tx_fg = cmd_tx.clone();
        cx.spawn(async move |cx| {
            while let Some(ev) = inbound_rx.recv().await {
                let mut follow_up = EventFollowUp::default();
                let updated = state.update(cx, |st, cx| {
                    match ev {
                        InboundIpc::Disconnected => {
                            st.mark_disconnected();
                        }
                        InboundIpc::Message(DaemonMessage::Response(resp)) => {
                            follow_up = st.apply_rpc_result(&resp.id, resp.result);
                        }
                        InboundIpc::Message(DaemonMessage::Event(ev)) => {
                            follow_up = st.apply_event(ev);
                        }
                        InboundIpc::Message(DaemonMessage::Pong) => {}
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
                if let Some(pid) = follow_up.pending_add_id {
                    let id = format!("ui-{}", NEXT_REQ_ID.fetch_add(1, Ordering::Relaxed));
                    let _ = self_tx_fg.send(RpcRequest {
                        id,
                        command: DaemonCommand::GetPendingAdd {
                            pending_add_id: pid,
                        },
                    });
                }
                if let Some(details_id) = follow_up.refresh_details_id {
                    let id = format!("ui-{}", NEXT_REQ_ID.fetch_add(1, Ordering::Relaxed));
                    let _ = self_tx_fg.send(RpcRequest {
                        id,
                        command: DaemonCommand::GetDownloadDetails { id: details_id },
                    });
                }
            }
        })
        .detach();

        std::thread::Builder::new()
            .name("magicdown-ui-ipc".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("build ui ipc tokio runtime");
                rt.block_on(run_ipc_loop(
                    inbound_tx,
                    cmd_rx,
                    shutdown_rx,
                    initial_pending_add,
                ));
            })
            .expect("spawn ui ipc thread");

        client
    }

    pub fn send(&self, command: DaemonCommand) {
        let kind = request_kind_for_command(&command);
        let _ = self.send_correlated(kind, 0, command);
    }

    /// Sends `command` tagged with the surface that originated it (`kind`, plus the form
    /// generation `seq` for probes). The daemon echoes the id back, so the response is routed
    /// to the originating surface instead of whichever dialog is open on arrival.
    pub fn send_correlated(
        &self,
        kind: RequestKind,
        seq: u64,
        command: DaemonCommand,
    ) -> String {
        let id = encode_request_id(kind, seq, NEXT_REQ_ID.fetch_add(1, Ordering::Relaxed));
        let _ = self.cmd_tx.send(RpcRequest {
            id: id.clone(),
            command,
        });
        id
    }

    /// Cancels the background IPC loop immediately so `magicdown-ui.exe` exits within 100ms.
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Tags commands whose Ack/Error owns an in-flight submit guard, so a response only clears the
/// guard of the command that actually produced it. Unmapped commands stay uncorrelated (`Plain`).
fn request_kind_for_command(command: &DaemonCommand) -> RequestKind {
    match command {
        DaemonCommand::AddBatchDownloads(_) | DaemonCommand::ImportDownloads { .. } => {
            RequestKind::AddBatch
        }
        DaemonCommand::UpsertQueue(_) => RequestKind::QueueSave,
        DaemonCommand::UpsertSchedule(_) => RequestKind::ScheduleSave,
        DaemonCommand::ScanSite(_) => RequestKind::Grabber,
        DaemonCommand::InstallMediaTool { .. } => RequestKind::MediaToolInstall,
        DaemonCommand::CheckForUpdates { .. } => RequestKind::UpdateCheck,
        DaemonCommand::DownloadAndInstallUpdate { .. } => RequestKind::UpdateInstall,
        DaemonCommand::UpdateDownload(_) => RequestKind::EditDownload,
        _ => RequestKind::Plain,
    }
}

#[cfg(test)]
mod tests {
    use super::request_kind_for_command;
    use crate::state::RequestKind;
    use magicdown_protocol::{
        BatchAddRequest, DaemonCommand, DownloadQueue, PostQueueAction, ScheduleRule,
        SiteGrabRequest,
    };

    #[test]
    fn guarded_commands_carry_their_own_request_kind() {
        assert_eq!(
            request_kind_for_command(&DaemonCommand::GetQueues),
            RequestKind::Plain
        );
        assert_eq!(
            request_kind_for_command(&DaemonCommand::AddBatchDownloads(BatchAddRequest {
                urls: vec!["https://example.com/a".into()],
                save_dir: None,
                category: None,
                connections: None,
                start_immediately: true,
                queue_id: None,
            })),
            RequestKind::AddBatch
        );
        assert_eq!(
            request_kind_for_command(&DaemonCommand::UpsertQueue(DownloadQueue {
                id: "q".into(),
                name: "Q".into(),
                max_concurrent: 2,
                post_action: PostQueueAction::None,
            })),
            RequestKind::QueueSave
        );
        assert_eq!(
            request_kind_for_command(&DaemonCommand::UpsertSchedule(ScheduleRule {
                id: "s".into(),
                queue_id: "main".into(),
                start_hhmm: None,
                stop_hhmm: None,
                days_mask: 0b0111_1111,
                enabled: true,
            })),
            RequestKind::ScheduleSave
        );
        assert_eq!(
            request_kind_for_command(&DaemonCommand::ScanSite(SiteGrabRequest {
                url: "https://example.com".into(),
                max_depth: 1,
                max_pages: 10,
                same_domain_only: true,
                extensions: Vec::new(),
            })),
            RequestKind::Grabber
        );
    }
}

async fn run_ipc_loop(
    inbound_tx: mpsc::UnboundedSender<InboundIpc>,
    mut cmd_rx: mpsc::UnboundedReceiver<RpcRequest>,
    mut shutdown_rx: watch::Receiver<bool>,
    mut pending_add_on_connect: Option<String>,
) {
    let pipe_name = pipe_name_for_current_user();
    let mut spawned_daemon = false;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let pipe = match ClientOptions::new().open(&pipe_name) {
            Ok(p) => p,
            Err(e) => {
                let code = e.raw_os_error().unwrap_or(0);
                if code == ERROR_PIPE_BUSY {
                    tokio::select! {
                        biased;
                        _ = shutdown_rx.changed() => break,
                        _ = tokio::time::sleep(Duration::from_millis(60)) => continue,
                    }
                }
                if code == ERROR_FILE_NOT_FOUND && !spawned_daemon {
                    spawned_daemon = true;
                    spawn_daemon_minimized();
                }
                let _ = inbound_tx.send(InboundIpc::Disconnected);
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => break,
                    _ = tokio::time::sleep(Duration::from_millis(250)) => continue,
                }
            }
        };

        let (read_half, mut write_half) = tokio::io::split(pipe);
        let mut reader = BufReader::new(read_half);

        let _ = write_rpc(
            &mut write_half,
            DaemonCommand::ClientHello {
                kind: ClientKind::Ui,
            },
        )
        .await;
        let _ = write_rpc(&mut write_half, DaemonCommand::GetSnapshot).await;
        let _ = write_rpc(&mut write_half, DaemonCommand::GetBridgeInfo).await;
        if let Some(pid) = pending_add_on_connect.take() {
            let _ = write_rpc(
                &mut write_half,
                DaemonCommand::GetPendingAdd {
                    pending_add_id: pid,
                },
            )
            .await;
        }

        let mut line = String::new();
        loop {
            line.clear();
            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        // Flush anything already queued (e.g. the quit-time DiscardPendingAdd)
                        // before the pipe closes.
                        while let Ok(req) = cmd_rx.try_recv() {
                            if write_raw_rpc(&mut write_half, &req).await.is_err() {
                                break;
                            }
                        }
                        return;
                    }
                }
                Some(req) = cmd_rx.recv() => {
                    if write_raw_rpc(&mut write_half, &req).await.is_err() {
                        break;
                    }
                }
                res = reader.read_line(&mut line) => {
                    match res {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let Ok(msg) = serde_json::from_str::<DaemonMessage>(&line) else {
                                continue;
                            };
                            if inbound_tx.send(InboundIpc::Message(msg)).is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn write_rpc<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    command: DaemonCommand,
) -> std::io::Result<()> {
    let req = RpcRequest {
        id: format!("ui-{}", NEXT_REQ_ID.fetch_add(1, Ordering::Relaxed)),
        command,
    };
    write_raw_rpc(writer, &req).await
}

async fn write_raw_rpc<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    req: &RpcRequest,
) -> std::io::Result<()> {
    let mut data = serde_json::to_vec(req).map_err(std::io::Error::other)?;
    data.push(b'\n');
    writer.write_all(&data).await?;
    writer.flush().await
}

fn spawn_daemon_minimized() {
    let daemon_exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("magicdown-daemon.exe")))
        .unwrap_or_else(|| std::path::PathBuf::from("magicdown-daemon.exe"));
    let _ = Command::new(daemon_exe).arg("--minimized").spawn();
}
