import assert from 'node:assert/strict';

import { eventually } from './support/chromium.mjs';
import { journey, signIn } from './support/journey.mjs';

/// The ranks of the scale, by name.
async function scale(server) {
  await server.turnOn('ranks');
  const ranks = await server.asReader('GET', '/api/ranks');
  return Object.fromEntries(ranks.map(({ name, id }) => [name, id]));
}

/// Waits for the server to have these ranks of the reader, `[serie, rank]` each.
function stored(server, expected) {
  return eventually(async () => {
    const given = await server.asReader('GET', '/api/me/ranks');
    return JSON.stringify(given.map(({ serieId, rankId }) => [serieId, rankId])) === JSON.stringify(expected);
  });
}

const tier = (id) => `[data-tier="${id}"]`;
const under = (id) => `${tier(id)} .card-title`;

journey('a serie is rated from its page, and its rank dropped', async ({ server, page }) => {
  const ranks = await scale(server);
  const serie = await server.addSerie('Alpha');
  await signIn(page, `/web/series/${serie}`);
  await page.mark();
  await page.reads('[data-rate]', ['Rate']);
  await page.click('[data-rate]');
  assert.deepEqual(
    await page.evaluate(() => [
      document.querySelector('[data-no-rank]').checkVisibility(),
      document.querySelector('[data-rank-apply]').disabled,
    ]),
    [false, true],
    'no rank to drop, none chosen yet',
  );
  await page.click('dialog[open] .choice', { text: 'A' });
  await page.click('dialog[open] [data-rank-apply]');
  await page.reads('[data-rate]', ['A']);
  await stored(server, [[serie, ranks.A]]);
  await page.at(`/web/series/${serie}`, '[data-rate]');

  await page.click('[data-rate]');
  assert.equal(await page.evaluate(() => document.querySelector('dialog[open] input:checked').value), String(ranks.A));
  await page.click('dialog[open] [data-no-rank]');
  await page.click('dialog[open] [data-rank-apply]');
  await page.reads('[data-rate]', ['Rate']);
  await stored(server, []);
  assert.ok(await page.isMarked(), 'the page is loaded once');
});

journey('posters are dragged from a rank to another in the tier list', async ({ server, page }) => {
  const ranks = await scale(server);
  const [alpha, beta, gamma] = [
    await server.addSerie('Alpha'),
    await server.addSerie('Beta'),
    await server.addSerie('Gamma'),
  ];
  await signIn(page);
  await page.click('.sidebar a', { text: 'Tier list' });
  await page.at('/web/ranks', '[data-tiers]');
  await page.pushed('Connected');
  await page.mark();
  await page.reads(under(''), ['Alpha', 'Beta', 'Gamma']);
  assert.ok(
    await page.evaluate(() => document.documentElement.scrollHeight <= innerHeight),
    'the lists scroll, not the page',
  );

  await page.drag('.tier-card', 'Gamma', tier(ranks.SSS));
  await page.drag('.tier-card', 'Alpha', tier(ranks.SSS));
  // By title, whichever came first.
  await page.reads(under(ranks.SSS), ['Alpha', 'Gamma']);
  await page.reads(under(''), ['Beta']);
  await stored(server, [
    [alpha, ranks.SSS],
    [gamma, ranks.SSS],
  ]);
  await page.drag('.tier-card', 'Gamma', tier(''));
  await page.reads(under(''), ['Beta', 'Gamma']);
  await stored(server, [[alpha, ranks.SSS]]);
  assert.equal(await page.evaluate(() => location.pathname), '/web/ranks', 'a drag opens no serie');

  // Nothing is swapped under a drag; Escape gives it up.
  await page.until(() => !document.querySelector('[data-busy]'));
  await page.drag('.tier-card', 'Beta', tier(ranks.SSS), { release: false });
  await page.reads('.tier-ghost .card-title', ['Beta']);
  await server.rename(beta, 'Beta, again');
  await page.pushed('SerieUpdated');
  await new Promise((done) => setTimeout(done, 600));
  await page.reads(under(''), ['Beta', 'Gamma']);
  await page.press('Escape');
  await page.reads('.tier-ghost', []);
  await page.reads(under(''), ['Beta, again', 'Gamma']);

  await page.intercept('*/web/series/batch/rank', () => ({ status: 400 }));
  await page.drag('.tier-card', 'Beta', tier(ranks.SSS));
  await page.reads('[data-rank-message]', ['Something went wrong.']);
  await page.reads(under(''), ['Beta, again', 'Gamma']);
  await page.reported(/status of 400/);
  page.allow(/status of 400 .*batch\/rank$/);

  await page.click('.tier-card', { text: 'Alpha' });
  await page.at(`/web/series/${alpha}`, '.hero');
  assert.ok(await page.isMarked(), 'the page is loaded once');
});

journey('a poster held with a finger is given a rank', { phone: true }, async ({ server, page }) => {
  const ranks = await scale(server);
  const serie = await server.addSerie('Alpha');
  await signIn(page, '/web/ranks');
  await page.reads(under(''), ['Alpha']);
  await page.hold('.tier-card', 'Alpha', 'dialog[open]');
  await page.reads('dialog[open] [data-rank-serie]', ['Alpha']);
  await page.click('dialog[open] .choice', { text: 'SSS' });
  await page.click('dialog[open] [data-rank-apply]');
  await page.reads(under(ranks.SSS), ['Alpha']);
  await stored(server, [[serie, ranks.SSS]]);
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  await page.until(() => !document.querySelector('[data-busy]'));
  await page.click('.tier-card', { text: 'Alpha' });
  await page.at(`/web/series/${serie}`, '.hero');
});
