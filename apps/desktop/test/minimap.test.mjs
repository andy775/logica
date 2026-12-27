import test from 'node:test';
import assert from 'node:assert/strict';
import { LEAST, activity, dragTo, grab, rangeForKey, windowAt } from '../src/renderer/src/minimap.ts';

test('activity counts the edges of all traces per column, the busiest column being 1', () => {
  const a = activity([{ edges: [0, 10, 20, 990] }, { edges: [5] }], 0, 1000, 1, 10);
  assert.equal(a.length, 10);
  assert.equal(a[0], 1);
  assert.ok(a[9] > 0 && a[9] < 1);
  assert.deepEqual(a.slice(1, 9), new Array(8).fill(0));
});

test('activity takes transitions per bucket where the edges are too many to list', () => {
  // four buckets of 250 samples onto two columns
  const a = activity([{ counts: [3, 1, 0, 0] }], 0, 1000, 250, 2);
  assert.deepEqual(a, [1, 0]);
  // a quiet stretch next to a busy one still shows: the scale is logarithmic
  const b = activity([{ counts: [1000, 1] }], 0, 1000, 500, 2);
  assert.ok(b[1] > 0.05);
});

/** What `activity` counted per column, from its logarithmic scale: `most` is the busiest column's. */
const counted = (a, most) => a.map((v) => Math.expm1(v * Math.log1p(most)));
const total = (a) => a.reduce((n, v) => n + v, 0);
const near = (a, b) => assert.ok(Math.abs(a - b) < 1e-6 * Math.max(1, b), `${a} is not ${b}`);

test('activity shares a bucket out over the columns it covers, also when there are fewer buckets than columns', () => {
  // a signal that is busy throughout has no empty column; the lengths of a capture as it grows at
  // 250 MS/s, with buckets as the engine makes them for 1,384 columns
  for (const seconds of [1.5, 2, 3, 12, 60]) {
    const to = seconds * 250e6;
    const long = Math.ceil(to / 1384);
    const level = long >= 4 * 65536 ? 65536 : 256;
    const bucket = Math.ceil(long / level) * level;
    const counts = Array.from({ length: Math.ceil(to / bucket) }, (_, i) => Math.min(bucket, to - i * bucket) / 10);
    assert.ok(counts.length < 1384);
    const a = activity([{ counts }], 0, to, bucket, 1384);
    assert.ok(Math.min(...a) > 0.999, `an emptier column at ${seconds} s`);
  }
  // two buckets on three columns: the middle one has half of each
  assert.deepEqual(activity([{ counts: [30, 30] }], 0, 600, 300, 3), [1, 1, 1]);
});

test('activity keeps the number of transitions, with fewer buckets than columns, as many and more', () => {
  const counts = [5, 0, 7, 100, 3, 0, 1];
  // the last bucket is cut short by the end of the capture, at 650 samples
  for (const columns of [1, 2, 5, 10, 13, 65]) {
    const shares = new Array(columns).fill(0);
    counts.forEach((c, i) => {
      const [from, to] = [i * 100, Math.min(650, (i + 1) * 100)];
      for (let s = from; s < to; s++) shares[Math.floor((s * columns) / 650)] += c / (to - from);
    });
    const got = counted(activity([{ counts }], 0, 650, 100, columns), Math.max(...shares));
    got.forEach((v, i) => near(v, shares[i]));
    near(total(got), 116);
  }
  // as many as there are columns: each bucket is its column
  const same = counted(activity([{ counts }], 0, 700, 100, 7), 100);
  same.forEach((v, i) => near(v, counts[i]));
});

test('activity takes one bucket for the whole strip', () => {
  assert.deepEqual(activity([{ counts: [9] }], 0, 1000, 1000, 4), [1, 1, 1, 1]);
  assert.deepEqual(activity([{ counts: [9] }], 0, 1000, 4096, 4), [1, 1, 1, 1]);
});

