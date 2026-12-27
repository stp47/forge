"""Alternate WASM packages in clean Chromium contexts over local HTTP."""
import argparse
import http.server
import json
from pathlib import Path
import statistics
import sys
import threading

from playwright.sync_api import sync_playwright

from probe_assets import Handler, MOCK, STATIC, docx_fixture, module_assets, static_assets


CLIENT = r"""async () => {
  const root = document.getElementById('transcript');
  const ready = condition => new Promise((resolve, reject) => {
    const observer = new MutationObserver(check);
    const timer = setTimeout(() => {observer.disconnect();reject(Error("DOM timeout"));}, 10000);
    function check() {
      if (!condition()) return;
      clearTimeout(timer);
      observer.disconnect();
      resolve(performance.now());
    }
    observer.observe(root, {subtree:true, childList:true, attributes:true, characterData:true});
    check();
  });
  const frame = () => new Promise(requestAnimationFrame);
  if (root.querySelectorAll('math').length !== 700) throw Error('history mismatch');
  await document.fonts.ready;
  await frame();
  const inputs = {
    markdown: ["### Test\n\nHello **world** \u{1f642} [link](https://example.com/)\n\n".repeat(300), "strong", 300],
    table: ["| A | B | C |\n|---|---|---|\n"+"| hello | 123 | *text* |\n".repeat(400), "td", 1200],
    math: ["$$\\frac{x_{2}}{\\sqrt{1+y^2}}$$\n\n".repeat(300), "math", 300]
  };
  const stats = {bootstrap:window.bootstrapStart, history:window.historyReady-window.historyStart};
  for (const [name,[text,tag,count]] of Object.entries(inputs)) {
    const times = [];
    for (let i=0;i<4;i++) {
      await frame();
      await frame();
      const last = root.lastElementChild;
      const start = performance.now();
      send('message_delta', text);
      send('message_done');
      const end = await ready(() => last !== root.lastElementChild &&
        !root.lastElementChild.classList.contains('streaming'));
      const node = root.lastElementChild;
      if (node.querySelectorAll(tag).length !== count) throw Error(name+" mismatch");
      if (i) times.push(end-start);
    }
    stats[name] = times.sort((a,b)=>a-b)[1];
  }
  return {stats};
}"""

DOCUMENTS = r"""async () => {
  const stats = {};
  const inputs = [];
  for (const kind of ["pdf","docx"]) {
    const bytes = await (await fetch("/fixture."+kind)).arrayBuffer();
    const file = new File([bytes], "probe."+kind);
    const times = [];
    let reference;
    for (let i=0;i<4;i++) {
      const start = performance.now();
      const text = await forgeExtractDocument(file, kind, undefined, 1_050_000);
      times.push(performance.now()-start);
      const marker = kind === "pdf" ? "ForgePage" : "Forge document fixture";
      const count = text.split(marker).length-1;
      if (count !== (kind === "pdf" ? 20 : 1500)) throw Error(kind+" mismatch "+count);
      reference ??= text;
      if (text !== reference) throw Error(kind+" inconsistent extraction");
    }
    if (kind === "pdf") stats.first_pdf = times[0];
    stats[kind] = times.slice(1).sort((a,b)=>a-b)[1];
    inputs.push([kind, new Uint8Array(bytes), reference]);
  }
  const mod = await import("/pkg/forge_documents.js");
  await mod.default();
  for (const [kind, bytes, reference] of inputs) {
    const times = [];
    for (let i=0;i<7;i++) {
      const start = performance.now();
      const text = mod.extract(kind, bytes, 1_050_000);
      if (i>=2) times.push(performance.now()-start);
      if (text !== reference) throw Error(kind+" worker mismatch");
    }
    stats[kind+"_extract"] = times.sort((a,b)=>a-b)[2];
  }
  return {stats, texts:inputs.map(([, , text]) => text)};
}"""

INIT = MOCK + r"""
new MutationObserver((_, observer) => {
  if (!window.historyStart) return;
  const root = document.getElementById("transcript");
  if (root?.querySelectorAll(".assistant").length === 25 && !root.querySelector(".streaming")
      && root.lastElementChild.textContent.trimEnd().endsWith("END")) {
    window.historyReady = performance.now();
    observer.disconnect();
  }
}).observe(document,{subtree:true, childList:true, attributes:true, characterData:true});
"""


def benchmark(args, server, chromium):
    browser = chromium.launch()
    print(f"Chromium {browser.version}", file=sys.stderr)
    base = f"http://127.0.0.1:{server.server_port}/"
    assets = static_assets()
    if args.documents:
        page = browser.new_page()
        page.set_content("".join(f'<p style="break-before:page">ForgePage {i}</p>' for i in range(20)))
        assets["/fixture.pdf"] = page.pdf()
        assets["/fixture.docx"] = docx_fixture(1500)
        page.close()
        client = args.packages[0]
        if not (client / "forge_client.js").is_file():
            client = STATIC / "pkg"
        assets.update(module_assets(client, "forge_client"))
    module = "forge_documents" if args.documents else "forge_client"
    samples = {str(pkg): [] for pkg in args.packages}
    reference = None
    for trial in range(args.runs):
        offset = trial % len(args.packages)
        for package in args.packages[offset:] + args.packages[:offset]:
            server.assets = assets | module_assets(package, module)
            if args.cold:
                browser.close()
                browser = chromium.launch()
            context = browser.new_context(viewport={"width": 390, "height": 844},
                                          is_mobile=True, has_touch=True)
            page = context.new_page()
            errors = []
            page.on("pageerror", lambda e: errors.append(str(e)))
            page.add_init_script(INIT)
            page.goto(base)
            page.wait_for_function("window.historyReady > 0 && typeof window.send === 'function'",
                                   timeout=15000)
            result = page.evaluate(DOCUMENTS if args.documents else CLIENT)
            if errors:
                raise RuntimeError(errors)
            context.close()
            if args.documents:
                if reference is None:
                    reference = result["texts"]
                elif result["texts"] != reference:
                    raise ValueError(f"{package}: document text differs from the first sample")
            data = result["stats"]
            samples[str(package)].append(data)
            print(json.dumps({"package": str(package), "trial": trial + 1, **data}), flush=True)
    browser.close()
    for name, rows in samples.items():
        print(json.dumps({"package": name, "median_ms": {
            k: round(statistics.median(r[k] for r in rows), 2) for k in rows[0]}}))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("packages", nargs="+", type=Path)
    parser.add_argument("--runs", type=int, default=6)
    parser.add_argument("--documents", action="store_true")
    parser.add_argument("--cold", action="store_true", help="Restart Chromium before each sample")
    args = parser.parse_args()
    if len({p.resolve() for p in args.packages}) != len(args.packages):
        parser.error("specify each package once and use --runs for repetitions")
    if args.runs < 1:
        parser.error("--runs must be positive")
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server, sync_playwright() as pw:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            benchmark(args, server, pw.chromium)
        finally:
            server.shutdown()


if __name__ == "__main__":
    main()
