export const BULK_STATUS_AWAITING = 'awaiting_confirmation' as const;

export interface BulkResultLike {
  url: string;
  ok: boolean;
  status?: string;
  code?: string;
  message?: string;
}

export interface BulkResultSummary {
  okCount: number;
  awaiting: BulkResultLike[];
  failures: BulkResultLike[];
}

export function isAwaitingConfirmationAck(
  ack: { queued?: boolean; pending_add_id?: string | null } | null | undefined,
): boolean {
  if (!ack) return false;
  if (typeof ack.pending_add_id === 'string' && ack.pending_add_id.length > 0) return true;
  return ack.queued === false;
}

export function summarizeBulkResults(
  results: readonly BulkResultLike[] | null | undefined,
): BulkResultSummary {
  const summary: BulkResultSummary = { okCount: 0, awaiting: [], failures: [] };
  for (const result of results ?? []) {
    if (!result || typeof result.url !== 'string') continue;
    if (result.ok) {
      summary.okCount += 1;
    } else if (result.status === BULK_STATUS_AWAITING) {
      summary.awaiting.push(result);
    } else {
      summary.failures.push(result);
    }
  }
  return summary;
}