test('activity puts a short busy stretch where it is, and nothing beside it', () => {
  // 1,000 buckets on 1,384 columns, busy in the one from 400,000 to 401,000 only
  const counts = Array.from({ length: 1000 }, (_, i) => (i === 400 ? 50 : 0));
  const a = activity([{ counts }], 0, 1e6, 1000, 1384);
  const busy = a.flatMap((v, i) => (v > 0 ? [i] : []));
  assert.deepEqual(busy, [553, 554]);
  assert.equal(Math.max(...a), 1);
  // bucket and column ends that meet leave the neighbours at exactly nothing
  const b = activity([{ counts: [0, 0, 0, 1, 0, 0, 0] }], 0, 700, 100, 49);
  assert.deepEqual(b.flatMap((v, i) => (v > 0 ? [i] : [])), [21, 22, 23, 24, 25, 26, 27]);
});

test('activity counts from where the answer begins, as after the start of a capture was cut', () => {
  const counts = [0, 8, 0, 4];
  const cut = 3 * 65536;
  assert.deepEqual(activity([{ counts }], cut, cut + 4000, 1000, 6), activity([{ counts }], 0, 4000, 1000, 6));
  // edges of a quiet channel and buckets of a busy one land in the same columns
  const both = activity([{ edges: [cut + 1500] }, { counts }], cut, cut + 4000, 1000, 4);
  assert.deepEqual(both.map((v) => v > 0), [false, true, false, true]);
});

test('activity of nothing is nothing', () => {
  assert.deepEqual(activity([], 0, 1000, 1, 3), [0, 0, 0]);
  assert.deepEqual(activity([{ edges: [1] }], 0, 0, 1, 3), [0, 0, 0]);
  assert.deepEqual(activity([{ edges: [1] }], 0, 10, 1, 0), []);
  assert.deepEqual(activity([{ edges: [], counts: null }], 0, 10, 1, 2), [0, 0]);
});

test('the window sits where the view is, and is never too narrow to take hold of', () => {
  assert.deepEqual(windowAt({ from: 250, to: 500 }, 1000, 400), { x: 100, w: 100 });
  assert.deepEqual(windowAt({ from: 0, to: 1000 }, 1000, 400), { x: 0, w: 400 });
  // a deep zoom: the least width, centred on the view and kept inside
  assert.deepEqual(windowAt({ from: 500, to: 501 }, 1000, 400), { x: 200.2 - LEAST / 2, w: LEAST });
  assert.deepEqual(windowAt({ from: 999, to: 1000 }, 1000, 400), { x: 400 - LEAST, w: LEAST });
  assert.deepEqual(windowAt({ from: 0, to: 0 }, 0, 400), { x: 0, w: 400 });
});

test('a drag inside the window keeps the place under the pointer; outside it centres the view', () => {
  const view = { from: 250, to: 500 };
  // taken at a quarter of the window
  const held = grab(125, view, 1000, 400);
  assert.equal(held, 62.5);
  assert.deepEqual(dragTo(125, held, 250, 1000, 400), { from: 250, to: 500 });
  assert.deepEqual(dragTo(225, held, 250, 1000, 400), { from: 500, to: 750 });
  // outside: the middle of the view goes to the pointer
  assert.equal(grab(300, view, 1000, 400), 125);
  assert.deepEqual(dragTo(300, 125, 250, 1000, 400), { from: 625, to: 875 });
  // and never past the ends
  assert.deepEqual(dragTo(-50, 125, 250, 1000, 400), { from: 0, to: 250 });
  assert.deepEqual(dragTo(900, 125, 250, 1000, 400), { from: 750, to: 1000 });
});

test('keys move the view by a tenth, a half or a whole view, and to the ends', () => {
  const view = { from: 400, to: 600 };
  assert.deepEqual(rangeForKey('ArrowRight', false, view, 1000), { from: 420, to: 620 });
  assert.deepEqual(rangeForKey('ArrowLeft', true, view, 1000), { from: 300, to: 500 });
  assert.deepEqual(rangeForKey('PageDown', false, view, 1000), { from: 600, to: 800 });
  assert.deepEqual(rangeForKey('PageUp', false, view, 1000), { from: 200, to: 400 });
  assert.deepEqual(rangeForKey('Home', false, view, 1000), { from: 0, to: 200 });
  assert.deepEqual(rangeForKey('End', false, view, 1000), { from: 800, to: 1000 });
  assert.equal(rangeForKey('a', false, view, 1000), null);
});
