import assert from 'node:assert/strict';

import { journey, signIn } from './support/journey.mjs';

/// Nothing is wider than the screen, and the bar is at its bottom with this entry marked.
async function fits(page, entry) {
  await page.reads('.bottom-bar [aria-current]', [entry]);
  assert.deepEqual(
    await page.evaluate(() => ({
      sideways: document.documentElement.scrollWidth > innerWidth,
      sidebar: document.querySelector('.sidebar').checkVisibility(),
      bar: Math.round(document.querySelector('.bottom-bar').getBoundingClientRect().bottom) === innerHeight,
    })),
    { sideways: false, sidebar: false, bar: true },
  );
}

journey('a phone has its bar at the bottom and a reader for fingers', { phone: true }, async ({ server, page }) => {
  const serie = await server.addSerie('Alpha');
  const [first, second] = [await server.addChapter(serie, 1, 5), await server.addChapter(serie, 2, 3)];
  await signIn(page);
  await fits(page, 'Home');
  await page.click('.bottom-bar a', { text: 'More' });
  await page.at('/web/more', '.more-links');
  await fits(page, 'More');
  await page.click('.more-links a', { text: 'Statistics' });
  await page.at('/web/stats', 'h1');
  await fits(page, 'More');
  await page.click('.bottom-bar a', { text: 'Home' });
  await page.at('/web', '[data-row] [data-serie]');
  await fits(page, 'Home');

  await page.click('[data-row] [data-serie]', { text: 'Alpha' });
  await page.at(`/web/series/${serie}`, '.actions .primary');
  await fits(page, 'Home');
  await page.click('.actions .primary', { text: 'Start' });
  await page.at(`/web/chapters/${first}`, '.reader.rtl .reader-stage.paged');
  await page.reads('[data-position]', ['1 / 5']);
  assert.ok(
    await page.evaluate(() => {
      const box = (part) => document.querySelector(part).getBoundingClientRect();
      const [stage, controls] = [box('.reader-stage'), box('.reader-controls')];
      return controls.top >= stage.bottom && Math.round(controls.bottom) <= innerHeight && controls.right <= innerWidth;
    }),
    'the controls are under the pages, on the screen',
  );

  await page.click('[data-stage]');
  await page.until(() => document.querySelector('.reader.bare'));
  await page.click('[data-stage]');
  await page.until(() => !document.querySelector('.reader.bare'));
  // A book goes to the left, the slider too: its end is there.
  await page.click('[data-slider]', { at: [0.02, 0.5] });
  await page.reads('[data-position]', ['5 / 5']);
  await page.click('[data-stage]', { at: [0.1, 0.5] });
  await page.at(`/web/chapters/${second}`, '.reader.rtl .reader-stage.paged');
  await page.reads('[data-position]', ['1 / 3']);
  await server.recorded(serie, first, 4);
  await page.click('[data-stage]', { at: [0.1, 0.5] });
  await page.reads('[data-position]', ['2 / 3']);
  await page.swipe('[data-stage]', [0.8, 0.5], [0.2, 0.5]);
  await page.reads('[data-position]', ['1 / 3']);
});

// Shows a bug: Chromium takes a swipe to the right for its own gesture, Back, as nothing on the stage of the paged
// modes tells it not to (`touch-action`).
const goesBack = { phone: true, todo: 'a swipe to the right also goes back in the history' };
journey('a swipe to the right turns the page and stays in the reader', goesBack, async ({ server, page }) => {
  const serie = await server.addSerie('Alpha');
  const chapter = await server.addChapter(serie, 1, 5);
  await signIn(page, `/web/series/${serie}`);
  await page.click('.actions .primary');
  await page.at(`/web/chapters/${chapter}`, '.reader.rtl .reader-stage.paged');
  await page.reads('[data-position]', ['1 / 5']);
  await page.swipe('[data-stage]', [0.2, 0.5], [0.8, 0.5]);
  await page.reads('[data-position]', ['2 / 5']);
  await page.swipe('[data-stage]', [0.2, 0.5], [0.8, 0.5]);
  await page.reads('[data-position]', ['3 / 5']);
});
