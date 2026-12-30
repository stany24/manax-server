// Selecting series on the lists and the categories page: a click toggles, Shift+click takes a range, Ctrl+click starts
// selecting, Escape ends. What is decided without the page is `selection.js`. No library, no inline script: the pages'
// CSP allows these files only. The categories dialog of a serie's page is here too: it sends to the same route.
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

  // Every serie of the list, the pages not loaded yet included.
  async function matching() {
    const response = await fetch(`${location.pathname}/ids${location.search}`);
    if (!response.ok || response.redirected) throw new Error(String(response.status));
    return response.json();
  }

  function failed() {
    message = bar()?.dataset.error ?? '';
    draw();
  }

  // The page's content, fetched again from the address on screen: covers and marks follow what was done. Asked from
  // `#live`, which adds no entry to the history.
  function refresh() {
    window.htmx?.ajax('GET', location.pathname + location.search, {
      source: '#live',
      target: '#content',
      swap: 'innerHTML show:window:top',
    });
  }

  // What the server did not change, or why it refused: texts of `root`.
  async function post(path, body, root) {
    try {
      const response = await fetch(path, { method: 'POST', body });
      // The one conflict: the name of a new category.
      if (response.status === 409) return { done: false, message: root?.dataset.taken ?? '' };
      if (!response.ok || response.redirected) throw new Error(String(response.status));
      const outcome = await response.json();
      return { done: true, message: outcome.failed > 0 ? `${root?.dataset.failed ?? ''} ${outcome.failed}` : '' };
    } catch {
      return { done: false, message: root?.dataset.error ?? '' };
    }
  }

  async function send(path, fields) {
    const body = new URLSearchParams(fields);
    for (const id of selection.ids) body.append('serie', String(id));
    message = '';
    const answer = await post(path, body, bar());
    message = answer.message;
    if (answer.done) refresh();
    else draw();
  }

  const serieDialog = () => document.querySelector('[data-serie-categories]');
  const newCategory = (dialog) => dialog.querySelector('[data-new-category]');

  async function applyToSerie(dialog) {
    dialog.close();
    const body = new URLSearchParams();
    for (const box of dialog.querySelectorAll('[data-held]')) {
      if (box.checked !== box.defaultChecked) body.append(box.checked ? 'add' : 'remove', box.dataset.held);
    }
    const name = newCategory(dialog).value.trim();
    if (name) body.append('new', name);
    if ([...body].length === 0) return;
    body.append('serie', dialog.dataset.serieCategories);
    const answer = await post('/web/series/batch/categories', body, dialog);
    const status = document.querySelector('[data-serie-categories-message]');
    if (status) status.textContent = answer.message;
    if (answer.done) refresh();
  }

  function apply(what, dialog) {
    if (what === 'read' || what === 'unread') {
      send('/web/series/batch/read', { read: String(what === 'read') });
    } else if (what === 'rank') {
      send('/web/series/batch/rank', { rank: dialog.querySelector('input[name="rank"]:checked').value });
    } else {
      const fields = [];
      const name = newCategory(dialog).value.trim();
      if (name) fields.push(['new', name]);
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
    const field = newCategory(dialog);
    if (field) field.value = '';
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

  document.addEventListener('click', (event) => {
    const button = event.target instanceof Element ? event.target.closest('button') : null;
    const dialog = serieDialog();
    if (!button || !dialog) return;
    if (button.hasAttribute('data-serie-categories-open')) {
      // As the page shows them: what a cancelled dialog was left with is gone.
      for (const box of dialog.querySelectorAll('[data-held]')) box.checked = box.defaultChecked;
      newCategory(dialog).value = '';
      dialog.showModal();
    } else if (button.hasAttribute('data-serie-categories-close')) {
      dialog.close();
    } else if (button.hasAttribute('data-serie-categories-apply')) {
      applyToSerie(dialog);
    }
  });

  // Enter in the field applies, as the dialog's button.
  document.addEventListener('keydown', (event) => {
    if (event.key !== 'Enter' || !(event.target instanceof Element) || !event.target.matches('[data-new-category]')) return;
    event.preventDefault();
    event.target.closest('dialog').querySelector('.button.primary').click();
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
