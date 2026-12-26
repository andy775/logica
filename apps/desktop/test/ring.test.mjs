import test from 'node:test';
import assert from 'node:assert/strict';
import { DEFAULT_KEEP, dimmedUntil, keepInput, keepText } from '../src/renderer/src/ring.ts';

test('a capture until stopped that keeps its newest part asks the engine for a ring', () => {
  assert.deepEqual(keepInput('stream', true, { on: true, seconds: 30 }), { keep: { seconds: 30 } });
  // off, never chosen, not until stopped, a Buffer capture or no seconds: a whole capture
  assert.deepEqual(keepInput('stream', true, DEFAULT_KEEP), {});
  assert.deepEqual(keepInput('stream', true, undefined), {});
  assert.deepEqual(keepInput('stream', false, { on: true, seconds: 30 }), {});
  assert.deepEqual(keepInput('buffer', true, { on: true, seconds: 30 }), {});
  assert.deepEqual(keepInput('stream', true, { on: true, seconds: 0 }), {});
  assert.deepEqual(keepInput('stream', true, { on: true, seconds: Number.NaN }), {});
  // starting at whole packets is asked for only when chosen, and only with keeping on
  assert.deepEqual(keepInput('stream', true, { on: true, seconds: 30, whole: true }), { keep: { seconds: 30, wholePackets: true } });
  assert.deepEqual(keepInput('stream', true, { on: true, seconds: 30, whole: false }), { keep: { seconds: 30 } });
  assert.deepEqual(keepInput('stream', true, { on: false, seconds: 30, whole: true }), {});
  assert.match(keepText(60), /newest 60 s .* count from the start\.$/);
});

test('a channel is dimmed up to where the first decoder that reads it starts', () => {
  const start = (at) => ({ at, certain: true, because: '' });
  const until = dimmedUntil([
    { channels: [0, 1], start: start(900) },
    { channels: [1, 2], start: start(400) },
    { channels: [1], start: start(700) },
    { channels: [3] },
    { channels: [4], start: null },
  ]);
  assert.deepEqual([...until], [[0, 900], [1, 400], [2, 400]]);
  assert.deepEqual([...dimmedUntil([])], []);
});
