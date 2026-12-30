import assert from 'node:assert/strict';

import { eventually } from './support/chromium.mjs';
import { journey, signIn } from './support/journey.mjs';
import { WEBTOON, colourOf } from './support/server.mjs';

/// Waits for the reader to show this page, from 0, of `count`: its number, and the colour that no other page has.
async function shows(page, chapter, n, count) {
  await page.reads('[data-position]', [`${n + 1} / ${count}`]);
  await page.until(
    (colour) => {
      const [img, ...others] = document.querySelectorAll('.reader-page');
      if (!img?.complete || !img.naturalWidth || others.length > 0) return false;
      const canvas = new OffscreenCanvas(1, 1).getContext('2d');
      canvas.drawImage(img, 0, 0, 1, 1);
      return canvas.getImageData(0, 0, 1, 1).data.slice(0, 3).join() === colour;
    },
    colourOf(chapter, n).join(),
  );
}

journey('the reader opens where the user stopped, goes on and records it', async ({ server, page }) => {
  const serie = await server.addSerie('Alpha');
  const [first, second] = [await server.addChapter(serie, 1, 5), await server.addChapter(serie, 2, 3)];
  await server.read(first, 2);
  await signIn(page, `/web/series/${serie}`);
  await page.mark();
  await page.click('.actions .primary', { text: 'Continue' });
  await page.at(`/web/chapters/${first}`, '.reader.rtl .reader-stage.paged');
  await shows(page, 1, 2, 5);

  // A book goes to the left.
  await page.press('ArrowLeft');
  await shows(page, 1, 3, 5);
  await page.press('ArrowRight');
  await shows(page, 1, 2, 5);
  await page.click('[data-stage]', { at: [0.1, 0.5] });
  await shows(page, 1, 3, 5);
  await server.recorded(serie, first, 3);
  await page.click('[data-stage]');
  await page.until(() => document.querySelector('.reader.bare'));
  assert.ok(!(await page.evaluate(() => document.querySelector('.reader-bar').checkVisibility())));
  await page.click('[data-stage]');
  await page.until(() => !document.querySelector('.reader.bare'));

  await page.press('End');
  await shows(page, 1, 4, 5);
  await page.press('ArrowLeft');
  await page.at(`/web/chapters/${second}`, '.reader.rtl .reader-stage.paged');
  await shows(page, 2, 0, 3);
  // Told as the chapter was left.
  await server.recorded(serie, first, 4);

  await page.press('ArrowLeft');
  await shows(page, 2, 1, 3);
  await server.recorded(serie, second, 1);
  assert.ok(await page.isMarked(), 'one chapter leads to the next without a load');
  await page.reload();
  await page.at(`/web/chapters/${second}`, '.reader.rtl');
  await shows(page, 2, 1, 3);

  await page.click('.reader-bar a', { text: 'Back' });
  await page.at(`/web/series/${serie}`, '#chapters');
  await page.reads('.chapters li.read .chapter-number', ['Ch. 1']);
  await page.reads('.chapter-pages.started', ['p. 2 / 3']);
});

journey('a page refused is asked for when the server said, one that fails is passed', async ({ server, page }) => {
  const serie = await server.addSerie('Alpha');
  const chapter = await server.addChapter(serie, 1, 4);
  await signIn(page);
  const asked = [];
  await page.intercept('*/pages/*', (path) => {
    if (path.endsWith('/pages/2')) return { status: 404 };
    if (!path.endsWith('/pages/0')) return null;
    asked.push(performance.now());
    return asked.length === 1 ? { status: 429, headers: { 'Retry-After': '1' } } : null;
  });

  await page.goto(`/web/chapters/${chapter}`);
  await shows(page, 1, 0, 4);
  assert.equal(asked.length, 2);
  // Timers may be a little early.
  assert.ok(asked[1] - asked[0] > 950, `asked again after ${asked[1] - asked[0]} ms`);

  await page.press('ArrowLeft');
  await shows(page, 1, 1, 4);
  await page.press('ArrowLeft');
  await page.until(() => document.querySelector('.reader-page.failed')?.alt === 'This page could not be loaded.');
  await page.press('ArrowLeft');
  await shows(page, 1, 3, 4);
  page.allow(/status of 429 .*\/pages\/0$/, /status of 404 .*\/pages\/2$/);
});

journey('a strip asks only for the pages in sight, and the mode chosen is kept', async ({ server, page }) => {
  const serie = await server.addSerie('Alpha');
  const first = await server.addChapter(serie, 1, 30, WEBTOON);
  const second = await server.addChapter(serie, 2, 3, WEBTOON);
  await signIn(page, `/web/chapters/${first}`);
  await page.until(() => document.querySelector('.reader-stage.strip .reader-page')?.naturalWidth > 0);
  await page.reads('[data-position]', ['1 / 30']);
  await page.wheel(2000);
  await page.reads('[data-position]', ['2 / 30']);

  await page.evaluate(() => {
    const stage = document.querySelector('[data-stage]');
    stage.scrollTop = stage.scrollHeight;
  });
  await page.reads('[data-position]', ['30 / 30']);
  await page.until(() => [...document.querySelectorAll('.reader-page')].at(-1).naturalWidth > 0);
  assert.ok(!page.requests.includes(`/web/chapters/${first}/pages/15`), 'the pages passed over are not asked for');
  await page.click('.reader-next');
  await page.at(`/web/chapters/${second}`, '.reader-stage.strip');
  await server.recorded(serie, first, 29);

  await page.click('.reader-controls summary');
  await page.click('.reader-controls .option', { text: 'Paged, left to right' });
  await page.at(`/web/chapters/${second}`, '.reader-stage.paged');
  // The keys are those of the pages again, not of the list of modes.
  await eventually(() => page.evaluate(() => document.activeElement === document.body));
  await page.press('ArrowRight');
  await shows(page, 2, 1, 3);
  await page.goto(`/web/chapters/${first}`);
  await page.at(`/web/chapters/${first}`, '.reader:not(.rtl) .reader-stage.paged');
  await page.reads('.reader-controls [data-shown]', ['Paged, left to right']);
});
