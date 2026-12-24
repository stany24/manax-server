import assert from 'node:assert/strict';
import { test } from 'node:test';

import { Pager } from '../../src/web/static/pager.js';

const LAYOUT = { auto: 'rtl', spreads: [[0], [1, 2], [3], [4, 5]] };

function pager(choice, start = 0) {
  const pages = new Pager(6, start, choice);
  pages.lay(LAYOUT);
  return pages;
}

test('until the layout is known each page is alone in a strip', () => {
  const pages = new Pager(6, 2, 'auto');
  assert.equal(pages.mode, 'strip');
  pages.lay(LAYOUT);
  assert.equal(pages.mode, 'rtl');
  assert.deepEqual(pages.view, [2]);
});

test('an unknown mode is auto', () => {
  assert.equal(pager('sideways').choice, 'auto');
});

test('a chapter opens within its pages', () => {
  assert.equal(new Pager(6, 99, 'ltr').page, 5);
  assert.equal(new Pager(6, -1, 'ltr').page, 0);
  assert.equal(new Pager(6, NaN, 'ltr').page, 0);
  const empty = new Pager(0, 0, 'ltr');
  assert.equal(empty.view, undefined);
  assert.equal(empty.turn(1), 'end');
});

test('a pair is reached by its last page, and drawn in the direction it is read', () => {
  const left = pager('double', 2);
  assert.deepEqual([left.page, left.reached, left.position], [1, 2, '2–3 / 6']);
  assert.deepEqual(left.shown, [1, 2]);
  assert.deepEqual(pager('double-rtl', 2).shown, [2, 1]);
});

test('turning stops at the first page and tells the end', () => {
  const pages = pager('double');
  assert.equal(pages.turn(-1), null);
  assert.equal(pages.turn(1), 'turned');
  assert.deepEqual(pages.view, [1, 2]);
  pages.show(pages.views.length - 1);
  assert.equal(pages.turn(1), 'end');
  assert.deepEqual(pages.view, [4, 5]);
});

test('changing the mode keeps the page', () => {
  const pages = pager('ltr', 4);
  pages.choose('double');
  assert.deepEqual(pages.view, [4, 5]);
  pages.choose('strip');
  assert.equal(pages.page, 4);
  assert.equal(pages.turn(1), null);
});

test('a strip moves by scrolling', () => {
  const pages = pager('strip');
  assert.equal(pages.scrolled(0), false);
  assert.equal(pages.scrolled(3), true);
  assert.equal(pages.position, '4 / 6');
});

test('the pages ahead are loaded, and the ones just behind', () => {
  const pages = pager('double', 1);
  assert.deepEqual(pages.around(3), [3, 0, 4, 5]);
});

test('left is forward when read from right to left', () => {
  const [left, right] = [pager('ltr'), pager('rtl')];
  assert.deepEqual([left.key('ArrowLeft'), left.key('ArrowRight')], [-1, 1]);
  assert.deepEqual([right.key('ArrowLeft'), right.key('ArrowRight')], [1, -1]);
  assert.deepEqual([left.tap(0.1), left.tap(0.5), left.tap(0.9)], [-1, null, 1]);
  assert.deepEqual([right.tap(0.1), right.tap(0.5), right.tap(0.9)], [1, null, -1]);
  // The finger goes the other way: to the left for what is on the right.
  assert.deepEqual([left.swipe(-80, 0), left.swipe(80, 0)], [1, -1]);
  assert.deepEqual([right.swipe(-80, 0), right.swipe(80, 0)], [-1, 1]);
});

test('a short or steep move is no swipe', () => {
  assert.equal(pager('ltr').swipe(-49, 0), null);
  assert.equal(pager('ltr').swipe(-60, 50), null);
});

test('the other keys go the way of the reading whatever its direction', () => {
  for (const mode of ['ltr', 'rtl', 'double-rtl']) {
    const pages = pager(mode);
    for (const key of ['ArrowDown', 'PageDown', 'Enter', ' ']) assert.equal(pages.key(key, false), 1, key);
    for (const key of ['ArrowUp', 'PageUp']) assert.equal(pages.key(key, false), -1, key);
    assert.equal(pages.key(' ', true), -1);
    assert.equal(pages.key('Home'), 'first');
    assert.equal(pages.key('End'), 'last');
    assert.equal(pages.key('a'), null);
  }
});

test('a jump shows the view that holds the page', () => {
  const paired = pager('double');
  paired.jump(5);
  assert.deepEqual([paired.view, paired.page, paired.reached], [[4, 5], 4, 5]);
  const single = pager('rtl', 4);
  single.jump(1);
  assert.deepEqual([single.view, single.page], [[1], 1]);
});

test('a strip leaves keys, taps and swipes to the browser', () => {
  const pages = pager('strip');
  assert.deepEqual([pages.key('ArrowDown'), pages.tap(0.1), pages.swipe(-80, 0)], [null, null, null]);
});
