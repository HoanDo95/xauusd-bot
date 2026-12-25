import { test } from 'node:test';
import assert from 'node:assert/strict';
import type { Signal, WorkflowEvent } from '../types';
import {
  activeNodeOf,
  applyWorkflowEvents,
  buildWorkflow,
  isOpenSignalStatus,
  isOpenTopdownRecord,
  isTerminalStatus,
  telegramStatusText,
} from './signalWorkflow';

function makeSignal(overrides: Partial<Signal> = {}): Signal {
  return {
    id: 'SIG-TOPDOWN-SELL-1797949800000',
    symbol: 'XAU/USD',
    signal_type: 'SELL',
    timeframe: 'M15',
    entry_price: 3605.49,
    stop_loss: 3620.59,
    take_profit_1: 3572.97,
    take_profit_2: 3572.97,
    risk_points: 15.1,
    reward_points_tp1: 32.52,
    reward_points_tp2: 32.52,
    risk_reward_ratio: 2.15,
    volume_surge_ratio: 2.5,
    price_action_notes: 'TopDown breakdown',
    volume_analysis_notes: '',
    full_rationale: '',
    status: 'StopLossHit',
    created_at: '2026-12-22T14:45:00Z',
    outcome_at: '2026-12-22T15:00:14Z',
    dedup_key: 'TOPDOWN_1797949800000_SELL',
    candle_timestamp: 1797949800000,
    telegram_message_id: null,
    ...overrides,
  } as Signal;
}

function telegramEvent(status: string, detail = ''): WorkflowEvent {
  return {
    signal_id: 'SIG-TOPDOWN-SELL-1797949800000',
    stage: 'TELEGRAM',
    at: '2026-12-22T14:45:00Z',
    status,
    detail,
  };
}

test('terminal TopDown signal with skipped Telegram event selects Outcome station', () => {
  const signal = makeSignal();
  const events = [telegramEvent('skipped', 'dashboard-only · không gửi Telegram')];
  const nodes = applyWorkflowEvents(buildWorkflow(signal), events);
  assert.equal(nodes.find((node) => node.id === 'telegram')?.state, 'done');
  assert.equal(activeNodeOf(nodes, signal)?.id, 'outcome');
  assert.equal(telegramStatusText(signal, events), 'dashboard-only');
});

test('legacy terminal signal without Telegram message id is not stuck at Telegram', () => {
  const signal = makeSignal();
  const nodes = buildWorkflow(signal);
  assert.equal(nodes.find((node) => node.id === 'telegram')?.state, 'done');
  assert.equal(activeNodeOf(nodes, signal)?.id, 'outcome');
  assert.equal(telegramStatusText(signal, []), 'dashboard-only');
});

test('RSI50 runner stopped at the original SL still shows TP1 as reached', () => {
  const nodes = buildWorkflow(
    makeSignal({
      dedup_key: 'RSI50SWING_XAUUSD_M15_1',
      take_profit_2: 3560,
      tp1_hit_candle_timestamp: 1797949800000,
    }),
  );
  assert.equal(nodes.find((node) => node.id === 'tp1')?.state, 'done');
  assert.match(nodes.find((node) => node.id === 'runner')?.detail ?? '', /SL hit 3620\.59 · -1\.00R/);
});

test('RSI50 keeps the original stop after TP1 while other signals move it to TP1', () => {
  const hit = { status: 'Target1Hit', take_profit_2: 3560 } as const;
  const runner = (dedup_key: string) =>
    buildWorkflow(makeSignal({ ...hit, dedup_key })).find((node) => node.id === 'runner')?.detail;
  assert.match(runner('RSI50SWING_XAUUSD_M15_1') ?? '', /SL giữ ở mức gốc/);
  assert.match(runner('DAILY_XAUUSD_M15_1') ?? '', /khóa stop tại TP1/);
});

test('Target1Closed is terminal while Target1Hit is still open', () => {
  assert.equal(isTerminalStatus('Target1Closed'), true);
  assert.equal(isTerminalStatus('Target2Hit'), true);
  assert.equal(isTerminalStatus('StopLossHit'), true);
  assert.equal(isTerminalStatus('Cancelled'), true);
  assert.equal(isTerminalStatus('Target1Hit'), false);
  assert.equal(isTerminalStatus('Active'), false);
});

test('open counts include Target1Hit but exclude Target1Closed', () => {
  assert.equal(isOpenSignalStatus('Active'), true);
  assert.equal(isOpenSignalStatus('Target1Hit'), true);
  assert.equal(isOpenSignalStatus('Target1Closed'), false);
  assert.equal(isOpenSignalStatus('Target2Hit'), false);
  assert.equal(isOpenSignalStatus('StopLossHit'), false);
  assert.equal(isOpenSignalStatus('Cancelled'), false);
});

test('TopDown badge counts only PENDING/OPEN triggered records', () => {
  assert.equal(isOpenTopdownRecord({ decision: 'TRIGGERED', status: 'OPEN' }), true);
  assert.equal(isOpenTopdownRecord({ decision: 'TRIGGERED', status: 'PENDING' }), true);
  assert.equal(isOpenTopdownRecord({ decision: 'TRIGGERED', status: 'SL' }), false);
  assert.equal(isOpenTopdownRecord({ decision: 'TRIGGERED', status: 'TP2' }), false);
  assert.equal(isOpenTopdownRecord({ decision: 'BLOCKED', status: 'OPEN' }), false);
});

test('single-TP terminal outcome uses TP HIT label', () => {
  const signal = makeSignal({ status: 'Target1Closed' });
  const nodes = buildWorkflow(signal);
  assert.equal(nodes.find((node) => node.id === 'outcome')?.detail, 'TP HIT (single TP)');
});

test('workflow events apply status and dashboard delivery labels', () => {
  const signal = makeSignal({ status: 'StopLossHit', telegram_message_id: 42 });
  assert.equal(telegramStatusText(signal, []), '#42');
  const blocked = applyWorkflowEvents(buildWorkflow(makeSignal({ status: 'Active' })), [
    telegramEvent('failed', 'lưu notification lỗi'),
  ]);
  assert.equal(blocked.find((node) => node.id === 'telegram')?.state, 'blocked');
  assert.equal(
    telegramStatusText(makeSignal({ status: 'Active' }), [telegramEvent('failed')]),
    'failed'
  );
  assert.equal(
    telegramStatusText(makeSignal({ status: 'Active', is_simulated: true }), []),
    'SIM'
  );
});
