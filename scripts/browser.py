#!/usr/bin/env python3
"""Exercise the full Forge UI against a local server in headless Chromium."""

import argparse
import json
import math
import os
import shutil
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

from cdp import Browser, Page
from fixture import DEV, ROOT, SERVER, STATIC, TOKEN, Server, long_answer_text, write_fixture_project

AUDIT_JS = Path(__file__).with_name("layout_probe.js").read_text(encoding="utf-8")

MEASURE_SCROLL_JS = r"""
(async () => {
  const box = document.getElementById('messages');
  if (!box) return null;
  const frames = [];
  let last = performance.now();
  box.scrollTop = 0;
  await new Promise((r) => requestAnimationFrame(r));
  const span = box.scrollHeight - box.clientHeight;
  const steps = [];
  for (let i = 0; i <= 40; i++) steps.push(Math.round((span * i) / 40));
  for (let i = 40; i >= 0; i--) steps.push(Math.round((span * i) / 40));
  let reached = 0;
  for (const y of steps) {
    box.scrollTop = y;
    reached = Math.max(reached, box.scrollTop);
    await new Promise((r) => requestAnimationFrame(r));
    const now = performance.now();
    frames.push(now - last);
    last = now;
  }
  frames.sort((a, b) => a - b);
  return {
    median: Math.round(frames[Math.floor(frames.length / 2)]),
    p95: Math.round(frames[Math.floor(frames.length * 0.95)]),
    worst: Math.round(frames[frames.length - 1]),
    span: Math.round(span),
    reached: Math.round(reached),
  };
})()
"""


PERF_JS = Path(__file__).with_name("cadence_probe.js").read_text(encoding="utf-8")

MATHS_JS = r"""
(() => {
  const host = document.getElementById('transcript');
  const box = document.createElement('div');
  box.className = 'msg assistant';
  box.style.contentVisibility = 'visible';
  host.appendChild(box);
  const math = (body, mode) => '<math display="' + (mode || 'inline') + '"><mrow>' +
    body + '</mrow></math>';
  const forms = {
    plain: math('<mi>E</mi><mo>=</mo><mi>m</mi><msup><mi>c</mi><mn>2</mn></msup>'),
    frac: math('<mfrac><mrow><mi>n</mi><mo>+</mo><mn>1</mn></mrow><mi>x</mi></mfrac>'),
    sqrt: math('<msqrt><mfrac><mn>1</mn><mi>x</mi></mfrac></msqrt>'),
    matrix: math('<mo>(</mo><mtable><mtr><mtd><mi>a</mi></mtd><mtd><mi>b</mi></mtd></mtr>' +
                '<mtr><mtd><mi>c</mi></mtd><mtd><mi>d</mi></mtd></mtr></mtable><mo>)</mo>'),
    wide: math('<mspace width="700px"></mspace><mfrac><mn>1</mn><mi>x</mi></mfrac>'),
  };
  const rows = {};
  for (const name of Object.keys(forms)) {
    const p = document.createElement('p');
    p.style.whiteSpace = 'nowrap';
    p.innerHTML = 'text before <span class="mwi">' + forms[name] + '</span> text after';
    box.appendChild(p);
    const span = p.querySelector('.mwi');
    const ref = span.cloneNode(true);
    ref.style.display = 'inline';
    ref.style.overflow = 'visible';
    ref.style.verticalAlign = 'baseline';
    span.after(ref);
    const a = span.querySelector('math').getBoundingClientRect();
    const b = ref.querySelector('math').getBoundingClientRect();
    const h = span.getBoundingClientRect();
    span.scrollLeft = 1e6;
    const max = span.scrollWidth - span.clientWidth;
    const reached = span.scrollLeft;
    span.scrollLeft = 0;
    rows[name] = {
      delta: Math.round((a.top - b.top) * 100) / 100,
      scrollable: span.scrollWidth > span.clientWidth,
      range: max,
      reached: reached,
      h: Math.round(h.height * 100) / 100,
      inner: Math.round(a.height * 100) / 100,
    };
    p.remove();
  }
  const wide30 = math(Array.from({ length: 30 }, () => '<mi>x</mi><mo>+</mo>').join('') +
                      '<mn>0</mn>', 'block');
  const narrow = math('<mi>a</mi><mo>+</mo><mi>b</mi>', 'block');
  const pw = document.createElement('p');
  pw.innerHTML = '<span class="mw">' + wide30 + '</span>';
  box.appendChild(pw);
  const mw = pw.querySelector('.mw');
  const kids = mw.querySelectorAll('math *');
  const first = kids[0];
  const last = kids[kids.length - 1];
  const c = mw.getBoundingClientRect();
  mw.scrollLeft = 0;
  const left = first.getBoundingClientRect().left - c.left;
  const maxw = mw.scrollWidth - mw.clientWidth;
  mw.scrollLeft = 1e6;
  const at = mw.scrollLeft;
  const end = c.right - last.getBoundingClientRect().right;
  mw.scrollLeft = 0;
  const pn = document.createElement('p');
  pn.innerHTML = '<span class="mw">' + narrow + '</span>';
  box.appendChild(pn);
  const mwn = pn.querySelector('.mw');
  const nk = mwn.querySelectorAll('math *');
  const cn = mwn.getBoundingClientRect();
  const nl = nk[0].getBoundingClientRect();
  const nr = nk[nk.length - 1].getBoundingClientRect();
  const result = {
    rows: rows,
    mw: {
      scrollable: mw.scrollWidth > mw.clientWidth,
      left: Math.round(left * 100) / 100,
      max: maxw,
      reached: at,
      end_gap: Math.round(end * 100) / 100,
      center: Math.round(((nl.left + nr.right - cn.left - cn.right) / 2) * 100) / 100,
      narrow_w: Math.round((nr.right - nl.left) * 100) / 100,
    },
  };
  host.removeChild(box);
  return result;
})()
"""


def percentile(values: list[float], q: float) -> float:
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, math.ceil(q * len(ordered)) - 1)]


class Report:
    def __init__(self, out: Path):
        self.out = out
        self.rows: list[dict] = []
        self.failures = 0

    def check(self, name: str, ok: bool, detail: object = None) -> None:
        self.rows.append({"check": name, "ok": bool(ok), "detail": detail})
        if not ok:
            self.failures += 1
        mark = "PASS" if ok else "FAIL"
        text = "" if detail is None else f" {json.dumps(detail, ensure_ascii=False)}"
        print(f"{mark} {name}{text}")

    def audit(self, label: str, audit: dict) -> None:
        self.check(f"{label}: no horizontal overflow", not audit["horizontal_overflow"],
                   audit["horizontal_overflow"][:4])
        self.check(f"{label}: tap targets meet the size threshold for this pointer", not audit["small_targets"],
                   audit["small_targets"][:4])
        self.check(f"{label}: no clipped text", not audit["clipped"], audit["clipped"][:4])

    def save(self) -> None:
        payload = {"failures": self.failures, "checks": self.rows}
        (self.out / "report.json").write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def api(base: str, method: str, path: str, body: dict | None = None) -> dict:
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(
        base + path,
        data=data,
        method=method,
        headers={
            "Authorization": f"Bearer {TOKEN}",
            "Content-Type": "application/json",
        },
    )
    with urllib.request.urlopen(request, timeout=30) as response:
        return json.loads(response.read() or b"{}")


def open_drawer(page: Page, timeout: int = 30) -> None:
    expr = "document.getElementById('drawer').hidden === false"
    if page.eval(expr):
        return
    for attempt in range(2):
        trigger = "#open-projects" if page.eval("document.getElementById('app').dataset.state === 'none'") else "#drawer-btn"
        page.double_tap(trigger, gap=0.12)
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if page.eval(expr):
                return
            time.sleep(0.1)
        if attempt == 0:
            time.sleep(0.5)
    raise RuntimeError("the drawer did not open after two double taps")


def distribution(values: list[float]) -> dict:
    if not values:
        return {}
    return {"p50_ms": round(percentile(values, .5), 1),
            "p95_ms": round(percentile(values, .95), 1), "max_ms": round(max(values), 1)}


def check_cadence(report: Report, perf: dict) -> None:
    frames = perf["frames"]
    chunks = perf["chunks"]
    updates = []
    lags = []
    cursor = 0
    for at, length, _, height in frames:
        if not length or (updates and length <= updates[-1][1]):
            continue
        updates.append((at, length, height))
        while cursor < len(chunks) and chunks[cursor][1] <= length:
            lags.append(at - chunks[cursor][0])
            cursor += 1
    finish = perf["finish"]
    first = perf["firstText"]
    live = next((frame for frame in reversed(frames) if frame[2]), None)
    if not chunks or not updates or first is None or finish is None or live is None:
        report.check("the long answer was observed during streaming", False,
                     {"events": len(chunks), "updates": len(updates), "finish": finish})
        return
    start, end = chunks[0][0], chunks[-1][0]
    gaps = [b[0] - a[0] for a, b in zip(updates, updates[1:])]
    growth = [b[2] - a[2] for a, b in zip(updates, updates[1:])]
    elapsed = updates[-1][0] - updates[0][0]
    first_frames = sum(start <= frame[0] < first for frame in frames)
    tasks = [duration for _, duration in perf["tasks"]]
    report.check("the long answer was measured throughout streaming",
                 len(updates) >= 20 and elapsed > 500 and cursor == len(chunks),
                 {"updates": len(updates), "events": len(chunks), "covered": cursor, "span_ms": round(elapsed, 1)})
    report.check("first text reaches the DOM within two frames of the first text delta",
                 first >= start and first_frames <= 2,
                 {"elapsed_ms": round(first - start, 1), "frames": first_frames})
    report.check("p95 gap between visible updates stays within 100 ms",
                 bool(gaps) and percentile(gaps, .95) <= 100, distribution(gaps))
    report.check("no pause over 600 ms between updates", bool(gaps) and max(gaps) <= 600,
                 {"max_ms": round(max(gaps, default=0), 1)})
    report.check("streaming finishes within 2.5 s of the last text delta",
                 0 <= finish - end <= 2500, {"elapsed_ms": round(finish - end, 1)})
    report.check("p95 delay from a delta to its last visible character stays within 2 s",
                 bool(lags) and min(lags) >= 0 and percentile(lags, .95) <= 2000, distribution(lags))
    report.check("no main-thread task blocks the page for over 320 ms during the long answer",
                 max(tasks, default=0) <= 320, {"max_ms": round(max(tasks, default=0), 1)})
    report.check("no frame grows the message by more than 600 px",
                 bool(growth) and max(growth) <= 600, {"max_px": round(max(growth, default=0), 1)})
    last_height = frames[-1][3]
    report.check("finishing a turn changes its height by at most 4% or 4 px",
                 abs(last_height - live[3]) <= max(4, .04 * last_height),
                 {"stream_px": live[3], "settled_px": last_height})


