import { test } from 'node:test';
import assert from 'node:assert/strict';
import type { Signal } from '../types';
import {
  closedRMultiple,
  computeLiveStats,
  isClosedStatus,
  isSingleTpSignal,
  signalStatusLabel,
} from './pnl';

function makeSignal(overrides: Partial<Signal> = {}): Signal {
  return {
    id: 'SIG-PNL',
    symbol: 'XAU/USD',
    signal_type: 'BUY',
    timeframe: 'M15',
    entry_price: 100,
    stop_loss: 95,
    take_profit_1: 110,
    take_profit_2: 115,
    risk_points: 5,
    reward_points_tp1: 10,
    reward_points_tp2: 15,
    risk_reward_ratio: 3,
    volume_surge_ratio: 1,
    price_action_notes: '',
    volume_analysis_notes: '',
    full_rationale: '',
    status: 'Active',
    created_at: '2026-12-25T00:00:00Z',
    dedup_key: 'TEST',
    candle_timestamp: 0,
    telegram_message_id: null,
    ...overrides,
  } as Signal;
}

test('open statuses are not closed and have no realized R', () => {
  assert.equal(isClosedStatus('Active'), false);
  assert.equal(isClosedStatus('Target1Hit'), false);
  assert.equal(isClosedStatus('Target1Closed'), true);
  assert.equal(isClosedStatus('Target2Hit'), true);
  assert.equal(isClosedStatus('StopLossHit'), true);
  assert.equal(isClosedStatus('Cancelled'), true);
  assert.equal(closedRMultiple(makeSignal({ status: 'Active' })), null);
  assert.equal(closedRMultiple(makeSignal({ status: 'Target1Hit' })), null);
});

test('closed R mirrors Rust pnl::closed_r', () => {
  assert.equal(closedRMultiple(makeSignal({ status: 'Target1Closed' })), 2);
  assert.equal(closedRMultiple(makeSignal({ status: 'Target2Hit' })), 3);
  assert.equal(closedRMultiple(makeSignal({ status: 'StopLossHit' })), -1);
  assert.equal(closedRMultiple(makeSignal({ status: 'Cancelled' })), 0);
  assert.equal(
    closedRMultiple(makeSignal({ status: 'Cancelled', exit_price: 98 })),
    -0.4,
  );
  assert.equal(
    closedRMultiple(
      makeSignal({
        signal_type: 'SELL',
        entry_price: 100,
        stop_loss: 105,
        take_profit_1: 90,
        take_profit_2: 85,
        status: 'Cancelled',
        exit_price: 102,
      }),
    ),
    -0.4,
  );
  assert.equal(
    closedRMultiple(makeSignal({ entry_price: 100, stop_loss: 100, status: 'Target2Hit' })),
    null,
  );
});

test('actual exit fills override target R in closed R mirror', () => {
  assert.equal(
    closedRMultiple(makeSignal({ status: 'Target1Closed', exit_price: 108 })),
    1.6,
  );
  assert.equal(
    closedRMultiple(
      makeSignal({
        signal_type: 'SELL',
        entry_price: 100,
        stop_loss: 105,
        take_profit_1: 90,
        take_profit_2: 85,
        status: 'Target1Closed',
        exit_price: 92,
      }),
    ),
    1.6,
  );
  assert.equal(
    closedRMultiple(makeSignal({ status: 'StopLossHit', exit_price: 93 })),
    -1.4,
  );
  assert.equal(
    closedRMultiple(
      makeSignal({
        signal_type: 'SELL',
        entry_price: 100,
        stop_loss: 105,
        take_profit_1: 90,
        take_profit_2: 85,
        status: 'StopLossHit',
        exit_price: 107,
      }),
    ),
    -1.4,
  );
});

test('single TP detection and labels', () => {
  const single = makeSignal({ take_profit_1: 110, take_profit_2: 110, status: 'Target1Closed' });
  assert.equal(isSingleTpSignal(single), true);
  assert.equal(isSingleTpSignal(makeSignal({ take_profit_1: 110, take_profit_2: 115 })), false);
  assert.equal(signalStatusLabel(single), 'TP HIT (single TP)');
  assert.equal(
    signalStatusLabel(makeSignal({ take_profit_1: 110, take_profit_2: 110, status: 'Target2Hit' })),
    'TP HIT (single TP)',
  );
  assert.equal(signalStatusLabel(makeSignal({ status: 'StopLossHit' })), 'StopLossHit');
});

test('computeLiveStats matches backend closed-only accounting in one pass', () => {
  const signals = [
    makeSignal({ status: 'Active', is_simulated: false }),
    makeSignal({ status: 'Target1Hit', is_simulated: false }),
    makeSignal({ status: 'Target1Closed', is_simulated: false }),
    makeSignal({ status: 'Target2Hit', is_simulated: false }),
    makeSignal({ status: 'StopLossHit', is_simulated: false }),
    makeSignal({ status: 'Cancelled', is_simulated: false }),
    makeSignal({ status: 'Target2Hit', is_simulated: true }),
  ];
  const stats = computeLiveStats(signals);
  assert.equal(stats.liveCount, 6);
  assert.equal(stats.activeCount, 2);
  assert.equal(stats.closed, 4);
  assert.equal(stats.wins, 2);
  assert.equal(stats.losses, 1);
  assert.equal(stats.netR, 4);
  assert.equal(stats.avgR, 1);
  assert.equal(stats.winRatePct, 50);
});
