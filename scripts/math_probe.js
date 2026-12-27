async ({cases, engine}) => {
  const frame = () => new Promise(requestAnimationFrame);
  const root = document.querySelector("#transcript");
  const previous = root.lastElementChild;
  const compare = cases.some(test => test.control !== undefined);
  const inputs = cases.flatMap(({tex, control}) => compare ? [tex, control ?? tex] : [tex]);
  const message = inputs.map(tex => "$" + tex + "$\n\n$$" + tex + "$$").join("\n\n");
  send("message_delta", message);
  send("message_done");
  const start = performance.now();
  while (root.lastElementChild === previous || root.lastElementChild.matches(".streaming")) {
    if (performance.now() - start > 10000) throw Error("Math message did not finish");
    await frame();
  }
  const msg = root.lastElementChild;
  const output = [...msg.querySelectorAll(".mwi, .mw, .math-err")];
  if (output.length !== inputs.length * 2) {
    throw Error(`Expected ${inputs.length * 2} expressions, got ${output.length}: ${msg.innerText.slice(0, 400)}`);
  }

  const sheet = document.createElement("style");
  sheet.textContent = [
    "#gallery { position:fixed; inset:0; z-index:9999; background:var(--bg); display:grid;",
    "grid-template-columns: 40% 30% 30%; grid-template-rows:64px; grid-auto-rows:minmax(0,1fr); }",
    "#gallery > * { display:grid; place-items:center; border-bottom:1px solid var(--line); }",
    "#gallery > header { font-size:17px; color:var(--primary); background:var(--bg-2); }",
    "#gallery > :nth-child(3n+1) { justify-items:start; padding-left:24px; }",
    "#gallery > code { font:16px var(--mono); color:var(--muted); overflow-wrap:anywhere; }",
    "#gallery > .msg { content-visibility:visible; font-size:24px; }",
    "#gallery .mw { margin:0; width:100%; }"
  ].join("\n");
  document.head.append(sheet);
  const gallery = document.createElement("div");
  gallery.id = "gallery";
  document.body.append(gallery);
  function add(tag, text) {
    const node = document.createElement(tag);
    node.textContent = text;
    gallery.append(node);
    return node;
  }
  for (const title of [engine, "Inline", "Display"]) add("header", title);
  const cells = [];
  const arity = new Map([
    ["mroot", 2], ["mfrac", 2], ["msub", 2], ["msup", 2], ["munder", 2],
    ["mover", 2], ["msubsup", 3], ["munderover", 3], ["mmultiscripts", 6]
  ]);
  const operands = [...arity.keys()].join(",");
  for (const [i, fixture] of cases.entries()) {
    add("code", fixture.tex);
    for (const [j, mode] of ["inline", "block"].entries()) {
      const cell = add("div", "");
      cell.className = "msg assistant";
      const index = i * (compare ? 4 : 2) + j;
      const actual = output[index], control = compare ? output[index + 2] : actual;
      const errors = new Set();
      const notes = [];
      for (const el of new Set([actual, control])) {
        const math = el.querySelector("math");
        if (el.matches(".math-err") || el.querySelector("merror")) {
          errors.add("render error");
          continue;
        }
        if (math?.namespaceURI !== "http://www.w3.org/1998/Math/MathML" ||
            math.getAttribute("display") !== mode || !el.matches(j ? ".mw" : ".mwi")) {
          errors.add("invalid MathML");
        }
      }
      if (!errors.size && fixture.selector && !actual.querySelector(fixture.selector)) {
        errors.add("missing " + fixture.selector);
      }
      if (!errors.size) {
        const math = actual.querySelector("math");
        if ([...math.childNodes].some(n => n.nodeType === Node.TEXT_NODE && n.data.trim())) {
          errors.add("loose text");
        }
        for (const op of math.querySelectorAll(operands)) {
          if (op.childElementCount !== arity.get(op.localName)) errors.add("invalid " + op.localName + " operands");
        }
        for (const space of math.querySelectorAll("mspace[width]")) {
          if (space.getAttribute("width").endsWith("mu")) errors.add("unconverted mu unit");
        }
        if (fixture.expected !== undefined && actual.textContent !== fixture.expected) {
          errors.add("unexpected text");
        }
      }
      cell.append(actual.cloneNode(true));
      cells.push({cell, actual, control, errors, notes, row:fixture.row, id:fixture.id + "/" + mode});
    }
  }
  const family = "New Computer Modern Math";
  const sample = gallery.querySelector("math");
  if (!sample || !getComputedStyle(sample).fontFamily.split(",")[0].includes(family)) {
    throw Error("Unexpected MathML font family");
  }
  const loaded = await document.fonts.load('26px "' + family + '"', "∑");
  if (loaded.length !== 1 || loaded[0].status !== "loaded") throw Error("Missing math font");
  async function settle() {
    await document.fonts.ready;
    await frame();
    await frame();
    for (const {cell, errors} of cells) {
      const el = cell.firstElementChild;
      const math = el.querySelector("math");
      if (!math) continue;
      const {width, height, left, right, top, bottom} = math.getBoundingClientRect();
      const bounds = el.getBoundingClientRect();
      if (!width || !height) errors.add("empty");
      if (cell.scrollHeight > cell.clientHeight + 1) errors.add("gallery overflow");
      if (left < bounds.left - 1 || right > bounds.right + 1 ||
          top < bounds.top - 1 || bottom > bounds.bottom + 1) {
        errors.add("wrapper overflow");
      }
    }
  }
  window.showControls = async () => {
    for (const {cell, control} of cells) cell.replaceChildren(control.cloneNode(true));
    await settle();
  };
  await settle();
  return cells.map(({cell, id, actual, row, errors, notes}) => {
    const {left, top, right, bottom} = cell.getBoundingClientRect();
    let stacked;
    if (row) {
      const [a, b] = row.map(selector => actual.querySelector(selector)?.getBoundingClientRect());
      if (a && b) stacked = a.bottom <= b.top || b.bottom <= a.top;
      else errors.add("missing operands");
    }
    const math = actual.querySelector("math");
    const overflow = math ? actual.scrollWidth - actual.clientWidth : 0;
    if (math && !row && math.children.length > 1) {
      const parts = [...math.children].filter(n => n.localName !== "mspace")
        .map(n => n.getBoundingClientRect()).filter(r => r.width && r.height);
      stacked = parts.some((r, i) => i > 0 && parts[i-1].bottom <= r.top);
    }
    const bounds = actual.getBoundingClientRect();
    const rect = math?.getBoundingClientRect();
    if (rect && (rect.left < bounds.left - 1 || rect.right > bounds.right + 1 ||
                 rect.top < bounds.top - 1 || rect.bottom > bounds.bottom + 1)) notes.push("chat bounds");
    return {id, overflow, box:[left+1, top+1, right-1, bottom-2].map(n => Math.round(n*devicePixelRatio)),
            stacked, notes, errors:[...errors], text:actual.textContent, markup:cell.firstElementChild.outerHTML};
  });
}