def drive(server: Server, browser: Browser, out: Path, only: str | None) -> Report:
    report = Report(out)
    page = Page(browser, 390, 844, 3.0, True)
    page.theme("dark")

    def want(step: str) -> bool:
        return only is None or only == step

    def settle(seconds: float = 0.35) -> None:
        time.sleep(seconds)
        page.eval("new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)))")

    def phase_text() -> str:
        return page.eval("document.getElementById('phase-status').textContent.trim()")

    def idle_js() -> str:
        return "document.getElementById('app').dataset.state === 'idle'"

    def running_js() -> str:
        return "document.getElementById('app').dataset.state === 'running'"

    def prompt_posts() -> int:
        return len([r for r in page.network() if r["url"].endswith("/prompt")])

    def ctrl_enter() -> None:
        page.eval(
            "document.getElementById('input').dispatchEvent(new KeyboardEvent("
            "'keydown', {key: 'Enter', ctrlKey: true, bubbles: true, cancelable: true})); true"
        )

    def rect(selector: str) -> dict:
        return page.eval(
            "(() => { const el = document.querySelector(%s); if (!el) return null;"
            " const r = el.getBoundingClientRect();"
            " return { l: r.left, r: r.right, t: r.top, b: r.bottom, w: r.width, h: r.height }; })()"
            % json.dumps(selector)
        )

    def layout() -> dict:
        return page.eval(
            "(() => {"
            " const m = document.getElementById('transcript');"
            " const ms = getComputedStyle(m);"
            " const mr = m.getBoundingClientRect();"
            " const r = (el) => { const b = el.getBoundingClientRect();"
            "   return { l: b.left, r: b.right, t: b.top, b: b.bottom, w: b.width, h: b.height }; };"
            " const left = document.querySelector('.tb-left');"
            " const leftHidden = left.hidden;"
            " const logo = document.querySelector('#drawer-btn');"
            " return { form: r(document.getElementById('input-form')), leftHidden,"
            "   app: r(document.getElementById('app')), left: { ...r(left), hidden: leftHidden }, logo: r(logo),"
            "   content: { l: mr.left + parseFloat(ms.paddingLeft),"
            "     r: mr.right - parseFloat(ms.paddingRight) } };"
            "})()"
        )

    def check_composer(label: str) -> None:
        form, field, attach, send = map(rect, ("#input-form", "#input", "#attach-btn", "#send-btn"))
        report.check(
            f"{label} keeps equal insets and room for both touch targets",
            all(box["w"] >= 44 and box["h"] >= 44 for box in (attach, send))
            and abs(attach["l"] - form["l"] - (form["r"] - send["r"])) <= 0.5
            and abs(attach["b"] - field["b"]) <= 0.5
            and abs(send["b"] - field["b"]) <= 0.5
            and abs(field["l"] - attach["r"] - (send["l"] - field["r"])) <= 0.5
            and attach["r"] < field["l"] < field["r"] < send["l"],
            [form, field, attach, send],
        )

    def clip(box: dict) -> str:
        return page.send(
            "Page.captureScreenshot",
            {
                "format": "png",
                "captureBeyondViewport": False,
                "clip": {
                    "x": box["l"],
                    "y": box["t"],
                    "width": max(1.0, box["w"]),
                    "height": max(1.0, box["h"]),
                    "scale": 1,
                },
            },
        )["data"]

    def icon_check(selector: str, label: str) -> None:
        box = rect(selector)
        first = clip(box)
        again = clip(box)
        report.check(
            f"{label}: two clips of the untouched button are byte-identical",
            first == again,
            {"bytes": len(first)},
        )
        hidden = None
        try:
            page.eval(
                "Array.from(document.querySelectorAll(%s + ' svg'))"
                ".forEach((s) => { s.style.visibility = 'hidden'; }); true" % json.dumps(selector)
            )
            time.sleep(0.15)
            hidden = clip(box)
        finally:
            page.eval(
                "Array.from(document.querySelectorAll(%s + ' svg'))"
                ".forEach((s) => { s.style.visibility = ''; }); true" % json.dumps(selector)
            )
        report.check(
            f"{label}: the icon is painted on the plate",
            hidden is not None and hidden != first,
            {"with_icon": len(first), "without_icon": None if hidden is None else len(hidden)},
        )

    def input_metrics() -> dict:
        return page.eval(
            "(() => { const i = document.getElementById('input'); const s = getComputedStyle(i);"
            " return { lh: parseFloat(s.lineHeight), pt: parseFloat(s.paddingTop),"
            "   pb: parseFloat(s.paddingBottom), padL: parseFloat(s.paddingLeft),"
            "   padR: parseFloat(s.paddingRight), h: i.clientHeight, sh: i.scrollHeight,"
            "   top: i.scrollTop, inline: parseFloat(i.style.height),"
            "   value: i.value }; })()"
        )

    def six_line_metrics() -> dict:
        page.eval(
            "(() => { const i = document.getElementById('input');"
            " i.value = Array.from({length: 6}, (_, k) => 'line ' + (k + 1)).join('\\n');"
            " i.dispatchEvent(new Event('input', {bubbles: true})); i.focus();"
            " i.setSelectionRange(i.value.length, i.value.length); return true; })()"
        )
        settle(0.2)
        return input_metrics()

    def set_input(text: str) -> None:
        page.eval(
            "(() => { const i = document.getElementById('input');"
            f" i.value = {json.dumps(text)};"
            " i.dispatchEvent(new Event('input', {bubbles: true})); return true; })()"
        )

    def user_count() -> int:
        return page.eval("document.querySelectorAll('#messages .msg.user').length")

    def prompt(text: str) -> None:
        set_input(text)
        page.double_tap("#send-btn")

    page.send("Page.addScriptToEvaluateOnNewDocument", {"source": PERF_JS})
    page.goto(server.base + "/")
    page.wait("!document.getElementById('login').hidden", label="the login card")
    settle()
    if want("login"):
        page.shot(out / "01-login-mobile.png")
        report.audit("login/mobile", page.eval(AUDIT_JS))

    page.eval(
        "(() => { const i = document.getElementById('token');"
        " i.value = 'wrong-token-0123456789';"
        " document.getElementById('login-form').requestSubmit(); return true; })()"
    )
    page.wait(
        "document.getElementById('login-err').textContent.trim().length > 0",
        label="the login error",
    )
    report.check(
        "a wrong token is reported on the form",
        page.eval("!document.getElementById('login').hidden"),
        page.eval("document.getElementById('login-err').textContent.trim()"),
    )
    settle()
    if want("login-error"):
        page.shot(out / "01b-login-error-mobile.png")
        report.audit("login-error/mobile", page.eval(AUDIT_JS))

    page.eval(
        "(() => { const i = document.getElementById('token');"
        f" i.value = '{TOKEN}';"
        " document.getElementById('login-form').requestSubmit(); return true; })()"
    )
    page.wait("!document.getElementById('app').hidden", label="the app shell")
    page.wait("document.fonts.status === 'loaded'", label="the fonts")
    boot = page.eval(
        "(() => ({ hint: getComputedStyle(document.getElementById('boot-hint')).display,"
        " fonts: performance.getEntriesByType('resource').filter(e=>e.name.includes('/font/')).length,"
        " families: Array.from(document.fonts, f => f.family) }))()"
    )
    report.check("boot hint is hidden after start", boot["hint"] == "none", boot)
    report.check("empty startup needs no font downloads", boot["fonts"] == 0, boot)
    report.check("code and math fonts are available on demand",
                 {"JetBrains Mono", "ForgeMathText", "New Computer Modern Math"}.issubset(boot["families"]), boot["families"])
    settle()
    if want("empty"):
        page.shot(out / "02-empty-mobile.png")
        report.audit("empty/mobile", page.eval(AUDIT_JS))

    probed = []
    menu_gap = page.double_tap(
        "#open-projects",
        between=lambda: probed.append(page.eval("document.getElementById('drawer').hidden")),
    )
    report.check(
        "a single tap on the menu button leaves the drawer closed and the second opens it",
        probed == [True] and menu_gap < 400 and page.eval("document.getElementById('drawer').hidden") is False,
        {"hidden_between_taps": probed, "gap_ms": menu_gap},
    )
    page.wait("!document.getElementById('drawer').hidden", label="the drawer")
    settle()
    if want("drawer"):
        page.shot(out / "03-drawer-mobile.png")
        report.audit("drawer/mobile", page.eval(AUDIT_JS))
    plus_buttons = page.eval("document.querySelectorAll('#projects .row-btn').length")
    project_rows = page.eval("document.querySelectorAll('#projects .row').length")
    report.check(
        "every project row offers its own + to start a session",
        project_rows > 0 and plus_buttons == project_rows,
        {"rows": project_rows, "plus": plus_buttons},
    )
    page.eval("document.getElementById('drawer-close').click(); true")
    page.wait("document.getElementById('drawer').hidden", label="the drawer to close")

    if want("logout"):
        other = Page(browser, 390, 844, 2.0, True)
        try:
            other.goto(server.base + "/")
            other.wait("!document.getElementById('app').hidden")
            open_drawer(other)
            other.wait("document.querySelector('#projects .row') !== null")
            other.eval("document.getElementById('new-project').value = 'unsaved'")
            page.send("Page.bringToFront")
            open_drawer(page)
            page.eval("document.getElementById('logout-btn').click(); true")
            page.wait("!document.getElementById('login').hidden")
            other.wait("!document.getElementById('login').hidden", label="logout in the second tab")
            report.check(
                "logout clears the other tab without a refresh",
                other.eval("document.getElementById('app').hidden && "
                           "!document.querySelector('#projects .row') && "
                           "document.getElementById('new-project').value === ''"),
            )
        finally:
            browser.call("Target.closeTarget", {"targetId": other.target})
            page.send("Page.bringToFront")
        page.eval(f"document.getElementById('token').value = '{TOKEN}'; "
                  "document.getElementById('login-form').requestSubmit(); true")
        page.wait("!document.getElementById('app').hidden", label="sign in again after logout")

    session = api(server.base, "POST", "/api/sessions", {"project": "demo", "title": "Layout check"})
    open_drawer(page)
    page.wait(
        "document.querySelectorAll('#sessions button, #sessions [role=button]').length > 0",
        label="the session row",
    )
    report.check(
        "the recent list holds at most three sessions and every row offers a delete",
        page.eval("document.querySelectorAll('#sessions .row').length <= 3")
        and page.eval(
            "document.querySelectorAll('#sessions .row').length"
            " === document.querySelectorAll('#sessions .row-del').length"
        ),
        page.eval(
            "[document.querySelectorAll('#sessions .row').length,"
            " document.querySelectorAll('#sessions .row-del').length]"
        ),
    )
    before_expand = len(api(server.base, "GET", "/api/sessions"))
    sub_before = page.eval("document.querySelectorAll('#projects .row.session.sub').length")
    page.eval("(() => { const r = document.querySelector('#projects .row'); r.querySelector('.row-main').click(); return true; })()")
    settle(0.2)
    sub_after = page.eval("document.querySelectorAll('#projects .row.session.sub').length")
    after_expand = len(api(server.base, "GET", "/api/sessions"))
    report.check(
        "tapping a project row expands its sessions instead of creating one",
        sub_after > sub_before and after_expand == before_expand,
        [sub_before, sub_after, before_expand, after_expand],
    )
    page.eval("document.querySelector('#sessions button, #sessions [role=button]').click(); true")
    page.wait("document.getElementById('project-name').textContent === 'demo'")
    page.wait("document.getElementById('drawer').hidden", label="the drawer to close on selection")

    page.wait("document.getElementById('messages').clientWidth > 0", label="the visible transcript")
    page.wait("getComputedStyle(document.getElementById('scrim')).visibility === 'hidden'",
              label="the drawer exit transition")
    settle(0)

    if want("maths"):
        page.wait("""document.fonts.load('16px "New Computer Modern Math"').then(faces => faces.length)""",
                  label="the math font")
        maths = page.eval(MATHS_JS)
        deltas = {k: v["delta"] for k, v in maths["rows"].items()}
        report.check(
            "an inline formula sits on the text baseline",
            all(abs(d) <= 0.5 for d in deltas.values()),
            deltas,
        )
        report.check(
            "an inline formula is never clipped vertically",
            all(v["h"] >= v["inner"] - 0.5 and v["inner"] > 0 for v in maths["rows"].values()),
            {k: [v["h"], v["inner"]] for k, v in maths["rows"].items()},
        )
        report.check(
            "a wide inline formula still scrolls to its end",
            maths["rows"]["wide"]["scrollable"]
            and abs(maths["rows"]["wide"]["reached"] - maths["rows"]["wide"]["range"]) <= 1,
            maths["rows"]["wide"],
        )
        mw = maths["mw"]
        report.check(
            "display maths keeps its start reachable at scrollLeft 0",
            mw["scrollable"] and mw["left"] >= -0.5,
            mw,
        )
        report.check(
            "display maths scrolls to its end",
            abs(mw["reached"] - mw["max"]) <= 1 and mw["end_gap"] >= -0.5,
            mw,
        )
        report.check(
            "a narrow display formula stays centred",
            mw["narrow_w"] > 0 and abs(mw["center"]) <= 1,
            mw,
        )

    if want("shell"):
        mob = layout()
        mob_column = mob["content"]["r"] - mob["content"]["l"]
        report.check(
            "390px coarse: the composer is exactly the transcript column",
            abs(mob["form"]["w"] - mob_column) <= 0.5,
            [round(mob["form"]["w"], 2), round(mob_column, 2)],
        )
        report.check(
            "390px coarse: the menu logo aligns with the composer",
            (mob["left"]["hidden"] or abs(mob["left"]["l"] - mob["form"]["l"]) <= 0.5)
            and abs(mob["logo"]["l"] - mob["form"]["l"]) <= 0.5,
            [
                round(mob["left"]["l"] - mob["form"]["l"], 2),
                round(mob["logo"]["l"] - mob["form"]["l"], 2),
            ],
        )
        check_composer("390px coarse")
        icon_check("#attach-btn", "attach")
        icon_check("#send-btn", "send idle")

        coarse = six_line_metrics()
        cap = 3 * coarse["lh"] + coarse["pt"] + coarse["pb"]
        report.check(
            "three lines fit and a fourth one does not",
            abs(coarse["h"] - cap) <= 2
            and coarse["h"] - coarse["pt"] - coarse["pb"] < 4 * coarse["lh"],
            {"h": coarse["h"], "cap": round(cap, 2), "content": coarse["h"] - coarse["pt"] - coarse["pb"]},
        )
        report.check(
            "a capped field keeps its newest line in view",
            coarse["sh"] > coarse["h"] and coarse["top"] + coarse["h"] >= coarse["sh"] - 1,
            {"h": coarse["h"], "sh": coarse["sh"], "top": coarse["top"]},
        )
        page.resize(1440, 900, 1.0, False)
        settle(0.4)
        fine = input_metrics()
        fine_cap = 3 * fine["lh"] + fine["pt"] + fine["pb"]
        report.check(
            "a viewport change refits the field instead of keeping a stale height",
            abs(fine["inline"] - fine_cap) <= 2
            and abs(fine["h"] - fine_cap) <= 2
            and fine["top"] + fine["h"] >= fine["sh"] - 1,
            {
                "coarse_inline": coarse["inline"],
                "fine_inline": fine["inline"],
                "expected": round(fine_cap, 2),
            },
        )
        page.eval(
            "(() => { const i = document.getElementById('input'); i.value = '';"
            " i.dispatchEvent(new Event('input', {bubbles: true})); return true; })()"
        )

        for width, height in ((1440, 900), (1000, 800), (700, 800)):
            if (width, height) != (1440, 900):
                page.resize(width, height, 1.0, False)
            settle(0.3)
            lay = layout()
            column = lay["content"]["r"] - lay["content"]["l"]
            report.check(
                f"{width}px: the composer follows the transcript column",
                abs(lay["form"]["w"] - column) <= 1 and lay["app"]["w"] <= 880,
                [round(lay["form"]["w"], 2), round(column, 2)],
            )
            report.check(
                f"{width}px: the menu logo aligns with the composer",
                (lay["left"]["hidden"] or abs(lay["left"]["l"] - lay["form"]["l"]) <= 0.5)
                and abs(lay["logo"]["l"] - lay["form"]["l"]) <= 0.5,
                [
                    round(lay["left"]["l"] - lay["form"]["l"], 2),
                    round(lay["logo"]["l"] - lay["form"]["l"], 2),
                ],
            )
            check_composer(f"{width}px")
        page.resize(390, 844, 3.0, True)
        settle(0.3)

    page.eval("(() => { const i = document.getElementById('input'); i.value = '/';"
              " i.dispatchEvent(new Event('input', {bubbles: true})); return true; })()")
    wide = page.eval("document.querySelectorAll('#slash-palette > *').length")
    page.eval("(() => { const i = document.getElementById('input'); i.value = '/yo';"
              " i.dispatchEvent(new Event('input', {bubbles: true})); return true; })()")
    settle(0.2)
    narrow = page.eval("document.querySelectorAll('#slash-palette > *').length")
    report.check(
        "typing a prefix narrows the slash palette",
        0 < narrow < wide,
        [wide, narrow, page.eval("document.getElementById('slash-palette').innerText.slice(0, 80)")],
    )
    page.eval("(() => { const i = document.getElementById('input'); i.value = '/';"
              " i.dispatchEvent(new Event('input', {bubbles: true})); return true; })()")
    settle(0.2)
    settle()
    if want("palette"):
        page.shot(out / "04-slash-palette-mobile.png")
        report.audit("palette/mobile", page.eval(AUDIT_JS))
        report.check(
            "the slash palette lists the server commands",
            page.eval("document.querySelectorAll('#slash-palette .pal-item, #slash-palette button, #slash-palette [role=option]').length >= 2"),
            page.eval("document.getElementById('slash-palette').innerText.slice(0, 120)"),
        )
    page.eval("(() => { const i = document.getElementById('input'); i.value = '';"
              " i.dispatchEvent(new Event('input', {bubbles: true})); return true; })()")

    page.send("Page.setInterceptFileChooserDialog", {"enabled": True})
    page.eval(
        "(() => { window.__pickers = 0;"
        " const orig = HTMLInputElement.prototype.click;"
        " HTMLInputElement.prototype.click = function () {"
        "   if (this.id === 'attach-input') window.__pickers += 1;"
        "   return orig.call(this); }; return true; })()"
    )
    attach_probe = []
    attach_gap = page.double_tap(
        "#attach-btn",
        between=lambda: attach_probe.append(
            [
                page.eval("window.__pickers"),
                page.eval("document.getElementById('attach-row').children.length"),
            ]
        ),
    )
    settle(0.2)
    pickers = page.eval("window.__pickers")
    choosers = page.file_choosers()
    report.check(
        "a single tap on attach opens no file dialog and the second opens exactly one",
        attach_probe == [[0, 0]] and pickers == 1 and choosers <= 1 and attach_gap < 400,
        {
            "after_first_tap": attach_probe,
            "after_second_tap": pickers,
            "cdp_choosers": choosers,
            "gap_ms": attach_gap,
        },
    )

    page.eval("window.__pickers = 0; true")
    set_input("draft with text")
    page.double_tap("#attach-btn")
    settle(0.2)
    report.check(
        "the attach button still opens the picker while a draft is present",
        page.eval("window.__pickers") == 1
        and page.eval("document.getElementById('input').value") == "draft with text",
        [
            page.eval("window.__pickers"),
            page.eval("document.getElementById('input').value"),
        ],
    )
    six = six_line_metrics()
    six_cap = 3 * six["lh"] + six["pt"] + six["pb"]
    report.check(
        "a sixth line stops the field from growing and keeps the newest line in view",
        abs(six["h"] - six_cap) <= 2
        and six["sh"] > six["h"]
        and six["top"] >= six["sh"] - six["h"] - 2,
        {"h": six["h"], "cap": round(six_cap, 2), "sh": six["sh"], "top": six["top"]},
    )
    page.eval(
        "(() => { const i = document.getElementById('input'); i.value = '';"
        " i.dispatchEvent(new Event('input', {bubbles: true})); return true; })()"
    )

    set_input("PERM Show a table, code and formulas")
    before_send = user_count()
    stale = []
    send_gap = page.double_tap(
        "#send-btn",
        between=lambda: stale.append(user_count()),
    )
    page.wait(
        f"document.querySelectorAll('#messages .msg.user').length === {before_send + 1}",
        label="one sent prompt",
    )
    report.check(
        "a single tap on send sends nothing and the second sends exactly one prompt",
        stale == [before_send] and user_count() == before_send + 1 and send_gap < 400,
        {"user_messages": [before_send, *stale, user_count()], "gap_ms": send_gap},
    )
    page.wait("document.querySelector('#messages .msg.assistant') !== null", label="the first streamed text")
    page.wait(running_js(), label="the running phase")
    settle(0.2)
    if want("stream"):
        page.shot(out / "05-streaming-mobile.png")
        report.audit("streaming/mobile", page.eval(AUDIT_JS))

    if want("shell"):
        report.check(
            "the send button is in its running paint while a turn is live",
            page.eval("document.getElementById('send-btn').classList.contains('running')"),
            page.eval("document.getElementById('send-btn').className"),
        )
        icon_check("#send-btn", "send running")

    before_enter = user_count()
    page.eval(
        "(() => { const i = document.getElementById('input'); i.value = 'do not send';"
        " i.dispatchEvent(new Event('input', {bubbles: true})); i.focus(); return true; })()"
    )
    page.enter()
    settle(0.3)
    report.check(
        "Enter during a turn only adds a newline and never cancels it",
        page.eval(running_js())
        and page.eval("document.getElementById('input').value") == "do not send\n"
        and user_count() == before_enter,
        [phase_text(), page.eval("document.getElementById('input').value"), user_count()],
    )
    page.eval(
        "(() => { const i = document.getElementById('input'); i.value = '';"
        " i.dispatchEvent(new Event('input', {bubbles: true})); return true; })()"
    )

    page.wait("!document.getElementById('perm-bar').hidden", timeout=60, label="the permission card")
    settle()
    if want("permission"):
        page.shot(out / "06-permission-mobile.png")
        report.audit("permission/mobile", page.eval(AUDIT_JS))
        report.check(
            "the permission card is modal",
            page.eval("document.querySelector('.conversation').hasAttribute('inert')"),
        )
        report.check(
            "the dialog itself holds focus, so no button is armed",
            page.eval("document.activeElement === document.getElementById('perm-bar')"),
            page.eval("document.activeElement && (document.activeElement.id || document.activeElement.className)"),
        )
        page.enter()
        settle(0.4)
        report.check(
            "a stray Enter on a fresh permission request neither approves nor dismisses it",
            page.eval("!document.getElementById('perm-bar').hidden")
            and page.eval("document.getElementById('phase-status').textContent.trim() === 'Response required'"),
            [phase_text(), page.eval("document.getElementById('perm-bar').hidden")],
        )
    page.eval(
        "document.dispatchEvent(new KeyboardEvent('keydown', {key: 'Escape', bubbles: true})); true"
    )
    page.wait("document.getElementById('perm-bar').hidden", timeout=30, label="escape to close the card")
    report.check(
        "escape cancels the request instead of ignoring it",
        page.eval("document.querySelector('.conversation').hasAttribute('inert') === false"),
    )
    report.check(
        "answering a permission leaves the composer unfocused",
        page.eval("document.activeElement !== document.getElementById('input')"),
        page.eval(
            "document.activeElement && (document.activeElement.id || document.activeElement.tagName)"
        ),
    )
    page.wait(idle_js(), timeout=90, label="the turn to end")
    settle()
    if want("done"):
        page.shot(out / "07-turn-done-mobile.png")
        report.audit("turn-done/mobile", page.eval(AUDIT_JS))
        report.check("markdown tables survive the render", page.eval("document.querySelector('#messages table') !== null"))
        report.check("math becomes MathML", page.eval("document.querySelector('#messages math') !== null"))
        report.check("code is highlighted", page.eval("document.querySelector('#messages pre code') !== null"))
        report.check("a tool card is rendered", page.eval("document.querySelector('#messages .tool-card') !== null"))
        report.check("a footnote link exists", page.eval("document.querySelector('#messages a[href^=\"#\"]') !== null"))
        report.check("the send button is usable again", page.eval("!document.getElementById('send-btn').disabled"))
        report.check(
            "the cancelled permission left its own card in the error state",
            page.eval("document.querySelector('#messages .tool-card[data-status=\"error\"]') !== null"),
            page.eval("Array.from(document.querySelectorAll('#messages .tool-card')).map(e => [e.dataset.id, e.dataset.status])"),
        )

    draft = "draft, keep this text"
    page.eval(
        "(() => { const i = document.getElementById('input');"
        f" i.value = {json.dumps(draft)};"
        " i.dispatchEvent(new Event('input', {bubbles: true})); return true; })()"
    )
    open_drawer(page)
    page.eval(
        "document.querySelector('#sessions .row.current .row-main, #sessions .row-main').click(); true"
    )
    page.wait("document.getElementById('drawer').hidden", label="the drawer to close again")
    report.check(
        "re-selecting the current session keeps the draft",
        page.eval("document.getElementById('input').value") == draft,
        page.eval("document.getElementById('input').value"),
    )
    page.eval(
        "(() => { const i = document.getElementById('input'); i.value = '';"
        " i.dispatchEvent(new Event('input', {bubbles: true})); return true; })()"
    )
    prompt("PERM permission while the drawer is open")
    page.wait(running_js(), label="the running phase before the drawer")
    open_drawer(page)
    page.wait(
        "!document.getElementById('perm-bar').hidden",
        timeout=60,
        label="the card after a request made with the drawer open",
    )
    settle()
    report.check(
        "a permission request closes the drawer instead of hiding behind it",
        page.eval("document.getElementById('drawer').hidden"),
    )
    report.check(
        "the card is reachable without the inert shell",
        page.eval("document.getElementById('perm-opts').closest('[inert]') === null"),
    )
    if want("drawer-perm"):
        report.audit("drawer-perm/mobile", page.eval(AUDIT_JS))
    page.eval("document.querySelector('#perm-opts button').click(); true")
    page.wait("document.getElementById('perm-bar').hidden", timeout=30, label="the card to close")
    page.wait(idle_js(), timeout=90, label="the turn to end")

    for _ in range(3):
        prompt("PERM Try again, please, with a long answer")
        page.wait("!document.getElementById('perm-bar').hidden", timeout=60, label="permission again")
        page.eval("document.querySelector('#perm-opts button').click(); true")
        page.wait("document.getElementById('perm-bar').hidden", timeout=30)
        page.wait(idle_js(), timeout=90, label="the turn to end")
    if want("cadence"):
        page.eval(
            "(() => { const m = document.getElementById('messages');"
            " m.scrollTop = m.scrollHeight; return true; })()"
        )
        settle(0.3)
        page.eval("window.__perf.start()")
    assistants = page.eval("document.querySelectorAll('#messages .msg.assistant').length")

    def check_send_button(running: bool) -> None:
        state = page.eval("""(() => {
          const btn = document.getElementById("send-btn");
          const icons = Array.from(btn.querySelectorAll("svg")).filter(icon => icon.getClientRects().length);
          return {icons: icons.map(icon => icon.getAttribute("class")), color: getComputedStyle(btn).backgroundColor};
        })()""")
        if running:
            report.check("a running turn shows only the red stop action",
                         state == {"icons": ["i-stop"], "color": "rgb(255, 180, 171)"}, state)
        else:
            report.check("an idle turn shows only the green send action",
                         state == {"icons": ["i-send"], "color": "rgb(151, 237, 189)"}, state)

    long_started = time.monotonic()
    prompt("LONG answer please")
    page.wait(running_js(), label="the long turn to start")
    check_send_button(True)
    page.wait(idle_js(), timeout=240, label="the long turn to end")
    check_send_button(False)
    page.wait(
        "(() => { const m = document.querySelectorAll('#messages .msg.assistant');"
        " const last = m.length ? m[m.length - 1] : null;"
        " return !last || !last.classList.contains('streaming'); })()",
        timeout=30,
        label="the reveal to drain",
    )
    long_seconds = time.monotonic() - long_started
    settle(0.2)
    perf = page.eval("window.__perf.read()") if want("cadence") else None
    page.eval("document.getElementById('messages').scrollTop = 0; true")
    settle()
    if want("long"):
        page.shot(out / "08-long-mobile.png")
        audit = page.eval(AUDIT_JS)
        report.audit("long/mobile", audit)
        report.check(
            "a 240-paragraph answer renders in bounded time",
            long_seconds < 5,
            round(long_seconds, 1),
        )
        report.check("the DOM stays bounded", audit["nodes"] < 5000, audit["nodes"])
        scroll = page.eval(MEASURE_SCROLL_JS)
        report.check(
            "scrolling a long transcript is smooth while it really moves",
            scroll is not None
            and scroll["span"] > 2000
            and scroll["reached"] >= scroll["span"] - 2
            and page.eval(
                "getComputedStyle(document.getElementById('messages')).overflowY === 'auto'"
            )
            and scroll["p95"] < 120,
            scroll,
        )
        page.eval("window.savedRows = Array.from(document.querySelectorAll('#transcript > *')); true")
        page.eval(
            "(() => { const box = document.getElementById('messages');"
            " for (let i = 0; i < 30; i++) {"
            "   box.scrollTop = i % 2 ? 0 : box.scrollHeight;"
            "   box.dispatchEvent(new Event('scroll'));"
            " } return true; })()"
        )
        settle(0.5)
        report.check("scrolling preserves the transcript nodes", page.eval("""(() => {
          const rows = document.querySelectorAll('#transcript > *');
          const saved = window.savedRows;
          delete window.savedRows;
          return rows.length > 0 && rows.length === saved.length && saved.every((row,i)=>row===rows[i]);
        })()"""))

    messages = page.eval("""(() => {
      const turns = document.querySelectorAll('#messages .msg.assistant');
      const last = turns[turns.length - 1];
      return {count: turns.length, paragraphs: Array.from(last.querySelectorAll('p'), p=>p.textContent)};
    })()""")
    report.check("the long answer adds exactly one assistant message", messages["count"] == assistants + 1,
                 {"before": assistants, "after": messages["count"]})
    expected = long_answer_text().split("\n\n")
    actual = messages["paragraphs"]
    first_bad = next((i for i, (a, b) in enumerate(zip(actual, expected)) if a != b), None)
    report.check("every long-answer paragraph preserves its text and whitespace", actual == expected,
                 {"expected": len(expected), "actual": len(actual), "first_difference": first_bad})
    if perf is not None:
        check_cadence(report, perf)

    if want("shell"):
        set_input("gesture")
        page.eval("document.getElementById('input').focus(); true")
        users = user_count()
        posts = prompt_posts()
        page.enter()
        time.sleep(0.6)
        report.check(
            "Enter only adds a newline and posts nothing",
            prompt_posts() == posts
            and user_count() == users
            and page.eval("document.getElementById('input').value") == "gesture\n",
            [prompt_posts() - posts, user_count() - users, page.eval("document.getElementById('input').value")],
        )
        ctrl_enter()
        time.sleep(0.6)
        report.check(
            "a single Ctrl+Enter still posts nothing",
            prompt_posts() == posts and user_count() == users,
            [prompt_posts() - posts, user_count() - users],
        )
        ctrl_enter()
        ctrl_enter()
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline and prompt_posts() < posts + 1:
            page.eval("0")
            time.sleep(0.05)
        report.check(
            "a double Ctrl+Enter posts exactly one prompt",
            prompt_posts() - posts == 1,
            {"posts": prompt_posts() - posts, "users": user_count() - users},
        )
        page.wait(idle_js(), timeout=120, label="the gesture turn to end")

    page.resize(320, 568, 2.0, True)
    settle()
    page.eval("document.getElementById('messages').scrollTop = 0; true")
    settle()
    if want("narrow"):
        page.shot(out / "09-narrow-mobile.png")
        report.audit("narrow/mobile", page.eval(AUDIT_JS))

    page.resize(1440, 900, 1.0, False)
    settle()
    page.eval("document.getElementById('messages').scrollTop = 0; true")
    settle()
    if want("desktop"):
        page.shot(out / "10-desktop.png")
        report.audit("desktop", page.eval(AUDIT_JS))
        open_drawer(page)
        settle()
        page.shot(out / "11-desktop-drawer.png")
        report.audit("desktop/drawer", page.eval(AUDIT_JS))
        page.shot(out / "12-desktop-fullpage.png", full=True)
        page.eval("document.getElementById('drawer-close').click(); true")

    if want("shell"):
        middle = page.eval(
            "(() => { const m = document.getElementById('messages');"
            " m.scrollTop = Math.round((m.scrollHeight - m.clientHeight) / 2);"
            " return m.scrollTop; })()"
        )
        settle(0.3)

        def align_block(top: float) -> dict:
            block = page.eval(
                "(() => { const m = document.getElementById('messages');"
                " return { scroll: m.scrollTop, max: m.scrollHeight - m.clientHeight,"
                "   blocks: Array.from(m.querySelectorAll('.msg.assistant pre')).map((p) => {"
                "     const r = p.getBoundingClientRect();"
                "     return { top: r.top + m.scrollTop, h: r.height }; }).filter((p) => p.h >= 18) }; })()"
            )
            picks = [b for b in block["blocks"] if 0 <= b["top"] - (top - 6) <= block["max"]]
            if not picks:
                return {"ok": False}
            pick = min(picks, key=lambda b: abs((b["top"] - (top - 6)) - block["scroll"]))
            page.eval(f"document.getElementById('messages').scrollTop = {round(pick['top'] - (top - 6))}; true")
            settle(0.2)
            return {"ok": True, "h": pick["h"], "scroll": round(pick["top"] - (top - 6))}

        lay = layout()
        form, app, left = lay["form"], lay["app"], lay["left"]
        bands = {
            "below the composer": {
                "l": app["l"] + 1, "r": app["r"] - 1, "t": form["b"], "b": app["b"],
            },
            "beside the left pill": {
                "l": app["l"], "r": left["l"], "t": left["t"], "b": left["b"],
            },
            "to the right of the title": {
                "l": left["r"], "r": app["r"] - 1, "t": left["t"], "b": left["b"],
            },
        }
        for name, band in bands.items():
            gutter = band["r"] <= lay["content"]["l"]
            if gutter:
                page.eval("document.getElementById('transcript').style.backgroundColor = 'var(--primary)'")
            band["w"] = band["r"] - band["l"]
            band["h"] = band["b"] - band["t"]
            page.eval(f"document.getElementById('messages').scrollTop = {middle}; true")
            settle(0.15)
            aligned = align_block(band["t"])
            base = clip(band)
            again = clip(band)
            report.check(
                f"the strip {name} clips byte-identically twice",
                aligned["ok"] and base == again,
                {
                    "w": round(band["w"], 1),
                    "h": round(band["h"], 1),
                    "bytes": len(base),
                    "block": aligned,
                },
            )
            page.eval("document.getElementById('messages').style.visibility = 'hidden'; true")
            try:
                hidden = clip(band)
            finally:
                page.eval("document.getElementById('messages').style.visibility = ''; true")
                if gutter:
                    page.eval("document.getElementById('transcript').style.backgroundColor = ''")
            report.check(
                f"the strip {name} is painted by the transcript, not a dead band",
                aligned["ok"] and hidden != base,
                {"bytes": len(base), "hidden_bytes": len(hidden), "aligned": aligned["ok"]},
            )
        hit = page.eval(
            "(() => { const f = document.getElementById('input-form').getBoundingClientRect();"
            " const el = document.elementFromPoint(f.left + f.width / 2, f.top - 2);"
            " return { on_band: el ? el.closest('#input-wrap') !== null : true,"
            "   el: el ? (el.id || el.className || el.tagName) : null }; })()"
        )
        report.check(
            "the band above the composer lets the transcript take the pointer",
            hit["on_band"] is False,
            hit,
        )
        page.eval("document.getElementById('messages').scrollTop = 0; true")
        settle(0.3)
        top = page.eval(
            "(() => { const m = document.getElementById('messages');"
            " const first = m.querySelector('.msg');"
            " const bar = document.getElementById('topbar').getBoundingClientRect();"
            " return { first: first ? first.getBoundingClientRect().top : null, bar: bar.bottom }; })()"
        )
        report.check(
            "the transcript starts below the topbar instead of under it",
            top["first"] is not None and top["first"] >= top["bar"] - 1,
            top,
        )
        page.eval(
            "(() => { const i = document.getElementById('input');"
            " i.value = Array.from({length: 3}, (_, k) => 'line ' + (k + 1)).join('\\n');"
            " i.dispatchEvent(new Event('input', {bubbles: true})); return true; })()"
        )
        settle(0.5)
        grown = page.eval(
            "(() => { const m = document.getElementById('messages'); m.scrollTop = m.scrollHeight;"
            " const msgs = m.querySelectorAll('.msg'); const last = msgs[msgs.length - 1];"
            " const f = document.getElementById('input-form').getBoundingClientRect();"
            " return { last: last ? last.getBoundingClientRect().bottom : null, form: f.top,"
            "   input: document.getElementById('input').clientHeight,"
            "   pad: parseFloat(getComputedStyle(m).paddingBottom) }; })()"
        )
        report.check(
            "a three-line composer still lets the last message scroll clear of it",
            grown["last"] is not None and grown["last"] <= grown["form"] + 1,
            grown,
        )
        page.eval(
            "(() => { const i = document.getElementById('input'); i.value = '';"
            " i.dispatchEvent(new Event('input', {bubbles: true})); return true; })()"
        )
        settle(0.4)
        page.eval("document.getElementById('messages').scrollTop = 0; true")
        settle()

    dark_background = page.eval("getComputedStyle(document.body).backgroundColor")
    page.theme("light")
    settle()
    if want("light"):
        page.shot(out / "13-desktop-light.png")
        audit = page.eval(AUDIT_JS)
        report.audit("desktop/light", audit)
        report.check(
            "the dark theme wins over a light OS preference",
            audit["theme"] == "light" and audit["body"]["background"] == dark_background
            and page.eval("getComputedStyle(document.documentElement).colorScheme === 'dark'"),
            [audit["theme"], audit["body"]["background"]],
        )
        report.check("text keeps AA contrast either way", contrast_ok(page), audit["text"])
    page.theme("dark")

    page.resize(390, 844, 3.0, True)
    page.send("Emulation.setPageScaleFactor", {"pageScaleFactor": 2})
    settle()
    if want("zoom"):
        page.shot(out / "14-zoom200-mobile.png")
        report.audit("zoom200/mobile", page.eval(AUDIT_JS))
    page.send("Emulation.setPageScaleFactor", {"pageScaleFactor": 1})

    api(server.base, "POST", f"/api/slash?session={session['id']}", {"command": "/yolo"})
    page.goto(server.base + "/")
    page.wait("!document.getElementById('app').hidden", timeout=30)
    open_drawer(page)
    page.wait("document.querySelectorAll('#sessions button, #sessions [role=button]').length > 0")
    page.eval("document.querySelector('#sessions button, #sessions [role=button]').click(); true")
    page.wait("document.querySelector('#messages .msg.assistant') !== null", timeout=30, label="the reconnected transcript")
    settle(0.5)
    page.wait("document.getElementById('drawer-btn').dataset.access === 'auto'", label="session auto approval")
    if want("reconnect"):
        page.shot(out / "15-reconnected-mobile.png")
        report.audit("reconnect/mobile", page.eval(AUDIT_JS))
        report.check(
            "the reconnected transcript is complete",
            page.eval("document.querySelectorAll('#messages .msg.assistant').length >= 5"),
            page.eval("document.querySelectorAll('#messages .msg.assistant').length"),
        )
    api(server.base, "POST", f"/api/slash?session={session['id']}", {"command": "/yolo"})
    if want("shell"):
        open_drawer(page)
        page.eval(
            "(() => { const i = document.getElementById('new-project'); i.value = 'probe-one';"
            " i.focus(); return true; })()"
        )
        names = sorted(p["name"] for p in api(server.base, "GET", "/api/projects"))
        page.enter()
        settle(0.8)
        after_enter = sorted(p["name"] for p in api(server.base, "GET", "/api/projects"))
        page.eval(
            "(() => { const i = document.getElementById('new-project'); i.value = 'probe-two';"
            " return true; })()"
        )
        page.tap("#new-project-add")
        settle(0.8)
        after_tap = sorted(p["name"] for p in api(server.base, "GET", "/api/projects"))
        entered_ok = after_enter == names
        tapped_ok = "probe-two" in after_tap and after_tap != after_enter
        report.check(
            "Enter in the new-project field creates nothing",
            entered_ok,
            {"before": names, "after": after_enter},
        )
        report.check(
            "one click on the add button creates the project",
            tapped_ok,
            {"before": after_enter, "after": after_tap},
        )

    served = page.network()
    compressed = [r for r in served if r["url"].endswith((".wasm", ".js", ".css", ".html", "/"))]
    report.check(
        "every text asset is brotli",
        bool(compressed) and all(r["encoding"] == "br" for r in compressed),
        [(r["url"], r["encoding"]) for r in compressed],
    )
    wasm_by_url: dict[str, dict] = {}
    for r in served:
        if r["url"].endswith(".wasm") and r["status"] == 200:
            seen = wasm_by_url.get(r["url"])
            if seen is None or r["bytes"] > seen["bytes"]:
                wasm_by_url[r["url"]] = r
    wasm = list(wasm_by_url.values())
    report.check(
        "the wasm arrives brotli",
        bool(wasm) and all(r["encoding"] == "br" for r in wasm),
        [(r["url"], r["bytes"]) for r in wasm],
    )
    raw = (STATIC / "pkg/forge_client_bg.wasm").stat().st_size
    limit = 3 * 1024 * 1024 if raw < 10 * 1024 * 1024 else 6 * 1024 * 1024
    report.check(
        f"the wasm is under {limit // 1048576} MiB on the wire ({raw // 1048576} MiB raw)",
        bool(wasm) and all(0 < r["bytes"] < limit for r in wasm),
        [r["bytes"] for r in wasm],
    )

    if page.eval("!document.getElementById('drawer').hidden"):
        page.eval("document.getElementById('drawer-close').click(); true")
        page.wait("document.getElementById('drawer').hidden", label="the drawer to close")
    page.resize(1440, 900, 1.0, False)
    settle(0.4)

    radii = page.eval(
        "(() => { const r = (s) => parseFloat(getComputedStyle(document.querySelector(s)).borderRadius);"
        " return { form: r('#input-form'), attach: r('#attach-btn'), send: r('#send-btn'),"
        "   menu: r('#drawer-btn') }; })()"
    )
    report.check(
        "the composer controls are round and the menu logo has rounded corners",
        radii["attach"] == radii["send"] == 50 and radii["menu"] == 16 and min(radii.values()) > 0,
        radii,
    )

    focus_app = page.eval(
        "(() => { const read = (el) => { const c = getComputedStyle(el);"
        "   return { outline: c.outlineStyle, width: c.outlineWidth, shadow: c.boxShadow,"
        "     bg: c.backgroundColor, edge: c.borderTopColor,"
        "     border: [c.borderTopWidth, c.borderRightWidth, c.borderBottomWidth, c.borderLeftWidth]"
        "       .join(' ') + ' ' + c.borderTopStyle }; };"
        " const form = document.getElementById('input-form');"
        " const formBg = getComputedStyle(form).backgroundColor;"
        " const i = document.getElementById('input');"
        " const before = getComputedStyle(i).backgroundColor; i.focus();"
        " const out = { active: document.activeElement === i, ...read(i),"
        "   bgBefore: before, formBg: formBg,"
        "   formBgAfter: getComputedStyle(form).backgroundColor, form: read(form) };"
        " i.blur(); return out; })()"
    )
    open_drawer(page)
    focus_drawer = page.eval(
        "(() => { const read = (el) => { const c = getComputedStyle(el);"
        "   return { outline: c.outlineStyle, width: c.outlineWidth, shadow: c.boxShadow, bg: c.backgroundColor,"
        "     border: [c.borderTopWidth, c.borderRightWidth, c.borderBottomWidth, c.borderLeftWidth]"
        "       .join(' ') + ' ' + c.borderTopStyle }; };"
        " const n = document.getElementById('new-project');"
        " const before = getComputedStyle(n).backgroundColor; n.focus();"
        " const out = { active: document.activeElement === n, ...read(n), bgBefore: before };"
        " n.blur(); return out; })()"
    )
    report.check(
        "the composer and its frame paint no focus effect",
        focus_app["active"]
        and focus_app["outline"] == "none"
        and focus_app["shadow"] == "none"
        and focus_app["edge"] == "rgba(0, 0, 0, 0)"
        and focus_app["border"].split()[:4] == ["11px", "0px", "11px", "0px"]
        and focus_app["bg"] == "rgba(0, 0, 0, 0)"
        and focus_app["bgBefore"] == focus_app["bg"]
        and focus_app["formBg"] == focus_app["formBgAfter"]
        and focus_app["form"]["shadow"] == "none"
        and focus_app["form"]["outline"] == "none"
        and focus_app["form"]["border"].split()[4] == "solid",
        focus_app,
    )
    report.check(
        "the new-project field paints no focus effect",
        focus_drawer["active"]
        and focus_drawer["outline"] == "none"
        and focus_drawer["shadow"] == "none"
        and focus_drawer["border"].split()[4] == "none"
        and focus_drawer["border"].split()[0] == "0px"
        and focus_drawer["bgBefore"] == focus_drawer["bg"],
        focus_drawer,
    )
    page.eval("document.getElementById('drawer-close').click(); true")
    page.wait("document.getElementById('drawer').hidden", label="the drawer to close")
    settle(0.25)

    for width, height, dpr, mobile in (
        (1440, 900, 1.0, False),
        (1000, 800, 1.0, False),
        (390, 844, 3.0, True),
    ):
        page.resize(width, height, dpr, mobile)
        settle(0.35)
        check_composer(f"{width}px")
    page.resize(1440, 900, 1.0, False)
    settle(0.35)

    title, menu = map(rect, (".tb-mid", "#drawer-btn"))
    report.check(
        "the logo opens the menu and sits to the left of the title",
        menu["w"] == 44 and menu["r"] < title["l"] < title["r"]
        and page.eval("document.querySelectorAll('#topbar button').length === 2 && !!document.querySelector('#files-btn.tb-mid')"),
        [title, menu],
    )

    def press_holds(selector: str, pad: int = 8) -> dict:
        box = rect(selector)
        if box is None:
            raise RuntimeError(f"missing press target: {selector}")
        box["l"] -= pad
        box["t"] -= pad
        box["w"] += 2 * pad
        box["h"] += 2 * pad
        before = clip(box)
        cx = box["l"] + box["w"] / 2
        cy = box["t"] + box["h"] / 2
        page.send(
            "Input.dispatchMouseEvent",
            {"type": "mousePressed", "x": cx, "y": cy, "button": "left", "buttons": 1, "clickCount": 1},
        )
        settle(0.15)
        during = clip(box)
        page.send(
            "Input.dispatchMouseEvent",
            {"type": "mouseReleased", "x": 2, "y": 2, "button": "left", "buttons": 0, "clickCount": 1},
        )
        settle(0.2)
        return {"same": before == during, "before": len(before), "during": len(during)}

    tips_main = page.eval("document.querySelectorAll('[title]').length")
    page.eval(
        "(() => { const i = document.getElementById('input'); i.value = '/';"
        " i.dispatchEvent(new Event('input', {bubbles: true})); return true; })()"
    )
    settle(0.25)
    tips_palette = page.eval("document.querySelectorAll('[title]').length")
    palette_border = page.eval(
        "(() => { const i = document.querySelector('#slash-palette .pitem');"
        " if (!i) return null; const c = getComputedStyle(i);"
        " return [c.borderTopWidth, c.borderRightWidth, c.borderBottomWidth, c.borderLeftWidth]"
        ".map(parseFloat); })()"
    )
    report.check(
        "the slash cards carry no border on any side",
        palette_border is not None and all(w == 0 for w in palette_border),
        palette_border,
    )
    page.eval(
        "(() => { const i = document.getElementById('input'); i.value = '';"
        " i.dispatchEvent(new Event('input', {bubbles: true})); return true; })()"
    )
    settle(0.2)
    open_drawer(page)
    tips_drawer = page.eval("document.querySelectorAll('[title]').length")
    report.check(
        "nothing in the app carries a hover tooltip",
        tips_main == 0 and tips_palette == 0 and tips_drawer == 0,
        [tips_main, tips_palette, tips_drawer],
    )

    plus_borders = page.eval(
        "(() => { const w = (s) => { const e = document.querySelector(s); if (!e) return null;"
        "   const c = getComputedStyle(e);"
        "   return [c.borderTopWidth, c.borderRightWidth, c.borderBottomWidth, c.borderLeftWidth]"
        "   .map(parseFloat); };"
        " return { form: w('#new-project-add'), row: w('#projects .row-btn') }; })()"
    )
    report.check(
        "the + buttons carry no border on any side",
        plus_borders["form"] is not None
        and plus_borders["row"] is not None
        and all(w == 0 for w in plus_borders["form"] + plus_borders["row"]),
        plus_borders,
    )

    for _ in range(6):
        page.eval("document.querySelector('#projects .row-btn').click(); true")
        page.wait("document.getElementById('drawer').hidden", label="the drawer to close after +")
        settle(0.15)
        open_drawer(page)
    pick = page.eval(
        "(() => { const row = Array.from(document.querySelectorAll('#projects .row'))"
        ".find((x) => !x.classList.contains('session')"
        " && parseInt((x.querySelector('.row-meta') || {}).textContent, 10) > 5);"
        " if (!row) return false; row.querySelector('.row-main').click(); return true; })()"
    )
    settle(0.4)
    scroller = page.eval(
        "(() => { const s = document.querySelector('.rows.sub'); if (!s) return null;"
        " const rows = Array.from(s.querySelectorAll('.row')); if (!rows.length) return null;"
        " const h = rows[0].getBoundingClientRect().height;"
        " return { count: rows.length, visible: s.clientHeight / h, sh: s.scrollHeight,"
        "   ch: s.clientHeight, scrollable: s.scrollHeight > s.clientHeight }; })()"
    )
    report.check(
        "an expanded project shows exactly five rows and scrolls for the rest",
        pick is True
        and scroller is not None
        and abs(scroller["visible"] - 5) <= 0.03
        and scroller["count"] > 5
        and scroller["scrollable"],
        scroller,
    )
    clipped = page.eval(
        "(() => { const s = document.querySelector('.rows.sub'); if (!s) return null;"
        " const rows = Array.from(s.querySelectorAll('.row'));"
        " return rows.map((r) => [r.clientHeight, r.scrollHeight]); })()"
    )
    report.check(
        "no session row clips its own content",
        clipped is not None and all(sh <= ch + 1 for ch, sh in clipped),
        clipped,
    )

    five = server.projects / "five"
    five.mkdir(parents=True, exist_ok=True)
    for k in range(5):
        api(server.base, "POST", "/api/sessions", {"project": "five", "title": f"exactly five {k}"})
    page.eval("document.getElementById('drawer-close').click(); true")
    page.wait("document.getElementById('drawer').hidden", label="the drawer to close")
    open_drawer(page)
    page.wait(
        "(() => Array.from(document.querySelectorAll('#projects .row'))"
        ".some((x) => x.getAttribute('data-project') === 'five'))()",
        label="the five project row",
    )
    page.eval(
        "(() => { const r = Array.from(document.querySelectorAll('#projects .row'))"
        ".find((x) => x.getAttribute('data-project') === 'five'); if (!r) return false;"
        " if (r.querySelector('.row-main').getAttribute('aria-expanded') !== 'true') r.querySelector('.row-main').click(); return true; })()"
    )
    page.wait(
        "(() => { const r = Array.from(document.querySelectorAll('#projects .row'))"
        ".find((x) => x.getAttribute('data-project') === 'five');"
        " const s = r && r.nextElementSibling;"
        " return !!s && s.classList.contains('sub'); })()",
        label="the five project to expand",
    )
    settle(0.25)
    five_rows = page.eval(
        "(() => { const row = Array.from(document.querySelectorAll('#projects .row'))"
        ".find((x) => x.getAttribute('data-project') === 'five');"
        " const s = row && row.nextElementSibling;"
        " if (!s || !s.classList.contains('sub')) return null;"
        " return { n: s.querySelectorAll('.row').length, sh: s.scrollHeight, ch: s.clientHeight };"
        " })()"
    )
    report.check(
        "exactly five sessions need no scroll",
        five_rows is not None
        and five_rows["n"] == 5
        and five_rows["sh"] <= five_rows["ch"] + 1,
        five_rows,
    )

    page.eval(
        "(() => { const row = Array.from(document.querySelectorAll('#projects .row'))"
        ".find((x) => !x.classList.contains('session')"
        " && parseInt((x.querySelector('.row-meta') || {}).textContent, 10) > 5);"
        " if (!row) return false; if (row.querySelector('.row-main').getAttribute('aria-expanded') !== 'true') row.querySelector('.row-main').click();"
        " return true; })()"
    )
    settle(0.4)
    page.resize(390, 844, 3.0, True)
    settle(0.45)
    coarse = page.eval(
        "(() => { const s = document.querySelector('.rows.sub'); if (!s) return null;"
        " const rows = Array.from(s.querySelectorAll('.row')); if (!rows.length) return null;"
        " const h = rows[0].getBoundingClientRect().height;"
        " return { count: rows.length, visible: s.clientHeight / h, h: h,"
        "   scrollable: s.scrollHeight > s.clientHeight, sw: s.scrollWidth, cw: s.clientWidth }; })()"
    )
    report.check(
        "on a coarse pointer five taller rows fit and the rest scroll without sideways drift",
        coarse is not None
        and abs(coarse["visible"] - 5) <= 0.03
        and coarse["h"] >= 60
        and coarse["scrollable"]
        and coarse["sw"] <= coarse["cw"] + 1,
        coarse,
    )
    page.resize(1440, 900, 1.0, False)
    settle(0.35)

    held = press_holds("#projects .row.session.sub", pad=0)
    report.check("a session row paints no press highlight", held["same"], held)

    page.eval("document.getElementById('drawer-close').click(); true")
    page.wait("document.getElementById('drawer').hidden", label="the drawer to close")
    open_drawer(page)
    collapsed = page.eval("document.querySelectorAll('#projects .row.session.sub').length")
    report.check("every project is collapsed whenever the drawer opens", collapsed == 0, collapsed)

    live = api(server.base, "POST", "/api/sessions", {"project": "demo", "title": "Transcript checks"})
    page.goto(server.base + "/")
    page.wait("!document.getElementById('app').hidden", timeout=30)
    def select_transcript() -> None:
        open_drawer(page)
        selector = f'#sessions [data-id="{live["id"]}"] .row-main'
        page.wait(f"document.querySelector({json.dumps(selector)}) !== null", label="the transcript row")
        page.eval(f"document.querySelector({json.dumps(selector)}).click()")
        page.wait("document.getElementById('drawer').hidden", label="the drawer to close on selection")

    select_transcript()
    page.wait(idle_js(), label="an idle fresh session")

    for selector, label in (
        ("#drawer-btn", "the menu button"),
        ("#attach-btn", "the attach button"),
        ("#send-btn", "the send button"),
    ):
        held = press_holds(selector)
        report.check(f"{label} paints nothing while held down", held["same"], held)

    mw_before = page.eval("document.querySelectorAll('#messages .mw').length")
    stress = api(server.base, "POST", f"/api/slash?session={live['id']}", {"command": "/stresstest"})
    page.wait(
        f"document.querySelectorAll('#messages .mw').length > {mw_before}",
        label="the stress formulas",
    )
    page.wait(
        "document.querySelector('#messages .msg.assistant.streaming') === null",
        label="the stress reveal to drain",
    )
    page.resize(390, 844, 3.0, True)
    settle(0.5)
    formula = page.eval(
        "(() => { const ws = Array.from(document.querySelectorAll('#messages .mw'));"
        " let best = null;"
        " for (const w of ws) { const m = w.querySelector('math'); if (!m) continue;"
        "   const wr = w.getBoundingClientRect(); const mr = m.getBoundingClientRect();"
        "   const rec = { sw: w.scrollWidth, cw: w.clientWidth, mw: mr.width, mh: mr.height,"
        "     fs: parseFloat(getComputedStyle(m).fontSize), left: mr.left - wr.left,"
        "     scrollLeft: w.scrollLeft, count: ws.length };"
        "   if (!best || rec.mw > best.mw) best = rec; }"
        " return best; })()"
    )
    report.check(
        "a display formula keeps one line and scrolls sideways instead of folding",
        stress["ok"] is True
        and formula is not None
        and formula["mh"] <= formula["fs"] * 2.7
        and formula["mw"] > formula["cw"]
        and formula["sw"] > formula["cw"]
        and formula["left"] >= -0.5
        and abs(formula["mw"] - formula["sw"]) <= 1.5,
        {"stress": stress, "formula": formula,
         "ratio": round(formula["mh"] / formula["fs"], 2) if formula else None},
    )

    page.goto(server.base + "/")
    page.wait("!document.getElementById('app').hidden", timeout=30)
    page.wait(
        "(() => { const m = document.getElementById('messages');"
        " return m.scrollHeight > m.clientHeight; })()",
        timeout=30,
        label="the restored transcript to fill the column",
    )
    settle(0.2)
    perf = page.eval(
        """(() => {
          const nav = performance.getEntriesByType('navigation')[0] || {};
          const res = performance.getEntriesByType('resource');
          const pick = (p) => res.filter((r) => r.name.includes(p))[0] || {};
          const wasm = pick('.wasm');
          const total = res.reduce((n, r) => n + (r.transferSize || 0), 0);
          return {
            dom: Math.round(nav.domContentLoadedEventEnd || 0),
            html_bytes: nav.transferSize,
            html_size: nav.encodedBodySize,
            load: Math.round(nav.loadEventEnd || 0),
            wasm_ms: Math.round(wasm.duration || 0),
            assets: res.filter(r => r.name.includes("/assets/")).map(r => r.transferSize),
            bootstrap: res.filter(r => r.name.endsWith("/api/bootstrap")).length,
            transferred: total,
          };
        })()"""
    )
    report.check("warm navigation reuses the HTML body", 0 < perf["html_bytes"] < perf["html_size"], perf)
    report.check("warm assets need no network requests", len(perf["assets"]) >= 4
                 and not any(perf["assets"]), perf)
    report.check("one initial bootstrap", perf["bootstrap"] == 1, perf)
    report.check("a warm load finishes in well under a second", perf["load"] < 1500, perf)
    report.check("a warm load transfers less than 400 KiB", perf["transferred"] < 400 * 1024, perf)

    scrolled = page.eval(
        "(() => { window.scrollTo(0, 600); const y = window.scrollY;"
        " window.scrollTo(0, 0);"
        " const m = document.getElementById('messages');"
        " const vv = window.visualViewport;"
        " return { page_scrolled: y, doc: document.documentElement.scrollHeight,"
        " view: window.innerHeight, msg_h: m.clientHeight, msg_scroll: m.scrollHeight,"
        " vv_scale: vv ? vv.scale : null, vv_top: vv ? Math.round(vv.offsetTop) : null,"
        " drawer_open: !document.getElementById('drawer').hidden }; })()"
    )
    report.check(
        "only the transcript scrolls, never the page",
        scrolled["page_scrolled"] == 0 and scrolled["msg_scroll"] > scrolled["msg_h"],
        scrolled,
    )

    page.resize(390, 12000, 3.0, True)
    page.eval(
        "(() => { const m = document.getElementById('messages');"
        " m.style.overflow = 'visible'; m.style.height = 'auto'; m.style.maxHeight = 'none';"
        " const a = document.getElementById('app'); a.style.height = 'auto';"
        " a.style.minHeight = '0'; return m.scrollHeight; })()"
    )
    settle(0.6)
    page.shot(out / "16-transcript-mobile-full.png", full=True)
    page.send("Emulation.setPageScaleFactor", {"pageScaleFactor": 1})

    if want("interaction"):
        page.resize(390, 844, 3.0, True)
        page.eval(
            "(() => { const m = document.getElementById('messages'); const a = document.getElementById('app');"
            " m.style.cssText = ''; a.style.cssText = ''; return true; })()"
        )
        settle(0.4)

        meta = page.eval(
            "(() => { const m = document.querySelector('meta[name=viewport]');"
            " return m ? m.content : null; })()"
        )
        gestures = page.eval(
            "(() => { const wheel = (ctrl) => document.body.dispatchEvent(new WheelEvent('wheel',"
            "   {ctrlKey: ctrl, cancelable: true, bubbles: true}));"
            " const key = (k) => document.body.dispatchEvent(new KeyboardEvent('keydown',"
            "   {key: k, ctrlKey: true, cancelable: true, bubbles: true}));"
            " const gesture = (t) => document.body.dispatchEvent(new Event(t,"
            "   {cancelable: true, bubbles: true}));"
            " const touch = getComputedStyle(document.documentElement).touchAction;"
            " return { wheel_ctrl: wheel(true), wheel_plain: wheel(false),"
            "   key_plus: key('+'), key_minus: key('-'), key_zero: key('0'), key_a: key('a'),"
            "   gesture_start: gesture('gesturestart'), gesture_change: gesture('gesturechange'),"
            "   touch, inner: window.innerWidth }; })()"
        )
        report.check(
            "390px coarse: allow panning without pinch zoom and preserve keyboard and wheel events",
            meta is not None
            and "user-scalable" not in meta
            and "maximum-scale" not in meta
            and "viewport-fit=cover" in meta
            and gestures["touch"] == "pan-x pan-y"
            and gestures["wheel_ctrl"] is True
            and gestures["wheel_plain"] is True
            and gestures["key_plus"] is True
            and gestures["key_minus"] is True
            and gestures["key_zero"] is True
            and gestures["key_a"] is True
            and gestures["gesture_start"] is True
            and gestures["gesture_change"] is True
            and gestures["inner"] == 390,
            {"meta": meta, "gestures": gestures},
        )

        page.goto(server.base + "/")
        page.wait("!document.getElementById('app').hidden", label="the app shell after the reload")
        page.wait("document.getElementById('boot-hint').hidden", label="the reload boot")
        settle(0.4)
        boot_focus = page.eval(
            "document.activeElement ? (document.activeElement.id || document.activeElement.tagName) : null"
        )
        report.check(
            "a reload never puts the caret in the composer",
            boot_focus != "input",
            boot_focus,
        )

        open_drawer(page)
        page.wait("document.querySelectorAll('#sessions .row').length > 0", label="the session rows")
        picked = page.eval(
            "(() => { const r = document.querySelector('#sessions .row'); if (!r) return null;"
            " r.querySelector('.row-main').click(); return (r.querySelector('.row-name') || {}).textContent || null; })()"
        )
        page.wait(
            "document.getElementById('drawer').hidden",
            label="the drawer to close on selection",
        )
        settle(0.4)
        select_focus = page.eval(
            "document.activeElement ? (document.activeElement.id || document.activeElement.tagName) : null"
        )
        report.check(
            "selecting a session never puts the caret in the composer",
            picked is not None and select_focus != "input",
            {"picked": picked, "active": select_focus},
        )

        long = "p" * 40
        (server.projects / long).mkdir(parents=True, exist_ok=True)
        (server.projects / long / "README.md").write_text("# long\n")
        api(server.base, "POST", "/api/sessions", {"project": long, "title": "long"})
        page.goto(server.base + "/")
        page.wait("!document.getElementById('app').hidden", label="the app shell before the long project")
        page.wait("document.getElementById('boot-hint').hidden", label="the long project boot")
        open_drawer(page)
        page.wait(
            "(() => Array.from(document.querySelectorAll('#sessions .row .row-name'))"
            ".some((x) => x.textContent.trim() === 'long'))()",
            label="the long project session row",
        )
        drawer_name = page.eval(
            "(() => { const r = Array.from(document.querySelectorAll('#projects .row'))"
            ".find((x) => x.getAttribute('data-project') === %s);"
            " const n = r && r.querySelector('.row-name'); return n ? n.textContent : null; })()"
            % json.dumps(long)
        )
        page.eval(
            "(() => { const r = Array.from(document.querySelectorAll('#sessions .row'))"
            ".find((x) => (x.querySelector('.row-name') || {}).textContent.trim() === 'long');"
            " if (!r) return false; r.querySelector('.row-main').click(); return true; })()"
        )
        page.wait(
            "document.getElementById('drawer').hidden",
            label="the drawer to close on the long project",
        )
        page.wait(
            "document.getElementById('project-name').textContent.startsWith('p')",
            label="the long project pill",
        )
        pill = page.eval(
            "(() => { const p = document.getElementById('project-name');"
            " const s = getComputedStyle(p);"
            " return { text: p.textContent, over: s.textOverflow, width: p.clientWidth }; })()"
        )
        report.check(
            "long project names fit in the title and remain available in the drawer",
            pill["text"] == long[:16] and pill["over"] == "clip"
            and drawer_name == long and pill["width"] > 0,
            {
                "pill": pill,
                "drawer_name": None if drawer_name is None else len(drawer_name),
            },
        )

        select_transcript()
        page.wait(
            "document.querySelectorAll('#messages .mw math').length > 0",
            timeout=30,
            label="the display formulas",
        )
        settle(0.4)
        face = page.eval(
            "(() => { const w = document.querySelector('#messages .mw');"
            " if (!w) return { missing: 'no .mw in the transcript' };"
            " const m = w.querySelector('math'); if (!m) return { missing: 'no math inside .mw' };"
            " const probe = document.createElementNS('http://www.w3.org/1998/Math/MathML', 'mtext');"
            " probe.textContent = 'probe'; m.appendChild(probe);"
            " const mtext = getComputedStyle(probe).fontFamily; probe.remove();"
            " const sheet = Array.from(document.styleSheets).find((s) => (s.href || '').includes('/app.css'));"
            " const rules = sheet ? Array.from(sheet.cssRules) : [];"
            " return { math: getComputedStyle(m).fontFamily, mtext: mtext,"
            "   display: getComputedStyle(m).display,"
            "   namespaces: rules.filter((r) => r.type === 10).length,"
            "   mtext_rules: rules.filter((r) => { try { return (r.selectorText || '').includes('mtext'); }"
            "     catch (e) { return false; } }).length }; })()"
        )
        report.check(
            "a display formula paints with the bundled New Computer Modern Math face",
            face.get("missing") is None
            and face["math"].startswith('"New Computer Modern Math"')
            and face["mtext"] == "ForgeMathText, serif"
            and face["display"] == "block math"
            and face["namespaces"] >= 1
            and face["mtext_rules"] >= 1,
            face,
        )

        def menu_motion(opening: bool) -> dict:
            return page.eval("""
            (async opening => {
                const d = document.getElementById('drawer');
                const s = document.getElementById('scrim');
                const toggle = document.getElementById(opening ? 'drawer-btn' : 'drawer-close');
                await Promise.all([d,s].flatMap(el => el.getAnimations().map(a=>a.finished)));
                toggle.click();
                if (opening) toggle.click();
                const transitions = [d,s].flatMap(el => el.getAnimations());
                const properties = transitions.map(t=>t.transitionProperty);
                await Promise.all(transitions.map(t=>t.finished));
                return {properties,hidden:d.hidden,inert:d.inert,
                    scrim:Number(getComputedStyle(s).opacity),
                    position:d.getBoundingClientRect()[opening?'right':'left']-innerWidth};
            })(%s)""" % json.dumps(opening))

        open_drawer(page)
        for opening in (False, True, False):
            motion = menu_motion(opening)
            report.check(
                "drawer motion uses transform and scrim opacity",
                {"transform","opacity"}.issubset(motion["properties"])
                and motion["hidden"] != opening and motion["inert"] != opening
                and motion["scrim"] == int(opening) and abs(motion["position"]) <= 1,
                motion,
            )

        def marked_open() -> dict:
            if not page.eval("document.getElementById('drawer').hidden"):
                page.eval("document.getElementById('drawer-close').click(); true")
                page.wait("document.getElementById('drawer').hidden", label="the drawer to reset")
            page.double_tap("#drawer-btn")
            page.wait("!document.getElementById('drawer').hidden", timeout=5, label="the drawer to reset open")
            page.eval(
                "(() => { const open = document.querySelector('#projects .row-main[aria-expanded=true]');"
                " if (open) open.click(); return true; })()"
            )
            settle(0.3)
            page.eval("document.getElementById('drawer-close').click(); true")
            page.wait("document.getElementById('drawer').hidden", label="the drawer to reset close")
            page.eval(
                "(() => { const r = document.querySelector('#sessions > .row');"
                " if (r) r.setAttribute('data-probe', 'keep'); return !!r; })()"
            )
            rows_before = page.eval("document.querySelectorAll('#sessions > .row').length")
            page.double_tap("#drawer-btn")
            page.wait("!document.getElementById('drawer').hidden", timeout=5, label="the drawer to probe")
            time.sleep(0.9)
            out = page.eval(
                "(() => ({ kept: !!document.querySelector('#sessions > .row[data-probe]'),"
                " rows: document.querySelectorAll('#sessions > .row').length,"
                " titles: Array.from(document.querySelectorAll('#sessions .row-name'))"
                "   .map((n) => n.textContent.trim()) }))()"
            )
            out["before"] = rows_before
            return out

        probe = marked_open()
        api(server.base, "POST", "/api/sessions", {"project": "demo", "title": "Drawer refresh"})
        page.eval("document.getElementById('drawer-close').click(); true")
        page.wait("document.getElementById('drawer').hidden", label="the drawer to close before the rebuild")
        page.double_tap("#drawer-btn")
        page.wait("!document.getElementById('drawer').hidden", timeout=5, label="the drawer after the rebuild")
        time.sleep(0.9)
        rebuilt = page.eval(
            "(() => ({ kept: !!document.querySelector('#sessions > .row[data-probe]'),"
            " rows: document.querySelectorAll('#sessions > .row').length,"
            " titles: Array.from(document.querySelectorAll('#sessions .row-name'))"
            "   .map((n) => n.textContent.trim()) }))()"
        )
        report.check(
            "opening the drawer keeps the rows it already has and only a real change rebuilds them",
            probe["kept"]
            and probe["rows"] == probe["before"]
            and len(probe["titles"]) == probe["rows"]
            and not rebuilt["kept"]
            and rebuilt["rows"] >= probe["rows"]
            and "Drawer refresh" in rebuilt["titles"],
            {"probe": probe, "rebuilt": rebuilt},
        )

        page.eval("document.getElementById('drawer-close').click(); true")
        page.wait(
            "document.getElementById('drawer').hidden",
            label="the drawer to close after the rebuild probe",
        )

        for width, height, dpr, mobile in ((1440, 900, 1, False), (390, 844, 3, True)):
            page.resize(width, height, dpr, mobile)
            settle()
            check_composer(f"{width}px")

        page.eval(
            "(() => { const i = document.getElementById('input'); i.value = '';"
            " i.dispatchEvent(new Event('input', {bubbles: true})); i.focus(); return true; })()"
        )
        page.touch_tap("#attach-btn")
        touch_attach = page.eval(
            "document.activeElement ? (document.activeElement.id || document.activeElement.tagName) : null"
        )
        page.touch_tap("#send-btn")
        touch_send = page.eval(
            "document.activeElement ? (document.activeElement.id || document.activeElement.tagName) : null"
        )
        send_after = page.eval("document.getElementById('send-btn').className")
        report.check(
            "a single touch on attach or send keeps the caret in the composer",
            touch_attach == "input" and touch_send == "input" and "idle" in send_after,
            {"after_attach": touch_attach, "after_send": touch_send, "send": send_after},
        )
        time.sleep(0.5)

        page.send(
            "Network.emulateNetworkConditions",
            {"offline": False, "latency": 3000, "downloadThroughput": 500000, "uploadThroughput": 500000},
        )
        page.eval(
            "(() => { window.__net = {prompt: 0, cancel: 0}; const orig = window.fetch;"
            " window.fetch = function (...args) { const a = args[0];"
            "   const url = typeof a === 'string' ? a : (a && a.url) || '';"
            "   if (url.endsWith('/prompt')) window.__net.prompt += 1;"
            "   if (url.includes('/cancel')) window.__net.cancel += 1;"
            "   return orig.apply(this, args); }; return true; })()"
        )
        set_input("cancel test")
        page.touch_tap("#send-btn")
        page.touch_tap("#send-btn")
        sent_at = time.monotonic()
        page.wait(
            "document.getElementById('send-btn').className.includes('running')",
            timeout=10,
            label="the in-flight send",
        )
        time.sleep(0.5)
        probe_gap = time.monotonic() - sent_at
        page.touch_tap("#send-btn")
        deadline = time.monotonic() + 0.4
        while time.monotonic() < deadline:
            page.eval("0")
            time.sleep(0.05)
        single_cancel = page.eval("window.__net.cancel")
        ctrl_enter()
        ctrl_enter()
        deadline = time.monotonic() + 0.4
        while time.monotonic() < deadline:
            page.eval("0")
            time.sleep(0.05)
        key_cancel = page.eval("window.__net.cancel")
        page.touch_tap("#send-btn")
        page.touch_tap("#send-btn")
        page.wait("window.__net.cancel > 0", timeout=10, label="the double tap cancel")
        net = page.eval("window.__net")
        report.check(
            "a single tap on a running send never cancels",
            net["prompt"] >= 1 and single_cancel == 0,
            {"prompt": net["prompt"], "cancel": single_cancel, "gap": round(probe_gap, 3)},
        )
        report.check(
            "Ctrl+Enter on a running send never cancels",
            net["prompt"] >= 1 and key_cancel == 0,
            {"prompt": net["prompt"], "cancel": key_cancel},
        )
        report.check(
            "a double tap on a running send cancels the turn",
            net["cancel"] >= 1,
            net,
        )
        page.send(
            "Network.emulateNetworkConditions",
            {"offline": False, "latency": 0, "downloadThroughput": -1, "uploadThroughput": -1},
        )
        page.wait(idle_js(), timeout=30, label="the cancelled turn to settle")

        page.eval(
            """(() => { const real = window.fetch;
      window.fetch = function (input, init) {
        const url = typeof input === 'string' ? input : (input && input.url) || '';
        if (url.endsWith('/prompt')) {
          window.__drafts += 1;
          return new Promise((_, rej) => {
            window.__failPrompt = () => rej(new TypeError('network'));
          });
        }
        return real.apply(this, arguments); };
      window.__drafts = 0; return true; })()"""
        )
        set_input("draft")
        page.touch_tap("#send-btn")
        page.touch_tap("#send-btn")
        page.wait("document.getElementById('send-btn').className.includes('running')", timeout=10,
                  label="the failing send")
        page.wait("typeof window.__failPrompt === 'function'", label="the deferred prompt POST")
        page.eval("document.dispatchEvent(new Event('visibilitychange'));"
                  "window.dispatchEvent(new Event('online')); true")
        inflight = page.eval(
            "({count: window.__drafts, running: document.getElementById('send-btn').classList.contains('running')})"
        )
        page.eval("window.__failPrompt(); true")
        report.check(
            "restarting the stream preserves the pending POST",
            inflight["running"] and inflight["count"] == 1,
            inflight,
        )
        page.wait("document.getElementById('input').value === 'draft'", timeout=10,
                  label="the restored draft")
        draft = page.eval(
            "(() => ({ v: document.getElementById('input').value,"
            " users: document.querySelectorAll('#messages .msg.user').length,"
            " cls: document.getElementById('send-btn').className }))()"
        )
        report.check(
            "a failed send survives a lifecycle reconnect as a draft",
            draft["v"] == "draft" and draft["cls"].endswith("idle"),
            draft,
        )

        page.goto(server.base + "/")
        page.wait("!document.getElementById('app').hidden", label="the app shell before the scroll probe")
        page.wait("document.getElementById('boot-hint').hidden", label="the scroll probe boot")
        select_transcript()
        page.wait(
            "document.querySelectorAll('#messages .mw math').length > 0",
            timeout=30,
            label="the replayed display formulas",
        )
        page.wait(idle_js(), timeout=30, label="an idle transcript")
        settle(0.4)
        page.eval("document.getElementById('messages').style.overflowAnchor = 'none'; true")
        before = page.eval(
            "(() => { const m = document.getElementById('messages');"
            " m.scrollTop = Math.round((m.scrollHeight - m.clientHeight) / 2);"
            " return { top: m.scrollTop, max: Math.round(m.scrollHeight - m.clientHeight),"
            "   sh: m.scrollHeight }; })()"
        )
        prompt("more")
        settle(0.4)
        page.wait(idle_js(), timeout=90, label="the scroll probe turn to finish")
        settle(0.6)
        after = page.eval(
            "(() => { const m = document.getElementById('messages');"
            " return { top: m.scrollTop, max: Math.round(m.scrollHeight - m.clientHeight),"
            "   sh: m.scrollHeight }; })()"
        )
        page.eval("document.getElementById('messages').style.overflowAnchor = ''; true")
        report.check(
            "the client never scrolls the transcript when a turn arrives",
            abs(after["top"] - before["top"]) <= 2 and after["sh"] > before["sh"],
            {"before": before, "after": after},
        )

    if want("sessions"):
        page.resize(1280, 900, 1.0, False)

        def reload_app(label: str) -> None:
            page.goto(server.base + "/")
            page.wait("!document.getElementById('app').hidden", label=f"the app shell {label}")
            page.wait("document.getElementById('boot-hint').hidden", label=f"the boot {label}")
            settle(0.4)

        def blank() -> None:
            page.send("Page.navigate", {"url": "about:blank"})
            page.wait("location.href === 'about:blank'", label="the blank page")

        pill_js = (
            "(() => { const l = document.getElementById('tb-left');"
            " const r = l.getBoundingClientRect();"
            " const f = document.getElementById('input-form').getBoundingClientRect();"
            " const m = document.querySelector('#drawer-btn').getBoundingClientRect();"
            " return { hidden: l.hidden, w: r.width, h: r.height,"
            "   left: r.left, form: f.left, menu: m.width,"
            "   project: document.getElementById('project-name').textContent }; })()"
        )

        blank()
        for row in api(server.base, "GET", "/api/sessions"):
            api(server.base, "DELETE", f"/api/sessions/{row['id']}")
        reload_app("before the first session")
        nothing = page.eval(pill_js)

        made = api(server.base, "POST", "/api/sessions", {"project": "demo", "title": "Single session"})
        reload_app("after the only session")
        alone = page.eval(pill_js)

        blank()
        api(server.base, "DELETE", f"/api/sessions/{made['id']}")
        reload_app("after the last session")
        gone = page.eval(pill_js)
        report.check(
            "the project/session pill disappears when there is no session at all",
            nothing["hidden"]
            and nothing["w"] == 0
            and nothing["h"] == 0
            and not alone["hidden"]
            and alone["w"] > 0
            and alone["h"] > 0
            and alone["project"] == "demo"
            and abs(alone["left"] - alone["form"]) <= 0.5
            and gone["hidden"]
            and gone["w"] == 0
            and gone["h"] == 0
            and gone["menu"] == 0 and alone["menu"] == 44,
            {"nothing": nothing, "alone": alone, "gone": gone},
        )

        for k in range(3):
            api(
                server.base,
                "POST",
                "/api/sessions",
                {"project": "demo", "title": f"Session card {k}"},
            )
        reload_app("before the card check")
        open_drawer(page)
        page.wait(
            "document.querySelectorAll('#sessions > .row').length > 0",
            label="the recent session cards",
        )
        page.eval(
            "(() => { const r = Array.from(document.querySelectorAll('#projects .row'))"
            ".find((x) => x.getAttribute('data-project') === 'demo');"
            " if (!r) return false; if (r.querySelector('.row-main').getAttribute('aria-expanded') !== 'true') r.querySelector('.row-main').click();"
            " return true; })()"
        )
        page.wait(
            "document.querySelectorAll('.rows.sub > .row').length > 0",
            label="the nested session cards",
        )
        settle(0.35)

        def cards() -> dict:
            return page.eval(
                "(() => { const pick = (el) => { const s = getComputedStyle(el);"
                "   const r = el.getBoundingClientRect();"
                "   return { height: Math.round(r.height * 100) / 100, opacity: s.opacity,"
                "     paddingTop: s.paddingTop, paddingBottom: s.paddingBottom,"
                "     left: r.left, width: r.width, borderBottomWidth: s.borderBottomWidth,"
                "     borderBottomColor: s.borderBottomColor, fontSize: s.fontSize,"
                "     lineHeight: s.lineHeight }; };"
                " const top = document.querySelector('#sessions > .row');"
                " const sub = document.querySelector('.rows.sub > .row');"
                " return { top: top ? pick(top) : null, sub: sub ? pick(sub) : null }; })()"
            )

        shared = (
            "opacity",
            "paddingTop",
            "paddingBottom",
            "borderBottomWidth",
            "borderBottomColor",
            "fontSize",
            "lineHeight",
        )

        def one_card_style(sample: dict, height: float) -> bool:
            top, sub = sample["top"], sample["sub"]
            if top is None or sub is None:
                return False
            return (
                all(top[k] == sub[k] for k in shared)
                and abs(top["height"] - sub["height"]) <= 0.01
                and abs(top["height"] - height) <= 0.01
                and top["opacity"] == sub["opacity"] == "1"
                and top["left"] == sub["left"] and top["width"] == sub["width"]
            )

        fine_cards = cards()
        page.resize(390, 844, 3.0, True)
        settle(0.45)
        coarse_cards = cards()
        report.check(
            "recent and nested session cards share one card style",
            one_card_style(fine_cards, 62) and one_card_style(coarse_cards, 62),
            {"fine": fine_cards, "coarse": coarse_cards},
        )

        collapsed = page.eval(
            "(() => { const row = document.querySelector('#projects .row');"
            " if (!row) return false;"
            " if (row.querySelector('.row-main').getAttribute('aria-expanded') !== 'true') row.querySelector('.row-main').click();"
            " return true; })()"
        )
        settle(0.3)
        before_close = page.eval(
            "(() => ({ expanded: document.querySelectorAll('#projects .row-main[aria-expanded=true]').length,"
            " subs: document.querySelectorAll('#projects .rows.sub').length }))()"
        )
        page.eval("document.getElementById('drawer-close').click(); true")
        page.wait("document.getElementById('drawer').hidden", label="the drawer to close on the collapse probe")
        page.double_tap("#drawer-btn")
        page.wait("!document.getElementById('drawer').hidden", timeout=5, label="the drawer after the collapse")
        settle(0.5)
        after_close = page.eval(
            "(() => ({ expanded: document.querySelectorAll('#projects .row-main[aria-expanded=true]').length,"
            " subs: document.querySelectorAll('#projects .rows.sub').length }))()"
        )
        report.check(
            "closing the drawer leaves no expanded project behind, in the DOM or for a screen reader",
            collapsed
            and before_close["expanded"] == 1
            and before_close["subs"] == 1
            and after_close["expanded"] == 0
            and after_close["subs"] == 0,
            {"before": before_close, "after": after_close},
        )

        fade = page.eval(
            "(() => { const rows = document.querySelectorAll('.rows .row.session');"
            " const el = rows[rows.length - 1]; if (!el) return null;"
            " const saved = el.style.transition;"
            " el.style.transition = 'none';"
            " el.classList.add('removing');"
            " el.getBoundingClientRect();"
            " const op = getComputedStyle(el).opacity;"
            " const max = getComputedStyle(el).maxHeight;"
            " el.classList.remove('removing');"
            " el.getBoundingClientRect();"
            " const back = getComputedStyle(el).opacity;"
            " el.style.transition = saved;"
            " return { removing: op, max, back }; })()"
        )
        report.check(
            "a session row that is being removed fades out instead of snapping",
            fade is not None and fade["removing"] == "0" and fade["back"] == "1",
            fade,
        )

        page.eval("document.getElementById('drawer-close').click(); true")
        page.wait("document.getElementById('drawer').hidden", label="the drawer to close after the cards")
        settle(0.3)

        placeholder = page.eval("document.getElementById('input').placeholder")
        report.check(
            "the composer has the English placeholder",
            placeholder == "Message",
            placeholder,
        )

        page.resize(1280, 900, 1.0, False)
        reload_app("before the stress transcript")
        current = page.eval("localStorage.getItem('forge.session')")
        page.wait(
            "document.getElementById('app').dataset.state === 'idle'",
            label="an idle session for the stress transcript",
        )
        stress = api(
            server.base, "POST", f"/api/slash?session={current}", {"command": "/stresstest"}
        )
        page.wait(
            "document.querySelectorAll('#messages .mwi').length > 0",
            timeout=30,
            label="the inline formulas",
        )
        page.wait(
            "document.querySelector('#messages .msg.assistant.streaming') === null",
            label="the stress reveal to drain",
        )
        settle(0.5)

        def scroll_to_end() -> None:
            for _ in range(2):
                page.eval(
                    "(() => { const m = document.getElementById('messages');"
                    " m.scrollTop = m.scrollHeight; return true; })()"
                )
                settle(0.3)

        def air() -> dict:
            return page.eval(
                "(() => { const m = document.getElementById('messages');"
                " const last = document.getElementById('transcript').lastElementChild;"
                " const top = document.getElementById('input-wrap').getBoundingClientRect().top;"
                " return { gap: top - last.getBoundingClientRect().bottom, height: m.clientHeight, top: m.scrollTop,"
                " at_end: Math.abs(m.scrollTop + m.clientHeight - m.scrollHeight) <= 1,"
                " span: m.scrollHeight - m.clientHeight }; })()"
            )

        scroll_to_end()
        fine_air = air()
        page.resize(390, 844, 3.0, True)
        settle(0.45)
        scroll_to_end()
        coarse_air = air()
        page.eval(
            "(() => { const bar = document.createElement('div');"
            " bar.id = 'stacked-bar'; bar.style.height = '40px';"
            " document.getElementById('input-wrap').prepend(bar); return true; })()"
        )
        settle()
        stationary = air()
        report.check(
            "adding a bar leaves the reader in place",
            abs(stationary["top"] - coarse_air["top"]) <= 1 and not stationary["at_end"],
            [coarse_air, stationary],
        )
        scroll_to_end()
        with_bar = air()
        page.eval("document.getElementById('stacked-bar').remove(); true")
        settle()
        after_bar = air()
        samples = [fine_air, coarse_air, with_bar, after_bar]
        report.check(
            "manual scrolling exposes the last message above the composer at all heights",
            all(19 <= s["gap"] <= 21 and s["at_end"] and s["span"] > 400 for s in samples)
            and with_bar["height"] == coarse_air["height"]
            and with_bar["span"] >= coarse_air["span"] + 40
            and after_bar["height"] == coarse_air["height"],
            samples,
        )

        page.eval(
            "(() => { const ws = Array.from(document.querySelectorAll('#messages .mwi'));"
            " const w = ws.reduce((a, b) => (!a || b.scrollWidth > a.scrollWidth ? b : a), null);"
            " if (!w) return false; w.scrollIntoView({block: 'center'}); return true; })()"
        )
        settle(0.3)
        inline = page.eval(
            "(() => { const ws = Array.from(document.querySelectorAll('#messages .mwi'));"
            " const w = ws.reduce((a, b) => (!a || b.scrollWidth > a.scrollWidth ? b : a), null);"
            " if (!w) return null; const r = w.getBoundingClientRect();"
            " const math = w.querySelector('math');"
            " return { h: Math.round(r.height * 100) / 100,"
            "   fs: parseFloat(getComputedStyle(math || w).fontSize),"
            "   sw: w.scrollWidth, cw: w.clientWidth, n: ws.length }; })()"
        )
        report.check(
            "an inline formula stays on one line and scrolls sideways",
            stress["ok"] is True
            and inline is not None
            and inline["cw"] > 100
            and inline["sw"] > 2 * inline["cw"]
            and inline["h"] < 2.6 * inline["fs"],
            {"stress": stress, "inline": inline},
        )

    errors = [
        e
        for e in page.console_errors()
        if "favicon" not in e.lower() and "401" not in e and "409" not in e
    ]
    report.check("no console errors", not errors, errors[:4])
    page.send("Target.closeTarget", {"targetId": page.target})
    report.save()
    return report


