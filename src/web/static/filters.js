// The search, filters and order of the lists of series, for `lists.js`, which keeps them as long as the browser tab:
// one for every library ("All series" counts as one) or one each, as the user picked in the settings. A library is its
// id as text, '' for all series; what a list is filtered on is its query string without the library and the page. The
// categories have a memory of their own, by `category`. No DOM here: tested by `node --test` (`tests/js/`).

// What narrows and orders a list, of the query string of its address.
function filtersOf(params) {
  const kept = [...params].filter(([name, value]) => name !== 'library' && name !== 'category' && name !== 'page' && value !== '');
  return new URLSearchParams(kept).toString();
}

export class FilterMemory {
  // `saved` is what `save` gave, or null; `tab` the name of what the lists are told apart by in their addresses.
  constructor(saved = null, tab = 'library') {
    this.tab = tab;
    const text = (value) => (typeof value === 'string' ? value : '');
    this.shared = saved?.shared !== false;
    // The one of every library when shared, else what a library without its own starts from.
    this.base = text(saved?.base);
    this.own = new Map((Array.isArray(saved?.own) ? saved.own : []).map(([library, filters]) => [text(library), text(filters)]));
    // The library shown last.
    this.last = text(saved?.last);
    // The one an address without any shows: '' is all series, but the categories page shows the first category.
    this.first = text(saved?.first);
  }

  save() {
    return { shared: this.shared, base: this.base, own: [...this.own], last: this.last, first: this.first };
  }

  // Shared, every library takes the filters of the one shown last; no longer shared, each starts from those.
  share(shared) {
    if (shared === this.shared) return;
    if (shared) this.base = this.own.get(this.last) ?? this.base;
    this.own.clear();
    this.shared = shared;
  }

  // The list with this query string is shown, `first` being the one shown without a library or category.
  shown(search, first = '') {
    const params = new URLSearchParams(search);
    this.first = first;
    this.last = params.get(this.tab) ?? first;
    if (this.shared) this.base = filtersOf(params);
    else this.own.set(this.last, filtersOf(params));
  }

  // The query string to open the list with instead of `search`: a link to a library alone takes what is remembered, one
  // with filters and no order the order remembered. Null when there is nothing to add.
  complete(search) {
    const params = new URLSearchParams(search);
    if (params.has('sort')) return null;
    const library = params.get(this.tab) ?? this.first;
    const remembered = new URLSearchParams((this.shared ? null : this.own.get(library)) ?? this.base);
    const bare = filtersOf(params) === '';
    let added = false;
    for (const [name, value] of remembered) {
      if (!bare && name !== 'sort' && name !== 'order') continue;
      params.append(name, value);
      added = true;
    }
    return added ? `?${params}` : null;
  }
}
