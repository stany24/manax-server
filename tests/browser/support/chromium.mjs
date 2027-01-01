// A Chromium of its own, driven over the DevTools protocol through a pipe: no port, no package. Every page has its own
// cookies and storage, and keeps what went wrong in it (`problems`).
import { spawn } from 'node:child_process';
import { accessSync, constants, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { delimiter, join } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';

const NAMES = ['google-chrome', 'google-chrome-stable', 'chromium', 'chromium-browser'];
const TIMEOUT = 15_000;
const EVERY = 50;

const DESKTOP = { width: 1280, height: 800, deviceScaleFactor: 1, mobile: false };
const PHONE = { width: 390, height: 844, deviceScaleFactor: 1, mobile: true };

export const CTRL = 2;
export const SHIFT = 8;

const KEYS = { ArrowLeft: 37, ArrowRight: 39, End: 35, Enter: 13, Escape: 27 };

/// The browser `MANAX_BROWSER` names, else the first of the usual ones in the `PATH`; null for none.
export function findBrowser() {
  const folders = (process.env.PATH ?? '').split(delimiter).filter(Boolean);
  const paths = process.env.MANAX_BROWSER
    ? [process.env.MANAX_BROWSER]
    : NAMES.flatMap((name) => folders.map((folder) => join(folder, name)));
  return (
    paths.find((path) => {
      try {
        accessSync(path, constants.X_OK);
        return true;
      } catch {
        return false;
      }
    }) ?? null
  );
}

/// What `ask` answers once it is truthy. Fails with `describe()` when it is not in time.
export async function eventually(ask, describe = () => String(ask)) {
  const end = performance.now() + TIMEOUT;
  let last;
  while (performance.now() < end) {
    try {
      last = await ask();
      if (last) return last;
    } catch (error) {
      // The page may be on its way to another one.
      last = error;
    }
    await sleep(EVERY);
  }
  const found = last instanceof Error ? last.message : JSON.stringify(last);
  throw new Error(`Not in ${TIMEOUT} ms: ${await describe()}\nLast: ${found}`);
}

export class Browser {
  #child;
  #profile;
  #exited;
  #kill;
  #next = 1;
  #waiting = new Map();
  #pages = new Map();

  static async launch(path) {
    const browser = new Browser();
    browser.#start(path);
    await browser.send('Browser.getVersion');
    return browser;
  }

  #start(path) {
    this.#profile = mkdtempSync(join(tmpdir(), 'manax-browser-'));
    const flags = [
      '--headless=new',
      '--remote-debugging-pipe',
      `--user-data-dir=${join(this.#profile, 'profile')}`,
      '--no-first-run',
      '--no-default-browser-check',
      '--disable-background-networking',
      '--disable-component-update',
      '--disable-default-apps',
      '--disable-extensions',
      '--disable-gpu',
      '--disable-sync',
      '--mute-audio',
      '--accept-lang=en-US',
      // Nothing but the server of the test can be reached.
      '--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1',
      'about:blank',
    ];
    // Its own home too: a packaged browser reads flags from the user's.
    const env = { PATH: process.env.PATH, HOME: this.#profile, XDG_CONFIG_HOME: this.#profile, LANG: 'C.UTF-8' };
    this.#child = spawn(path, flags, { env, stdio: ['ignore', 'ignore', 'ignore', 'pipe', 'pipe'] });
    this.#kill = () => this.#child.kill('SIGKILL');
    process.on('exit', this.#kill);
    this.#exited = new Promise((resolve) => {
      this.#child.once('error', resolve);
      this.#child.once('exit', resolve);
    });
    this.#exited.then(() => {
      for (const { reject } of this.#waiting.values()) reject(new Error('The browser is gone'));
      this.#waiting.clear();
    });
    const [, , , input, output] = this.#child.stdio;
    input.on('error', () => {});
    output.on('error', () => {});
    let read = '';
    output.setEncoding('utf8').on('data', (chunk) => {
      const messages = (read + chunk).split('\0');
      read = messages.pop();
      for (const message of messages) this.#receive(JSON.parse(message));
    });
  }

  #receive({ id, sessionId, method, params, result, error }) {
    if (id === undefined) {
      this.#pages.get(sessionId)?.receive(method, params);
      return;
    }
    const call = this.#waiting.get(id);
    this.#waiting.delete(id);
    if (error) call?.reject(new Error(`${call.method}: ${error.message}`));
    else call?.resolve(result);
  }

  send(method, params = {}, sessionId = undefined) {
    const id = this.#next;
    this.#next += 1;
    return new Promise((resolve, reject) => {
      this.#waiting.set(id, { method, resolve, reject });
      this.#child.stdio[3].write(`${JSON.stringify({ id, method, params, sessionId })}\0`);
    });
  }

  /// A page on the site at `origin`, signed in nowhere.
  async open(origin, { phone = false } = {}) {
    const { browserContextId } = await this.send('Target.createBrowserContext');
    const { targetId } = await this.send('Target.createTarget', { url: 'about:blank', browserContextId });
    const { sessionId } = await this.send('Target.attachToTarget', { targetId, flatten: true });
    const page = new Page(origin, phone, (method, params) => this.send(method, params, sessionId));
    page.close = async () => {
      await this.send('Target.disposeBrowserContext', { browserContextId });
      this.#pages.delete(sessionId);
    };
    this.#pages.set(sessionId, page);
    for (const domain of ['Page', 'Runtime', 'Log', 'Network']) await page.send(`${domain}.enable`);
    await page.send('Emulation.setDeviceMetricsOverride', phone ? PHONE : DESKTOP);
    if (phone) await page.send('Emulation.setTouchEmulationEnabled', { enabled: true, maxTouchPoints: 1 });
    return page;
  }

  async close() {
    this.send('Browser.close').catch(() => {});
    const stubborn = setTimeout(this.#kill, 5000);
    await this.#exited;
    clearTimeout(stubborn);
    process.off('exit', this.#kill);
    rmSync(this.#profile, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
  }
}

/// Where to press on the first element of `selector` with this text, once it is there and nothing covers it.
function reach(selector, text, [across, down]) {
  const found = [...document.querySelectorAll(selector)].find(
    (element) => (text === null || element.textContent.includes(text)) && element.checkVisibility(),
  );
  if (!found) return null;
  found.scrollIntoView({ block: 'center', behavior: 'instant' });
  const box = found.getBoundingClientRect();
  const [x, y] = [box.left + box.width * across, box.top + box.height * down];
  return found.contains(document.elementFromPoint(x, y)) ? { x, y } : null;
}

class Page {
  /// Uncaught exceptions, console errors (a refused or failed request is one), violations of the CSP, requests to
  /// anywhere else and answers 5xx.
  problems = [];
  /// The path of every request.
  requests = [];
  /// How often `live.js` asked for the page again.
  refreshes = 0;
  #origin;
  #phone;
  #listeners = new Set();
  #pushed = [];
  #intercepted = null;

  constructor(origin, phone, send) {
    this.#origin = origin;
    this.#phone = phone;
    this.send = send;
  }

  receive(method, params) {
    for (const listener of this.#listeners) listener(method, params);
    if (method === 'Runtime.exceptionThrown') {
      const { text, exception } = params.exceptionDetails;
      this.problems.push(`Uncaught: ${exception?.description ?? text}`);
    } else if (method === 'Runtime.consoleAPICalled' && ['error', 'assert'].includes(params.type)) {
      this.problems.push(`Console: ${params.args.map((arg) => arg.description ?? arg.value).join(' ')}`);
    } else if (method === 'Log.entryAdded') {
      const { level, source, text, url } = params.entry;
      if (level === 'error' || source === 'security') this.problems.push(`${source}: ${text} ${url ?? ''}`.trim());
    } else if (method === 'Network.requestWillBeSent') {
      const { url, headers } = params.request;
      if (Object.keys(headers).some((name) => name.toLowerCase() === 'x-live')) this.refreshes += 1;
      if (url.startsWith(`${this.#origin}/`)) this.requests.push(url.slice(this.#origin.length));
      else if (!/^(blob|data|about):/.test(url)) this.problems.push(`Request to ${url}`);
    } else if (method === 'Network.responseReceived' && params.response.status >= 500) {
      this.problems.push(`${params.response.status} of ${params.response.url}`);
    } else if (method === 'Network.webSocketFrameReceived') {
      // A ping is a frame too.
      if (params.response.opcode === 1) this.#pushed.push(JSON.parse(params.response.payloadData).type);
    } else if (method === 'Fetch.requestPaused') {
      this.#answer(params);
    }
  }

  /// Waits for a problem like `pattern`.
  reported(pattern) {
    return eventually(
      () => this.problems.some((problem) => pattern.test(problem)),
      () => `${pattern} among ${JSON.stringify(this.problems)}`,
    );
  }

  /// Drops the problems a journey makes on purpose.
  allow(...expected) {
    this.problems = this.problems.filter((problem) => !expected.some((pattern) => pattern.test(problem)));
  }

  // ---- what is on screen ---------------------------------------------------------------------------------------

  /// Runs `task` in the page. It sees its arguments and the page, nothing of the test.
  async evaluate(task, ...given) {
    const { result, exceptionDetails } = await this.send('Runtime.evaluate', {
      expression: `(${task})(...${JSON.stringify(given)})`,
      awaitPromise: true,
      returnByValue: true,
    });
    if (exceptionDetails) throw new Error(exceptionDetails.exception?.description ?? exceptionDetails.text);
    return result.value;
  }

  /// Waits for `condition`, run in the page, to hold.
  until(condition, ...given) {
    return eventually(
      () => this.evaluate(condition, ...given),
      async () => `${condition} with ${JSON.stringify(given)}\n${await this.#describe()}`,
    );
  }

  #describe() {
    return this.evaluate(() => `${location.href}\n${document.body?.innerText.slice(0, 1500)}`).catch(String);
  }

  /// Waits for the page at `path` to be shown whole, `selector` in it, with nothing left for htmx to do.
  at(path, selector) {
    return this.until(
      (path, selector) =>
        location.pathname === path &&
        document.readyState === 'complete' &&
        !document.querySelector('.htmx-request, .htmx-swapping, .htmx-settling, .htmx-added') &&
        !!document.querySelector(selector)?.checkVisibility(),
      path,
      selector,
    );
  }

  texts(selector) {
    return this.evaluate(
      (selector) => [...document.querySelectorAll(selector)].map((found) => found.textContent.trim()),
      selector,
    );
  }

  /// Waits for the elements of `selector` to read `texts`.
  reads(selector, texts) {
    return eventually(
      async () => JSON.stringify(await this.texts(selector)) === JSON.stringify(texts),
      async () => {
        const found = await this.texts(selector).catch(String);
        return `${selector} to read ${JSON.stringify(texts)}, not ${JSON.stringify(found)}\n${await this.#describe()}`;
      },
    );
  }

  /// Marks the document: `isMarked` tells whether the page was swapped in place since, or loaded again.
  mark() {
    return this.evaluate(() => {
      window.markedByTheTest = true;
    });
  }

  isMarked() {
    return this.evaluate(() => window.markedByTheTest === true);
  }

  // ---- going somewhere -----------------------------------------------------------------------------------------

  async #loads(action) {
    let listener;
    const loaded = new Promise((resolve) => {
      listener = (method) => method === 'Page.loadEventFired' && resolve(true);
      this.#listeners.add(listener);
    });
    try {
      await action();
      const inTime = await Promise.race([loaded, sleep(TIMEOUT, false, { ref: false })]);
      if (!inTime) throw new Error(`Not loaded: ${await this.#describe()}`);
    } finally {
      this.#listeners.delete(listener);
    }
  }

  goto(path) {
    return this.#loads(async () => {
      const { errorText } = await this.send('Page.navigate', { url: this.#origin + path });
      if (errorText) throw new Error(`${path}: ${errorText}`);
    });
  }

  reload() {
    return this.#loads(() => this.send('Page.reload'));
  }

  /// `-1` is the Back button, `1` the Forward one.
  go(steps) {
    return this.evaluate((steps) => history.go(steps), steps);
  }

  // ---- hands ---------------------------------------------------------------------------------------------------

  async #reach(selector, text, at) {
    let before = null;
    return eventually(
      async () => {
        const now = await this.evaluate(reach, selector, text, at);
        // Still where it was: nothing moves it any more.
        const still = now && before && now.x === before.x && now.y === before.y;
        before = now;
        return still && now;
      },
      async () => `${selector} ${text ?? ''} to press\n${await this.#describe()}`,
    );
  }

  /// A click, or on a phone a tap. `at` is where on the element, from 0 to 1 across and down.
  async click(selector, { text = null, at = [0.5, 0.5], modifiers = 0 } = {}) {
    const point = await this.#reach(selector, text, at);
    if (this.#phone) {
      await this.#touch('touchStart', [point]);
      await this.#touch('touchEnd', []);
      return;
    }
    const mouse = (type, buttons) =>
      this.send('Input.dispatchMouseEvent', { type, ...point, button: 'left', buttons, clickCount: 1, modifiers });
    await this.send('Input.dispatchMouseEvent', { type: 'mouseMoved', ...point, modifiers });
    await mouse('mousePressed', 1);
    await mouse('mouseReleased', 0);
  }

  #touch(type, touchPoints) {
    return this.send('Input.dispatchTouchEvent', { type, touchPoints });
  }

  /// A finger from one place of the element to another, each as `at` of `click`.
  async swipe(selector, from, to) {
    const start = await this.#reach(selector, null, from);
    const end = await this.#reach(selector, null, to);
    await this.#touch('touchStart', [start]);
    for (const part of [0.25, 0.5, 0.75, 1]) {
      const point = { x: start.x + (end.x - start.x) * part, y: start.y + (end.y - start.y) * part };
      await this.#touch('touchMove', [point]);
    }
    await this.#touch('touchEnd', []);
  }

  /// The mouse takes the element with this text to `to`, or does not let go yet.
  async drag(selector, text, to, { release = true } = {}) {
    // Found first: what is scrolled to reach it does not move the element taken.
    await this.#reach(to, null, [0.5, 0.5]);
    const start = await this.#reach(selector, text, [0.5, 0.5]);
    const end = await this.evaluate((to) => {
      const box = document.querySelector(to).getBoundingClientRect();
      return { x: box.left + box.width / 2, y: box.top + box.height / 2 };
    }, to);
    const mouse = (type, point, buttons) =>
      this.send('Input.dispatchMouseEvent', { type, ...point, button: 'left', buttons, clickCount: 1 });
    await this.send('Input.dispatchMouseEvent', { type: 'mouseMoved', ...start });
    await mouse('mousePressed', start, 1);
    for (const part of [0.1, 0.5, 1]) {
      const point = { x: start.x + (end.x - start.x) * part, y: start.y + (end.y - start.y) * part };
      await mouse('mouseMoved', point, 1);
    }
    if (release) await mouse('mouseReleased', end, 0);
  }

  /// A finger held on the element with this text until `shown` is there.
  async hold(selector, text, shown) {
    await this.#touch('touchStart', [await this.#reach(selector, text, [0.5, 0.5])]);
    await this.until((shown) => !!document.querySelector(shown), shown);
    await this.#touch('touchEnd', []);
  }

  wheel(deltaY) {
    const middle = { x: DESKTOP.width / 2, y: DESKTOP.height / 2 };
    return this.send('Input.dispatchMouseEvent', { type: 'mouseWheel', ...middle, deltaX: 0, deltaY });
  }

  async press(key) {
    const text = { Enter: '\r' }[key] ?? (key.length === 1 ? key : undefined);
    // None for a sign: its character has the number of another key.
    const windowsVirtualKeyCode = KEYS[key] ?? (/^[a-z0-9 ]$/i.test(key) ? key.toUpperCase().charCodeAt(0) : 0);
    await this.send('Input.dispatchKeyEvent', { type: 'keyDown', key, text, windowsVirtualKeyCode });
    await this.send('Input.dispatchKeyEvent', { type: 'keyUp', key, windowsVirtualKeyCode });
  }

  async type(selector, text) {
    await this.click(selector);
    for (const letter of text) await this.press(letter);
  }

  // ---- the network ---------------------------------------------------------------------------------------------

  /// Waits for the `count`-th event of this type on the live channel.
  pushed(type, count = 1) {
    return eventually(
      () => this.#pushed.filter((pushed) => pushed === type).length >= count,
      () => `${count} ${type} pushed, only ${this.#pushed}`,
    );
  }

  /// Answers the requests of a URL like `pattern` (`*` for anything) in the server's place, as `answer(path)` says:
  /// `{ status, headers }`, `fail` for a connection lost, or nothing to let the request through.
  async intercept(pattern, answer) {
    this.#intercepted = answer;
    await this.send('Fetch.enable', { patterns: [{ urlPattern: pattern }] });
  }

  async #answer({ requestId, request }) {
    const answer = await this.#intercepted(request.url.slice(this.#origin.length));
    const answered =
      answer === 'fail'
        ? this.send('Fetch.failRequest', { requestId, errorReason: 'Failed' })
        : answer
          ? this.send('Fetch.fulfillRequest', {
              requestId,
              responseCode: answer.status,
              responseHeaders: Object.entries(answer.headers ?? {}).map(([name, value]) => ({ name, value })),
            })
          : this.send('Fetch.continueRequest', { requestId });
    // Given up by the page meanwhile.
    await answered.catch(() => {});
  }
}
