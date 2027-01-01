import assert from 'node:assert/strict';

import { eventually } from './support/chromium.mjs';
import { journey, signIn } from './support/journey.mjs';

const titles = '.grid .card-title';

journey('what changes on the server shows on the page open, in place', async ({ server, page }) => {
  const alpha = await server.addSerie('Alpha');
  await signIn(page);
  await page.click('.tabs a', { text: 'All series' });
  await page.at('/web/series', '.grid [data-serie]');
  await page.pushed('Connected');
  await page.mark();
  const visited = await page.evaluate(() => history.length);

  const beta = await server.addSerie('Beta', { poster: false });
  await page.reads(titles, ['Alpha', 'Beta']);
  const cover = (serie) => document.querySelector(`[data-serie="${serie}"] img`);
  await page.until(`(serie) => (${cover})(serie).complete`, beta);
  await server.addPoster(beta);
  await page.until(`(serie) => (${cover})(serie).naturalWidth > 0`, beta);

  await page.click('.grid [data-serie]', { text: 'Alpha' });
  await page.at(`/web/series/${alpha}`, '.hero');
  const chapter = await server.addChapter(alpha, 1, 5);
  await page.reads('.chapter-number', ['Ch. 1']);
  await page.reads('.actions .primary', ['Start · Ch. 1']);
  // Read on another device.
  await server.read(chapter, 1);
  await page.reads('.chapter-pages', ['p. 2 / 5']);
  await page.reads('.actions .primary', ['Continue · Ch. 1']);
  await server.rename(alpha, 'Alpha, again');
  await page.reads('.hero h1', ['Alpha, again']);
  assert.ok(await page.isMarked(), 'the page is not loaded again');
  assert.equal(await page.evaluate(() => history.length), visited + 1, 'only the serie opened is in the history');

  // The navigation is not in the content: a feature turned on loads the page again.
  await page.reads('.sidebar a[data-section="ranks"]', []);
  await server.turnOn('ranks');
  await page.reads('.sidebar a[data-section="ranks"]', ['Tier list']);
  assert.ok(!(await page.isMarked()));
  // The cover that was not there yet.
  page.allow(new RegExp(`status of 404 .*/web/series/${beta}/poster$`));
});

journey('a page whose connection drops takes it again and catches up with what it missed', async ({ server, page }) => {
  await server.addSerie('Alpha');
  await signIn(page);
  await page.click('.tabs a', { text: 'All series' });
  await page.at('/web/series', '.grid [data-serie]');
  await page.pushed('Connected');
  await page.mark();

  server.line.cut();
  await eventually(
    () => server.line.refused > 0,
    () => 'the page to try to connect again',
  );
  const beta = await server.addSerie('Beta');
  assert.deepEqual(await page.texts(titles), ['Alpha']);
  server.line.mend();
  await page.pushed('Connected', 2);
  await page.reads(titles, ['Alpha', 'Beta']);
  await server.rename(beta, 'Gamma');
  await page.reads(titles, ['Alpha', 'Gamma']);
  assert.ok(await page.isMarked(), 'the page is not loaded again');
  page.allow(/WebSocket connection to '[^']*\/web\/push' failed/);
});
