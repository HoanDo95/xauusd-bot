import { NewsImpactReaction } from '../types';

/** Display direction for a measured reaction or conditional lean. */
export type NewsDirection = 'BULLISH' | 'BEARISH' | 'NEUTRAL' | '—';

/**
 * Map a measured reaction to a plain-language direction.
 * Gold UP = bullish gold; USD UP = bullish USD (bearish gold).
 */
export function reactionDirection(reaction?: NewsImpactReaction | string | null): NewsDirection {
  switch ((reaction || '').toUpperCase()) {
    case 'UP':
      return 'BULLISH';
    case 'DOWN':
      return 'BEARISH';
    case 'FLAT':
      return 'NEUTRAL';
    default:
      return '—';
  }
}

/** Conditional lean uses UP/DOWN/UNCLEAR for gold. */
export function leanDirection(lean?: string | null): NewsDirection {
  switch ((lean || '').toUpperCase()) {
    case 'UP':
      return 'BULLISH';
    case 'DOWN':
      return 'BEARISH';
    default:
      return '—';
  }
}

/** Tailwind badge tone shared by the news calendar and the impact table. */
export function directionTone(direction: NewsDirection): string {
  switch (direction) {
    case 'BULLISH':
      return 'bg-emerald-500/15 text-emerald-300 border-emerald-500/40';
    case 'BEARISH':
      return 'bg-rose-500/15 text-rose-300 border-rose-500/40';
    case 'NEUTRAL':
      return 'bg-sky-500/15 text-sky-300 border-sky-500/40';
    default:
      return 'bg-neutral-950 text-neutral-500 border-neutral-800';
  }
}

/**
 * Percent-point formatter for DXY/gold returns.
 * Backend values are already in percent points (e.g. -1.08 = -1.08%).
 */
export function formatPctPoints(value?: number | null, digits = 2): string {
  if (typeof value !== 'number' || !Number.isFinite(value)) return 'n/a';
  return `${value >= 0 ? '+' : ''}${value.toFixed(digits)}%`;
}
