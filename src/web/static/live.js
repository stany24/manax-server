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

  // What each event changes, by its name: `{ topic, serie }`, written by the server (`live.rs`). A region of the page
  // lists the topics it shows in `data-live`; the topic `page` is the page whole. `serie` tells where the payload names
  // the one serie the event is about.
  const EVENTS = JSON.parse(document.getElementById('live').dataset.events);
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
  // The last refresh swapped in, null once something else was: the same answer again changes nothing.
  let last = null;
  // Whether a picture on screen may have changed, which the page does not tell.
  let pictures = false;

  // The one serie an event is about, null for none told.
  function serieOf(event, payload) {
    if (event.serie === 'payload') {
      return payload;
    }
    return (event.serie && payload && payload[event.serie]) ?? null;
  }

  function regions() {
    const content = document.getElementById('content');
    return content ? Array.from(content.querySelectorAll('[data-live]')) : [];
  }

  function shows(event, payload) {
    const serie = serieOf(event, payload);
    return regions().some((region) => {
      if (!region.dataset.live.split(' ').includes(event.topic)) {
        return false;
      }
      const only = region.dataset.liveSerie;
      return !only || serie === null || String(serie) === only;
    });
  }

  // Whether a picture of this serie is on screen.
  function pictured(serie) {
    return document.querySelector(`#content img[src^="/web/series/${serie}/"]`) !== null;
  }

  function onMessage(message) {
    const event = EVENTS[message.type];
    if (!event) {
      return;
    }
    if (event.topic === 'page') {
      reload = true;
      schedule();
    } else if (shows(event, message.payload)) {
      if (event.topic === 'people' || (event.topic === 'images' && pictured(serieOf(event, message.payload)))) {
        pictures = true;
      }
      wanted = true;
      schedule();
    }
  }

  function schedule(delay = COALESCE) {
    clearTimeout(timer);
    timer = setTimeout(run, delay);
  }

  // Typing in a field of the page, in one of its menus, or moving a serie of the tier list (`data-busy`, until it is
  // saved): its content is not swapped under the user's hands.
  function typing() {
    const field = document.activeElement;
    const content = document.getElementById('content');
    if (content && content.querySelector('details.drop[open], dialog[open], [data-busy]')) {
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

  // The cards of the list on screen, or of the home page's row: the server gives back as many, so that those of the
  // pages loaded since stay.
  function cardsShown() {
    return document.querySelectorAll('#content .grid [data-serie], #content [data-row] [data-serie]').length;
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
        headers: { 'X-Live': String(cardsShown()) },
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
      return;
    }
    // A menu or a dialog was opened while it was on its way: asked for again once it is closed.
    if (typing()) {
      wanted = true;
      detail.shouldSwap = false;
      return;
    }
    // An import sends events without end, most of them about series a filtered list does not show: it is left alone.
    if (detail.serverResponse === last && !pictures) {
      detail.shouldSwap = false;
      return;
    }
    last = detail.serverResponse;
    pictures = false;
  });

  document.body.addEventListener('htmx:afterSwap', (event) => {
    if (!event.detail.requestConfig?.headers?.['X-Live']) {
      last = null;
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
          pictures = true;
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
