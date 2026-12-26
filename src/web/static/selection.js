// What selecting series decides without the page: which are selected, a range, what a filter leaves, and the three
// states of a category. `select.js` draws it.
export class Selection {
  ids = new Set();
  // The serie a range starts from.
  anchor = null;

  get size() {
    return this.ids.size;
  }

  has(id) {
    return this.ids.has(id);
  }

  toggle(id) {
    if (!this.ids.delete(id)) this.ids.add(id);
    this.anchor = id;
  }

  // Selects from the anchor to `id` in the order on screen; `id` alone is toggled without one.
  range(order, id) {
    const from = order.indexOf(this.anchor);
    const to = order.indexOf(id);
    if (from < 0 || to < 0) {
      this.toggle(id);
      return;
    }
    for (const between of order.slice(Math.min(from, to), Math.max(from, to) + 1)) this.ids.add(between);
  }

  add(ids) {
    for (const id of ids) this.ids.add(id);
  }

  // Drops those no longer shown: no action reaches a serie out of sight.
  keep(shown) {
    const still = new Set(shown);
    for (const id of this.ids) {
      if (!still.has(id)) this.ids.delete(id);
    }
  }

  clear() {
    this.ids.clear();
    this.anchor = null;
  }
}

// The tab an address shows: the selection does not follow to another.
export function scope(pathname, search) {
  const params = new URLSearchParams(search);
  return `${pathname}?${params.get('library') ?? ''}&${params.get('category') ?? ''}`;
}

// A category is left as it is, then added to, then removed from.
export function nextMark(mark) {
  return { keep: 'add', add: 'remove', remove: 'keep' }[mark] ?? 'keep';
}
