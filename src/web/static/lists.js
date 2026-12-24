// Opens the lists of series with the search, filters and order remembered (`filters.js` tells which), kept in
// `sessionStorage`: until the browser tab is closed or the user signs out. Whether the libraries share them is
// `data-shared-filters` on `<html>`, set by `ui.js`. No library, no inline script: the pages' CSP allows these files
// only.
import { FilterMemory } from './filters.js';

(() => {
  const KEY = 'manax.filters';
  const LIST = '/web/series';

  // Signing out leads there.
  if (location.pathname === '/web/login') {
    try {
      sessionStorage.removeItem(KEY);
    } catch {
      // Storage is off: nothing was kept.
    }
    return;
  }

  // Signed in as someone else from another tab: theirs are not these.
  const user = document.querySelector('.who-name')?.textContent ?? '';

  function restored() {
    try {
      const saved = JSON.parse(sessionStorage.getItem(KEY));
      return new FilterMemory(saved?.user === user ? saved : null);
    } catch {
      // Storage is off, or what it holds is broken.
      return new FilterMemory();
    }
  }

  const memory = restored();

  // The setting may have changed since, in another tab too.
  function followSetting() {
    memory.share(document.documentElement.dataset.sharedFilters !== 'off');
  }

  // Remembers what the list on screen is filtered on.
  function remember() {
    if (location.pathname !== LIST) return;
    followSetting();
    memory.shown(location.search);
    try {
      sessionStorage.setItem(KEY, JSON.stringify({ user, ...memory.save() }));
    } catch {
      // Storage is off: only kept while the page is open.
    }
  }

  // A link followed within the page. The form of the list and its next pages always tell their order: left as they are.
  document.addEventListener('htmx:configRequest', (event) => {
    const { detail } = event;
    if (!(detail.elt instanceof HTMLAnchorElement)) return;
    const url = new URL(detail.path, location.origin);
    if (url.pathname !== LIST) return;
    followSetting();
    const search = memory.complete(url.search);
    if (search !== null) detail.path = LIST + search;
  });
  document.addEventListener('htmx:afterSettle', remember);

  // A page loaded whole. Not when going back or reloading, which show the address as it is.
  if (location.pathname === LIST && performance.getEntriesByType('navigation')[0]?.type === 'navigate') {
    followSetting();
    const search = memory.complete(location.search);
    if (search !== null) {
      location.replace(LIST + search);
      return;
    }
  }
  remember();
})();
