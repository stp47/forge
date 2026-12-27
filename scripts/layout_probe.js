(() => {
  const vw = window.innerWidth, vh = window.innerHeight;
  const doc = document.documentElement;
  const name = (el) => {
    let s = el.tagName.toLowerCase();
    if (el.id) s += '#' + el.id;
    const cls = (el.className || '').toString().trim().split(/\s+/).filter(Boolean).slice(0, 2);
    if (cls.length) s += '.' + cls.join('.');
    return s;
  };
  const scrollable = (el) => {
    for (let p = el.parentElement; p; p = p.parentElement) {
      const style = getComputedStyle(p);
      if (/(auto|scroll)/.test(style.overflowX)) return true;
    }
    return false;
  };
  const over = [];
  const targets = [];
  const clipped = [];
  let nodes = 0;
  for (const el of document.querySelectorAll('body *')) {
    nodes += 1;
    const style = getComputedStyle(el);
    if (style.display === 'none' || style.visibility === 'hidden') continue;
    const r = el.getBoundingClientRect();
    if (r.width === 0 && r.height === 0) continue;
    if ((r.right > vw + 1 || r.left < -1) && !scrollable(el)) {
      over.push({ el: name(el), left: Math.round(r.left), right: Math.round(r.right) });
    }
    const tag = el.tagName.toLowerCase();
    const role = el.getAttribute('role');
    const interactive = tag === 'button' || tag === 'a' || tag === 'input' ||
      tag === 'textarea' || tag === 'select' || tag === 'summary' ||
      role === 'button' || el.hasAttribute('tabindex') && role === 'tab';
    const disabled = el.hasAttribute('disabled') || el.getAttribute('aria-disabled') === 'true';
    const visual_only = el.closest('.sr') !== null;
    if (interactive && !visual_only && el.offsetParent !== null && !disabled) {
      const min = Math.min(r.width, r.height);
      const coarse = matchMedia('(pointer: coarse)').matches;
      const inline_text = tag === 'a' && style.display === 'inline';
      const in_prose = el.closest('.msg') !== null;
      const floor = inline_text ? 0 : coarse ? (in_prose ? 24 : 44) : in_prose ? 18 : 28;
      if (floor > 0 && min > 0 && min < floor) {
        targets.push({
          el: name(el), w: Math.round(r.width), h: Math.round(r.height), floor,
          html: el.outerHTML.slice(0, 90),
        });
      }
    }
    if (style.display !== 'inline' && el.children.length === 0 && el.scrollWidth > el.clientWidth + 2 &&
        style.overflowX === 'visible' && el.textContent.trim()) {
      clipped.push({ el: name(el), scroll: el.scrollWidth, client: el.clientWidth });
    }
  }
  const fonts = document.fonts ? document.fonts.status : 'n/a';
  const sample = (sel) => {
    const el = document.querySelector(sel);
    if (!el) return null;
    const s = getComputedStyle(el);
    return { color: s.color, background: s.backgroundColor, size: s.fontSize, family: s.fontFamily };
  };
  return {
    viewport: { w: vw, h: vh, dpr: window.devicePixelRatio },
    scroll: { w: doc.scrollWidth, h: doc.scrollHeight },
    horizontal_overflow: over,
    small_targets: targets,
    clipped,
    nodes,
    fonts,
    theme: matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark',
    text: sample('#messages'),
    body: sample('body'),
  };
})()
