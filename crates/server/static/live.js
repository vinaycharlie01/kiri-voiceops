// Live dashboard: refresh the page's content in place every few seconds
// (no full reload, so the scroll position and open details stay put).
(() => {
  // A one-time message (?msg=…) should not come back on every refresh.
  if (location.search.includes('msg=')) {
    history.replaceState(null, '', location.pathname);
  }
  const swap = (doc, selector) => {
    const fresh = doc.querySelector(selector);
    const current = document.querySelector(selector);
    if (fresh && current && fresh.innerHTML !== current.innerHTML) {
      current.innerHTML = fresh.innerHTML;
    }
  };
  let busy = false;
  setInterval(async () => {
    if (busy || document.hidden) return;
    busy = true;
    try {
      const r = await fetch(location.pathname, { cache: 'no-store' });
      if (r.ok && !r.redirected) {
        const doc = new DOMParser().parseFromString(await r.text(), 'text/html');
        swap(doc, '.pills');
        swap(doc, '.tabs');
        swap(doc, 'main');
      }
    } catch (_) {
      // offline for a moment: try again next tick
    } finally {
      busy = false;
    }
  }, 3000);
})();
