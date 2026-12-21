// The look of the web UI that CSS alone cannot give: the theme chosen, the page marked in the navigation, menus that
// close as menus do, and the newly added series taking turns. Loaded before the page is drawn, for the theme. No
// library, no inline script: the pages' CSP allows this file only.
(() => {
  'use strict';

  const THEME = 'manax.theme';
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
    if (event.key === THEME) showTheme();
  });

  // ---- navigation --------------------------------------------------------------------------------------------

  // The entry a path is under: the rule of `section` in `mod.rs`, for the pages htmx swaps in.
  function section(path) {
    const own = /^\/web\/(categories|ranks|stats)$/.exec(path);
    if (own) return own[1];
    return /^\/web(\/series(\/.+)?|\/chapters\/.+)?$/.test(path) ? 'home' : '';
  }

  function markSection() {
    const current = section(location.pathname);
    for (const link of document.querySelectorAll('[data-section]')) {
      if (link.dataset.section === current) link.setAttribute('aria-current', 'page');
      else link.removeAttribute('aria-current');
    }
  }

  // ---- menus -------------------------------------------------------------------------------------------------

  function closeMenus(except) {
    for (const menu of document.querySelectorAll('details.drop[open]')) {
      if (menu !== except) menu.open = false;
    }
  }

  document.addEventListener('click', (event) => {
    if (!(event.target instanceof Element)) return;
    if (event.target.closest('[data-theme-toggle]')) toggleTheme();
    closeMenus(event.target.closest('details.drop'));
  });

  document.addEventListener('keydown', (event) => {
    if (event.key !== 'Escape') return;
    const menu = document.querySelector('details.drop[open]');
    if (!menu) return;
    closeMenus(null);
    menu.querySelector('summary').focus();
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
    const root = document.querySelector('[data-featured]');
    if (turning && turning.root !== root) {
      turning.stop();
      turning = null;
    }
    if (root && !turning) turning = turnFeatured(root);
  }

  // After the swap and after the address changed, whichever comes last.
  document.addEventListener('htmx:afterSettle', scan);
  document.addEventListener('htmx:pushedIntoHistory', markSection);
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', scan);
  else scan();
})();
