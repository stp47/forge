"""Capture the Forge MathML corpus and compare pixels within each browser."""

import argparse
import csv
import hashlib
import io
import json
import platform
import re
from pathlib import Path

from PIL import Image, ImageChops
from playwright.sync_api import sync_playwright

from probe_assets import MOCK, STATIC, TEMPLATES, serve_assets

ROOT = STATIC.parent
MATH_FONT = "font/newcm-math-8.1.1.woff2"
ENGINES = {"chromium": "Chromium", "firefox": "Firefox", "webkit": "WebKit"}
CASES = [
    dict(id="power", tex="x^2", selector="msup"),
    dict(id="fraction", tex=r"\frac{1}{\sqrt{1+x^2}}", selector="mfrac msqrt"),
    dict(id="sum", tex=r"\sum_{k=1}^{n}k^2", selector="mo", row=["munderover, msubsup", "msup"]),
    dict(id="matrix", tex=r"\begin{pmatrix}a&b\\c&d\end{pmatrix}", selector="mtable mtd"),
    dict(id="not", tex=r"\not=", control="=", different=True),
    dict(id="group-not", tex=r"\not{x+y}", control="{{x+y}}", different=True),
    dict(id="box", tex=r"\boxed{x}", control="x", different=True),
    dict(id="boxed-fraction", tex=r"\boxed{\frac{a}{b}}", control=r"\dfrac{a}{b}", different=True),
    dict(id="cancel", tex=r"\cancel{x+y}", control="{x+y}", different=True),
    dict(id="cancel-power", tex=r"\cancel{x}^2", control="x^2", different=True),
]


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def capture(browser, engine, package, cases):
    row_height = 164 if any("substack" in case["tex"] for case in cases) else 144
    context = browser.new_context(
        viewport={"width": 1000, "height": 64 + row_height * len(cases)}, device_scale_factor=2,
        locale="en-US", reduced_motion="reduce", service_workers="block")
    errors = []
    page = context.new_page()
    page.on("pageerror", lambda exc: errors.append(str(exc)))
    base = serve_assets(context, package)
    page.add_init_script("window.historyCount = 1;\n" + MOCK)
    page.goto(base)
    page.wait_for_function("""typeof window.send === 'function' &&
        document.querySelector('#transcript .assistant') &&
        !document.querySelector('#transcript .streaming')""", timeout=15000)
    script = Path(__file__).with_name("math_probe.js").read_text(encoding="utf-8")
    label = f"{ENGINES[engine]} {browser.version}"
    cells = page.evaluate(script, {"cases": cases, "engine": label})
    if not page.evaluate("path => performance.getEntriesByName(new URL(path, location.href).href).length",
                         MATH_FONT):
        raise RuntimeError("Bundled math font was not requested")

    def snapshot():
        return Image.open(io.BytesIO(page.screenshot(animations="disabled"))).convert("RGB")

    actual = snapshot()
    control = None
    if any("control" in case for case in cases):
        page.evaluate("window.showControls()")
        control = snapshot()
    context.close()
    if errors:
        raise RuntimeError(errors)
    return cells, actual, control


def changed(actual, other, box):
    r, g, b = ImageChops.difference(actual.crop(box), other.crop(box)).split()
    delta = ImageChops.lighter(r, ImageChops.lighter(g, b))
    return delta.width * delta.height - delta.histogram()[0]


def measure_accent(crop, cell):
    background = Image.new("RGB", crop.size, crop.getpixel((0, 0)))
    ink = ImageChops.difference(crop, background).convert("L").point(lambda x: 255 if x > 40 else 0)
    rows = bytes(ink.getprojection()[1])
    bands = list(re.finditer(b"[^\x00]+", rows))
    if len(bands) < 2:
        cell["notes"].append("inspect accent")
        return
    below = "<munder" in cell["markup"]
    split = bands[0].end() if below else bands[-1].start()
    upper = ink.crop((0, 0, ink.width, split)).getbbox()
    lower = ink.crop((0, split, ink.width, ink.height)).getbbox()
    base, mark = (upper, lower) if below else (lower, upper)
    cell["accent_px"] = mark[2] - mark[0]
    cell["base_px"] = base[2] - base[0]
    if cell["accent_px"] < cell["base_px"] * 0.75:
        cell["notes"].append("short accent")


