// Live updates of the web UI. A WebSocket to /web/push brings the events of the push channel (the library's
// `notification.rs`); the ones that change what is on screen make htmx fetch the page again and swap it in place.
// The server renders the fragments, so what each user may see stays the loaders' business. No library, no inline
// script: the pages' CSP allows this file only.
(() => {
  'use strict';

  const url = document.body.dataset.push;
  if (!url) {
    return;
  }

  // The topic of each event a page may show. A region of the page lists the topics it shows in `data-live`.
  const TOPICS = {
    SerieCreated: 'series',
    SerieUpdated: 'series',
    SerieDeleted: 'series',
    PosterUpdated: 'images',
    BannerUpdated: 'images',
    ChapterAdded: 'chapters',
    ChapterUpdated: 'chapters',
    ChapterRemoved: 'chapters',
    ReadCreated: 'reads',
    ReadDeleted: 'reads',
    LibraryUpdated: 'libraries',
    LibraryDeleted: 'libraries',
    TagUpdated: 'tags',
    TagDeleted: 'tags',
    PersonUpdated: 'persons',
    RankCreated: 'ranks',
    RankUpdated: 'ranks',
    RankDeleted: 'ranks',
  };
  // What the navigation and the visible content depend on: the page is loaded again whole.
  const RELOADS = ['PermissionModified', 'FeatureModified'];
  // Topics that are about one serie, when the region is about one serie (`data-live-serie`).
  const OF_A_SERIE = ['images', 'chapters'];
  // Events for one burst of changes (a chapter upload sends many) are one refresh.
  const COALESCE = 300;
  const RETRY_AFTER = 1500;
  const BACKOFF_MIN = 1000;
  const BACKOFF_MAX = 30000;
  // A refresh swaps in a page the user asked for, or says it is gone or no longer theirs; any other answer is left.
  const SWAPPED = [200, 403, 404];

  let socket = null;
  let stopped = false;
  // Whether a connection was ever made: one that never was (a refused handshake, 429 when the user has too many
  // pages open) is not tried again until the page is loaded again.
  let connectedOnce = false;
  let failures = 0;
  let retry = null;
  let timer = null;
  let reload = false;
  let wanted = false;
  let refreshing = false;

  function serieOf(message) {
    const payload = message.payload;
    switch (message.type) {
      case 'PosterUpdated':
      case 'BannerUpdated':
        return payload;
      case 'ChapterAdded':
      case 'ChapterUpdated':
        return payload && payload.serieId;
      default:
        // A removed chapter is its id only.
        return null;
    }
  }

  function regions() {
    const content = document.getElementById('content');
    return content ? Array.from(content.querySelectorAll('[data-live]')) : [];
  }

  function shows(message) {
    const topic = TOPICS[message.type];
    if (!topic) {
      return false;
    }
    const serie = serieOf(message);
    return regions().some((region) => {
      if (!region.dataset.live.split(' ').includes(topic)) {
        return false;
      }
      const only = region.dataset.liveSerie;
      return !only || !OF_A_SERIE.includes(topic) || serie === null || String(serie) === only;
    });
  }

  function onMessage(message) {
    if (RELOADS.includes(message.type)) {
      reload = true;
      schedule();
    } else if (shows(message)) {
      wanted = true;
      schedule();
    }
  }

  function schedule(delay = COALESCE) {
    clearTimeout(timer);
    timer = setTimeout(run, delay);
  }

  // Typing in a field of the page, or in one of its menus: its content is not swapped under the user's hands.
  function typing() {
    const field = document.activeElement;
    const content = document.getElementById('content');
    if (content && content.querySelector('details.drop[open]')) {
      return true;
    }
    return !!field && !!content && content.contains(field) && field.matches('input, select, textarea');
  }

  function run() {
    timer = null;
    if (reload) {
      location.reload();
      return;
    }
    if (!wanted) {
      return;
    }
    if (refreshing) {
      return;
    }
    if (typing()) {
      schedule(RETRY_AFTER);
      return;
    }
    refresh();
  }

  // The page's content, fetched again from the address on screen and swapped in place: no history entry, no scroll.
  function refresh() {
    wanted = false;
    if (regions().length === 0 || !window.htmx) {
      return;
    }
    refreshing = true;
    const done = () => {
      refreshing = false;
      if (wanted) {
        schedule();
      }
    };
    window.htmx
      .ajax('GET', location.pathname + location.search, {
        source: '#live',
        target: '#content',
        headers: { 'X-Live': '1' },
      })
      .then(done, done);
  }

  // What came back is for the page that asked: not for one the user went to since, nor an error of the server.
  document.body.addEventListener('htmx:beforeSwap', (event) => {
    const detail = event.detail;
    if (!detail.requestConfig || !detail.requestConfig.headers || !detail.requestConfig.headers['X-Live']) {
      return;
    }
    const asked = detail.pathInfo && detail.pathInfo.requestPath;
    if (asked !== location.pathname + location.search || !SWAPPED.includes(detail.xhr.status)) {
      detail.shouldSwap = false;
    }
  });

  function connect() {
    const scheme = location.protocol === 'https:' ? 'wss:' : 'ws:';
    const current = new WebSocket(scheme + '//' + location.host + url);
    socket = current;
    let opened = false;
    current.addEventListener('message', (event) => {
      let message;
      try {
        message = JSON.parse(event.data);
      } catch {
        return;
      }
      if (message.type === 'Connected') {
        opened = true;
        failures = 0;
        // What was pushed while the connection was down is lost: see the page as it is now.
        if (connectedOnce) {
          wanted = true;
          schedule(0);
        }
        connectedOnce = true;
      } else {
        onMessage(message);
      }
    });
    current.addEventListener('close', () => {
      if (socket !== current) {
        return;
      }
      socket = null;
      if (stopped || (!opened && !connectedOnce)) {
        return;
      }
      const delay = Math.min(BACKOFF_MAX, BACKOFF_MIN * 2 ** failures);
      failures += 1;
      retry = setTimeout(connect, delay / 2 + Math.random() * (delay / 2));
    });
  }

  // A page kept for going back holds no connection: it takes one again when it is shown.
  window.addEventListener('pagehide', () => {
    stopped = true;
    clearTimeout(retry);
    if (socket) {
      const closing = socket;
      socket = null;
      closing.close();
    }
  });
  window.addEventListener('pageshow', (event) => {
    if (event.persisted && stopped) {
      stopped = false;
      failures = 0;
      connect();
    }
  });

  connect();
})();
