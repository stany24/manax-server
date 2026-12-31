import assert from 'node:assert/strict';

import { journey, signIn } from './support/journey.mjs';
import { PASSWORD } from './support/server.mjs';

/// Layout and content, once each, with the entry of the navigation marked: not a fragment alone, nor a page in a page.
async function isWhole(page, entry) {
  await page.reads('.sidebar [data-section][aria-current]', [entry]);
  const counted = () => ['.sidebar', '#content', '#live', 'h1'].map((part) => document.querySelectorAll(part).length);
  assert.deepEqual(await page.evaluate(counted), [1, 1, 1, 1]);
}

journey('a user signs in, goes through the pages, back and forward, and signs out', async ({ server, page }) => {
  const alpha = await server.addSerie('Alpha');
  const beta = await server.addSerie('Beta');
  await server.addChapter(alpha, 1, 2);
  await signIn(page, `/web/series/${beta}`);
  await page.reads('.hero h1', ['Beta']);

  await page.mark();
  await page.click('.brand');
  // Its sections each come on their own.
  await page.at('/web', '[data-row] [data-serie]');
  await page.reads('[data-row] .card-title', ['Alpha']);
  await page.click('.tabs a', { text: 'All series' });
  await page.at('/web/series', '.grid [data-serie]');
  await page.click('.grid [data-serie]', { text: 'Alpha' });
  await page.at(`/web/series/${alpha}`, '.hero');
  await page.click('.sidebar a', { text: 'History' });
  await page.at('/web/history', 'h1');
  await isWhole(page, 'History');
  assert.ok(await page.isMarked(), 'the links swap the content, the page is loaded once');
  assert.match(await page.evaluate(() => document.title), /^History/);

  await page.go(-1);
  await page.at(`/web/series/${alpha}`, '.hero');
  await isWhole(page, 'Home');
  assert.equal(await page.evaluate(() => document.title), 'Alpha · Manax');
  await page.go(-1);
  await page.at('/web/series', '.grid [data-serie]');
  await page.reads('.grid .card-title', ['Alpha', 'Beta']);
  await isWhole(page, 'Home');
  await page.go(-1);
  await page.at('/web', '[data-row] [data-serie]');
  await isWhole(page, 'Home');
  await page.go(1);
  await page.at('/web/series', '.grid [data-serie]');
  await page.mark();
  await page.click('.grid [data-serie]', { text: 'Beta' });
  await page.at(`/web/series/${beta}`, '.hero');
  assert.ok(await page.isMarked(), 'the links of a page gone back to swap the content too');

  await page.click('.account summary');
  await page.click('.signout button');
  await page.at('/web/login', '#username');
  await page.go(-1);
  // Asked of the server again, not shown from a copy.
  await page.until(() => location.pathname === '/web/login' && location.search.startsWith('?next='));
  await page.at('/web/login', '#username');
});

journey('a page on its way shows its placeholder, one that never comes the page left', async ({ server, page }) => {
  await server.addSerie('Alpha');
  await signIn(page);
  let lose = null;
  await page.intercept('*/web/history', () => new Promise((resolve) => (lose = () => resolve('fail'))));
  const waiting = () =>
    page.until(
      () =>
        document.getElementById('content').hidden &&
        document.getElementById('placeholder').childElementCount > 0 &&
        document.querySelector('.sidebar [data-section][aria-current]').textContent === 'History',
    );

  await page.click('.sidebar a', { text: 'History' });
  await waiting();
  lose();
  await page.until(() => !document.getElementById('content').hidden && document.getElementById('placeholder').hidden);
  await page.at('/web', '[data-featured]');
  await isWhole(page, 'Home');

  // The last link clicked wins over one still on its way.
  await page.click('.sidebar a', { text: 'History' });
  await waiting();
  await page.click('.sidebar a', { text: 'Statistics' });
  await page.at('/web/stats', 'h1');
  await isWhole(page, 'Statistics');
  assert.ok(await page.evaluate(() => document.getElementById('placeholder').hidden));
  lose();
  page.allow(/htmx:(afterRequest|sendError|sendAbort)/, /ERR_FAILED .*\/web\/history$/);
});

journey('what goes wrong in a page is seen by the journeys', async ({ page }) => {
  await signIn(page);
  assert.deepEqual(page.problems, []);
  await page.evaluate(() => {
    document.body.append(Object.assign(document.createElement('style'), { textContent: 'body { color: red }' }));
    document.body.append(Object.assign(document.createElement('img'), { src: '/web/nothing.png' }));
    setTimeout(() => {
      throw new Error('thrown by the test');
    });
  });
  const expected = [
    /Content Security Policy/,
    /status of 404 .*\/web\/nothing\.png$/,
    /^Uncaught: Error: thrown by the test/,
  ];
  for (const pattern of expected) await page.reported(pattern);
  page.allow(...expected);
});

journey('the account tab tells what a new password lacks, then changes it', async ({ page }) => {
  const isOff = () => page.evaluate(() => document.querySelector('[data-password-form] button').disabled);
  await signIn(page, '/web/settings');
  await page.click('.tabs a', { text: 'Account' });
  await page.at('/web/settings', '[data-password-form]');
  await page.type('#current-password', PASSWORD);
  await page.type('#new-password', 'another');
  await page.reads('.password-rules .met', ['A lowercase letter']);
  await page.type('#new-password', '-Horse-2');
  await page.type('#confirm-password', 'another');
  await page.until(() => !document.querySelector('[data-mismatch]').hidden);
  assert.equal(await isOff(), true);
  await page.type('#confirm-password', '-Horse-2');
  await page.until(() => document.querySelector('[data-mismatch]').hidden);
  assert.equal(await isOff(), false);
  await page.click('[data-password-form] button');
  await page.at('/web/settings', '.success');
  await page.reads('.success', ['Password changed.']);
});