def check(args, engine, browser, cases, key):
    cells, actual, control = capture(browser, engine, args.pkg, cases)
    environment = dict(engine=engine, version=browser.version, os=platform.system(),
                       font=digest(STATIC / MATH_FONT), cases=cases)
    report = dict(environment=environment, cells=cells, wasm=digest(args.pkg / "forge_client_bg.wasm"),
                  css=digest(TEMPLATES / "app.css"))
    actual.save(args.out / f"{key}.png", compress_level=2)
    if control:
        control.save(args.out / f"{key}-controls.png", compress_level=2)
    reference = None
    if args.baseline:
        previous = json.loads((args.baseline / f"{key}.json").read_text(encoding="utf-8"))
        reference = Image.open(args.baseline / f"{key}.png").convert("RGB")
        if (previous["environment"] != environment or actual.size != reference.size or
                [c["box"] for c in previous["cells"]] != [c["box"] for c in cells]):
            raise ValueError(f"{engine} baseline environment or layout differs")
    failures = []
    for i, cell in enumerate(cells):
        name, box = cell["id"], cell["box"]
        fixture = cases[i // 2]
        problems = cell["errors"]
        crop = actual.crop(box)
        if crop.getcolors(1) is not None:
            problems.append("blank")
        if fixture.get("stretch"):
            measure_accent(crop, cell)
            if "min_coverage" in fixture and (
                    not cell.get("base_px") or cell["accent_px"] < cell["base_px"] * fixture["min_coverage"]):
                problems.append("insufficient accent coverage")
        if cell.get("stacked"):
            problems.append("stacked operands")
        diff = cell["control_pixels"] = changed(actual, control, box) if control else None
        if "control" not in fixture and diff:
            problems.append("unstable identical inputs")
        if fixture.get("different") and not diff:
            problems.append("missing expected visual difference")
        if cell["overflow"] > 1:
            if fixture.get("fit"):
                problems.append(f"unexpected {cell['overflow']}px horizontal scroll")
            elif not args.full:
                print(f"{engine} {name} has {cell['overflow']}px horizontal overflow in chat")
        if reference:
            before = previous["cells"][i]
            if bool(cell.get("stacked")) != bool(before.get("stacked")) or cell["overflow"] != before.get("overflow", 0):
                problems.append("chat layout changed")
            delta = cell["baseline_pixels"] = changed(actual, reference, box)
            if delta:
                problems.append(f"changed {delta} pixels")
        failures.extend(f"{name} {error}" for error in problems)
    report["failures"] = failures
    (args.out / f"{key}.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(f"{key} {browser.version} | {len(cells)} samples | {len(failures)} failures", flush=True)
    for i, case in enumerate(cases if not args.full else []):
        if "control" in case:
            counts = [c["control_pixels"] for c in cells[i*2:i*2+2]]
            print(f"  {case['id']:16} {counts[0]:5} inline   {counts[1]:5} display pixels differ")
    return [f"{engine} {failure}" for failure in failures]


def matrix(out, engines, batches):
    rows = []
    versions = {}
    with (out / "matrix.csv").open("w", newline="", encoding="utf-8") as file:
        writer = csv.writer(file)
        writer.writerow(["group", "tex", "mode", "engine", "version", "errors", "observations",
                         "control_pixels", "overflow_px", "image", "markup"])
        for i, cases in enumerate(batches):
            page = []
            for engine in engines:
                key = f"{engine}-{i:02}" if i else engine
                data = json.loads((out / f"{key}.json").read_text(encoding="utf-8"))
                version = data["environment"]["version"]
                versions[engine] = f"{ENGINES[engine]} {version}"
                for j, cell in enumerate(data["cells"]):
                    case = cases[j // 2]
                    mode = cell["id"].rsplit("/", 1)[1]
                    group = case.get("group", "core")
                    notes = list(cell["notes"])
                    if cell.get("stacked"):
                        notes.append("stacked")
                    if cell["overflow"] > 1:
                        notes.append(f"scroll +{cell['overflow']}px")
                    pixels = cell["control_pixels"] if "control" in case else None
                    if pixels == 0:
                        notes.append("same as control")
                    writer.writerow([group, case["tex"], mode, engine, version, ", ".join(cell["errors"]),
                                     ", ".join(notes), pixels, cell["overflow"], key + ".png", cell["markup"]])
                    if j == len(page):
                        page.append(dict(group=group, mode=mode, tex=case["tex"], control=case.get("control"),
                                         box=cell["box"], results=[]))
                    page[j]["results"].append(dict(key=key, errors=cell["errors"], notes=notes, pixels=pixels))
            rows.extend(page)
    template = Path(__file__).with_name("math_matrix.html").read_text(encoding="utf-8")
    payload = json.dumps(dict(rows=rows, versions=versions, font=MATH_FONT),
                         separators=(",", ":")).replace("<", r"\u003c")
    (out / "index.html").write_text(template.replace("__REPORT__", payload), encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pkg", type=Path, default=ROOT / "target/forge-dev/static/pkg")
    parser.add_argument("--out", type=Path)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--full", action="store_true", help="Include the extended command and environment corpus")
    for engine, name in ENGINES.items():
        parser.add_argument(f"--{engine}", type=Path, help=f"Playwright {name} executable outside the default cache")
    parser.add_argument("--browser", choices=ENGINES, help="Run one engine instead of all three")
    args = parser.parse_args()
    if not args.out:
        args.out = ROOT / "target" / ("math-matrix" if args.full else "math-visual")
    if args.baseline and args.out.resolve() == args.baseline.resolve():
        parser.error("choose a separate output directory for comparisons")
    for name in ("forge_client.js", "forge_client_bg.wasm"):
        if not (args.pkg / name).is_file():
            parser.error(f"missing {name} in {args.pkg}, build with 'just wasm' or pass --pkg")
    args.out.mkdir(parents=True, exist_ok=True)
    engines = [args.browser] if args.browser else ENGINES
    batches = [CASES]
    if args.full:
        from math_cases import extended
        corpus = extended()
        batches.extend(corpus[i:i+24] for i in range(0, len(corpus), 24))
    failures = []
    with sync_playwright() as pw:
        for engine in engines:
            browser = getattr(pw, engine).launch(executable_path=getattr(args, engine))
            try:
                for i, cases in enumerate(batches):
                    key = f"{engine}-{i:02}" if i else engine
                    failures.extend(check(args, engine, browser, cases, key))
            finally:
                browser.close()
    if args.full:
        matrix(args.out, engines, batches)
    if failures:
        raise SystemExit("\n".join(failures))


if __name__ == "__main__":
    main()
