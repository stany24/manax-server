// The look of the web UI that CSS alone cannot give: the theme, accent and series previews chosen, the page marked in the navigation, menus that
// close as menus do, placeholders while a page comes, and the newly added series taking turns. Loaded before the page is drawn, for the theme. No
// library, no inline script: the pages' CSP allows this file only.
(() => {
  'use strict';

  const THEME = 'manax.theme';
  const APPEARANCE = 'manax.appearance';
  // How long a newly added serie stays, as in the client.
  const TURN = 8000;

  // ---- theme -------------------------------------------------------------------------------------------------

  const dark = matchMedia('(prefers-color-scheme: dark)');

  function chosen() {
    try {
      const theme = localStorage.getItem(THEME);
      return theme === 'dark' || theme === 'light' ? theme : null;
    } catch {
      return null;
    }
  }

  // The theme chosen, else the system's.
  function showTheme(theme = chosen()) {
    document.documentElement.dataset.theme = theme || (dark.matches ? 'dark' : 'light');
  }

  function toggleTheme() {
    const theme = document.documentElement.dataset.theme === 'dark' ? 'light' : 'dark';
    try {
      localStorage.setItem(THEME, theme);
    } catch {
      // Storage is off: the theme is only kept while the page is open.
    }
    showTheme(theme);
  }

  showTheme();
  dark.addEventListener('change', () => showTheme());
  // Chosen in another tab.
  window.addEventListener('storage', (event) => {
    // Without a key, everything was cleared.
    if (event.key === THEME || event.key === null) showTheme();
    if (event.key === APPEARANCE || event.key === null) {
      appearance = savedAppearance();
      showAppearance();
      watchRow();
    }
  });

  // ---- accent ------------------------------------------------------------------------------------------------

  // The colours of the accent in each scheme, by the rule of the client's `theme.rs`: every text drawn with it keeps
  // a WCAG contrast of 4.5. A colour is its three channels, from 0 to 255.
  const READABLE = 4.5;
  const WHITE = [255, 255, 255];
  const BLACK = [0, 0, 0];
  const ON_LIGHT_FILL = [0x11, 0x12, 0x14];
  // The background of each scheme, what the accent is moved towards to stand out of it, and how much it tints
  // `accent-soft`.
  const LIGHT_SCHEME = { background: [0xf7, 0xf7, 0xf8], stronger: BLACK, soft: 0.12 };
  const DARK_SCHEME = { background: [0x0e, 0x0f, 0x11], stronger: WHITE, soft: 0.16 };

  const mix = (from, to, amount) => from.map((channel, i) => channel + (to[i] - channel) * amount);

  function luminance(color) {
    const [r, g, b] = color.map((value) => {
      const channel = value / 255;
      return channel <= 0.03928 ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
  }

  function contrast(one, other) {
    const [a, b] = [luminance(one), luminance(other)];
    return (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
  }

  // Moved by steps of 5 % until it is readable.
  function readableOver(color, behind, towards) {
    for (let step = 0; step <= 20; step += 1) {
      const moved = mix(color, towards, step / 20);
      if (contrast(moved, behind) >= READABLE) return moved;
    }
    return towards;
  }

  const hexOf = (color) => '#' + color.map((channel) => Math.round(channel).toString(16).padStart(2, '0')).join('');

  // Six hex digits, with or without their `#`; null for anything else.
  function parseColor(text) {
    const digits = /^#?([0-9a-f]{6})$/i.exec(String(text).trim());
    return digits && [0, 2, 4].map((at) => parseInt(digits[1].slice(at, at + 2), 16));
  }

  function showAccent(hex) {
    const accent = parseColor(hex);
    const onFill = contrast(accent, WHITE) >= 3 ? WHITE : ON_LIGHT_FILL;
    const [light, dark] = [LIGHT_SCHEME, DARK_SCHEME].map(({ background, stronger, soft }) => {
      const tinted = mix(background, accent, soft);
      return {
        accent: readableOver(accent, background, stronger),
        soft: tinted,
        softText: readableOver(accent, tinted, stronger),
      };
    });
    const both = (name) => `light-dark(${hexOf(light[name])}, ${hexOf(dark[name])})`;
    const { style } = document.documentElement;
    style.setProperty('--accent', both('accent'));
    style.setProperty('--accent-fill', hexOf(readableOver(accent, onFill, onFill === WHITE ? BLACK : WHITE)));
    style.setProperty('--on-accent', hexOf(onFill));
    style.setProperty('--accent-soft', both('soft'));
    style.setProperty('--accent-soft-text', both('softText'));
  }

  // ---- appearance --------------------------------------------------------------------------------------------

  // The names and the defaults of the client's `appearance.json`, but for the accent, `#RRGGBB` here.
  const DEFAULTS = {
    accent: '#E5484D',
    previewWidth: 130,
    previewChapterCount: true,
    previewTitleOverCover: false,
    previewTitleLines: 2,
    sharedFilters: true,
  };
  const LIMITS = { previewWidth: [100, 260], previewTitleLines: [1, 5] };

  // The value as it is kept, or null when it is not one of the setting.
  function checked(name, value) {
    if (name === 'accent') {
      const color = parseColor(value);
      return color && hexOf(color).toUpperCase();
    }
    if (name in LIMITS) {
      const [least, most] = LIMITS[name];
      return Number.isFinite(value) ? Math.min(most, Math.max(least, Math.round(value))) : null;
    }
    return typeof value === 'boolean' ? value : null;
  }

  function savedAppearance() {
    let saved = null;
    try {
      saved = JSON.parse(localStorage.getItem(APPEARANCE));
    } catch {
      // Storage is off, or what it holds is broken: the defaults.
    }
    const values = { ...DEFAULTS };
    for (const name of Object.keys(DEFAULTS)) {
      values[name] = checked(name, saved?.[name]) ?? DEFAULTS[name];
    }
    return values;
  }

  let appearance = savedAppearance();

  function showAppearance() {
    const root = document.documentElement;
    showAccent(appearance.accent);
    root.style.setProperty('--preview-width', `${appearance.previewWidth}px`);
    root.style.setProperty('--title-lines', String(appearance.previewTitleLines));
    root.dataset.chapterCount = appearance.previewChapterCount ? 'on' : 'off';
    root.dataset.titles = appearance.previewTitleOverCover ? 'over' : 'below';
    // For `lists.js`.
    root.dataset.sharedFilters = appearance.sharedFilters ? 'on' : 'off';
    fillSettings();
  }

  // The fields of the settings page, when it is the one shown.
  function fillSettings() {
    const form = document.querySelector('[data-appearance]');
    if (!form) return;
    form.querySelector('[data-accent-picker]').value = appearance.accent.toLowerCase();
    form.querySelector('[data-accent-hex]').value = appearance.accent;
    for (const preset of form.querySelectorAll('[data-accent]')) {
      preset.setAttribute('aria-pressed', String(preset.dataset.accent === appearance.accent));
    }
    for (const field of form.querySelectorAll('[data-setting]')) {
      const value = appearance[field.dataset.setting];
      if (field.type === 'checkbox') field.checked = value;
      else field.value = String(value);
    }
  }

  // What is not a value of the setting leaves it as it is, and its field goes back to it.
  function choose(name, value) {
    const kept = checked(name, value);
    if (kept !== null) {
      appearance[name] = kept;
      try {
        localStorage.setItem(APPEARANCE, JSON.stringify(appearance));
      } catch {
        // Storage is off: only kept while the page is open.
      }
    }
    showAppearance();
  }

  showAppearance();

  // While the picker is open, shown but not saved.
  document.addEventListener('input', (event) => {
    if (event.target.matches('[data-accent-picker]')) showAccent(event.target.value);
  });

  document.addEventListener('change', (event) => {
    const field = event.target;
    if (field.matches('[data-accent-picker], [data-accent-hex]')) choose('accent', field.value);
    else if (field.matches('[data-setting]')) {
      choose(field.dataset.setting, field.type === 'checkbox' ? field.checked : field.valueAsNumber);
    }
  });

  // ---- changing the password ---------------------------------------------------------------------------------

  // What the new password still lacks, by the rule of the library's `password.rs`, which the server checks again. The
  // button does not wait for the current one: a browser that fills it in tells no script until the page is used.
  function showPasswordRules() {
    const form = document.querySelector('[data-password-form]');
    if (!form) return;
    const { password, confirmation } = form.elements;
    const characters = [...password.value];
    const met = {
      length: characters.length >= Number(form.dataset.minLength),
      lowercase: /[a-z]/.test(password.value),
      uppercase: /[A-Z]/.test(password.value),
      'digit-or-special': characters.some((c) => /[0-9]/.test(c) || form.dataset.special.includes(c)),
    };
    for (const rule of form.querySelectorAll('[data-rule]')) rule.classList.toggle('met', met[rule.dataset.rule]);
    const same = password.value === confirmation.value;
    form.querySelector('[data-mismatch]').hidden = same || confirmation.value === '';
    form.querySelector('[type="submit"]').disabled = !same || Object.values(met).includes(false);
  }

  document.addEventListener('input', (event) => {
    if (event.target.closest('[data-password-form]')) showPasswordRules();
  });

  // Sent once: a second request would come with the session the first one ended.
  document.addEventListener('submit', (event) => {
    if (event.target.matches('[data-password-form]')) event.target.querySelector('[type="submit"]').disabled = true;
  });

  // ---- navigation --------------------------------------------------------------------------------------------

  // A page htmx swapped in tells the entry it is under; one loaded whole has it marked already.
  function markSection() {
    const at = document.querySelector('#content > [data-at]');
    if (!at) return;
    for (const link of document.querySelectorAll('[data-section]')) {
      if (link.dataset.section.split(' ').includes(at.dataset.at)) link.setAttribute('aria-current', 'page');
      else link.removeAttribute('aria-current');
    }
  }

  // ---- placeholders ------------------------------------------------------------------------------------------

  // The navigation request under way, and the entries marked before its placeholder was shown.
  let asked = null;
  let marked = null;

  // The content is hidden, not removed: the link clicked may be in it, and htmx needs it where it is.
  function showPlaceholder(path) {
    const template = document.querySelector(`template[data-placeholder="${CSS.escape(path)}"]`);
    if (!template) return;
    const placeholder = document.getElementById('placeholder');
    placeholder.replaceChildren(template.content.cloneNode(true));
    placeholder.hidden = false;
    document.getElementById('content').hidden = true;
    marked = [...document.querySelectorAll('[data-section][aria-current]')];
    for (const link of document.querySelectorAll('[data-section]')) {
      if (link.dataset.section.split(' ').includes(template.dataset.at)) link.setAttribute('aria-current', 'page');
      else link.removeAttribute('aria-current');
    }
    window.scrollTo(0, 0);
  }

  // `failed`: nothing came to take its place, so the page left is the one still shown.
  function dropPlaceholder(failed) {
    if (!marked) return;
    document.getElementById('placeholder').hidden = true;
    document.getElementById('placeholder').replaceChildren();
    document.getElementById('content').hidden = false;
    if (failed) {
      for (const link of document.querySelectorAll('[data-section]')) link.removeAttribute('aria-current');
      for (const link of marked) link.setAttribute('aria-current', 'page');
    }
    marked = null;
  }

  document.addEventListener('htmx:beforeRequest', (event) => {
    const { elt, target, xhr, pathInfo } = event.detail;
    if (target?.id !== 'content' || !elt.matches('a')) return;
    // The last link clicked wins, whatever order the answers would come in.
    asked?.abort();
    dropPlaceholder(true);
    asked = xhr;
    showPlaceholder(pathInfo.requestPath);
  });

  document.addEventListener('htmx:afterSwap', (event) => {
    const { target, requestConfig } = event.detail;
    if (target?.id === 'content' && !requestConfig?.headers?.['X-Live']) dropPlaceholder(false);
  });

  for (const failure of ['htmx:sendError', 'htmx:sendAbort', 'htmx:timeout']) {
    document.addEventListener(failure, (event) => {
      if (event.detail.xhr === asked) dropPlaceholder(true);
    });
  }

  // ---- the history ---------------------------------------------------------------------------------------------

  // Its days and times come in UTC: written again in the time zone of the browser, a day over its first entry only.
  function showLocalTimes() {
    const two = (number) => String(number).padStart(2, '0');
    let above = null;
    for (const entry of document.querySelectorAll('[data-read]')) {
      const date = new Date(entry.dataset.read);
      const [year, month, day] = [date.getFullYear(), two(date.getMonth() + 1), two(date.getDate())];
      // As `Lang::date`.
      const { lang } = document.documentElement;
      let text = `${year}-${month}-${day}`;
      if (lang === 'de') text = `${day}.${month}.${year}`;
      else if (['es', 'fr', 'id', 'it', 'pt'].includes(lang)) text = `${day}/${month}/${year}`;
      const heading = entry.querySelector('.day');
      heading.textContent = text;
      heading.hidden = text === above;
      above = text;
      entry.querySelector('time').textContent = `${two(date.getHours())}:${two(date.getMinutes())}`;
    }
  }

  // ---- the next page of a list ---------------------------------------------------------------------------------

  // Asked for when its end is this many rows below the screen, as `ROW_MARGIN` in the client. htmx's own `revealed`
  // waits for the end itself to be on screen.
  const ROW_MARGIN = 2;
  let ends = null;

  function watchEnd() {
    ends?.disconnect();
    ends = null;
    const end = document.querySelector('.grid > .more[hx-trigger="near"]');
    const card = end?.parentElement.querySelector('.poster-card');
    if (!card) return;
    const row = card.offsetHeight + (parseFloat(getComputedStyle(end.parentElement).rowGap) || 0);
    ends = new IntersectionObserver(
      (entries, observer) => {
        if (!entries.some((entry) => entry.isIntersecting)) return;
        observer.disconnect();
        end.dispatchEvent(new CustomEvent('near'));
      },
      { rootMargin: `0px 0px ${Math.ceil(ROW_MARGIN * row)}px 0px` },
    );
    ends.observe(end);
  }

  // The height of a row follows the width of the page.
  window.addEventListener('resize', watchEnd);

  // ---- the row of new chapters ---------------------------------------------------------------------------------

  // As many whole cards as fit, at least as wide as those of the grids.
  function fitRow(row) {
    row.style.removeProperty('--row-card');
    const style = getComputedStyle(row);
    const least = parseFloat(style.gridAutoColumns);
    const gap = parseFloat(style.columnGap) || 0;
    const width = row.clientWidth - parseFloat(style.paddingLeft) - parseFloat(style.paddingRight);
    if (!(least > 0) || !(width > 0)) return;
    const count = Math.max(1, Math.floor((width + gap) / (least + gap)));
    row.style.setProperty('--row-card', `${(width - (count - 1) * gap) / count}px`);
  }

  // The arrows are there when the row scrolls, each off at its end.
  function showArrows(row) {
    const arrows = row.parentElement.querySelector('[data-arrows]');
    const room = row.scrollWidth - row.clientWidth;
    arrows.hidden = room < 1;
    arrows.querySelector('[data-scroll="-1"]').disabled = row.scrollLeft < 1;
    arrows.querySelector('[data-scroll="1"]').disabled = row.scrollLeft > room - 1;
  }

  // Its next cards are asked for while those after the ones in sight are still a screen of them.
  let rowEnd = null;

  function watchRow() {
    rowEnd?.disconnect();
    rowEnd = null;
    const row = document.querySelector('[data-row]');
    if (!row) return;
    fitRow(row);
    showArrows(row);
    const end = row.querySelector('.more');
    if (!end) return;
    rowEnd = new IntersectionObserver(
      (entries, observer) => {
        if (!entries.some((entry) => entry.isIntersecting)) return;
        observer.disconnect();
        end.dispatchEvent(new CustomEvent('near'));
      },
      { root: row, rootMargin: `0px ${row.clientWidth}px 0px 0px` },
    );
    rowEnd.observe(end);
  }

  window.addEventListener('resize', watchRow);
  // Scrolling does not bubble.
  document.addEventListener(
    'scroll',
    (event) => {
      if (event.target instanceof Element && event.target.matches('[data-row]')) showArrows(event.target);
    },
    { capture: true, passive: true },
  );
  document.addEventListener('click', (event) => {
    const button = event.target instanceof Element && event.target.closest('[data-scroll]');
    if (!button) return;
    const row = button.closest('section').querySelector('[data-row]');
    const gap = parseFloat(getComputedStyle(row).columnGap) || 0;
    // A screen of cards, the gap after the last one with it.
    row.scrollBy({
      left: Number(button.dataset.scroll) * (row.clientWidth - 16 + gap),
      behavior: calm.matches ? 'auto' : 'smooth',
    });
  });

  // ---- menus -------------------------------------------------------------------------------------------------

  function closeMenus(except) {
    for (const menu of document.querySelectorAll('details.drop[open]')) {
      if (menu !== except) menu.open = false;
    }
  }

  document.addEventListener('click', (event) => {
    if (!(event.target instanceof Element)) return;
    if (event.target.closest('[data-theme-toggle]')) toggleTheme();
    const preset = event.target.closest('[data-accent]');
    if (preset) choose('accent', preset.dataset.accent);
    closeMenus(event.target.closest('details.drop'));
  });

  document.addEventListener('keydown', (event) => {
    if (event.key !== 'Escape') return;
    const menu = document.querySelector('details.drop[open]');
    if (!menu) return;
    // Not a dialog around it too.
    event.preventDefault();
    closeMenus(null);
    menu.querySelector('summary').focus();
  });

  // ---- dropdowns ---------------------------------------------------------------------------------------------

  // Closes the panel once the click or the key has checked its row.
  function picked(dropdown) {
    setTimeout(() => {
      dropdown.open = false;
      dropdown.querySelector('summary').focus();
      dropdown.dispatchEvent(new CustomEvent('dropdown:picked'));
      // A form of that one choice is sent by making it.
      dropdown.closest('form[data-submit-on-pick]')?.requestSubmit();
    });
  }

  document.addEventListener('change', (event) => {
    const row = event.target.closest('.dropdown label');
    if (row) row.closest('.dropdown').querySelector('[data-shown]').textContent = row.textContent;
  });

  // The arrow keys click the radio they check, with no `detail`: they leave the panel open.
  document.addEventListener('click', (event) => {
    if (!(event.target instanceof Element) || event.detail === 0) return;
    const row = event.target.closest('.dropdown label');
    if (row) picked(row.closest('.dropdown'));
  });

  document.addEventListener('keydown', (event) => {
    if ((event.key !== 'Enter' && event.key !== ' ') || !event.target.matches('.dropdown input')) return;
    event.preventDefault();
    event.target.checked = true;
    picked(event.target.closest('.dropdown'));
  });

  // ---- newly added series --------------------------------------------------------------------------------------

  const calm = matchMedia('(prefers-reduced-motion: reduce)');
  let turning = null;

  function turnFeatured(root) {
    const slides = root.querySelector('[data-slides]');
    const controls = root.querySelector('[data-controls]');
    if (!slides || !controls) return null;
    const number = controls.querySelector('[data-number]');
    const count = slides.children.length;
    let timer = 0;

    const shown = () => Math.round(slides.scrollLeft / Math.max(1, slides.clientWidth));

    function step(by) {
      const to = (shown() + by + count) % count;
      slides.scrollTo({ left: to * slides.clientWidth, behavior: calm.matches ? 'auto' : 'smooth' });
    }

    // A turn by hand waits a full period before the next.
    function wait() {
      clearInterval(timer);
      if (!calm.matches) {
        timer = setInterval(() => {
          // Not under the pointer or the keyboard of someone reading it, nor in a tab nobody looks at.
          if (!document.hidden && !root.matches(':hover, :focus-within')) step(1);
        }, TURN);
      }
    }

    controls.hidden = false;
    controls.addEventListener('click', (event) => {
      const button = event.target.closest('[data-step]');
      if (!button) return;
      step(Number(button.dataset.step));
      wait();
    });
    slides.addEventListener(
      'scroll',
      () => {
        number.textContent = String(shown() + 1);
      },
      { passive: true },
    );
    wait();
    return { root, stop: () => clearInterval(timer) };
  }

  function scan() {
    markSection();
    fillSettings();
    showPasswordRules();
    showLocalTimes();
    watchEnd();
    watchRow();
    const root = document.querySelector('[data-featured]');
    if (turning && turning.root !== root) {
      turning.stop();
      turning = null;
    }
    if (root && !turning) turning = turnFeatured(root);
  }

  document.addEventListener('htmx:afterSettle', scan);
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', scan);
  else scan();
})();
