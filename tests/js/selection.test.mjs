import assert from 'node:assert/strict';
import { test } from 'node:test';

import { Selection, nextMark, scope } from '../../src/web/static/selection.js';

const chosen = (selection) => [...selection.ids].sort((a, b) => a - b);

test('a range runs from the last serie toggled, either way', () => {
  const selection = new Selection();
  const order = [5, 3, 8, 1, 9];
  selection.toggle(8);
  selection.range(order, 9);
  assert.deepEqual(chosen(selection), [1, 8, 9]);
  selection.range(order, 5);
  assert.deepEqual(chosen(selection), [1, 3, 5, 8, 9]);
  selection.toggle(8);
  assert.deepEqual(chosen(selection), [1, 3, 5, 9]);
});

test('a range without its start toggles the serie alone', () => {
  const selection = new Selection();
  selection.range([1, 2, 3], 2);
  assert.deepEqual(chosen(selection), [2]);
});

test('what is no longer shown is no longer selected', () => {
  const selection = new Selection();
  selection.add([1, 2, 3]);
  selection.keep([3, 4, 1]);
  assert.deepEqual(chosen(selection), [1, 3]);
});

test('another library or category is another scope, a filter is not', () => {
  const series = (search) => scope('/web/series', search);
  assert.equal(series('?library=1&q=a'), series('?library=1&tag=2'));
  assert.notEqual(series('?library=1'), series('?library=2'));
  assert.notEqual(series(''), series('?library=2'));
  assert.notEqual(scope('/web/categories', '?category=1'), scope('/web/categories', '?category=2'));
});

test('a category is kept, added, removed, then kept again', () => {
  assert.equal(nextMark('keep'), 'add');
  assert.equal(nextMark('add'), 'remove');
  assert.equal(nextMark('remove'), 'keep');
});
