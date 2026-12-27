// Where the user is in a chapter and what each move does, for the reader (`reader.js`), which draws it. No DOM here:
// tested by `node --test` (`tests/js/`).

export const MODES = ['ltr', 'rtl', 'double', 'double-rtl', 'strip'];

// The least a finger moves for a swipe, in pixels.
const SWIPE = 50;

const FORWARD = 1;
const BACKWARD = -1;

export class Pager {
  // `count` pages, opened on `start`, in the mode the user chose: one of `MODES`, or `auto`.
  constructor(count, start, choice) {
    this.count = count;
    // The page the user is on (the first of the view), and the page reached (the last of the view).
    this.page = Math.min(Math.max(start || 0, 0), Math.max(count - 1, 0));
    this.reached = this.page;
    // Until the server says how the pages are laid out, and when it cannot, each is alone in a strip.
    this.layout = { auto: 'strip', spreads: this.singles() };
    this.choose(choice);
  }

  singles() {
    return Array.from({ length: this.count }, (_, n) => [n]);
  }

  // What the server says of the pages: the mode auto stands for and the pages paired.
  lay(layout) {
    this.layout = layout;
    this.choose(this.choice);
  }

  choose(choice) {
    this.choice = MODES.includes(choice) ? choice : 'auto';
    this.mode = this.choice === 'auto' ? this.layout.auto : this.choice;
    const paired = this.mode === 'double' || this.mode === 'double-rtl';
    this.views = this.strip ? [] : paired ? this.layout.spreads : this.singles();
    this.show(this.views.findIndex((view) => view.includes(this.page)));
  }

  get strip() {
    return this.mode === 'strip';
  }

  get rightToLeft() {
    return this.mode === 'rtl' || this.mode === 'double-rtl';
  }

  // The pages on screen in a paged mode, in reading order.
  get view() {
    return this.views[this.index];
  }

  // The same, from left to right.
  get shown() {
    return this.rightToLeft ? [...this.view].reverse() : this.view;
  }

  show(index) {
    this.index = Math.max(0, index);
    if (this.view) {
      this.page = this.view[0];
      this.reached = this.view[this.view.length - 1];
    }
  }

  // The view `delta` turns away: `turned`, `end` past the last page, or null when nothing moves.
  turn(delta) {
    if (this.strip) return null;
    const target = this.index + delta;
    if (target >= this.views.length) return 'end';
    if (target < 0) return null;
    this.show(target);
    return 'turned';
  }

  // Straight to page `n`, in the view that holds it; a strip is scrolled there by the reader.
  jump(n) {
    if (!this.strip) this.show(this.views.findIndex((view) => view.includes(n)));
  }

  // The strip is scrolled to page `n`; whether that is a move.
  scrolled(n) {
    if (n === this.page && n === this.reached) return false;
    this.page = n;
    this.reached = n;
    return true;
  }

  // The pages worth loading around the view: `ahead` turns after it and one before, the nearest first.
  around(ahead) {
    const pages = [];
    for (let k = 1; k <= ahead; k += 1) {
      pages.push(...(this.views[this.index + k] ?? []));
      if (k === 1) pages.push(...(this.views[this.index - 1] ?? []));
    }
    return pages;
  }

  // "3 / 10", or "3–4 / 10" for a pair.
  get position() {
    const [first, last] = [this.page + 1, this.reached + 1];
    return (first === last ? String(first) : first + '–' + last) + ' / ' + this.count;
  }

  // The turn towards a side of the screen.
  towards(side) {
    return (side === 'left') === this.rightToLeft ? FORWARD : BACKWARD;
  }

  // What a key does: the turn it makes, `first`, `last`, or null for a key that is not the reader's.
  key(name, shift) {
    if (this.strip) return null;
    switch (name) {
      case 'ArrowLeft':
        return this.towards('left');
      case 'ArrowRight':
        return this.towards('right');
      case 'ArrowDown':
      case 'PageDown':
      case 'Enter':
        return FORWARD;
      case 'ArrowUp':
      case 'PageUp':
        return BACKWARD;
      case ' ':
        return shift ? BACKWARD : FORWARD;
      case 'Home':
        return 'first';
      case 'End':
        return 'last';
      default:
        return null;
    }
  }

  // The turn a tap makes, `x` from 0 at the left of the screen to 1 at its right; null in the middle.
  tap(x) {
    if (this.strip || (x >= 1 / 3 && x <= 2 / 3)) return null;
    return this.towards(x < 1 / 3 ? 'left' : 'right');
  }

  // The turn a swipe makes, by how far the finger went; null for a move too short or too steep.
  swipe(dx, dy) {
    if (this.strip || Math.abs(dx) < SWIPE || Math.abs(dx) < Math.abs(dy) * 1.5) return null;
    // A swipe to the left turns the page the way a finger on paper does: it shows what is on the right.
    return this.towards(dx < 0 ? 'right' : 'left');
  }
}
