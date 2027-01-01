// What the scripts that change the user's own series share: sending a change, and showing the page as it is after it.

// What the server did not change, or why it refused: texts of `root`.
export async function post(path, body, root) {
  try {
    const response = await fetch(path, { method: 'POST', body });
    // The one conflict: the name of a new category.
    if (response.status === 409) return { done: false, failed: 0, message: root?.dataset.taken ?? '' };
    if (!response.ok || response.redirected) throw new Error(String(response.status));
    const { failed } = await response.json();
    return { done: true, failed, message: failed > 0 ? `${root?.dataset.failed ?? ''} ${failed}` : '' };
  } catch {
    return { done: false, failed: 0, message: root?.dataset.error ?? '' };
  }
}

// The page's content, fetched again from the address on screen: covers and marks follow what was done. Asked from
// `#live`, which adds no entry to the history.
export function refresh() {
  window.htmx?.ajax('GET', location.pathname + location.search, {
    source: '#live',
    target: '#content',
    swap: 'innerHTML show:window:top',
  });
}
