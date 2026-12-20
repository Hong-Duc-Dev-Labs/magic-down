mod mcp;
mod pipe;

use clap::{Parser, Subcommand, ValueEnum};
use magicdown_protocol::{
    AddDownloadRequest, BatchAddRequest, ClientKind, DaemonCommand, DownloadQueue,
    DownloadStatus, DownloadTaskKind, PostQueueAction, RpcResult, SiteGrabRequest,
    UpdateDownloadRequest, redact_headers,
};
use pipe::{DaemonTransport, ReconnectingPipeTransport};
use serde_json::json;
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Magic Down CLI & opt-in MCP server for AI agents.
#[derive(Debug, Parser)]
#[command(name = "magicdown-cli", version, about = "Magic Down CLI and MCP server")]
pub struct Cli {
    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Queue a new HTTP(S) or FTP(S) download.
    Add {
        /// Target URL to download.
        url: String,
        /// Destination directory.
        #[arg(short = 'd', long = "dir")]
        save_dir: Option<PathBuf>,
        /// Preferred output filename.
        #[arg(short = 'o', long = "filename")]
        filename: Option<String>,
        /// Number of parallel connections (1-32).
        #[arg(short = 'n', long)]
        connections: Option<u8>,
        /// Queue ID (default: 'main').
        #[arg(short = 'q', long)]
        queue: Option<String>,
        /// Expected SHA-256 hex digest.
        #[arg(long)]
        sha256: Option<String>,
        /// Add in paused/queued state without starting immediately.
        #[arg(long)]
        paused: bool,
        /// Browser fingerprint profile (chrome-131-windows, firefox-133-windows, ...).
        #[arg(long)]
        profile: Option<String>,
        /// Wait until the download finishes before exiting.
        #[arg(long)]
        wait: bool,
        /// Wait timeout in seconds (used with --wait).
        #[arg(long, default_value_t = 3600)]
        timeout: u64,
    },
    /// Queue a media download via yt-dlp/ffmpeg.
    Media {
        /// Media page or stream URL.
        url: String,
        /// Specific yt-dlp format ID.
        #[arg(short = 'f', long)]
        format: Option<String>,
        /// Extract audio in the specified format (e.g. mp3, m4a).
        #[arg(long)]
        audio_format: Option<String>,
        /// Audio bitrate (e.g. 192K).
        #[arg(long)]
        audio_bitrate: Option<String>,
        /// Destination directory.
        #[arg(short = 'd', long = "dir")]
        save_dir: Option<PathBuf>,
        /// Preferred output filename.
        #[arg(short = 'o', long = "filename")]
        filename: Option<String>,
        /// Queue ID (default: 'media').
        #[arg(short = 'q', long)]
        queue: Option<String>,
        /// Embed/download subtitles.
        #[arg(long)]
        subtitles: bool,
        /// Embed chapter metadata.
        #[arg(long)]
        chapters: bool,
        /// Enable SponsorBlock removal.
        #[arg(long)]
        sponsorblock: bool,
        /// Accelerate direct HTTP media streams using multi-connection engine.
        #[arg(long)]
        accelerate: bool,
        /// Browser fingerprint profile (chrome-131-windows, firefox-133-windows, ...).
        #[arg(long)]
        profile: Option<String>,
        /// Wait until the download finishes before exiting.
        #[arg(long)]
        wait: bool,
        /// Wait timeout in seconds (used with --wait).
        #[arg(long, default_value_t = 3600)]
        timeout: u64,
    },
    /// List downloads from the daemon.
    List {
        /// Filter by status (queued, downloading, paused, completed, failed, cancelled).
        #[arg(long)]
        status: Option<String>,
        /// Filter by queue ID.
        #[arg(short = 'q', long)]
        queue: Option<String>,
    },
    /// Show detailed status for a download ID.
    Status {
        /// Download ID.
        id: String,
    },
    /// Pause an active download.
    Pause {
        /// Download ID.
        id: String,
    },
    /// Resume a paused or failed download.
    Resume {
        /// Download ID.
        id: String,
    },
    /// Cancel an active or queued download.
    Cancel {
        /// Download ID.
        id: String,
    },
    /// Remove a download entry (optionally deleting the downloaded file).
    Remove {
        /// Download ID.
        id: String,
        /// Also delete the file on disk.
        #[arg(long)]
        delete_file: bool,
    },
    /// Wait until a download reaches a terminal state (completed/failed/cancelled).
    Wait {
        /// Download ID.
        id: String,
        /// Maximum seconds to wait.
        #[arg(long, default_value_t = 3600)]
        timeout: u64,
    },
    /// Edit a queued/downloading/paused/failed download in place.
    Edit {
        /// Download ID.
        id: String,
        /// Replacement URL (must resolve to the same size unless --reset-progress).
        #[arg(long)]
        url: Option<String>,
        /// Replacement header, repeatable (`--header 'K: V'`). Replaces the stored header set.
        #[arg(long = "header")]
        header: Vec<String>,
        /// Explicitly restart from byte 0 when the resource size differs.
        #[arg(long)]
        reset_progress: bool,
        /// Remove every stored extra header (an empty --header set means keep).
        #[arg(long)]
        clear_headers: bool,
        /// Replace the request User-Agent; pass an empty string to clear it.
        #[arg(long = "user-agent")]
        user_agent: Option<String>,
        /// Replace the Referer; pass an empty string to clear it.
        #[arg(long = "referer")]
        referrer: Option<String>,
        /// Replace the Cookie header; pass an empty string to clear it.
        #[arg(long)]
        cookies: Option<String>,
        /// Replace the browser fingerprint profile for this download.
        #[arg(long)]
        profile: Option<String>,
    },
    /// Probe a URL for filename, size, and range support (or media formats with --media).
    Probe {
        /// Target URL to probe.
        url: String,
        /// Probe media formats via yt-dlp instead of HTTP HEAD/Range.
        #[arg(long)]
        media: bool,
    },
    /// Manage download queues.
    #[command(alias = "queues")]
    Queue {
        #[command(subcommand)]
        action: QueueCommands,
    },
    /// Batch URL expansion and multi-URL enqueueing.
    Batch {
        #[command(subcommand)]
        action: BatchCommands,
    },
    /// Scan a web page for downloadable links (SSRF-safe Site Grabber).
    Grab {
        /// Root URL to scan.
        url: String,
        /// Maximum link crawl depth (default: 1).
        #[arg(long, default_value_t = 1)]
        depth: u8,
        /// Maximum pages to fetch (default: 20).
        #[arg(long, default_value_t = 20)]
        max_pages: u16,
        /// Comma-separated file extensions filter (e.g. pdf,zip,mp4).
        #[arg(long)]
        extensions: Option<String>,
        /// Allow following links outside the root domain.
        #[arg(long)]
        all_domains: bool,
    },
    /// Inspect the aria2-compatible JSON-RPC endpoint.
    #[command(name = "aria2")]
    Aria2 {
        #[command(subcommand)]
        action: Aria2Commands,
    },
    /// Run opt-in stdio JSON-RPC 2.0 MCP server for AI agents.
    Mcp,
}

