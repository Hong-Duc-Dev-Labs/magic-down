export type BroadcastTimer = number;

export interface BroadcastClock {
  now(): number;
  setTimeout(fn: () => void, ms: number): BroadcastTimer;
  clearTimeout(id: BroadcastTimer): void;
}

const defaultClock: BroadcastClock = {
  now: () => Date.now(),
  setTimeout: (fn, ms) => setTimeout(fn, ms),
  clearTimeout: (id) => clearTimeout(id),
};

/**
 * Throttled state broadcaster gated by an open extension UI (popup/options port).
 * Non-forced requests are coalesced into one trailing flush that reads the latest
 * state, so the final state is never dropped. Forced requests (structural events)
 * bypass the throttle but still respect the UI gate; reconnecting the UI requests
 * an immediate flush of the current state.
 */
export class StateBroadcaster<T> {
  private timer: BroadcastTimer | null = null;
  private lastSentAt = -Infinity;
  private uiConnected = false;

  constructor(
    private readonly getState: () => T,
    private readonly send: (state: T) => void,
    private readonly minIntervalMs = 500,
    private readonly clock: BroadcastClock = defaultClock,
  ) {}

  public setUiConnected(connected: boolean): void {
    if (this.uiConnected === connected) return;
    this.uiConnected = connected;
    if (connected) {
      this.request(true);
      return;
    }
    if (this.timer !== null) {
      this.clock.clearTimeout(this.timer);
      this.timer = null;
    }
  }

  public request(force = false): void {
    if (!this.uiConnected) return;
    const elapsed = this.clock.now() - this.lastSentAt;
    const delay = force ? 0 : Math.max(0, this.minIntervalMs - elapsed);
    if (delay > 0) {
      if (this.timer === null) {
        this.timer = this.clock.setTimeout(() => {
          this.timer = null;
          this.request(true);
        }, delay);
      }
      return;
    }
    this.lastSentAt = this.clock.now();
    this.send(this.getState());
  }
}
