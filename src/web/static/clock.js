// How long a chapter was read and what of it is still to report, for the reader (`reader.js`), which sends it. The
// seconds are those the page was visible: a tab left open in the background does not count. No DOM here: tested by
// `node --test` (`tests/js/`).

export class ReadingClock {
  // `now` tells the time in milliseconds.
  constructor(now, visible) {
    this.now = now;
    this.counted = 0;
    this.since = visible ? now() : null;
    this.reported = -1;
  }

  get milliseconds() {
    return this.counted + (this.since === null ? 0 : this.now() - this.since);
  }

  hide() {
    this.counted = this.milliseconds;
    this.since = null;
  }

  show() {
    this.counted = this.milliseconds;
    this.since = this.now();
  }

  // What to report with the user at page `reached`: the page and the whole seconds since the last report, or null when
  // there is nothing new. What is given is counted as reported; the fraction of a second stays for the next.
  report(reached) {
    const read = this.milliseconds;
    const seconds = Math.floor(read / 1000);
    if (reached === this.reported && seconds === 0) return null;
    this.counted = read - seconds * 1000;
    if (this.since !== null) this.since = this.now();
    this.reported = reached;
    return { page: reached, seconds };
  }
}
