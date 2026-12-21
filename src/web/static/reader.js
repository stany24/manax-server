// The chapter reader of the web UI: paged (left to right, right to left), double page and long strip.
// The server renders the page around `[data-reader]`; this file fills the stage, remembers the mode per serie in
// localStorage, and reports how far the user got. No library, no inline script: the pages' CSP allows this file only.
(() => {
  'use strict';

  const MODES = ['ltr', 'rtl', 'double', 'double-rtl', 'strip'];
  // Pages kept loaded on each side of the current one; the rest is let go.
  const KEEP = 8;
  // Pages loaded ahead of the current one in the paged modes.
  const AHEAD = 3;
  // Requests for pages at once: the server limits pages per minute per address.
  const PARALLEL = 3;
  const REPORT_DELAY = 4000;
  const REPORT_EVERY = 30000;
  const SWIPE = 50;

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

  function start(root) {
    const chapter = root.dataset.chapter;
    const serie = root.dataset.serie;
    const count = Number(root.dataset.pages) || 0;
    const canReport = root.dataset.report === '1';
    const failedText = root.dataset.failed || '';
    const stage = root.querySelector('[data-stage]');
    const select = root.querySelector('[data-mode]');
    const position = root.querySelector('[data-position]');
    const nextChapter = root.querySelector('[data-next]');
    const base = '/web/chapters/' + chapter;

    let dead = false;
    let sizes = [];
    let choice = storedMode(serie);
    let mode = 'ltr';
    // The page the user is on (the first of the view), and the page reached (the last of the view).
    let page = Math.min(Math.max(Number(root.dataset.start) || 0, 0), Math.max(count - 1, 0));
    let reached = page;
    let views = [];
    let viewIndex = 0;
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

    function isWide(n) {
      const size = sizes[n];
      return Boolean(size) && size.width > size.height;
    }

    // The first page alone (the cover), a wide page alone (a spread already), the rest in pairs.
    function spreads() {
      const out = [];
      let i = 0;
      while (i < count) {
        if (i === 0 || i + 1 >= count || isWide(i) || isWide(i + 1)) {
          out.push([i]);
          i += 1;
        } else {
          out.push([i, i + 1]);
          i += 2;
        }
      }
      return out;
    }

    // From the shape of the first pages: very tall ones are a strip, the rest are read left to right.
    function autoMode() {
      const shapes = sizes
        .slice(0, 3)
        .filter((size) => size.width > 0 && size.height > 0)
        .map((size) => size.height / size.width)
        .sort((a, b) => a - b);
      if (shapes.length === 0) return 'ltr';
      return shapes[Math.floor(shapes.length / 2)] >= 2.5 ? 'strip' : 'ltr';
    }

    function forwardIsLeft() {
      return mode === 'rtl' || mode === 'double-rtl';
    }

    function updatePosition() {
      if (!position) return;
      const first = page + 1;
      const last = reached + 1;
      position.textContent = (first === last ? String(first) : first + '–' + last) + ' / ' + count;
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
      mode = choice === 'auto' ? autoMode() : choice;
      stage.replaceChildren();
      stage.className = 'reader-stage ' + (mode === 'strip' ? 'strip' : 'paged');
      if (select) select.value = choice;
      if (count === 0) return;
      if (mode === 'strip') {
        showStrip();
      } else {
        views = mode === 'double' || mode === 'double-rtl' ? spreads() : Array.from({ length: count }, (_, i) => [i]);
        viewIndex = Math.max(
          0,
          views.findIndex((view) => view.includes(page)),
        );
        showView();
      }
    }

    function showView() {
      const view = views[viewIndex];
      page = view[0];
      reached = view[view.length - 1];
      const shown = forwardIsLeft() ? [...view].reverse() : view;
      const wanted = () => !dead && views[viewIndex] === view && stage.isConnected;
      stage.replaceChildren();
      stage.classList.toggle('pair', view.length === 2);
      stage.scrollTop = 0;
      for (const n of shown) {
        const img = makeImage(n);
        stage.append(img);
        fill(img, n, wanted);
      }
      // The pages around come in without being asked for twice.
      for (let k = 1; k <= AHEAD; k += 1) {
        const ahead = views[viewIndex + k];
        const behind = k === 1 ? views[viewIndex - 1] : undefined;
        for (const view of [ahead, behind]) {
          if (view) for (const n of view) fetchPage(n, () => !dead);
        }
      }
      release(page - KEEP, reached + KEEP);
      moved();
    }

    function go(delta) {
      if (mode === 'strip') return;
      const target = viewIndex + delta;
      if (target >= views.length) {
        if (nextChapter) nextChapter.click();
        return;
      }
      if (target < 0) return;
      viewIndex = target;
      showView();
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
      stage.scrollTop = strip[page] ? strip[page].offsetTop : 0;
      stripPosition();
    }

    // The page at the middle of the screen, or the last one at the end.
    function stripPosition() {
      frame = 0;
      if (mode !== 'strip' || strip.length === 0) return;
      const middle = stage.scrollTop + stage.clientHeight / 2;
      let low = 0;
      let high = strip.length - 1;
      while (low < high) {
        const mid = Math.ceil((low + high) / 2);
        if (strip[mid].offsetTop <= middle) low = mid;
        else high = mid - 1;
      }
      const atEnd = stage.scrollTop + stage.clientHeight >= stage.scrollHeight - 2;
      const now = atEnd ? strip.length - 1 : low;
      if (now !== page || now !== reached) {
        page = now;
        reached = now;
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

    function forward() {
      go(1);
    }

    function backward() {
      go(-1);
    }

    function onKey(event) {
      if (event.ctrlKey || event.altKey || event.metaKey) return;
      if (event.target instanceof HTMLElement && ['SELECT', 'INPUT', 'TEXTAREA'].includes(event.target.tagName)) return;
      if (mode === 'strip') return;
      const left = forwardIsLeft() ? forward : backward;
      const right = forwardIsLeft() ? backward : forward;
      switch (event.key) {
        case 'ArrowLeft':
          left();
          break;
        case 'ArrowRight':
          right();
          break;
        case 'ArrowDown':
        case 'PageDown':
        case 'Enter':
          forward();
          break;
        case 'ArrowUp':
        case 'PageUp':
          backward();
          break;
        case ' ':
          if (event.shiftKey) backward();
          else forward();
          break;
        case 'Home':
          viewIndex = 0;
          showView();
          break;
        case 'End':
          viewIndex = views.length - 1;
          showView();
          break;
        default:
          return;
      }
      event.preventDefault();
    }

    function onClick(event) {
      if (Date.now() - swipedAt < 400) return;
      const area = stage.getBoundingClientRect();
      const x = (event.clientX - area.left) / area.width;
      if (mode === 'strip' || (x >= 1 / 3 && x <= 2 / 3)) {
        root.classList.toggle('bare');
      } else if (x < 1 / 3) {
        (forwardIsLeft() ? forward : backward)();
      } else {
        (forwardIsLeft() ? backward : forward)();
      }
    }

    let touch = null;

    function onTouchStart(event) {
      const zoomed = window.visualViewport && window.visualViewport.scale > 1.01;
      touch = event.touches.length === 1 && !zoomed ? { x: event.touches[0].clientX, y: event.touches[0].clientY } : null;
    }

    function onTouchEnd(event) {
      if (!touch || mode === 'strip' || event.changedTouches.length !== 1) return;
      const dx = event.changedTouches[0].clientX - touch.x;
      const dy = event.changedTouches[0].clientY - touch.y;
      touch = null;
      if (Math.abs(dx) < SWIPE || Math.abs(dx) < Math.abs(dy) * 1.5) return;
      swipedAt = Date.now();
      // A swipe to the left turns the page the way a finger on paper does: forward when read left to right.
      const toLeft = dx < 0;
      (toLeft === forwardIsLeft() ? backward : forward)();
    }

    // ---- progress --------------------------------------------------------------------------------------------

    let reportedPage = -1;
    let accumulated = 0;
    let visibleSince = document.hidden ? null : performance.now();
    let timer = 0;

    function schedule() {
      if (canReport && !timer && !dead) timer = setTimeout(() => send(false), REPORT_DELAY);
    }

    function visibleMilliseconds() {
      return accumulated + (visibleSince === null ? 0 : performance.now() - visibleSince);
    }

    function send(leaving) {
      clearTimeout(timer);
      timer = 0;
      if (!canReport) return;
      const seconds = Math.floor(visibleMilliseconds() / 1000);
      if (reached === reportedPage && seconds === 0) return;
      // What was counted leaves; the fraction of a second stays for the next report.
      accumulated = visibleMilliseconds() - seconds * 1000;
      visibleSince = visibleSince === null ? null : performance.now();
      reportedPage = reached;
      const body = 'page=' + reached + '&seconds=' + seconds;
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

    // The seconds read are those the page was visible: a tab left open in the background does not count.
    function onVisibility() {
      if (document.hidden) {
        accumulated = visibleMilliseconds();
        visibleSince = null;
        send(true);
      } else {
        visibleSince = performance.now();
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
    if (select) {
      select.addEventListener('change', () => {
        choice = MODES.includes(select.value) ? select.value : 'auto';
        storeMode(serie, choice);
        select.blur();
        applyMode();
      });
    }

    // The sizes lay the strip out and pair the pages before any image arrives; without them the pages are portrait.
    fetch(base + '/sizes', { credentials: 'same-origin' })
      .then((response) => (response.ok && !response.redirected ? response.json() : []))
      .catch(() => [])
      .then((found) => {
        sizes = Array.isArray(found) ? found : [];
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
