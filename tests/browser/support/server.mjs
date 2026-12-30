// The server itself, as `cargo build` made it, on a temp folder and a free loopback port; seeded through its API as the
// owner. The browser reaches it through a line that can be cut.
import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, statSync } from 'node:fs';
import { connect, createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

import { eventually } from './chromium.mjs';
import { cbz, png } from './files.mjs';

const ROOT = resolve(import.meta.dirname, '../../..');
const BUILT = join(resolve(ROOT, process.env.CARGO_TARGET_DIR ?? 'target'), 'debug/manax-server');
const BINARY = process.env.MANAX_SERVER ?? BUILT;

/// Meets the rule for a new password.
export const PASSWORD = 'Correct-horse-1';
/// Taller than wide as a book, which the reader pages right to left, and as a webtoon, a strip.
export const BOOK = [200, 300];
export const WEBTOON = [200, 400];

const FEATURES = { ranks: 0, userCategories: 7, webUi: 10 };
const PNG = 1;

function newest(folder) {
  const files = readdirSync(join(ROOT, folder), { recursive: true, withFileTypes: true });
  return Math.max(...files.map((file) => statSync(join(file.parentPath, file.name)).mtimeMs));
}

/// Why there is no server to test, or null. The pages and scripts are in the binary: an old one tests old ones.
export function missingServer() {
  if (!existsSync(BINARY)) return `no server at ${BINARY}: run \`cargo build\``;
  const built = statSync(BINARY).mtimeMs;
  if (!process.env.MANAX_SERVER && ['src/web', 'templates'].some((folder) => newest(folder) > built)) {
    throw new Error(`${BINARY} is older than the pages: run \`cargo build\``);
  }
  return null;
}

/// The colour of a page of a chapter, its own.
export const colourOf = (chapter, page) => [20 + page * 7, 60 * chapter, 200];

function listen(server) {
  return new Promise((done, failed) => {
    server.once('error', failed);
    server.listen(0, '127.0.0.1', () => done(server.address().port));
  });
}

/// A port free a moment ago.
async function freePort() {
  const probe = createServer();
  const port = await listen(probe);
  await new Promise((done) => probe.close(done));
  return port;
}

/// What the connections of the browser go through.
class Line {
  /// The connections turned away while it is cut.
  refused = 0;
  #cut = false;
  #open = new Set();
  #server;

  async start(to) {
    this.#server = createServer((near) => {
      near.on('error', () => near.destroy());
      if (this.#cut) {
        this.refused += 1;
        near.destroy();
        return;
      }
      const far = connect(to, '127.0.0.1');
      far.on('error', () => far.destroy());
      for (const [one, other] of [
        [near, far],
        [far, near],
      ]) {
        this.#open.add(one);
        one.pipe(other);
        one.on('close', () => {
          this.#open.delete(one);
          other.destroy();
        });
      }
    });
    return listen(this.#server);
  }

  cut() {
    this.#cut = true;
    for (const socket of this.#open) socket.destroy();
  }

  mend() {
    this.#cut = false;
  }

  stop() {
    this.cut();
    return new Promise((done) => this.#server.close(done));
  }
}

export class Server {
  /// Where the browser finds it.
  origin;
  line = new Line();
  #folder;
  #child;
  #kill;
  #exited;
  #direct;
  #log = '';
  #owner;
  #reader;

  /// With the web UI on, an owner, and a `reader` with the permissions of any new user.
  static async start() {
    const server = new Server();
    try {
      await server.#start();
      await server.#seed();
      return server;
    } catch (error) {
      await server.stop();
      throw error;
    }
  }

  async #start() {
    this.#folder = mkdtempSync(join(tmpdir(), 'manax-server-'));
    const port = await freePort();
    this.#direct = `http://127.0.0.1:${port}`;
    const env = { MANAX_DATA_DIR: join(this.#folder, 'data'), MANAX_LISTEN: `127.0.0.1:${port}` };
    this.#child = spawn(BINARY, { cwd: this.#folder, env, stdio: ['ignore', 'pipe', 'pipe'] });
    this.#kill = () => this.#child.kill('SIGKILL');
    process.on('exit', this.#kill);
    let gone = false;
    this.#exited = new Promise((done) => {
      this.#child.once('error', done);
      this.#child.once('exit', done);
    }).then(() => {
      gone = true;
    });
    for (const output of [this.#child.stdout, this.#child.stderr]) {
      output.setEncoding('utf8').on('data', (text) => {
        this.#log = (this.#log + text).slice(-4000);
      });
    }
    await eventually(
      async () => gone || (await fetch(`${this.#direct}/api/auth/claim`)).ok,
      () => `the server to answer\n${this.log}`,
    );
    if (gone) throw new Error(`The server stopped:\n${this.log}`);
    this.origin = `http://127.0.0.1:${await this.line.start(port)}`;
  }

  async #seed() {
    // The first to sign in claims the server.
    this.#owner = await this.#signIn('owner');
    const folder = join(this.#folder, 'save');
    mkdirSync(folder);
    await this.api('POST', '/api/save-points', { path: folder });
    await this.api('PUT', '/api/settings', { imageFormat: PNG, posterFormat: PNG });
    await this.turnOn('webUi', 'userCategories');
    await this.api('POST', '/api/users', { role: 1, username: 'reader', password: PASSWORD, ageRatingId: 0 });
    this.#reader = await this.#signIn('reader');
  }

  async #signIn(username) {
    return (await this.api('POST', '/api/auth/login', { username, password: PASSWORD }, null)).accessToken;
  }

  /// The end of its log.
  get log() {
    return this.#log;
  }

  async stop() {
    if (this.origin) await this.line.stop();
    if (this.#child) {
      this.#kill();
      await this.#exited;
      process.off('exit', this.#kill);
    }
    rmSync(this.#folder, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
  }

  // ---- the API, straight to the server -------------------------------------------------------------------------

  /// The JSON of the answer, null for none. By the owner unless another token is given.
  async api(method, path, body = undefined, token = this.#owner) {
    const headers = token ? { Authorization: `Bearer ${token}` } : {};
    const form = body instanceof FormData;
    if (body !== undefined && !form) headers['Content-Type'] = 'application/json';
    const sent = form || body === undefined ? body : JSON.stringify(body);
    const response = await fetch(this.#direct + path, { method, headers, body: sent });
    const text = await response.text();
    if (!response.ok) throw new Error(`${method} ${path}: ${response.status} ${text}\n${this.log}`);
    return text ? JSON.parse(text) : null;
  }

  asReader(method, path, body = undefined) {
    return this.api(method, path, body, this.#reader);
  }

  turnOn(...names) {
    return this.api(
      'PUT',
      '/api/features',
      names.map((name) => ({ key: FEATURES[name], value: true })),
    );
  }

  /// With a poster, or its card would ask for one that is not there.
  async addSerie(title, { poster = true } = {}) {
    const id = await this.api('POST', '/api/series', { title });
    if (poster) await this.addPoster(id);
    return id;
  }

  addPoster(serie) {
    const form = new FormData();
    form.append('file', new Blob([png(...BOOK, [120, 40, 160])]), 'poster.png');
    return this.api('PUT', `/api/series/${serie}/poster`, form);
  }

  rename(serie, title) {
    return this.api('PUT', `/api/series/${serie}`, { title, status: 0, tagIds: [], persons: [] });
  }

  /// The id of the new chapter, of `count` pages of this size in their colours.
  async addChapter(serie, number, count, size = BOOK) {
    const pages = Array.from({ length: count }, (_, page) => [`${page + 1}.png`, png(...size, colourOf(number, page))]);
    const form = new FormData();
    form.append('SerieId', String(serie));
    form.append('Number', String(number));
    form.append('file', new Blob([cbz(pages)]), `${number}.cbz`);
    await this.api('POST', '/api/chapters', form);
    return (await this.api('GET', `/api/series/${serie}/chapters`)).at(-1);
  }

  /// The reader stops on this page, from 0.
  read(chapterId, page) {
    return this.asReader('POST', '/api/me/reads', { chapterId, page });
  }

  /// The page the reader reached in the chapter, from 0; undefined when it was never opened.
  async pageReached(serie, chapter) {
    const reads = await this.asReader('GET', `/api/series/${serie}/reads`);
    return reads.find((read) => read.chapterId === chapter)?.page;
  }

  /// Waits for the server to know the reader reached this page.
  recorded(serie, chapter, page) {
    return eventually(
      async () => (await this.pageReached(serie, chapter)) === page,
      async () => `page ${page} of chapter ${chapter} recorded, not ${await this.pageReached(serie, chapter)}`,
    );
  }
}