def contrast_ok(page: Page) -> bool:
    ratio = page.eval(
        r"""
        (() => {
          const lum = (c) => {
            const p = c.match(/\d+(\.\d+)?/g).slice(0, 3).map(Number).map((v) => {
              v /= 255;
              return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4);
            });
            return 0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2];
          };
          const bg = (el) => {
            for (let p = el; p; p = p.parentElement) {
              const c = getComputedStyle(p).backgroundColor;
              if (c && !c.includes('rgba(0, 0, 0, 0)')) return c;
            }
            return 'rgb(255,255,255)';
          };
          const el = document.querySelector('#messages .bubble') || document.querySelector('#messages');
          if (!el) return 0;
          const a = lum(getComputedStyle(el).color), b = lum(bg(el));
          return (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
        })()
        """
    )
    return ratio is not None and ratio >= 4.5


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", default=str(ROOT / ".recon/shots"))
    parser.add_argument("--keep", action="store_true")
    parser.add_argument(
        "--only", choices=(
            "login", "login-error", "empty", "drawer", "logout", "maths", "shell",
            "palette", "stream", "permission", "done", "drawer-perm", "cadence", "long",
            "narrow", "desktop", "light", "zoom", "reconnect", "interaction", "sessions",
        ), help="Run the shared journey with one optional group of checks",
    )
    args = parser.parse_args()
    if not SERVER.is_file():
        parser.error(f"missing Forge binary: {SERVER}")
    chrome = shutil.which(os.environ.get("FORGE_CHROMIUM", "chromium"))
    if not chrome:
        parser.error("install Chromium or set FORGE_CHROMIUM to its executable")

    from build import check_web
    check_web(DEV)

    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix="forge-browser-"))
    data, projects = work / "sessions", work / "projects"
    data.mkdir(mode=0o700)
    data.chmod(0o700)
    write_fixture_project(projects)

    server = Server(data, projects)
    browser = None
    try:
        server.start()
        print(f"server {server.base} | data {data}")
        browser = Browser(chrome, work / "chrome-profile")
        browser.connect()
        report = drive(server, browser, out, args.only)
        print(f"\n{len(report.rows) - report.failures} passed, {report.failures} failed")
        print(f"screenshots in {out}")
        return 0 if report.failures == 0 else 1
    finally:
        if browser:
            browser.stop()
        server.stop()
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
