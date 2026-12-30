import assert from 'node:assert/strict';

import { CTRL, SHIFT, eventually } from './support/chromium.mjs';
import { journey, signIn } from './support/journey.mjs';

const titles = '.grid .card-title';
const named = (from, to) =>
  Array.from({ length: to - from + 1 }, (_, index) => `Serie ${String(from + index).padStart(2, '0')}`);

// Shows a bug, harmless on screen: series_results.html always sends the count of the tags chosen, which filters.html only
// has a place for when there are tags.
const NO_TAGS = /htmx:oobErrorNoTarget, #tag-count$/;

async function addSeries(server, names) {
  const ids = [];
  for (const name of names) ids.push(await server.addSerie(name));
  return ids;
}

journey('a long list comes as it is scrolled, stays as long, is searched and sorted', async ({ server, page }) => {
  const names = named(1, 72);
  const ids = await addSeries(server, names);
  await signIn(page);
  await page.click('.tabs a', { text: 'All series' });
  await page.at('/web/series', '.grid [data-serie]');
  await page.pushed('Connected');
  await page.mark();
  assert.ok((await page.texts(titles)).length < names.length, 'the list does not come whole');
  await eventually(async () => {
    await page.wheel(1000);
    return (await page.texts(titles)).length >= names.length;
  });
  await page.reads(titles, names);
  await page.reads('.grid .more', []);
  assert.equal(await page.evaluate(() => location.search), '');

  await server.rename(ids.at(-1), 'Serie 72, again');
  await page.reads(titles, [...names.slice(0, -1), 'Serie 72, again']);
  assert.ok((await page.evaluate(() => scrollY)) > 0, 'the list stays where it was scrolled');

  await page.type('.filters [name="q"]', 'Serie 3');
  await page.reads(titles, named(30, 39));
  await page.at('/web/series', '.summary');
  assert.deepEqual(
    await page.evaluate(() => [new URLSearchParams(location.search).get('q'), document.activeElement.value]),
    ['Serie 3', 'Serie 3'],
  );
  await page.click('.filters summary[title="Order"]');
  await page.click('.filters .option', { text: 'Descending' });
  await page.reads(titles, named(30, 39).reverse());
  await page.until(() => !document.querySelector('.filters details[open]'));

  // The filters of the list are remembered, by a link that names none.
  await page.click('.brand');
  await page.at('/web', '[data-featured]');
  await page.click('.tabs a', { text: 'All series' });
  await page.at('/web/series', '.grid [data-serie]');
  await page.reads(titles, named(30, 39).reverse());
  await page.reads('.filters summary[title="Order"] [data-shown]', ['Descending']);
  assert.equal(await page.evaluate(() => document.querySelector('.filters [name="q"]').value), 'Serie 3');
  assert.ok(await page.isMarked(), 'the page is loaded once');
  page.allow(NO_TAGS);
});

journey('series selected are marked as read and put in a new category', async ({ server, page }) => {
  const ids = await addSeries(server, named(1, 30));
  const picked = ids.slice(0, 3);
  for (const id of picked) await server.addChapter(id, 1, 1);
  await signIn(page);
  await page.click('.tabs a', { text: 'All series' });
  await page.at('/web/series', '.grid [data-serie]');
  await page.pushed('Connected');
  await page.mark();

  await page.click('.grid [data-serie]', { text: 'Serie 01', modifiers: CTRL });
  await page.reads('[data-select-count]', ['1']);
  await page.click('.grid [data-serie]', { text: 'Serie 03', modifiers: SHIFT });
  await page.reads('[data-select-count]', ['3']);
  await page.reads('.poster-card.selected .card-title', named(1, 3));

  await page.click('[data-open="read"]');
  await page.click('dialog[open] [data-apply="read"]');
  await page.until(() => document.querySelectorAll('.cover-check').length === 3);
  for (const id of picked) assert.equal((await server.asReader('GET', `/api/series/${id}/reads`)).length, 1);
  await page.reads('.poster-card.selected .card-title', named(1, 3));
  // The marks are pushed to the page too, which is then asked for once more: not under the dialog opened next.
  await eventually(() => page.refreshes > 0);
  await page.at('/web/series', '[data-select-all]');

  await page.click('[data-open="categories"]');
  await page.type('dialog[open] [data-new-category]', 'Favourites');
  await page.press('Enter');
  const categories = await eventually(async () => {
    const found = await server.asReader('GET', '/api/me/categories');
    return found.length > 0 && found[0].serieIds.length > 0 && found;
  });
  assert.deepEqual(
    categories.map(({ name, serieIds }) => [name, serieIds.toSorted((a, b) => a - b)]),
    [['Favourites', picked]],
  );
  // The dialog offers it once the page followed.
  await page.reads('[data-dialog="categories"] .choice', ['Favourites']);
  await page.at('/web/series', '[data-select-all]');

  await page.click('[data-select-all]');
  await page.reads('[data-select-count]', ['30']);
  // What a filter hides is no longer selected.
  await page.type('.filters [name="q"]', 'Serie 2');
  await page.reads(titles, named(20, 29));
  await page.reads('[data-select-count]', ['10']);
  await page.click('[data-select-done]');
  await page.reads('.poster-card.selected', []);
  await page.click('.grid [data-serie]', { text: 'Serie 25' });
  await page.at(`/web/series/${ids[24]}`, '.hero');
  assert.ok(await page.isMarked(), 'the page is loaded once');
  page.allow(NO_TAGS);
});

// Shows a bug: `refresh` of select.js asks for the page from the body, whose `hx-push-url` adds the same address again.
const twice = { todo: 'the list is in the history once more after each action' };
journey('an action on the series selected leaves the history as it was', twice, async ({ server, page }) => {
  const serie = await server.addSerie('Alpha');
  await server.addChapter(serie, 1, 1);
  await signIn(page);
  await page.click('.tabs a', { text: 'All series' });
  await page.at('/web/series', '.grid [data-serie]');
  const visited = await page.evaluate(() => history.length);
  await page.click('.grid [data-serie]', { modifiers: CTRL });
  await page.click('[data-open="read"]');
  await page.click('dialog[open] [data-apply="read"]');
  await page.until(() => document.querySelector('.cover-check'));
  await page.at('/web/series', '.grid [data-serie]');
  assert.equal(await page.evaluate(() => history.length), visited);
});
