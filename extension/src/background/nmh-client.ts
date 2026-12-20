export const NMH_HOST_NAME = 'com.magicdown.host';

export interface NmhStatus {
  available: boolean;
  daemonAwake: boolean;
  lastError?: string;
  checkedAt: number;
}

export interface NmhRpcResult {
  type: string;
  [key: string]: unknown;
}

interface NmhRpcResponse {
  id?: string;
  result?: NmhRpcResult;
}

let cachedStatus: NmhStatus = {
  available: false,
  daemonAwake: false,
  checkedAt: 0,
};

let seq = 0;

function tr(key: string, substitutions?: string[]): string {
  try {
    return chrome.i18n?.getMessage?.(key, substitutions) || '';
  } catch {
    return '';
  }
}

function nextId(prefix: string): string {
  seq += 1;
  return `${prefix}-${Date.now()}-${seq}`;
}

export function getLastNmhStatus(): NmhStatus {
  return cachedStatus;
}

function sendNativeRaw<T>(payload: Record<string, unknown>, timeoutMs: number): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    if (typeof chrome?.runtime?.sendNativeMessage !== 'function') {
      reject(new Error(tr('nmhErrorPermission')));
      return;
    }

    let settled = false;
    const timer = setTimeout(() => {
      if (!settled) {
        settled = true;
        reject(new Error(tr('nmhErrorTimeout', [String(timeoutMs)])));
      }
    }, timeoutMs);

    try {
      chrome.runtime.sendNativeMessage(NMH_HOST_NAME, payload, (response) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        const runtimeErr = chrome.runtime.lastError;
        if (runtimeErr) {
          reject(new Error(runtimeErr.message || tr('nmhErrorNativeHost')));
          return;
        }
        resolve(response as T);
      });
    } catch (err) {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(err instanceof Error ? err : new Error(String(err)));
      }
    }
  });
}

/**
 * Pings `magicdown-nmh.exe`, which also auto-wakes `magicdown-daemon.exe --minimized`
 * if the SID-scoped Named Pipe is offline.
 */
export async function pingNmh(timeoutMs = 4500): Promise<NmhStatus> {
  try {
    const resp = await sendNativeRaw<{
      ok?: boolean;
      daemon_awake?: boolean;
      error?: string;
    }>({ action: 'ping', id: nextId('ping') }, timeoutMs);

    const daemonAwake = Boolean(resp?.ok && resp?.daemon_awake !== false);
    cachedStatus = {
      available: true,
      daemonAwake,
      lastError: daemonAwake ? undefined : resp?.error || tr('nmhErrorDaemonDidNotWake'),
      checkedAt: Date.now(),
    };
  } catch (err) {
    cachedStatus = {
      available: false,
      daemonAwake: false,
      lastError: err instanceof Error ? err.message : String(err),
      checkedAt: Date.now(),
    };
  }
  return cachedStatus;
}

export type NmhRpcOutcome =
  | { ok: true; result: NmhRpcResult }
  | { ok: false; transportError: boolean; code?: string; message: string };

/**
 * Sends a single `RpcRequest` over Native Messaging to `magicdown-nmh.exe`.
 * Distinguishes transport-level failures (NMH host not registered / missing)
 * from daemon-level `RpcResult::Error` responses.
 */
export async function nmhRpc(
  command: Record<string, unknown>,
  timeoutMs = 4500,
): Promise<NmhRpcOutcome> {
  const req = {
    id: nextId('rpc'),
    command,
  };

  try {
    const resp = await sendNativeRaw<NmhRpcResponse>(req, timeoutMs);
    const result = resp?.result;
    if (!result || typeof result.type !== 'string') {
      const malformed = tr('nmhErrorMalformedResponse');
      cachedStatus = {
        available: true,
        daemonAwake: false,
        lastError: malformed,
        checkedAt: Date.now(),
      };
      return {
        ok: false,
        transportError: true,
        message: malformed,
      };
    }

    if (result.type === 'error') {
      const code = typeof result.code === 'string' ? result.code : 'nmh_error';
      const message = typeof result.message === 'string' ? result.message : tr('nmhErrorDaemonRpc');
      const isPipeErr = code === 'nmh_pipe_error';
      cachedStatus = {
        available: true,
        daemonAwake: !isPipeErr,
        lastError: isPipeErr ? message : undefined,
        checkedAt: Date.now(),
      };
      return {
        ok: false,
        transportError: isPipeErr,
        code,
        message,
      };
    }

    cachedStatus = {
      available: true,
      daemonAwake: true,
      checkedAt: Date.now(),
    };
    return { ok: true, result };
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    cachedStatus = {
      available: false,
      daemonAwake: false,
      lastError: message,
      checkedAt: Date.now(),
    };
    return {
      ok: false,
      transportError: true,
      message,
    };
  }
}
