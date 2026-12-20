import { autoPairDaemon, DaemonSnapshot, DownloadSnapshot, getBridgeConfig } from './api-client';
import { StateBroadcaster } from './state-broadcast';

interface ProgressTick { id: string; downloaded_bytes: number; total_bytes: number | null; speed_bps: number; eta_secs: number | null; }
type DaemonFrame =
  | { kind: 'pong' }
  | { kind: 'event'; event: 'snapshot'; protocol_version: number; downloads: DownloadSnapshot[]; settings?: { theme?: 'dark' | 'light' | 'system' }; global_speed_bps: number; active_count: number }
  | { kind: 'event'; event: 'progress_batch'; items: ProgressTick[]; global_speed_bps: number }
  | { kind: 'event'; event: 'status_changed'; id: string; status: string; error: string | null };

export function shouldUpdateBadge(previous: number, next: number): boolean { return previous !== next; }

export class DaemonWsClient {
  private ws: WebSocket | null = null;
  private reconnectDelayMs = 1000;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private heartbeatTimer: ReturnType<typeof setInterval> | null = null;
  private snapshot: DaemonSnapshot | null = null;
  private downloadsById = new Map<string, DownloadSnapshot>();
  private connected = false;
  private pendingAutoPair = false;
  private lastBadgeCount = -1;
  private readonly broadcaster = new StateBroadcaster(
    () => ({ connected: this.connected, snapshot: this.snapshot }),
    (state) => {
      void chrome.runtime.sendMessage({ type: 'MAGICDOWN_STATE', connected: state.connected, snapshot: state.snapshot }).catch(() => undefined);
    },
  );

  public getState(): { connected: boolean; snapshot: DaemonSnapshot | null } { return { connected: this.connected, snapshot: this.snapshot }; }

  /** Popup/options port presence gates idle state broadcasts; reconnect flushes latest state. */
  public setUiConnected(connected: boolean): void { this.broadcaster.setUiConnected(connected); }

  public async connect(forceAutoPair = false): Promise<void> {
    this.disconnect();
    const shouldAutoPair = forceAutoPair || this.pendingAutoPair;
    this.pendingAutoPair = false;
    let didAutoPair = false;
    let cfg = await getBridgeConfig();
    if (shouldAutoPair || !cfg.token) {
      didAutoPair = true;
      const paired = await autoPairDaemon(cfg.port);
      if (paired) cfg = paired;
      else if (!cfg.token) { this.setBadge(0); this.broadcastState(true); this.scheduleReconnect(true); return; }
    }
    const url = `ws://127.0.0.1:${cfg.port}/ws`;
    let socket: WebSocket;
    try { socket = new WebSocket(url); } catch { this.scheduleReconnect(true); return; }
    this.ws = socket;
    let receivedSnapshot = false;
    socket.onopen = () => { this.reconnectDelayMs = 1000; socket.send(JSON.stringify({ type: 'Auth', token: cfg.token })); this.connected = true; this.syncHeartbeat(); this.broadcastState(true); };
    socket.onmessage = (ev) => {
      if (typeof ev.data !== 'string') return;
      let frame: DaemonFrame;
      try { frame = JSON.parse(ev.data) as DaemonFrame; } catch { return; }
      if (frame.kind !== 'event') return;
      let forceBroadcast = false;
      if (frame.event === 'snapshot') {
        forceBroadcast = true;
        receivedSnapshot = true;
        this.snapshot = { protocol_version: frame.protocol_version, downloads: frame.downloads, settings: frame.settings, global_speed_bps: frame.global_speed_bps, active_count: frame.active_count };
        this.downloadsById = new Map(frame.downloads.map((d) => [d.id, d]));
      } else if (frame.event === 'progress_batch' && this.snapshot) {
        this.snapshot.global_speed_bps = frame.global_speed_bps;
        for (const tick of frame.items) {
          const item = this.downloadsById.get(tick.id);
          if (item) { item.downloaded_bytes = tick.downloaded_bytes; item.total_bytes = tick.total_bytes; item.speed_bps = tick.speed_bps; item.eta_secs = tick.eta_secs; }
        }
      } else if (frame.event === 'status_changed' && this.snapshot) {
        forceBroadcast = true;
        const item = this.downloadsById.get(frame.id);
        if (item) { item.status = frame.status; item.error = frame.error; if (frame.status !== 'downloading') { item.speed_bps = 0; item.eta_secs = null; } }
        this.snapshot.active_count = this.snapshot.downloads.filter((d) => d.status === 'downloading' || d.status === 'probing' || d.status === 'merging').length;
      }
      this.setBadge(this.snapshot?.active_count ?? 0);
      this.syncHeartbeat();
      this.broadcastState(forceBroadcast);
    };
    socket.onclose = () => { this.connected = false; this.stopHeartbeat(); this.broadcastState(true); if (!receivedSnapshot && !didAutoPair) this.pendingAutoPair = true; this.scheduleReconnect(!receivedSnapshot); };
    socket.onerror = () => socket.close();
  }

  public disconnect(): void {
    if (this.reconnectTimer) { clearTimeout(this.reconnectTimer); this.reconnectTimer = null; }
    this.stopHeartbeat();
    if (this.ws) { this.ws.onclose = null; this.ws.close(); this.ws = null; }
    this.connected = false;
  }

  private syncHeartbeat(): void {
    // Heartbeat only while downloads are active: sending frames keeps an MV3 service
    // worker alive, so idle sessions must be allowed to sleep. The daemon keeps idle
    // sockets open for 300s (WS_IDLE_TIMEOUT) and sends a fresh snapshot on reconnect.
    if ((this.snapshot?.active_count ?? 0) > 0) {
      if (!this.heartbeatTimer) this.heartbeatTimer = setInterval(() => { if (this.ws?.readyState === WebSocket.OPEN) this.ws.send(JSON.stringify({ type: 'Ping' })); }, 20_000);
    } else {
      this.stopHeartbeat();
    }
  }
  private stopHeartbeat(): void { if (this.heartbeatTimer) { clearInterval(this.heartbeatTimer); this.heartbeatTimer = null; } }
  private scheduleReconnect(forceAutoPair = false): void { if (this.reconnectTimer) return; const delay = this.reconnectDelayMs; this.reconnectDelayMs = Math.min(this.reconnectDelayMs * 2, 30_000); this.reconnectTimer = setTimeout(() => { this.reconnectTimer = null; void this.connect(forceAutoPair); }, delay); }
  private setBadge(activeCount: number): void { if (!shouldUpdateBadge(this.lastBadgeCount, activeCount)) return; this.lastBadgeCount = activeCount; void chrome.action.setBadgeText({ text: activeCount > 0 ? String(activeCount) : '' }); if (activeCount > 0) void chrome.action.setBadgeBackgroundColor({ color: '#8839ef' }); }
  private broadcastState(force = false): void { this.broadcaster.request(force); }
}
