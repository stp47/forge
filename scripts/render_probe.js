async () => {
  const root = document.querySelector("#transcript");
  const frame = () => new Promise(requestAnimationFrame);
  const last = () => root.lastElementChild;
  const wait = async (fn) => {
    const start = performance.now();
    while (!fn()) {
      if (performance.now() - start > 10000) throw Error("render timeout");
      await frame();
    }
  };
  const settle = async () => { await frame(); await frame(); await frame(); };
  const start = async text => {
    const prev = last();
    send("message_delta", text);
    await wait(() => last() !== prev && last().textContent.length);
    last().scrollIntoView({block:"start"});
    await settle();
    return last();
  };
  const finish = async () => {
    send("message_done");
    await wait(() => !last().classList.contains("streaming"));
  };
  const failures = [];
  const check = (v, name) => { if (!v) failures.push(name); };
  const scrollable = el => el && el.clientWidth > 0 && el.scrollWidth > el.clientWidth;
  await document.fonts.ready;
  const formulas = [
    "x<y", "a<b<c", "0<t<1", "x>y", "a<b>c",
    "\\text{price < threshold}", "\\frac{1}{\\sqrt{1+x^2}}",
    "\\sum_{i=1}^{n} x_i", "\\left(\\frac ab\\right)",
    "\\begin{pmatrix}a&b\\\\c&d\\end{pmatrix}",
    "\\begin{cases}1&x>0\\\\0&x\\le0\\end{cases}",
    "\\begin{aligned}a&=b+c\\\\x&=y\\end{aligned}"
  ];
  const sample = await start(formulas.map(x => "$$"+x+"$$").join("\n\n"));
  await finish();
  const math = sample.querySelectorAll("math").length;
  const textFace = Array.from(document.fonts).find(f => f.family === "ForgeMathText");
  check(textFace && getComputedStyle(sample.querySelector("mtext")).fontFamily.includes("ForgeMathText") &&
        ![...await document.fonts.load("16px ForgeMathText", "Шш")].includes(textFace) &&
        (await document.fonts.load("16px ForgeMathText", "A")).includes(textFace), "math text fallback");
  check(math === formulas.length, "math "+[...sample.querySelectorAll(".math-err")].map(x=>x.textContent));
  check(sample.querySelectorAll("mtable").length === 3 && !sample.querySelector("merror"),"matrices");
  check(sample.querySelector("mo")?.textContent === "<", "literal relation");
  const invalid = await start("$\\unknowncommand{a}$ and $\\frac{3}{$ and $x^2$");
  await finish();
  check(invalid.querySelectorAll(".math-err").length === 1 &&
        invalid.textContent.includes("$\\frac{3}{$") &&
        invalid.querySelectorAll("math").length === 1 && !invalid.querySelector("merror"), "fallback isolation "+invalid.innerHTML);
  const table = await start("| Left column | Center column | Right column |\n|:---|:---:|---:|\n| a | b | c |\n");
  await finish();
  const alignment = [...table.querySelectorAll("td .tdx")].map(n=>getComputedStyle(n).textAlign);
  check(alignment.join() === "left,center,right", "alignment "+alignment);
  const long = "x^2+".repeat(160)+"y";
  const wide = await start("$$"+long+"$$ inline $"+long+"$ end");
  await wait(()=>wide.querySelectorAll("math").length===2 && wide.textContent.trimEnd().endsWith("end"));
  const firstMath = wide.querySelector("math");
  wide.querySelector(".mw").scrollLeft = 100;
  await settle();
  await finish();
  check(firstMath === wide.querySelector("math"),"final math identity");
  check(wide.querySelector(".mw").scrollLeft>0,"math scroll");
  check(scrollable(wide.querySelector(".mw")), "wide display");
  check(scrollable(wide.querySelector(".mwi")), "wide inline");
  check(root.scrollWidth <= root.clientWidth, "page overflow");
  const refs = await start("[see][ref]\n\n"+"paragraph ".repeat(80)+"\n\nnext");
  send("message_delta","\n\n[ref]: https://example.com/\n");
  await finish();
  check(refs.querySelector("a")?.textContent==="see", "late cross-block reference");
  const code = await start("~~~rust\nlet a = 1;\n");
  send("message_delta","~~~");
  await wait(()=>code.querySelector("code")?.textContent === "let a = 1;\n");
  await settle();
  check(code.querySelector("code").textContent === "let a = 1;\n", "closing fence at EOF");
  await finish();
  const style = getComputedStyle(code.querySelector("code"));
  const mono = await document.fonts.load("13px 'JetBrains Mono'", "Aш┼█");
  check(mono.length === 1 && mono[0].status === "loaded" && style.fontFamily.includes("JetBrains Mono") &&
        style.fontVariantLigatures === "none", "code font");
  const indented = await start("  ~~~rust\n  first\n");
  send("message_delta","  second\n");
  await wait(()=>indented.querySelector("code")?.textContent.endsWith("second\n"));
  check(indented.querySelector("code").textContent === "first\nsecond\n", "indented fence");
  await finish();
  const many = await start("~~~rs\n"+"line\n".repeat(50));
  await wait(()=>many.querySelector("code")?.textContent==="line\n".repeat(50));
  check(!many.querySelector(".clamped"), "50 lines");
  send("message_delta", "last");
  await wait(()=>many.textContent.includes("last"));
  check(many.querySelector(".clamped"), "51 lines");
  many.querySelector("pre").click();
  send("message_delta","\n~~~\n");
  await finish();
  check(many.querySelector("pre.expanded")?.getAttribute("aria-expanded")==="true","expanded code");
  const columns = Math.max(12, Math.ceil(root.clientWidth / 55));
  const header = "|"+Array.from({length:columns},(_,i)=>"column "+i+" |").join("")+"\n|"+"---|".repeat(columns)+"\n";
  const row = "|"+" $a^2$ |".repeat(columns)+"\n";
  const grid = await start(header+row.repeat(12));
  await wait(()=>grid.querySelectorAll("tbody tr").length===12 && grid.querySelectorAll("math").length===12*columns);
  const scroller = grid.querySelector(".tw");
  check(scrollable(scroller),"wide table");
  scroller.scrollLeft=125;
  const initialRow = grid.querySelector("tbody tr");
  const since=performance.now();
  for(let i=0;i<20;i++) {
    send("message_delta",row);
    await wait(()=>grid.querySelectorAll("tbody tr").length===13+i);
  }
  const rows_ms=Math.round(performance.now()-since);
  check(grid.querySelector("tbody tr")===initialRow,"row identity");
  check(grid.querySelector(".tw").scrollLeft>0,"stream scroll");
  await finish();
  check(grid.querySelector(".tw").scrollLeft>0,"final scroll");
  const html=grid.innerHTML;
  await start(header+row.repeat(32));
  await finish();
  check(last().innerHTML===html,"grid parity");
  const pieces = ["| **b", "old** | $x", "<y$ | ","a\\|b |\n","| z | 2 | 3 |\n"];
  const part = await start("| A | B | C |\n|---|---|---|\n| 1 | 2 | 3 |\n");
  for (const piece of pieces) {
    send("message_delta",piece);
    await settle();
  }
  const cells = n => [...n.querySelectorAll("td")].map(c=>c.innerHTML).join("");
  await wait(()=>part.querySelector("tbody tr:last-child td:last-child")?.textContent==="3" &&
    part.querySelectorAll("tbody tr").length===3);
  const before=cells(part);
  check(part.querySelectorAll("tbody tr").length===3 && !!part.querySelector("td math") &&
        !!part.querySelector("td strong") && part.textContent.includes("a|b"),"partial row");
  await finish();
  check(cells(part)===before,"partial row parity");
  const tex = await start("Test \\(x");
  send("message_delta","^2\\) and \\[\\sqrt{y}\\]");
  await wait(()=>tex.querySelectorAll("math").length===2);
  check(tex.querySelectorAll("math").length===2, "TeX delimiters");
  await finish();
  let copied;
  Object.defineProperty(navigator,"clipboard",{configurable:true,value:{
    writeText: async text => {copied=text;}
  }});
  const raw="const tex = '\\(x\\)'; // $x$ < & > 🙂";
  const copy = await start("~~~js\n"+raw+"\n~~~");
  await finish();
  copy.querySelector(".cb").click();
  check(copied===raw && !copy.querySelector("math"),"copy code");
  const stress = await start("|"+" a |".repeat(30)+"\n|"+"---|".repeat(30)+"\n"+
    ("|"+" cell |".repeat(30)+"\n").repeat(40)+"\n| a | b |\n|---|---|\n| "+"x".repeat(240)+" | b |\n");
  await finish();
  check(stress.querySelectorAll("table")[0]?.querySelectorAll("td").length===1200, "1200 cells");
  check(scrollable(stress.querySelectorAll(".tw")[1]?.querySelector("td .tdx")), "long cell");
  const batch=Array.from({length:300},(_,i)=>"$$\\frac{x_{"+i+"}}{\\sqrt{1+y^2}}$$").join("\n\n");
  const measurements=[];
  for(let i=0;i<3;i++){
    const prev=last(), t=performance.now();
    send("message_delta",batch);
    send("message_done");
    await wait(()=>last()!==prev && !last().classList.contains("streaming"));
    measurements.push(Math.round(performance.now()-t));
    check(last().querySelectorAll("math").length===300, "formula count");
    await settle();
  }
  const example = await start([
    "### Piecewise function",
    "For $0<x<1$ use the second branch.",
    "$$f(x)=\\begin{cases}0&x\\le 0\\\\\\sqrt{1-x^2}&0<x<1\\\\1&x\\ge 1\\end{cases}$$",
    "| $x$ | Branch | $f(x)$ |\n|:---|:---:|---:|\n| $-1$ | first | $0$ |\n| $1/2$ | second | $\\sqrt{3}/2$ |\n| $2$ | third | $1$ |",
    "~~~rust\nfn f(x: f64) -> f64 {\n    if x <= 0.0 { return 0.0; }\n    if x >= 1.0 { return 1.0; }\n    (1.0 - x * x).sqrt()\n}\n~~~"
  ].join("\n\n"));
  await finish();
  await document.fonts.ready;
  const view = document.getElementById("messages");
  view.scrollTop = view.scrollHeight;
  await settle();
  check(!example.querySelector(".math-err") && example.querySelectorAll("mtr").length===3 &&
        example.querySelectorAll("td").length===9 && example.querySelector("pre code"),"mixed layout");
  return {math, columns, rows_ms, batch_ms:measurements, failures};
}
