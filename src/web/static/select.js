// Selecting series on the lists and the categories page: a click toggles, Shift+click takes a range, Ctrl+click starts
// selecting, Escape ends. What is decided without the page is `selection.js`. No library, no inline script: the pages'
// CSP allows these files only.
import { Selection, nextMark, scope } from './selection.js';

(() => {
  const selection = new Selection();
  let selecting = false;
  let shownIn = null;
  let message = '';

  const bar = () => document.querySelector('[data-select]');
  const cards = () => [...document.querySelectorAll('.grid [data-serie]')];
  const idOf = (card) => Number(card.dataset.serie);
  const order = () => cards().map(idOf);

  function draw() {
    const root = bar();
    if (!root) return;
    root.querySelector('[data-select-start]').hidden = selecting;
    root.querySelector('[data-select-actions]').hidden = !selecting;
    root.querySelector('[data-select-count]').textContent = String(selection.size);
    root.querySelector('[data-select-message]').textContent = message;
    for (const button of root.querySelectorAll('[data-needs-selection]')) button.disabled = selection.size === 0;
    for (const card of cards()) {
      const selected = selecting && selection.has(idOf(card));
      card.classList.toggle('selected', selected);
      if (selecting) {
        card.setAttribute('role', 'checkbox');
        card.setAttribute('aria-checked', String(selected));
      } else {
        card.removeAttribute('role');
        card.removeAttribute('aria-checked');
      }
    }
  }

  function stop() {
    selecting = false;
    message = '';
    selection.clear();
    draw();
  }

  // Every serie of the list, the pages not loaded yet included; a category is whole on its page.
  async function matching() {
    if (location.pathname !== '/web/series') return order();
    const response = await fetch('/web/series/ids' + location.search);
    if (!response.ok || response.redirected) throw new Error(String(response.status));
    return response.json();
  }

  function failed() {
    message = bar()?.dataset.error ?? '';
    draw();
  }

  // The page's content, fetched again from the address on screen: covers and marks follow what was done.
  function refresh() {
    window.htmx?.ajax('GET', location.pathname + location.search, { target: '#content' });
  }

  async function send(path, fields) {
    const body = new URLSearchParams(fields);
    for (const id of selection.ids) body.append('serie', String(id));
    message = '';
    try {
      const response = await fetch(path, { method: 'POST', body });
      if (!response.ok || response.redirected) throw new Error(String(response.status));
      const outcome = await response.json();
      if (outcome.failed > 0) message = `${bar()?.dataset.failed ?? ''} ${outcome.failed}`;
    } catch {
      failed();
      return;
    }
    refresh();
  }

  function apply(what, dialog) {
    if (what === 'read' || what === 'unread') {
      send('/web/series/batch/read', { read: String(what === 'read') });
    } else if (what === 'rank') {
      send('/web/series/batch/rank', { rank: dialog.querySelector('input[name="rank"]:checked').value });
    } else {
      const fields = [];
      for (const box of dialog.querySelectorAll('[data-category]')) {
        if (box.dataset.mark !== 'keep') fields.push([box.dataset.mark, box.dataset.category]);
      }
      if (fields.length > 0) send('/web/series/batch/categories', fields);
    }
  }

  function showMark(box, mark) {
    box.dataset.mark = mark;
    box.checked = mark === 'add';
    box.indeterminate = mark === 'keep';
  }

  function open(name) {
    const dialog = bar().querySelector(`[data-dialog="${name}"]`);
    for (const box of dialog.querySelectorAll('[data-category]')) showMark(box, 'keep');
    dialog.showModal();
  }

  // Before htmx's own handler on the card: selecting does not follow the link.
  function clickCard(event, card) {
    const picking = selecting || event.ctrlKey || event.metaKey;
    if (!picking || !bar()) return;
    event.preventDefault();
    event.stopPropagation();
    selecting = true;
    shownIn = scope(location.pathname, location.search);
    if (event.shiftKey) selection.range(order(), idOf(card));
    else selection.toggle(idOf(card));
    // Unselecting the last serie ends the selection.
    if (selection.size === 0) stop();
    else draw();
  }

  document.addEventListener(
    'click',
    (event) => {
      if (!(event.target instanceof Element)) return;
      const card = event.target.closest('.grid [data-serie]');
      if (card) clickCard(event, card);
    },
    true,
  );

  document.addEventListener('click', (event) => {
    if (!(event.target instanceof Element) || !bar()) return;
    const box = event.target.closest('[data-category]');
    // The click has toggled the box already: its own state says what comes next.
    if (box) showMark(box, nextMark(box.dataset.mark));
    const button = event.target.closest('button');
    if (!button || !button.closest('[data-select]')) return;
    if (button.hasAttribute('data-select-start')) {
      selecting = true;
      shownIn = scope(location.pathname, location.search);
      draw();
    } else if (button.hasAttribute('data-select-done')) {
      stop();
    } else if (button.hasAttribute('data-select-all')) {
      matching().then((ids) => {
        selection.add(ids);
        draw();
      }, failed);
    } else if (button.dataset.open) {
      open(button.dataset.open);
    } else if (button.hasAttribute('data-close')) {
      button.closest('dialog').close();
    } else if (button.dataset.apply) {
      const dialog = button.closest('dialog');
      dialog.close();
      apply(button.dataset.apply, dialog);
    }
  });

  document.addEventListener('keydown', (event) => {
    if (event.key !== 'Escape' || !selecting || event.defaultPrevented) return;
    // It closes a dialog or a menu first.
    if (document.querySelector('dialog[open], details.drop[open]')) return;
    stop();
  });

  // The content changed: another tab ends the selection, a filter trims it.
  document.addEventListener('htmx:afterSettle', () => {
    if (!selecting) return;
    if (!bar() || scope(location.pathname, location.search) !== shownIn) {
      stop();
      return;
    }
    draw();
    if (selection.size === 0) return;
    matching().then((ids) => {
      selection.keep(ids);
      // The filter or the action took every serie selected.
      if (selection.size === 0) stop();
      else draw();
    }, failed);
  });
})();
