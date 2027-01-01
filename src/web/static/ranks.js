// Giving a serie a rank: the dialog of a serie's page, and the tier list, whose posters are dragged with the mouse from a
// rank to another and held on a touch screen for the same dialog. No library, no inline script: the pages' CSP allows
// these files only.
import { post, refresh } from './send.js';

(() => {
  // How far the mouse goes before a press is a drag, and a finger before it is no longer held, in pixels.
  const DRAG = 5;
  const WOBBLE = 10;
  const HOLD = 500;
  // Near the edge of a list, a drag scrolls it: how near, and how fast at most, in pixels a frame.
  const EDGE = 48;
  const SPEED = 14;

  const tiers = () => document.querySelector('[data-tiers]');
  const dialogOf = () => document.querySelector('[data-rank-dialog]');
  const element = (event) => (event.target instanceof Element ? event.target : null);

  function say(message) {
    const status = document.querySelector('[data-rank-message]');
    if (status) status.textContent = message;
  }

  // Null once the serie has the rank (empty: none), else why not. One that did not change is one refused.
  async function give(serie, rank, root) {
    const answer = await post('/web/series/batch/rank', new URLSearchParams({ serie, rank }), root);
    return answer.done && answer.failed === 0 ? null : (root?.dataset.error ?? '');
  }

  // ---- the dialog ------------------------------------------------------------------------------------------------

  // The serie it is open for, and what to do with the rank chosen.
  let asked = null;

  function ask(rank, title, chosen) {
    const dialog = dialogOf();
    if (!dialog || dialog.open) return;
    asked = { rank, chosen };
    const serie = dialog.querySelector('[data-rank-serie]');
    serie.textContent = title;
    serie.hidden = !title;
    dialog.querySelector('[data-no-rank]').hidden = !rank;
    for (const choice of dialog.querySelectorAll('input')) choice.checked = rank !== '' && choice.value === rank;
    dialog.querySelector('[data-rank-apply]').disabled = !rank;
    dialog.showModal();
  }

  document.addEventListener('change', (event) => {
    const dialog = element(event)?.closest('[data-rank-dialog]');
    if (dialog) dialog.querySelector('[data-rank-apply]').disabled = false;
  });

  document.addEventListener('click', (event) => {
    const button = element(event)?.closest('button');
    if (!button) return;
    if (button.hasAttribute('data-rate')) {
      const serie = button.dataset.rate;
      ask(button.dataset.rank, '', async (rank) => {
        say('');
        const refused = await give(serie, rank, dialogOf());
        if (refused === null) refresh();
        else say(refused);
      });
    } else if (button.hasAttribute('data-rank-close')) {
      button.closest('dialog').close();
    } else if (button.hasAttribute('data-rank-apply')) {
      const dialog = button.closest('dialog');
      const chosen = dialog.querySelector('input:checked');
      dialog.close();
      if (chosen && asked && chosen.value !== asked.rank) asked.chosen(chosen.value);
    }
  });

  // ---- the tier list ---------------------------------------------------------------------------------------------

  const tierOf = (card) => card.closest('[data-tier]');
  const titleOf = (card) => card.querySelector('.card-title').textContent;

  // Among the series of a rank, by title: the server tells the place of each among them all.
  function put(card, tier) {
    const list = tier.querySelector('[data-tier-series]');
    const place = Number(card.dataset.place);
    const next = [...list.children].find((other) => other !== card && Number(other.dataset.place) > place);
    list.insertBefore(card, next ?? null);
  }

  // Changes are sent one after the other, so that the last one made is the last one stored.
  let sending = Promise.resolve();
  let unsent = 0;

  // The page is left as it is, by `live.js`, while a poster is dragged or a change is on its way.
  function mark() {
    tiers()?.toggleAttribute('data-busy', unsent > 0 || drag?.ghost != null);
  }

  function move(card, tier) {
    const page = tiers();
    const from = tierOf(card);
    if (tier === from) return;
    // The rank the server knows, where the poster goes back to when a change is refused.
    card.stored ??= from;
    put(card, tier);
    say('');
    card.change = (card.change ?? 0) + 1;
    const change = card.change;
    unsent += 1;
    mark();
    sending = sending.then(async () => {
      const refused = await give(card.dataset.tierCard, tier.dataset.tier, dialogOf());
      if (refused === null) card.stored = tier;
      // Left where it is when it was moved again since.
      else if (card.change === change) put(card, card.stored);
      unsent -= 1;
      if (tiers() !== page) return;
      if (refused !== null) say(refused);
      mark();
    });
  }

  // ---- dragged with the mouse ----

  let drag = null;
  // The click that ends a drag or a hold opens no serie.
  let swallow = false;

  function target(x, y) {
    return document.elementFromPoint(x, y)?.closest('[data-tier]') ?? null;
  }

  function aim() {
    const over = target(drag.x, drag.y);
    if (over === drag.over) return;
    drag.over?.classList.remove('aimed');
    over?.classList.add('aimed');
    drag.over = over;
  }

  function scroll() {
    if (!drag?.ghost) return;
    for (const list of document.querySelectorAll('[data-tier-scroll]')) {
      const box = list.getBoundingClientRect();
      if (drag.x < box.left || drag.x > box.right || drag.y < box.top || drag.y > box.bottom) continue;
      const above = Math.max(0, EDGE - (drag.y - box.top));
      const below = Math.max(0, EDGE - (box.bottom - drag.y));
      list.scrollTop += Math.round(((below - above) / EDGE) * SPEED);
    }
    aim();
    drag.frame = requestAnimationFrame(scroll);
  }

  function lift() {
    const ghost = drag.card.cloneNode(true);
    ghost.classList.add('tier-ghost');
    ghost.removeAttribute('data-tier-card');
    ghost.setAttribute('aria-hidden', 'true');
    document.body.append(ghost);
    drag.ghost = ghost;
    drag.card.classList.add('lifted');
    document.documentElement.classList.add('dragging');
    mark();
    drag.frame = requestAnimationFrame(scroll);
  }

  function drop(event, kept) {
    if (!drag) return;
    const { card, ghost, over, frame } = drag;
    if (ghost) {
      cancelAnimationFrame(frame);
      ghost.remove();
      card.classList.remove('lifted');
      over?.classList.remove('aimed');
      document.documentElement.classList.remove('dragging');
      swallow = true;
    }
    drag = null;
    if (!ghost) return;
    const tier = kept ? target(event.clientX, event.clientY) : null;
    // Gone when the user left the page meanwhile.
    if (tier && card.isConnected) move(card, tier);
    mark();
  }

  // ---- held with a finger ----

  let held = null;

  function release() {
    clearTimeout(held?.timer);
    held = null;
  }

  function hold(card) {
    release();
    swallow = true;
    ask(tierOf(card).dataset.tier, titleOf(card), (rank) => {
      const tier = [...document.querySelectorAll('[data-tier]')].find((tier) => tier.dataset.tier === rank);
      if (tier && card.isConnected) move(card, tier);
    });
  }

  document.addEventListener('pointerdown', (event) => {
    swallow = false;
    release();
    const card = element(event)?.closest('[data-can-rank] [data-tier-card]');
    if (!card || event.button !== 0 || !event.isPrimary || drag) return;
    const { clientX: x, clientY: y } = event;
    if (event.pointerType === 'mouse') drag = { card, from: [x, y], x, y, over: null, ghost: null };
    else held = { card, from: [x, y], timer: setTimeout(() => hold(card), HOLD) };
  });

  document.addEventListener('pointermove', (event) => {
    const { clientX: x, clientY: y } = event;
    const far = ([left, top], most) => Math.hypot(x - left, y - top) > most;
    if (held && far(held.from, WOBBLE)) release();
    if (!drag || event.pointerType !== 'mouse') return;
    // Released out of the window.
    if (event.buttons === 0) {
      drop(event, false);
      return;
    }
    Object.assign(drag, { x, y });
    if (!drag.ghost && far(drag.from, DRAG)) {
      lift();
      drag.card.setPointerCapture(event.pointerId);
    }
    if (!drag.ghost) return;
    drag.ghost.style.left = `${x}px`;
    drag.ghost.style.top = `${y}px`;
    aim();
  });

  document.addEventListener('pointerup', (event) => {
    release();
    drop(event, true);
  });
  document.addEventListener('pointercancel', (event) => {
    release();
    drop(event, false);
  });

  document.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && drag?.ghost) drop(event, false);
  });

  // The menu of a link, which a finger held opens too, maybe before its time here.
  document.addEventListener('contextmenu', (event) => {
    const card = element(event)?.closest('[data-can-rank] [data-tier-card]');
    if (!card || (!held && !dialogOf()?.open)) return;
    event.preventDefault();
    if (held) hold(card);
  });

  // Before htmx's own handler on the poster. A click of the keyboard has no `detail`.
  document.addEventListener(
    'click',
    (event) => {
      if (!swallow || event.detail === 0 || !element(event)?.closest('[data-tier-card]')) return;
      swallow = false;
      event.preventDefault();
      event.stopPropagation();
    },
    true,
  );

  // A live update swaps the page: its lists stay where they were scrolled.
  let scrolled = null;
  const lists = () => [...document.querySelectorAll('[data-tier-scroll]')];
  const live = (event) => event.detail.requestConfig?.headers?.['X-Live'];
  document.addEventListener('htmx:beforeSwap', (event) => {
    scrolled = live(event) ? lists().map((list) => list.scrollTop) : null;
  });
  document.addEventListener('htmx:afterSwap', () => {
    lists().forEach((list, index) => {
      list.scrollTop = scrolled?.[index] ?? 0;
    });
    scrolled = null;
  });
})();
