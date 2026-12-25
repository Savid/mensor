// What a page shows in its visual viewport: the controls one can tap or type into, and the text runs, each with its
// box in CSS pixels from the viewport's top left. Run by android-harness in an isolated world of its own, so the
// page's scripts never see it; it reads and changes nothing. Bounded: at most MAX items of at most TEXT characters
// each and TOTAL in all, with separate bounds for text and markup so nested layout leaves room for visible text.
(() => {
  const MAX = 150, TEXT = 4000, TOTAL = 16000, TEXT_NODES = 6000, ELEMENTS = 24000;
  const vv = window.visualViewport;
  const left = vv ? vv.offsetLeft : 0, top = vv ? vv.offsetTop : 0;
  const width = vv ? vv.width : innerWidth, height = vv ? vv.height : innerHeight;
  // `f` is the height without the keyboard, which covers part of the page and leaves its layout alone.
  const out = { v: document.visibilityState, w: width, h: height, f: width * innerHeight / innerWidth, i: [] };
  if (out.v !== 'visible' || !document.body) return { ...out, truncated: true };
  const CONTROL = 'a[href],button,input,textarea,select,summary,[role=button],[role=link],[role=tab],' +
    '[role=menuitem],[role=checkbox],[role=radio],[role=switch],[role=searchbox],[role=textbox],[role=combobox],' +
    '[contenteditable=""],[contenteditable=true]';
  const shown = (e) => !e.checkVisibility ||
    e.checkVisibility({ opacityProperty: true, visibilityProperty: true, checkOpacity: true, checkVisibilityCSS: true });
  // A box clipped to the viewport, or null when none of it is on it.
  const clip = (r) => {
    const x1 = Math.max(r.left - left, 0), y1 = Math.max(r.top - top, 0);
    const x2 = Math.min(r.right - left, width), y2 = Math.min(r.bottom - top, height);
    return x2 - x1 >= 1 && y2 - y1 >= 1 ? [x1, y1, x2 - x1, y2 - y1] : null;
  };
  const clean = (s) => {
    // Half of a surrogate pair is no JSON.
    const value = String(s || '').replace(/\p{Cs}/gu, '\ufffd').replace(/\s+/g, ' ').trim();
    if (value.length <= TEXT) return value;
    out.truncated = true;
    return value.slice(0, TEXT).replace(/\p{Cs}/gu, '') + '…';
  };
  // Whether a tap at the middle of `box` reaches `e`: not something drawn over it, such as a sticky header, nor a
  // drawer kept out of sight under the page.
  const reached = (e, box) => {
    const at = document.elementFromPoint(left + box[0] + box[2] / 2, top + box[1] + box[3] / 2);
    return !!at && (at === e || e.contains(at));
  };
  // A label's text, without that of the control inside it, such as a list's options.
  const named = (label, e) => {
    const walk = document.createTreeWalker(label, NodeFilter.SHOW_TEXT);
    let text = '', n;
    while ((n = walk.nextNode())) if (!e.contains(n) && shown(n.parentElement)) text += n.data;
    return text;
  };
  const INVALID = '[aria-invalid=true]' + (CSS.supports('selector(:user-invalid)') ? ',:user-invalid' : '');
  // The labels whose text a listed control carries.
  const items = [], carried = new Set();
  for (const e of document.querySelectorAll(CONTROL)) {
    if (items.length >= MAX * 2) { out.truncated = true; break; }
    const box = clip(e.getBoundingClientRect());
    if (!box || !shown(e) || !reached(e, box)) continue;
    const tag = e.tagName, role = e.getAttribute('role'), type = (e.getAttribute('type') || '').toLowerCase();
    const by = (e.getAttribute('aria-labelledby') || '').split(/\s+/).map((id) => id && document.getElementById(id));
    const aria = by.map((l) => l ? l.innerText : '').join(' ').trim() || e.getAttribute('aria-label'), own = !aria && e.labels && e.labels[0];
    const label = clean(own ? named(own, e) : aria);
    let kind = tag === 'A' || role === 'link' ? 'link' : 'button', text = '', hint = '';
    const states = [];
    if (e.matches(':disabled')) states.push('disabled');
    if (e === document.activeElement) states.push('focused');
    if (e.matches(INVALID)) states.push('invalid');
    if ((tag === 'INPUT' && (type === 'checkbox' || type === 'radio')) || ['checkbox', 'radio', 'switch'].includes(role)) {
      kind = 'check';
      if (e.checked === true || e.getAttribute('aria-checked') === 'true') states.push('checked');
      text = label || clean(e.innerText || e.title);
    } else if (tag === 'INPUT' && ['submit', 'button', 'reset', 'image'].includes(type)) {
      text = clean(e.value || e.alt || aria || e.title);
    } else if (tag === 'INPUT' || tag === 'TEXTAREA' || e.isContentEditable ||
      ['searchbox', 'textbox', 'combobox'].includes(role)) {
      kind = 'edit';
      hint = [label, clean(e.placeholder)].filter(Boolean).join(' · ') || clean(e.title);
      // A password's value is never read.
      if (type === 'password' ||
          /(?:^|\s)(?:current|new)-password(?:\s|$)/i.test(e.getAttribute('autocomplete') || '')) states.push('password');
      else text = clean(typeof e.value === 'string' ? e.value : e.innerText);
    } else if (tag === 'SELECT') {
      text = clean(e.selectedOptions[0] && e.selectedOptions[0].text);
      hint = label;
    } else {
      const img = e.querySelector('img[alt]');
      text = clean(e.innerText || aria || e.title || (img && img.alt));
    }
    if (!text && !hint && kind !== 'edit' && kind !== 'check') continue;
    items.push([kind, text, box, hint, states]);
    if (own && label && (text === label || hint.startsWith(label))) carried.add(own);
  }
  // Text runs: the text of one block, links' text included, listed when some of it is outside any control.
  const blocks = new Map(), runs = new Map();
  const blockOf = (el) => {
    const path = [];
    let e = el, found = document.body;
    while (e && e !== document.body) {
      if (blocks.has(e)) { found = blocks.get(e); break; }
      path.push(e);
      const display = getComputedStyle(e).display;
      if (display !== 'inline' && display !== 'contents') { found = e; break; }
      e = e.parentElement;
    }
    for (const p of path) blocks.set(p, found);
    return found;
  };
  // The main document's text walk cannot see embedded documents or shadow trees.
  // Keep the rest of the view usable, without certifying absence in that case.
  const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT | NodeFilter.SHOW_TEXT);
  if (document.body.shadowRoot) out.truncated = true;
  const range = document.createRange();
  let texts = 0, elements = 0, gap = '', n;
  while ((n = walker.nextNode())) {
    if (n.nodeType === Node.ELEMENT_NODE) {
      if (++elements > ELEMENTS) { out.truncated = true; break; }
      if (n.localName === 'br') gap = ' ';
      if (!out.truncated && (n.shadowRoot || n.localName === 'iframe' || n.localName === 'frame' ||
          n.localName === 'embed' || n.localName === 'object')) {
        const rect = n.getBoundingClientRect();
        // A tracking iframe can have a border around a single content pixel.
        if (n.localName === 'iframe' && n.clientWidth <= 1 && n.clientHeight <= 1 &&
            rect.width <= n.offsetWidth && rect.height <= n.offsetHeight) continue;
        if (clip(rect) && shown(n)) out.truncated = true;
        else if (n.shadowRoot) {
          // A host can have no box or sit offscreen while its children are visible.
          range.selectNodeContents(n.shadowRoot);
          if (clip(range.getBoundingClientRect())) out.truncated = true;
        }
      }
      continue;
    }
    if (++texts > TEXT_NODES) { out.truncated = true; break; }
    const p = n.parentElement;
    if (!p || !n.data.trim()) continue;
    if (carried.has(p.closest('label'))) continue;
    range.selectNodeContents(n);
    const box = clip(range.getBoundingClientRect());
    if (!box || !shown(p)) continue;
    const key = blockOf(p);
    let run = runs.get(key);
    if (!run) {
      if (runs.size >= MAX * 2) { out.truncated = true; break; }
      run = { t: '', box, own: false };
      runs.set(key, run);
    } else {
      const r = run.box, x2 = Math.max(r[0] + r[2], box[0] + box[2]), y2 = Math.max(r[1] + r[3], box[1] + box[3]);
      r[0] = Math.min(r[0], box[0]);
      r[1] = Math.min(r[1], box[1]);
      r[2] = x2 - r[0];
      r[3] = y2 - r[1];
    }
    // Of a text that fills the view, the part in view.
    const caret = (x, y) => {
      const at = document.caretRangeFromPoint(x, y);
      return at && at.startContainer === n ? at.startOffset : undefined;
    };
    const seen = box[3] < height - 1 ? n.data :
      n.data.slice(caret(box[0] + 1, box[1] + 1) || 0, caret(box[0] + box[2] - 1, box[1] + box[3] - 1));
    if (run.t.length < TEXT) run.t += gap + seen;
    else out.truncated = true;
    gap = '';
    if (!p.closest(CONTROL)) run.own = true;
  }
  for (const [block, run] of runs) {
    const text = clean(run.t);
    if (run.own && text && reached(block, run.box)) items.push(['text', text, run.box, '', []]);
  }
  items.sort((a, b) => a[2][1] - b[2][1] || a[2][0] - b[2][0]);
  let room = TOTAL;
  for (const [kind, text, box, hint, states] of items) {
    room -= text.length + hint.length;
    if (out.i.length >= MAX || room < 0) { out.truncated = true; break; }
    out.i.push([kind, text, box.map(Math.round), hint, states]);
  }
  return out;
})()
