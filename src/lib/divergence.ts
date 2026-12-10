/** Human labels for regular and hidden RSI divergence variants. */
export function formatDivergenceLabel(value?: string | null): string {
  switch ((value || '').toUpperCase()) {
    case 'HIDDENBULLISH':
      return 'Hidden Bullish';
    case 'HIDDENBEARISH':
      return 'Hidden Bearish';
    case 'BULLISH':
      return 'Bullish';
    case 'BEARISH':
      return 'Bearish';
    case 'NONE':
    case '':
      return 'None';
    default:
      return value || 'None';
  }
}

export function isBullishDivergence(value?: string | null): boolean {
  const key = (value || '').toUpperCase();
  return key === 'BULLISH' || key === 'HIDDENBULLISH';
}

export function isBearishDivergence(value?: string | null): boolean {
  const key = (value || '').toUpperCase();
  return key === 'BEARISH' || key === 'HIDDENBEARISH';
}

export function isHiddenDivergence(value?: string | null): boolean {
  const key = (value || '').toUpperCase();
  return key === 'HIDDENBULLISH' || key === 'HIDDENBEARISH';
}
