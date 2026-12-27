import assert from 'node:assert/strict';
import { test } from 'node:test';

import { FilterMemory } from '../../src/web/static/filters.js';

function individual() {
  const memory = new FilterMemory();
  memory.share(false);
  return memory;
}

test('shared, every library opens with the filters of the last list shown', () => {
  const memory = new FilterMemory();
  assert.equal(memory.complete('?library=3'), null);
  memory.shown('?sort=updated&order=desc&q=salt+iron&library=3&tag=1&tag=2&page=2');
  assert.equal(memory.complete('?library=4'), '?library=4&sort=updated&order=desc&q=salt+iron&tag=1&tag=2');
  assert.equal(memory.complete(''), '?sort=updated&order=desc&q=salt+iron&tag=1&tag=2');
});

test('individual, a library finds its own filters again', () => {
  const memory = individual();
  memory.shown('?library=3&sort=name&order=asc&q=salt');
  assert.equal(memory.complete('?library=4'), null);
  memory.shown('?library=4');
  assert.equal(memory.complete('?library=3'), '?library=3&sort=name&order=asc&q=salt');
  assert.equal(memory.complete(''), null, 'all series are a library of their own');
});

test('a link with filters keeps them alone, with the order remembered unless it names one', () => {
  const memory = new FilterMemory();
  memory.shown('?sort=chapters&order=desc&q=salt&tag=1');
  assert.equal(memory.complete('?tag=9'), '?tag=9&sort=chapters&order=desc');
  assert.equal(memory.complete('?tag=9&sort=name&order=asc'), null);
  memory.shown('?tag=9&sort=chapters&order=desc');
  assert.equal(memory.complete('?library=3'), '?library=3&tag=9&sort=chapters&order=desc');
});

test('a completed address is not completed again', () => {
  const memory = new FilterMemory();
  memory.shown('?tag=9');
  const search = memory.complete('?library=3');
  assert.equal(search, '?library=3&tag=9');
  assert.equal(memory.complete(search), null);
});

test('the filters carry over when the setting changes', () => {
  const memory = individual();
  memory.shown('?library=3&sort=name&q=salt');
  memory.shown('?library=4&sort=name&q=iron');
  memory.share(true);
  assert.equal(memory.complete('?library=3'), '?library=3&sort=name&q=iron', 'those of the last library shown');
  memory.share(false);
  assert.equal(memory.complete('?library=5'), '?library=5&sort=name&q=iron');
  memory.shown('?library=5&sort=name');
  assert.equal(memory.complete('?library=3'), '?library=3&sort=name&q=iron');
});

test('what is saved is restored, and anything else is nothing remembered', () => {
  const memory = individual();
  memory.shown('?library=3&sort=name&q=salt');
  const restored = new FilterMemory(JSON.parse(JSON.stringify(memory.save())));
  assert.equal(restored.shared, false);
  assert.equal(restored.complete('?library=3'), '?library=3&sort=name&q=salt');
  for (const broken of [null, {}, 3, { base: 4, own: 'x', last: [] }]) {
    assert.equal(new FilterMemory(broken).complete('?library=3'), null);
  }
});

test('the categories are told apart by their own name, the first standing for an address without any', () => {
  const memory = new FilterMemory(null, 'category');
  memory.share(false);
  memory.shown('?sort=name&order=asc&q=salt', '7');
  assert.equal(memory.complete('?category=7'), '?category=7&sort=name&order=asc&q=salt');
  assert.equal(memory.complete('?category=8'), null);
  memory.shown('?category=8&sort=name&q=iron', '7');
  assert.equal(memory.complete(''), '?sort=name&order=asc&q=salt');
  const restored = new FilterMemory(JSON.parse(JSON.stringify(memory.save())), 'category');
  assert.equal(restored.complete(''), '?sort=name&order=asc&q=salt');
});
