// A journey is a test with a server and a page of its own, that fails on anything that went wrong in the page.
import assert from 'node:assert/strict';
import { after, test } from 'node:test';

import { Browser, findBrowser } from './chromium.mjs';
import { PASSWORD, Server, missingServer } from './server.mjs';

const path = findBrowser();
const missing = missingServer() ?? (path ? null : 'no Chromium nor Chrome in the PATH, nor in MANAX_BROWSER');
// Skipped where there is nothing to run, but not on the CI, which would pass without a test.
if (missing && process.env.CI) throw new Error(missing);

let browser = null;
after(() => browser?.close());

export function journey(name, options, run = options) {
  const { phone = false, todo } = run === options ? {} : options;
  test(name, { skip: missing ?? false, todo, timeout: 120_000 }, async (context) => {
    browser ??= await Browser.launch(path);
    const server = await Server.start();
    let page = null;
    try {
      page = await browser.open(server.origin, { phone });
      await run({ server, page });
      assert.deepEqual(page.problems, []);
    } catch (error) {
      context.diagnostic(`Problems in the page: ${JSON.stringify(page?.problems)}`);
      context.diagnostic(`End of the log of the server:\n${server.log}`);
      throw error;
    } finally {
      await page?.close();
      await server.stop();
    }
  });
}

/// Through the form, which leads to the page asked for.
export async function signIn(page, to = '/web') {
  await page.goto(to);
  await page.at('/web/login', '#username');
  await page.type('#username', 'reader');
  await page.type('#password', PASSWORD);
  await page.click('.sign-in button');
  await page.at(to, 'body.app');
}
