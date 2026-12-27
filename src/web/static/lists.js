// Opens the lists of series and the categories with the search, filters and order remembered (`filters.js` tells which), kept in
// `sessionStorage`: until the browser tab is closed or the user signs out. Whether the libraries share them is
// `data-shared-filters` on `<html>`, set by `ui.js`. No library, no inline script: the pages' CSP allows these files
// only.
import { FilterMemory } from './filters.js';

(() => {
  // By the page of the lists: where its memory is kept, and what tells its lists apart.
  const PAGES = {
    '/web/series': { key: 'manax.filters', tab: 'library' },
    '/web/categories': { key: 'manax.category-filters', tab: 'category' },
  };

  // Signing out leads there.
  if (location.pathname === '/web/login') {
    try {
      for (const { key } of Object.values(PAGES)) sessionStorage.removeItem(key);
    } catch {
      // Storage is off: nothing was kept.
    }
    return;
  }

  // Signed in as someone else from another tab: theirs are not these.
  const user = document.querySelector('.who-name')?.textContent ?? '';

  function restored({ key, tab }) {
    try {
      const saved = JSON.parse(sessionStorage.getItem(key));
      return new FilterMemory(saved?.user === user ? saved : null, tab);
    } catch {
      // Storage is off, or what it holds is broken.
      return new FilterMemory(null, tab);
    }
  }

  const memories = new Map(Object.entries(PAGES).map(([path, page]) => [path, restored(page)]));

  // The setting may have changed since, in another tab too.
  function followSetting(memory) {
    memory.share(document.documentElement.dataset.sharedFilters !== 'off');
  }

  // The category shown when the address names none: that of the first tab.
  function firstCategory() {
    const tab = document.querySelector('.tabs a[href*="?category="]');
    return tab ? (new URL(tab.href).searchParams.get('category') ?? '') : '';
  }

  // Remembers what the list on screen is filtered on.
  function remember() {
    const memory = memories.get(location.pathname);
    if (!memory) return;
    const { key, tab } = PAGES[location.pathname];
    // An empty category has no form: nothing was filtered.
    if (!document.querySelector('form.filters')) return;
    followSetting(memory);
    memory.shown(location.search, tab === 'category' ? firstCategory() : '');
    try {
      sessionStorage.setItem(key, JSON.stringify({ user, ...memory.save() }));
    } catch {
      // Storage is off: only kept while the page is open.
    }
  }

  // A link followed within the page. The form of the list and its next pages always tell their order: left as they are.
  document.addEventListener('htmx:configRequest', (event) => {
    const { detail } = event;
    if (!(detail.elt instanceof HTMLAnchorElement)) return;
    const url = new URL(detail.path, location.origin);
    const memory = memories.get(url.pathname);
    if (!memory) return;
    followSetting(memory);
    const search = memory.complete(url.search);
    if (search !== null) detail.path = url.pathname + search;
  });
  document.addEventListener('htmx:afterSettle', remember);

  // A page loaded whole. Not when going back or reloading, which show the address as it is.
  const opened = memories.get(location.pathname);
  if (opened && performance.getEntriesByType('navigation')[0]?.type === 'navigate') {
    followSetting(opened);
    const search = opened.complete(location.search);
    if (search !== null) {
      location.replace(location.pathname + search);
      return;
    }
  }
  remember();
})();
