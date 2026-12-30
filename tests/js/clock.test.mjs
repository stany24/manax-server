import assert from 'node:assert/strict';
import { test } from 'node:test';

import { ReadingClock } from '../../src/web/static/clock.js';

function clock(visible = true, pages = 1) {
  const time = { now: 1000 };
  return [time, new ReadingClock(() => time.now, visible, pages)];
}

test('whole seconds are reported once and the rest is kept', () => {
  const [time, reading] = clock();
  time.now += 2700;
  assert.deepEqual(reading.report(0), { page: 0, seconds: 2 });
  time.now += 400;
  assert.deepEqual(reading.report(1), { page: 1, seconds: 1 });
});

test('nothing new is not reported, a new page is even without a second', () => {
  const [time, reading] = clock();
  assert.deepEqual(reading.report(0), { page: 0, seconds: 0 });
  time.now += 999;
  assert.equal(reading.report(0), null);
  assert.deepEqual(reading.report(1), { page: 1, seconds: 0 });
  time.now += 1;
  assert.deepEqual(reading.report(1), { page: 1, seconds: 1 }, 'what was not reported still counts');
});

test('a hidden page does not count', () => {
  const [time, reading] = clock();
  time.now += 3000;
  reading.hide();
  time.now += 60000;
  assert.deepEqual(reading.report(0), { page: 0, seconds: 3 });
  time.now += 60000;
  assert.equal(reading.report(0), null);
  reading.show();
  time.now += 2000;
  assert.deepEqual(reading.report(0), { page: 0, seconds: 2 });
});

test('a page opened in the background starts when it is shown', () => {
  const [time, reading] = clock(false);
  time.now += 5000;
  reading.show();
  time.now += 1000;
  assert.equal(reading.report(0).seconds, 1);
});

test('shown or hidden twice counts once', () => {
  const [time, reading] = clock();
  time.now += 1000;
  reading.show();
  time.now += 1000;
  reading.hide();
  reading.hide();
  assert.equal(reading.report(0).seconds, 2);
});

test('the first page waits for a further one, its time included', () => {
  const [time, reading] = clock(true, 5);
  time.now += 5000;
  assert.equal(reading.report(0), null);
  time.now += 2000;
  assert.deepEqual(reading.report(1), { page: 1, seconds: 7 });
});

test('the first page is reported when the chapter is left there', () => {
  const [time, reading] = clock(true, 5);
  assert.deepEqual(reading.report(3), { page: 3, seconds: 0 });
  time.now += 2000;
  assert.equal(reading.report(0), null, 'passing over it');
  assert.deepEqual(reading.report(0, true), { page: 0, seconds: 2 });
});

test('a chapter of one page is reported while open', () => {
  const [, reading] = clock(true, 1);
  assert.deepEqual(reading.report(0), { page: 0, seconds: 0 });
});
