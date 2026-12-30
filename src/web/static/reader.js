// The chapter reader of the web UI: paged (left to right, right to left), double page and long strip.
// The server renders the page around `[data-reader]`; this file fills the stage, remembers the mode per serie in
// localStorage, and reports how far the user got. Where the user is and what a move does is `pager.js`, the time read
// `clock.js`: this file only draws and listens. No library, no inline script: the pages' CSP allows these files only.
import { ReadingClock } from './clock.js';
import { MODES, Pager } from './pager.js';

(() => {
  // Pages kept loaded on each side of the current one; the rest is let go.
  const KEEP = 8;
  // Pages loaded ahead of the current one in the paged modes.
  const AHEAD = 3;
  // Requests for pages at once: the server limits pages per minute per address.
  const PARALLEL = 3;
  const REPORT_DELAY = 4000;
  const REPORT_EVERY = 30000;

  let current = null;

  const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

  function storedMode(serie) {
    try {
      const mode = localStorage.getItem('manax.reader.' + serie);
      return MODES.includes(mode) ? mode : 'auto';
    } catch {
      return 'auto';
    }
  }

  function storeMode(serie, mode) {
    try {
      if (mode === 'auto') {
        localStorage.removeItem('manax.reader.' + serie);
      } else {
        localStorage.setItem('manax.reader.' + serie, mode);
      }
    } catch {
      // Storage is off: the mode is only kept while the page is open.
    }
  }

  function showChoice(dropdown, value) {
    const radio = dropdown?.querySelector(`input[value="${CSS.escape(value)}"]`);
    if (!radio) return;
    radio.checked = true;
    dropdown.querySelector('[data-shown]').textContent = radio.parentElement.textContent;
  }

  function start(root) {
    const chapter = root.dataset.chapter;
    const serie = root.dataset.serie;
    const count = Number(root.dataset.pages) || 0;
    const canReport = root.dataset.report === '1';
    const failedText = root.dataset.failed || '';
    const stage = root.querySelector('[data-stage]');
    const modes = root.querySelector('.dropdown');
    const position = root.querySelector('[data-position]');
    const slider = root.querySelector('[data-slider]');
    const nextChapter = root.querySelector('[data-next]');
    const base = '/web/chapters/' + chapter;

    let dead = false;
    // The size of every page, once the server told it.
    let sizes = [];
    const pager = new Pager(count, Number(root.dataset.start), storedMode(serie));
    // Nothing moves before the pages are laid out.
    let drawn = false;
    let swipedAt = 0;
    let observer = null;
    let strip = [];
    let frame = 0;

    // ---- pages -----------------------------------------------------------------------------------------------

    const pending = [];
    let running = 0;

    function gate(task) {
      return new Promise((resolve) => {
        pending.push(() => task().then(resolve, () => resolve(null)));
        pump();
      });
    }

    function pump() {
      while (running < PARALLEL && pending.length > 0) {
        const run = pending.shift();
        running += 1;
        run().finally(() => {
          running -= 1;
          pump();
        });
      }
    }

    const loaded = new Map();

    // One page as an object URL. A 429 waits as long as the server says, then asks again: the page is not failed.
    async function download(n) {
      let failures = 0;
      while (!dead) {
        let response;
        try {
          response = await fetch(base + '/pages/' + n, { credentials: 'same-origin' });
        } catch {
          failures += 1;
          if (failures > 3) return null;
          await sleep(1500 * failures);
          continue;
        }
        if (response.status === 429) {
          const wait = Number(response.headers.get('Retry-After'));
          await sleep((wait > 0 ? Math.min(wait, 60) : 2) * 1000);
          continue;
        }
        if (response.redirected) {
          // The session ended: the sign-in page answered.
          location.reload();
          return null;
        }
        if (!response.ok) return null;
        return URL.createObjectURL(await response.blob());
      }
      return null;
    }

    function fetchPage(n, wanted) {
      const known = loaded.get(n);
      if (known) return known;
      const promise = gate(async () => (dead || !wanted() ? null : download(n)));
      loaded.set(n, promise);
      promise.then((url) => {
        if (!url && loaded.get(n) === promise) loaded.delete(n);
      });
      return promise;
    }

    // Puts page `n` into `img`, as long as `wanted()`; marks the image when the page could not be loaded.
    async function fill(img, n, wanted) {
      for (let attempt = 0; attempt < 3 && wanted() && !dead; attempt += 1) {
        const url = await fetchPage(n, wanted);
        if (url && wanted() && !dead) {
          img.classList.remove('failed');
          img.src = url;
          return;
        }
        if (!wanted()) return;
        await sleep(1000);
      }
      if (wanted() && !dead) {
        img.classList.add('failed');
        img.alt = failedText;
      }
    }

    function release(keepFrom, keepTo, inUse = () => false) {
      for (const [n, promise] of loaded) {
        if ((n < keepFrom || n > keepTo) && !inUse(n)) {
          loaded.delete(n);
          promise.then((url) => url && URL.revokeObjectURL(url));
        }
      }
    }

    function makeImage(n) {
      const img = document.createElement('img');
      img.className = 'reader-page';
      img.alt = '';
      img.draggable = false;
      img.dataset.page = String(n);
      return img;
    }

    // ---- modes -----------------------------------------------------------------------------------------------

    function updatePosition() {
      if (position) position.textContent = pager.position;
      if (slider) {
        // The first page of a pair, but the last one at the end.
        slider.value = String((pager.reached === count - 1 ? pager.reached : pager.page) + 1);
        slider.setAttribute('aria-valuetext', pager.position);
      }
    }

    function moved() {
      updatePosition();
      schedule();
    }

    function applyMode() {
      if (observer) {
        observer.disconnect();
        observer = null;
      }
      strip = [];
      drawn = true;
      stage.replaceChildren();
      stage.className = 'reader-stage ' + (pager.strip ? 'strip' : 'paged');
      showChoice(modes, pager.choice);
      // The slider and the chapters around it go the way of the reading.
      root.classList.toggle('rtl', pager.rightToLeft);
      if (slider) {
        slider.dir = pager.rightToLeft ? 'rtl' : 'ltr';
        slider.hidden = count < 2;
      }
      if (count === 0) return;
      if (pager.strip) {
        showStrip();
      } else {
        showView();
      }
    }

    function showView() {
      const view = pager.view;
      const wanted = () => !dead && pager.view === view && stage.isConnected;
      stage.replaceChildren();
      stage.classList.toggle('pair', view.length === 2);
      stage.scrollTop = 0;
      for (const n of pager.shown) {
        const img = makeImage(n);
        stage.append(img);
        fill(img, n, wanted);
      }
      // The pages around come in without being asked for twice.
      for (const n of pager.around(AHEAD)) fetchPage(n, () => !dead);
      release(pager.page - KEEP, pager.reached + KEEP);
      moved();
    }

    function go(delta) {
      if (!drawn) return;
      const turned = pager.turn(delta);
      if (turned === 'turned') showView();
      else if (turned === 'end' && nextChapter) nextChapter.click();
    }

    function showStrip() {
      for (let n = 0; n < count; n += 1) {
        const img = makeImage(n);
        const size = sizes[n];
        img.style.aspectRatio = size && size.width > 0 && size.height > 0 ? size.width + ' / ' + size.height : '2 / 3';
        stage.append(img);
        strip.push(img);
      }
      // Only the pages near the screen are asked for, and a page that left it is not asked for any more.
      observer = new IntersectionObserver(
        (entries) => {
          for (const entry of entries) {
            const img = entry.target;
            const n = Number(img.dataset.page);
            if (entry.isIntersecting) {
              img.dataset.near = '1';
              if (!img.src) fill(img, n, () => img.dataset.near === '1');
            } else {
              delete img.dataset.near;
            }
          }
        },
        { root: stage, rootMargin: '150% 0px' },
      );
      for (const img of strip) observer.observe(img);
      if (nextChapter) {
        const next = document.createElement('button');
        next.type = 'button';
        next.className = 'button primary reader-next';
        next.textContent = nextChapter.title;
        next.addEventListener('click', (event) => {
          // Not a tap on the page.
          event.stopPropagation();
          nextChapter.click();
        });
        stage.append(next);
      }
      stage.scrollTop = strip[pager.page] ? strip[pager.page].offsetTop : 0;
      stripPosition();
    }

    // The page at the middle of the screen, or the last one at the end.
    function stripPosition() {
      frame = 0;
      if (!pager.strip || strip.length === 0) return;
      const middle = stage.scrollTop + stage.clientHeight / 2;
      let low = 0;
      let high = strip.length - 1;
      while (low < high) {
        const mid = Math.ceil((low + high) / 2);
        if (strip[mid].offsetTop <= middle) low = mid;
        else high = mid - 1;
      }
      // The end of the last page, not of the button under it.
      const last = strip[strip.length - 1];
      const atEnd = stage.scrollTop + stage.clientHeight >= last.offsetTop + last.offsetHeight - 2;
      const now = atEnd ? strip.length - 1 : low;
      if (pager.scrolled(now)) {
        const keepFrom = Math.max(0, now - KEEP * 2);
        const keepTo = now + KEEP * 2;
        const near = (n) => strip[n].dataset.near === '1';
        release(keepFrom, keepTo, near);
        for (let n = 0; n < strip.length; n += 1) {
          if ((n < keepFrom || n > keepTo) && !near(n) && strip[n].src) {
            strip[n].removeAttribute('src');
          }
        }
        moved();
      }
    }

    // ---- input -----------------------------------------------------------------------------------------------

    function onKey(event) {
      if (event.ctrlKey || event.altKey || event.metaKey) return;
      if (event.target instanceof HTMLElement && ['INPUT', 'TEXTAREA'].includes(event.target.tagName)) return;
      // The keys of an open dropdown and of its button are not those of the pages.
      if (event.target instanceof Element && event.target.closest('.dropdown')) return;
      const move = drawn ? pager.key(event.key, event.shiftKey) : null;
      if (move === null) return;
      event.preventDefault();
      if (typeof move === 'number') {
        go(move);
      } else if (count > 0) {
        pager.show(move === 'first' ? 0 : pager.views.length - 1);
        showView();
      }
    }

    function onClick(event) {
      if (Date.now() - swipedAt < 400) return;
      const area = stage.getBoundingClientRect();
      const turn = pager.tap((event.clientX - area.left) / area.width);
      if (turn === null) root.classList.toggle('bare');
      else go(turn);
    }

    let touch = null;

    function onTouchStart(event) {
      const zoomed = window.visualViewport && window.visualViewport.scale > 1.01;
      touch = event.touches.length === 1 && !zoomed ? { x: event.touches[0].clientX, y: event.touches[0].clientY } : null;
    }

    function onTouchEnd(event) {
      if (!touch || event.changedTouches.length !== 1) return;
      const { clientX, clientY } = event.changedTouches[0];
      const turn = pager.swipe(clientX - touch.x, clientY - touch.y);
      touch = null;
      if (turn === null) return;
      swipedAt = Date.now();
      go(turn);
    }

    // ---- progress --------------------------------------------------------------------------------------------

    const clock = new ReadingClock(() => performance.now(), !document.hidden, count);
    let timer = 0;

    function schedule() {
      if (canReport && !timer && !dead) timer = setTimeout(() => send(false), REPORT_DELAY);
    }

    // `left`: the chapter is left, not merely `hidden` with its tab. Either way the report may outlive the page.
    function send(left, hidden = false) {
      const leaving = left || hidden;
      clearTimeout(timer);
      timer = 0;
      if (!canReport) return;
      const report = clock.report(pager.reached, left);
      if (!report) return;
      const body = 'page=' + report.page + '&seconds=' + report.seconds;
      const url = base + '/progress';
      if (leaving) {
        const queued = navigator.sendBeacon && navigator.sendBeacon(url, new Blob([body], { type: 'application/x-www-form-urlencoded' }));
        if (queued) return;
      }
      fetch(url, {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
        body,
        keepalive: leaving,
      }).catch(() => {});
    }

    function onVisibility() {
      if (document.hidden) {
        clock.hide();
        send(false, true);
      } else {
        clock.show();
      }
    }

    const every = setInterval(() => send(false), REPORT_EVERY);

    function onScroll() {
      if (!frame) frame = requestAnimationFrame(stripPosition);
    }

    function onPageHide() {
      send(true);
    }

    function close() {
      if (dead) return;
      send(true);
      dead = true;
      clearInterval(every);
      clearTimeout(timer);
      if (observer) observer.disconnect();
      if (frame) cancelAnimationFrame(frame);
      document.removeEventListener('keydown', onKey);
      document.removeEventListener('visibilitychange', onVisibility);
      window.removeEventListener('pagehide', onPageHide);
      for (const promise of loaded.values()) promise.then((url) => url && URL.revokeObjectURL(url));
      loaded.clear();
    }

    document.addEventListener('keydown', onKey);
    document.addEventListener('visibilitychange', onVisibility);
    window.addEventListener('pagehide', onPageHide);
    stage.addEventListener('click', onClick);
    stage.addEventListener('scroll', onScroll, { passive: true });
    stage.addEventListener('touchstart', onTouchStart, { passive: true });
    stage.addEventListener('touchend', onTouchEnd, { passive: true });
    if (modes) {
      modes.addEventListener('change', (event) => {
        pager.choose(event.target.value);
        storeMode(serie, pager.choice);
        applyMode();
      });
      // The keys go back to the pages.
      modes.addEventListener('dropdown:picked', () => document.activeElement?.blur());
    }

    if (slider) {
      // While it is dragged, only the number follows: the pages passed over are not asked for.
      slider.addEventListener('input', () => {
        const text = slider.value + ' / ' + count;
        slider.setAttribute('aria-valuetext', text);
        if (position) position.textContent = text;
      });
      slider.addEventListener('change', () => {
        if (!drawn) return;
        const n = Number(slider.value) - 1;
        if (pager.strip) {
          stage.scrollTop = strip[n].offsetTop;
          updatePosition();
        } else {
          pager.jump(n);
          showView();
        }
      });
    }

    // The layout is known before any image arrives.
    fetch(base + '/layout', { credentials: 'same-origin' })
      .then((response) => (response.ok && !response.redirected ? response.json() : null))
      .catch(() => null)
      .then((found) => {
        // One of another number of pages is of a chapter replaced since the page was drawn.
        if (found && found.sizes.length === count) {
          sizes = found.sizes;
          pager.lay(found);
        }
        if (!dead) applyMode();
      });
    updatePosition();

    return { root, close };
  }

  function scan() {
    if (current && !current.root.isConnected) {
      current.close();
      current = null;
    }
    const root = document.querySelector('[data-reader]');
    if (root && (!current || current.root !== root)) {
      if (current) current.close();
      current = start(root);
    }
  }

  // Leaving by a link of the page: the reader reports what it has before its content is replaced.
  document.addEventListener('htmx:beforeSwap', (event) => {
    if (current && event.detail.shouldSwap && event.detail.target && event.detail.target.id === 'content') {
      current.close();
      current = null;
    }
  });
  document.addEventListener('htmx:load', scan);
  document.addEventListener('htmx:afterSettle', scan);
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', scan);
  else scan();
})();
