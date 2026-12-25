import type { Signal } from '../types';

export type PnlSignal = Pick<
  Signal,
  | 'signal_type'
  | 'entry_price'
  | 'stop_loss'
  | 'take_profit_1'
  | 'take_profit_2'
  | 'status'
  | 'exit_price'
  | 'is_simulated'
>;

export interface LiveStats {
  liveCount: number;
  closed: number;
  wins: number;
  losses: number;
  winRatePct: number | null;
  netR: number;
  avgR: number | null;
  activeCount: number;
}

const CLOSED_STATUSES = new Set<Signal['status']>([
  'Target1Closed',
  'Target2Hit',
  'StopLossHit',
  'Cancelled',
]);

/** Tolerance (price points) matching Rust pnl::SINGLE_TP_EPSILON. */
const SINGLE_TP_EPSILON = 0.011;

export function isClosedStatus(status: Signal['status']): boolean {
  return CLOSED_STATUSES.has(status);
}

export function isSingleTpSignal(
  signal: Pick<Signal, 'take_profit_1' | 'take_profit_2'>,
): boolean {
  return Math.abs(signal.take_profit_2 - signal.take_profit_1) <= SINGLE_TP_EPSILON;
}

/** Canonical closed-trade R; mirrors Rust `pnl::closed_r`. */
export function closedRMultiple(signal: PnlSignal): number | null {
  const risk = Math.abs(signal.entry_price - signal.stop_loss);
  if (!Number.isFinite(risk) || risk <= 0) return null;
  switch (signal.status) {
    case 'Active':
    case 'Target1Hit':
      return null;
    case 'Target1Closed':
      return Math.abs(signal.take_profit_1 - signal.entry_price) / risk;
    case 'Target2Hit':
      return Math.abs(signal.take_profit_2 - signal.entry_price) / risk;
    case 'StopLossHit':
      return -1;
    case 'Cancelled':
      if (typeof signal.exit_price === 'number') {
        return signal.signal_type === 'BUY'
          ? (signal.exit_price - signal.entry_price) / risk
          : (signal.entry_price - signal.exit_price) / risk;
      }
      return 0;
  }
}

export function signalStatusLabel(
  signal: Pick<Signal, 'status'> &
    Partial<Pick<Signal, 'take_profit_1' | 'take_profit_2'>>,
): string {
  if (
    (signal.status === 'Target1Closed' || signal.status === 'Target2Hit') &&
    typeof signal.take_profit_1 === 'number' &&
    typeof signal.take_profit_2 === 'number' &&
    isSingleTpSignal({
      take_profit_1: signal.take_profit_1,
      take_profit_2: signal.take_profit_2,
    })
  ) {
    return 'TP HIT (single TP)';
  }
  return signal.status;
}

/** Single-pass stats used by dashboard MetricCards (live real signals only). */
export function computeLiveStats(signals: PnlSignal[]): LiveStats {
  let liveCount = 0;
  let closed = 0;
  let wins = 0;
  let losses = 0;
  let activeCount = 0;
  let netR = 0;
  let rClosed = 0;

  for (const signal of signals) {
    if (signal.is_simulated) continue;
    liveCount += 1;
    if (signal.status === 'Active' || signal.status === 'Target1Hit') activeCount += 1;
    if (isClosedStatus(signal.status)) closed += 1;
    if (signal.status === 'Target1Closed' || signal.status === 'Target2Hit') wins += 1;
    if (signal.status === 'StopLossHit') losses += 1;
    const r = closedRMultiple(signal);
    if (r !== null) {
      netR += r;
      rClosed += 1;
    }
  }

  return {
    liveCount,
    closed,
    wins,
    losses,
    winRatePct: closed > 0 ? (wins / closed) * 100 : null,
    netR,
    avgR: rClosed > 0 ? netR / rClosed : null,
    activeCount,
  };
}