#[derive(Debug, Subcommand)]
pub enum Aria2Commands {
    /// Print aria2 RPC endpoint, enabled state, and token presence.
    Status {
        /// Print the stored RPC token (hidden by default to keep CI logs clean).
        #[arg(long)]
        show_token: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliPostAction {
    None,
    Exit,
    Sleep,
    Hibernate,
    Shutdown,
}

impl From<CliPostAction> for PostQueueAction {
    fn from(value: CliPostAction) -> Self {
        match value {
            CliPostAction::None => PostQueueAction::None,
            CliPostAction::Exit => PostQueueAction::ExitDaemon,
            CliPostAction::Sleep => PostQueueAction::Sleep,
            CliPostAction::Hibernate => PostQueueAction::Hibernate,
            CliPostAction::Shutdown => PostQueueAction::Shutdown,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum QueueCommands {
    /// List all configured download queues.
    List,
    /// Create or update a download queue.
    Create {
        /// Queue display name.
        name: String,
        /// Explicit queue ID (defaults to slugified name).
        #[arg(long)]
        id: Option<String>,
        /// Max concurrent downloads in this queue (1-16).
        #[arg(long, default_value_t = 3)]
        max_concurrent: u8,
        /// Post-queue completion action.
        #[arg(long, value_enum, default_value_t = CliPostAction::None)]
        post_action: CliPostAction,
    },
    /// Delete a custom queue.
    Delete {
        /// Queue ID.
        id: String,
    },
    /// Start/resume queued downloads in a queue.
    Start {
        /// Queue ID.
        id: String,
    },
    /// Pause active downloads in a queue.
    Stop {
        /// Queue ID.
        id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum BatchCommands {
    /// Expand a URL pattern such as `https://example.com/file_[01..05].zip`.
    Expand {
        /// URL pattern containing `[start..end]` or `[a..z]`.
        pattern: String,
    },
    /// Add multiple URLs (or a `--pattern`) in a single batch.
    Add {
        /// Explicit URLs to enqueue.
        urls: Vec<String>,
        /// Optional wildcard pattern to expand on the daemon.
        #[arg(long)]
        pattern: Option<String>,
        /// Destination directory.
        #[arg(short = 'd', long = "dir")]
        save_dir: Option<PathBuf>,
        /// Target queue ID.
        #[arg(short = 'q', long)]
        queue: Option<String>,
        /// Enqueue paused instead of starting immediately.
        #[arg(long)]
        paused: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    if matches!(cli.command, Commands::Mcp) {
        let stdin = io::stdin();
        let stdout = io::stdout();
        let mut reader = stdin.lock();
        let mut writer = stdout.lock();
        let mut transport = ReconnectingPipeTransport::new(ClientKind::Mcp);
        return match mcp::run_mcp_stdio(&mut reader, &mut writer, &mut transport) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("magicdown-cli mcp error: {e}");
                ExitCode::FAILURE
            }
        };
    }

    let mut transport = ReconnectingPipeTransport::new(ClientKind::Cli);
    match execute_cli(cli.command, cli.json, &mut transport) {
        Ok(output) => {
            if !output.is_empty() {
                println!("{output}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            if cli.json {
                let payload = json!({
                    "ok": false,
                    "error": err,
                });
                println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
            } else {
                eprintln!("Error: {err}");
            }
            ExitCode::FAILURE
        }
    }
}

fn execute_cli<T: DaemonTransport>(
    cmd: Commands,
    json_mode: bool,
    transport: &mut T,
) -> Result<String, String> {
    match cmd {
        Commands::Add {
            url,
            save_dir,
            filename,
            connections,
            queue,
            sha256,
            paused,
            profile,
            wait,
            timeout,
        } => {
            let req = AddDownloadRequest {
                url,
                filename_hint: filename,
                save_dir,
                capture: None,
                note: None,
                headers: BTreeMap::new(),
                cookies: None,
                referrer: None,
                user_agent: None,
                connections,
                category: None,
                start_immediately: !paused,
                confirm_in_ui: false,
                bulk_confirmed: false,
                task_kind: DownloadTaskKind::Http,
                expected_sha256: sha256,
                queue_id: queue,
                client_profile: profile,
            };
            let ack = call_rpc(transport, DaemonCommand::AddDownload(req))?;
            match ack {
                RpcResult::AddDownloadAck {
                    download_id,
                    queued,
                    pending_add_id,
                } => {
                    if wait {
                        let dl_id = download_id
                            .clone()
                            .ok_or_else(|| "daemon did not return a download_id to wait on".to_string())?;
                        let details = wait_for_download(&dl_id, timeout, transport)?;
                        let failed = details.snapshot.status != DownloadStatus::Completed;
                        let rendered = format_details(&details, json_mode);
                        if failed {
                            if json_mode {
                                println!("{rendered}");
                            }
                            return Err(format!(
                                "download '{dl_id}' ended with status {:?}{}",
                                details.snapshot.status,
                                details
                                    .snapshot
                                    .error
                                    .as_deref()
                                    .map(|e| format!(": {e}"))
                                    .unwrap_or_default()
                            ));
                        }
                        Ok(rendered)
                    } else if json_mode {
                        pretty_json(&json!({
                            "download_id": download_id,
                            "queued": queued,
                            "pending_add_id": pending_add_id,
                        }))
                    } else {
                        Ok(format!(
                            "Added download: {} (queued: {})",
                            download_id.as_deref().unwrap_or("<pending>"),
                            queued
                        ))
                    }
                }
                other => Err(unexpected_result(other)),
            }
        }
        Commands::Media {
            url,
            format,
            audio_format,
            audio_bitrate,
            save_dir,
            filename,
            queue,
            subtitles,
            chapters,
            sponsorblock,
            accelerate,
            profile,
            wait,
            timeout,
        } => {
            let req = AddDownloadRequest {
                url,
                filename_hint: filename,
                save_dir,
                capture: None,
                note: None,
                headers: BTreeMap::new(),
                cookies: None,
                referrer: None,
                user_agent: None,
                connections: None,
                category: None,
                start_immediately: true,
                confirm_in_ui: false,
                bulk_confirmed: false,
                task_kind: DownloadTaskKind::Media {
                    format_id: format,
                    audio_format,
                    audio_bitrate,
                    subtitles,
                    chapters,
                    sponsorblock,
                    accelerate_http: accelerate,
                },
                expected_sha256: None,
                queue_id: Some(queue.unwrap_or_else(|| "media".to_string())),
                client_profile: profile,
            };
            let ack = call_rpc(transport, DaemonCommand::AddDownload(req))?;
            match ack {
                RpcResult::AddDownloadAck {
                    download_id,
                    queued,
                    pending_add_id,
                } => {
                    if wait {
                        let dl_id = download_id
                            .clone()
                            .ok_or_else(|| "daemon did not return a download_id to wait on".to_string())?;
                        let details = wait_for_download(&dl_id, timeout, transport)?;
                        let failed = details.snapshot.status != DownloadStatus::Completed;
                        let rendered = format_details(&details, json_mode);
                        if failed {
                            if json_mode {
                                println!("{rendered}");
                            }
                            return Err(format!(
                                "media download '{dl_id}' ended with status {:?}",
                                details.snapshot.status
                            ));
                        }
                        Ok(rendered)
                    } else if json_mode {
                        pretty_json(&json!({
                            "download_id": download_id,
                            "queued": queued,
                            "pending_add_id": pending_add_id,
                        }))
                    } else {
                        Ok(format!(
                            "Added media download: {} (queued: {})",
                            download_id.as_deref().unwrap_or("<pending>"),
                            queued
                        ))
                    }
                }
                other => Err(unexpected_result(other)),
            }
        }
        Commands::List { status, queue } => {
            let status_lc = status.map(|s| s.to_ascii_lowercase());
            match call_rpc(transport, DaemonCommand::GetSnapshot)? {
                RpcResult::Snapshot(snap) => {
                    let items: Vec<_> = snap
                        .downloads
                        .into_iter()
                        .filter(|d| {
                            if let Some(ref st) = status_lc
                                && format!("{:?}", d.status).to_ascii_lowercase() != *st
                            {
                                return false;
                            }
                            if let Some(ref q) = queue
                                && d.queue_id != *q
                            {
                                return false;
                            }
                            true
                        })
                        .collect();

                    if json_mode {
                        pretty_json(&json!({
                            "downloads": items,
                            "active_count": snap.active_count,
                            "global_speed_bps": snap.global_speed_bps,
                        }))
                    } else if items.is_empty() {
                        Ok("No downloads found.".to_string())
                    } else {
                        let mut lines = Vec::with_capacity(items.len());
                        for d in items {
                            let pct = match d.total_bytes {
                                Some(t) if t > 0 => format!(
                                    "{:.1}%",
                                    (d.downloaded_bytes as f64 / t as f64) * 100.0
                                ),
                                _ => format!("{} B", d.downloaded_bytes),
                            };
                            lines.push(format!(
                                "{}  {:<12} {:>7}  [{}]  {}",
                                d.id,
                                format!("{:?}", d.status),
                                pct,
                                d.queue_id,
                                d.filename
                            ));
                        }
                        Ok(lines.join("\n"))
                    }
                }
                other => Err(unexpected_result(other)),
            }
        }
        Commands::Status { id } => {
            let details = get_details(&id, transport)?;
            Ok(format_details(&details, json_mode))
        }
        Commands::Pause { id } => {
            expect_ok(call_rpc(transport, DaemonCommand::Pause { id: id.clone() })?)?;
            format_action_ok("paused", &id, json_mode)
        }
        Commands::Resume { id } => {
            expect_ok(call_rpc(transport, DaemonCommand::Resume { id: id.clone() })?)?;
            format_action_ok("resumed", &id, json_mode)
        }
        Commands::Cancel { id } => {
            expect_ok(call_rpc(transport, DaemonCommand::Cancel { id: id.clone() })?)?;
            format_action_ok("cancelled", &id, json_mode)
        }
        Commands::Remove { id, delete_file } => {
            expect_ok(call_rpc(
                transport,
                DaemonCommand::Remove {
                    id: id.clone(),
                    delete_file,
                },
            )?)?;
            format_action_ok("removed", &id, json_mode)
        }
        Commands::Edit {
            id,
            url,
            header,
            reset_progress,
            clear_headers,
            user_agent,
            referrer,
            cookies,
            profile,
        } => {
            let mut headers = BTreeMap::new();
            for line in header {
                let Some((k, v)) = line.split_once(':') else {
                    return Err(format!("invalid header '{line}', expected 'Name: value'"));
                };
                let (k, v) = (k.trim(), v.trim());
                if k.is_empty() || v.is_empty() {
                    return Err(format!("invalid header '{line}', expected 'Name: value'"));
                }
                headers.insert(k.to_string(), v.to_string());
            }
            expect_ok(call_rpc(
                transport,
                DaemonCommand::UpdateDownload(UpdateDownloadRequest {
                    id: id.clone(),
                    url,
                    headers: (!headers.is_empty()).then_some(headers),
                    clear_headers,
                    user_agent,
                    referrer,
                    cookies,
                    proxy: None,
                    reset_progress,
                    client_profile: profile,
                }),
            )?)?;
            format_action_ok("updated", &id, json_mode)
        }
        Commands::Wait { id, timeout } => {
            let details = wait_for_download(&id, timeout, transport)?;
            let rendered = format_details(&details, json_mode);
            if details.snapshot.status != DownloadStatus::Completed {
                if json_mode {
                    println!("{rendered}");
                }
                return Err(format!(
                    "download '{id}' ended with status {:?}",
                    details.snapshot.status
                ));
            }
            Ok(rendered)
        }
        Commands::Probe { url, media } => {
            if media {
                match call_rpc(
                    transport,
                    DaemonCommand::ProbeMedia {
                        url,
                        headers: BTreeMap::new(),
                        cookies: None,
                        referrer: None,
                        user_agent: None,
                    },
                )? {
                    RpcResult::ProbeMediaResult(res) => {
                        if json_mode {
                            pretty_json(&res)
                        } else {
                            Ok(format!(
                                "Title: {}\nUploader: {}\nFormats: {}",
                                res.title,
                                res.uploader.as_deref().unwrap_or("-"),
                                res.formats.len()
                            ))
                        }
                    }
                    other => Err(unexpected_result(other)),
                }
            } else {
                match call_rpc(
                    transport,
                    DaemonCommand::ProbeUrl {
                        url,
                        headers: BTreeMap::new(),
                        cookies: None,
                        referrer: None,
                        user_agent: None,
                    },
                )? {
                    RpcResult::ProbeUrlResult(res) => {
                        if json_mode {
                            pretty_json(&res)
                        } else {
                            Ok(format!(
                                "Filename: {}\nSize: {}\nRange: {}\nFinal URL: {}",
                                res.filename,
                                res.total_bytes
                                    .map(|b| format!("{b} bytes"))
                                    .unwrap_or_else(|| "unknown".into()),
                                res.supports_range,
                                res.final_url
                            ))
                        }
                    }
                    other => Err(unexpected_result(other)),
                }
            }
        }
        Commands::Queue { action } => execute_queue(action, json_mode, transport),
        Commands::Aria2 { action } => execute_aria2(action, json_mode, transport),
        Commands::Batch { action } => execute_batch(action, json_mode, transport),
        Commands::Grab {
            url,
            depth,
            max_pages,
            extensions,
            all_domains,
        } => {
            let ext_list = extensions
                .map(|s| {
                    s.split(',')
                        .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
                        .filter(|e| !e.is_empty())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let req = SiteGrabRequest {
                url,
                max_depth: depth,
                max_pages,
                extensions: ext_list,
                same_domain_only: !all_domains,
            };
            match call_rpc(transport, DaemonCommand::ScanSite(req))? {
                RpcResult::SiteGrabResult(res) => {
                    if json_mode {
                        pretty_json(&res)
                    } else {
                        let mut lines = vec![format!(
                            "Scanned {} page(s), found {} link(s):",
                            res.pages_scanned,
                            res.items.len()
                        )];
                        for item in res.items {
                            lines.push(format!("  - {} ({})", item.url, item.filename));
                        }
                        Ok(lines.join("\n"))
                    }
                }
                other => Err(unexpected_result(other)),
            }
        }
        Commands::Mcp => unreachable!("handled before execute_cli"),
    }
}

fn execute_aria2<T: DaemonTransport>(
    action: Aria2Commands,
    json_mode: bool,
    transport: &mut T,
) -> Result<String, String> {
    match action {
        Aria2Commands::Status { show_token } => match call_rpc(transport, DaemonCommand::GetAria2Status)? {
            RpcResult::Aria2Status {
                enabled,
                port,
                endpoint,
                token_configured,
                listening,
                error,
                token,
            } => {
                if json_mode {
                    pretty_json(&json!({
                        "enabled": enabled,
                        "listening": listening,
                        "port": port,
                        "endpoint": endpoint,
                        "token_configured": token_configured,
                        "error": error,
                        "token": if show_token { token } else { None },
                    }))
                } else {
                    Ok(format!(
                        "aria2 RPC: {}{}\nEndpoint: {}\nToken: {}",
                        if enabled { "enabled" } else { "disabled" },
                        if listening {
                            " (listening)"
                        } else {
                            " (not listening)"
                        },
                        endpoint,
                        if token_configured {
                            match (&token, show_token) {
                                (Some(t), true) => format!(
                                    "{t} (pass token:<secret> as first RPC param)"
                                ),
                                _ => "configured (hidden; use --show-token to print)".to_string(),
                            }
                        } else {
                            "not configured (listener stays closed)".to_string()
                        }
                    ))
                }
            }
            other => Err(unexpected_result(other)),
        },
    }
}

fn execute_queue<T: DaemonTransport>(
    action: QueueCommands,
    json_mode: bool,
    transport: &mut T,
) -> Result<String, String> {
    match action {
        QueueCommands::List => match call_rpc(transport, DaemonCommand::GetQueues)? {
            RpcResult::Queues { queues } => {
                if json_mode {
                    pretty_json(&json!({ "queues": queues }))
                } else {
                    let lines: Vec<String> = queues
                        .into_iter()
                        .map(|q| {
                            format!(
                                "{:<16} {:<20} max_concurrent={} post_action={:?}",
                                q.id, q.name, q.max_concurrent, q.post_action
                            )
                        })
                        .collect();
                    Ok(lines.join("\n"))
                }
            }
            other => Err(unexpected_result(other)),
        },
        QueueCommands::Create {
            name,
            id,
            max_concurrent,
            post_action,
        } => {
            let queue_id = id.unwrap_or_else(|| slugify_queue_id(&name));
            let queue = DownloadQueue {
                id: queue_id.clone(),
                name,
                max_concurrent: max_concurrent.clamp(1, 16),
                post_action: post_action.into(),
            };
            match call_rpc(transport, DaemonCommand::UpsertQueue(queue))? {
                RpcResult::Queues { queues } => {
                    if json_mode {
                        pretty_json(&json!({ "queue_id": queue_id, "queues": queues }))
                    } else {
                        Ok(format!("Saved queue '{queue_id}' ({} total queues).", queues.len()))
                    }
                }
                other => Err(unexpected_result(other)),
            }
        }
        QueueCommands::Delete { id } => {
            match call_rpc(transport, DaemonCommand::DeleteQueue { id: id.clone() })? {
                RpcResult::Queues { queues } => {
                    if json_mode {
                        pretty_json(&json!({ "deleted": id, "queues": queues }))
                    } else {
                        Ok(format!("Deleted queue '{id}'."))
                    }
                }
                other => Err(unexpected_result(other)),
            }
        }
        QueueCommands::Start { id } => {
            expect_ok(call_rpc(transport, DaemonCommand::StartQueue { id: id.clone() })?)?;
            format_action_ok("started_queue", &id, json_mode)
        }
        QueueCommands::Stop { id } => {
            expect_ok(call_rpc(transport, DaemonCommand::StopQueue { id: id.clone() })?)?;
            format_action_ok("stopped_queue", &id, json_mode)
        }
    }
}

fn execute_batch<T: DaemonTransport>(
    action: BatchCommands,
    json_mode: bool,
    transport: &mut T,
) -> Result<String, String> {
    match action {
        BatchCommands::Expand { pattern } => {
            match call_rpc(transport, DaemonCommand::ExpandBatchUrls { pattern })? {
                RpcResult::BatchExpanded { urls } => {
                    if json_mode {
                        pretty_json(&json!({ "urls": urls }))
                    } else {
                        Ok(urls.join("\n"))
                    }
                }
                other => Err(unexpected_result(other)),
            }
        }
        BatchCommands::Add {
            mut urls,
            pattern,
            save_dir,
            queue,
            paused,
        } => {
            if let Some(pat) = pattern {
                match call_rpc(transport, DaemonCommand::ExpandBatchUrls { pattern: pat })? {
                    RpcResult::BatchExpanded { urls: expanded } => urls.extend(expanded),
                    other => return Err(unexpected_result(other)),
                }
            }
            if urls.is_empty() {
                return Err("provide at least one URL or --pattern".to_string());
            }
            let req = BatchAddRequest {
                urls,
                save_dir,
                queue_id: queue,
                connections: None,
                category: None,
                start_immediately: !paused,
            };
            match call_rpc(transport, DaemonCommand::AddBatchDownloads(req))? {
                RpcResult::BatchAdded {
                    download_ids,
                    failed,
                } => {
                    if json_mode {
                        pretty_json(&json!({
                            "download_ids": download_ids,
                            "failed": failed,
                        }))
                    } else {
                        Ok(format!(
                            "Queued {} download(s), {} failed.",
                            download_ids.len(),
                            failed.len()
                        ))
                    }
                }
                other => Err(unexpected_result(other)),
            }
        }
    }
}

fn call_rpc<T: DaemonTransport>(
    transport: &mut T,
    cmd: DaemonCommand,
) -> Result<RpcResult, String> {
    let resp = transport.call(cmd).map_err(|e| format!("daemon IPC failed: {e}"))?;
    match resp.result {
        RpcResult::Error { code, message } => Err(format!("{code}: {message}")),
        other => Ok(other),
    }
}

fn expect_ok(res: RpcResult) -> Result<(), String> {
    match res {
        RpcResult::Ok => Ok(()),
        other => Err(unexpected_result(other)),
    }
}

fn get_details<T: DaemonTransport>(
    id: &str,
    transport: &mut T,
) -> Result<magicdown_protocol::DownloadDetails, String> {
    match call_rpc(
        transport,
        DaemonCommand::GetDownloadDetails { id: id.to_string() },
    )? {
        RpcResult::DownloadDetails(mut details) => {
            details.redacted_headers = redact_headers(&details.redacted_headers);
            Ok(details)
        }
        other => Err(unexpected_result(other)),
    }
}

fn wait_for_download<T: DaemonTransport>(
    id: &str,
    timeout_secs: u64,
    transport: &mut T,
) -> Result<magicdown_protocol::DownloadDetails, String> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    loop {
        let details = get_details(id, transport)?;
        if mcp::is_terminal_status(details.snapshot.status) {
            return Ok(details);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out after {timeout_secs}s waiting for download '{id}' (status: {:?})",
                details.snapshot.status
            ));
        }
        std::thread::sleep(WAIT_POLL_INTERVAL);
    }
}

fn format_details(details: &magicdown_protocol::DownloadDetails, json_mode: bool) -> String {
    if json_mode {
        serde_json::to_string_pretty(details).unwrap_or_default()
    } else {
        let s = &details.snapshot;
        let total = s
            .total_bytes
            .map(|b| b.to_string())
            .unwrap_or_else(|| "unknown".into());
        format!(
            "ID: {}\nFilename: {}\nStatus: {:?}\nProgress: {} / {} bytes\nQueue: {}\nSave Dir: {}",
            s.id,
            s.filename,
            s.status,
            s.downloaded_bytes,
            total,
            s.queue_id,
            s.save_dir.display()
        )
    }
}

fn format_action_ok(action: &str, id: &str, json_mode: bool) -> Result<String, String> {
    if json_mode {
        pretty_json(&json!({ "ok": true, "action": action, "id": id }))
    } else {
        Ok(format!("{action}: {id}"))
    }
}

fn pretty_json<T: serde::Serialize>(val: &T) -> Result<String, String> {
    serde_json::to_string_pretty(val).map_err(|e| e.to_string())
}

fn unexpected_result(res: RpcResult) -> String {
    format!("unexpected daemon response: {res:?}")
}

fn fold_vietnamese_ascii(c: char) -> char {
    match c {
        'à' | 'á' | 'ạ' | 'ả' | 'ã' | 'â' | 'ầ' | 'ấ' | 'ậ' | 'ẩ' | 'ẫ' | 'ă' | 'ằ' | 'ắ'
        | 'ặ' | 'ẳ' | 'ẵ' | 'À' | 'Á' | 'Ạ' | 'Ả' | 'Ã' | 'Â' | 'Ầ' | 'Ấ' | 'Ậ' | 'Ẩ' | 'Ẫ'
        | 'Ă' | 'Ằ' | 'Ắ' | 'Ặ' | 'Ẳ' | 'Ẵ' => 'a',
        'è' | 'é' | 'ẹ' | 'ẻ' | 'ẽ' | 'ê' | 'ề' | 'ế' | 'ệ' | 'ể' | 'ễ' | 'È' | 'É' | 'Ẹ'
        | 'Ẻ' | 'Ẽ' | 'Ê' | 'Ề' | 'Ế' | 'Ệ' | 'Ể' | 'Ễ' => 'e',
        'ì' | 'í' | 'ị' | 'ỉ' | 'ĩ' | 'Ì' | 'Í' | 'Ị' | 'Ỉ' | 'Ĩ' => 'i',
        'ò' | 'ó' | 'ọ' | 'ỏ' | 'õ' | 'ô' | 'ồ' | 'ố' | 'ộ' | 'ổ' | 'ỗ' | 'ơ' | 'ờ' | 'ớ'
        | 'ợ' | 'ở' | 'ỡ' | 'Ò' | 'Ó' | 'Ọ' | 'Ỏ' | 'Õ' | 'Ô' | 'Ồ' | 'Ố' | 'Ộ' | 'Ổ' | 'Ỗ'
        | 'Ơ' | 'Ờ' | 'Ớ' | 'Ợ' | 'Ở' | 'Ỡ' => 'o',
        'ù' | 'ú' | 'ụ' | 'ủ' | 'ũ' | 'ư' | 'ừ' | 'ứ' | 'ự' | 'ử' | 'ữ' | 'Ù' | 'Ú' | 'Ụ'
        | 'Ủ' | 'Ũ' | 'Ư' | 'Ừ' | 'Ứ' | 'Ự' | 'Ử' | 'Ữ' => 'u',
        'ỳ' | 'ý' | 'ỵ' | 'ỷ' | 'ỹ' | 'Ỳ' | 'Ý' | 'Ỵ' | 'Ỷ' | 'Ỹ' => 'y',
        'đ' | 'Đ' => 'd',
        other => other.to_ascii_lowercase(),
    }
}

fn slugify_queue_id(name: &str) -> String {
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
    use super::*;
    use magicdown_protocol::{
        DownloadCategory, DownloadDetails, DownloadSnapshot, RpcResponse,
    };

    struct CliMockTransport {
        commands: Vec<DaemonCommand>,
    }

    impl CliMockTransport {
        fn new() -> Self {
            Self {
                commands: Vec::new(),
            }
        }
    }

    impl DaemonTransport for CliMockTransport {
        fn call(&mut self, command: DaemonCommand) -> io::Result<RpcResponse> {
            self.commands.push(command.clone());
            let result = match command {
                DaemonCommand::AddDownload(_) => RpcResult::AddDownloadAck {
                    download_id: Some("dl-42".into()),
                    queued: true,
                    pending_add_id: None,
                },
                DaemonCommand::GetDownloadDetails { id } => {
                    RpcResult::DownloadDetails(DownloadDetails {
                        snapshot: DownloadSnapshot {
                            id,
                            url: "https://example.com/app.zip".into(),
                            filename: "app.zip".into(),
                            save_dir: PathBuf::from(r"C:\Downloads"),
                            category: DownloadCategory::Archives,
                            task_kind: DownloadTaskKind::Http,
                            status: DownloadStatus::Completed,
                            total_bytes: Some(2048),
                            downloaded_bytes: 2048,
                            allocating_bytes: None,
                            speed_bps: 0,
                            eta_secs: None,
                            supports_range: true,
                            connections: 8,
                            connections_effective: 8,
                            connections_clamped_by_host_cap: false,
                            segments: vec![],
                            error: None,
                            expected_sha256: None,
                            actual_sha256: None,
                            queue_id: "main".into(),
                            client_profile: None,
                            note: None,
                            created_at_ms: 1,
                            updated_at_ms: 2,
                        },
                        redacted_headers: BTreeMap::new(),
                        user_agent: None,
                        referrer: None,
                        has_cookies: false,
                        retry_log: vec![],
                        etag: None,
                        last_modified: None,
                        content_type: None,
                        metadata_json: None,
                    })
                }
                DaemonCommand::GetQueues | DaemonCommand::UpsertQueue(_) => RpcResult::Queues {
                    queues: vec![DownloadQueue {
                        id: "nightly".into(),
                        name: "Nightly".into(),
                        max_concurrent: 2,
                        post_action: PostQueueAction::Sleep,
                    }],
                },
                _ => RpcResult::Ok,
            };
            Ok(RpcResponse {
                id: "cli-test".into(),
                result,
            })
        }
    }

    #[test]
    fn cli_parses_all_phase5_subcommands() {
        let add = Cli::try_parse_from([
            "magicdown-cli",
            "add",
            "https://example.com/a.zip",
            "--wait",
            "--json",
            "--connections",
            "8",
            "--queue",
            "main",
        ])
        .unwrap();
        assert!(add.json);
        assert!(matches!(add.command, Commands::Add { wait: true, .. }));

        let media = Cli::try_parse_from([
            "magicdown-cli",
            "media",
            "https://example.com/watch?v=1",
            "--subtitles",
            "--chapters",
            "--sponsorblock",
            "--accelerate",
        ])
        .unwrap();
        assert!(matches!(
            media.command,
            Commands::Media {
                subtitles: true,
                chapters: true,
                sponsorblock: true,
                accelerate: true,
                ..
            }
        ));

        let queue_create = Cli::try_parse_from([
            "magicdown-cli",
            "queue",
            "create",
            "Nightly",
            "--max-concurrent",
            "2",
            "--post-action",
            "sleep",
        ])
        .unwrap();
        assert!(matches!(
            queue_create.command,
            Commands::Queue {
                action: QueueCommands::Create { .. }
            }
        ));

        let queues_alias = Cli::try_parse_from(["magicdown-cli", "queues", "list"]).unwrap();
        assert!(matches!(
            queues_alias.command,
            Commands::Queue {
                action: QueueCommands::List
            }
        ));

        let mcp_cmd = Cli::try_parse_from(["magicdown-cli", "mcp"]).unwrap();
        assert!(matches!(mcp_cmd.command, Commands::Mcp));
    }

    #[test]
    fn cli_add_wait_json_returns_completed_summary() {
        let cli = Cli::try_parse_from([
            "magicdown-cli",
            "add",
            "https://example.com/app.zip",
            "--wait",
            "--json",
        ])
        .unwrap();
        let mut transport = CliMockTransport::new();
        let out = execute_cli(cli.command, cli.json, &mut transport).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["snapshot"]["id"], "dl-42");
        assert_eq!(parsed["snapshot"]["status"], "completed");
        assert!(matches!(transport.commands[0], DaemonCommand::AddDownload(_)));
        assert!(matches!(
            transport.commands[1],
            DaemonCommand::GetDownloadDetails { .. }
        ));
    }

    #[test]
    fn aria2_status_show_token_is_usable_after_the_subcommand() {
        let cli = Cli::try_parse_from([
            "magicdown-cli",
            "aria2",
            "status",
            "--show-token",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Aria2 {
                action: Aria2Commands::Status { show_token: true }
            }
        ));
        let cli = Cli::try_parse_from(["magicdown-cli", "aria2", "status"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Aria2 {
                action: Aria2Commands::Status { show_token: false }
            }
        ));
    }

    #[test]
    fn edit_keeps_ua_referer_cookie_clear_paths() {
        let cli = Cli::try_parse_from([
            "magicdown-cli",
            "edit",
            "dl-1",
            "--user-agent",
            "",
            "--referer",
            "https://ref/",
            "--cookies",
            "a=b",
            "--clear-headers",
        ])
        .unwrap();
        let Commands::Edit {
            user_agent,
            referrer,
            cookies,
            clear_headers,
            ..
        } = cli.command
        else {
            panic!("expected edit command");
        };
        assert_eq!(user_agent.as_deref(), Some(""));
        assert_eq!(referrer.as_deref(), Some("https://ref/"));
        assert_eq!(cookies.as_deref(), Some("a=b"));
        assert!(clear_headers);
    }

}
