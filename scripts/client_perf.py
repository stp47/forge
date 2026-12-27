"""Test the web client with local WASM assets or a running Forge fixture."""
import argparse
import json
from pathlib import Path

from playwright.sync_api import sync_playwright

from probe_assets import MOCK, STATIC, docx_fixture, serve_assets, xlsx_fixture

BENCH = Path(__file__).with_name("stream_probe.js").read_text(encoding="utf-8")


def check_documents(page, pw):
    browser = page.context.browser
    printer = browser if browser.browser_type.name == "chromium" else pw.chromium.launch()
    try:
        pdf_page = printer.new_page()
        pdf_page.set_content("<p>Forge PDF fixture</p>")
        pdf = pdf_page.pdf()
        pdf_page.set_content('<div style="break-after:page;height:1cm"></div><hr>')
        blank = pdf_page.pdf()
        pdf_page.close()
    finally:
        if printer is not browser:
            printer.close()
    results = page.evaluate("""async ([bytes, blank]) => {
        const file = new File([], 'empty.pdf');
        const valid = new File([new Uint8Array(bytes)], 'test.pdf');
        const pages = new File([new Uint8Array(blank)], 'blank.pdf');
        return Promise.allSettled([
            forgeExtractDocument(file, 'pdf', undefined, 1_050_000),
            forgeExtractDocument(valid, 'pdf', undefined, 1_050_000),
            forgeExtractDocument(pages, 'pdf', undefined, 1_050_000)
        ])
    }""", [list(pdf), list(blank)])
    assert results[0]["status"] == "rejected", results
    russian = page.locator("html").get_attribute("lang") == "ru"
    expected = "файл пуст" if russian else "The file is empty"
    assert results[0]["reason"] == expected, results
    assert "Forge PDF fixture" in results[1].get("value", ""), results
    expected = "PDF не содержит текстового слоя (скан?)" if russian else "PDF contains no selectable text"
    assert results[2].get("reason") == expected, results
    result = page.evaluate("""async bytes => {
        const file = new File([new Uint8Array(bytes)], 'test.xlsx');
        const read = limit => forgeExtractDocument(file, 'xlsx', undefined, limit);
        const text = await read(4096);
        const n = new TextEncoder().encode(text).length;
        return [text, await read(n), await read(n - 1).catch(error => error)];
    }""", list(xlsx_fixture()))
    assert "café 🦀" in result[0] and "314" in result[0] and result[0] == result[1], result
    expected = "документ превышает бюджет вложений" if russian else "Document exceeds the attachment limit"
    assert result[2] == expected, result
    data = docx_fixture()
    page.evaluate("""() => {
        window.documentWorkers = [0, 0];
        window.NativeWorker = window.Worker;
        window.Worker = class extends NativeWorker {
            constructor(...args) { super(...args); documentWorkers[0]++; }
            terminate() { documentWorkers[1]++; super.terminate(); }
        };
        const extract = window.originalExtractor = window.forgeExtractDocument;
        window.forgeExtractDocument = async (...args) => {
            if (args[0].name === '.env.report.DOCX') {
                await new Promise(resolve => { window.resumeDocument = resolve; });
            }
            return extract(...args);
        };
    }""")
    page.locator("#attach-input").set_input_files([
        {"name": "first.docx", "mimeType": "application/octet-stream", "buffer": data},
        {"name": ".env.report.DOCX", "mimeType": "application/octet-stream", "buffer": data},
        {"name": "third.docx", "mimeType": "application/octet-stream", "buffer": data},
        {"name": "fourth.docx", "mimeType": "application/octet-stream", "buffer": data},
        {"name": "probe.typ", "mimeType": "text/plain", "buffer": b"= Heading"},
        {"name": "LICENSE", "mimeType": "text/plain", "buffer": b"MIT"},
    ])
    page.wait_for_function("typeof window.resumeDocument === 'function'")
    assert page.locator("#send-btn").is_disabled()
    page.evaluate("resumeDocument()")
    page.locator(".af").first.wait_for(state="attached")
    assert page.locator("#send-btn").is_enabled()
    page.evaluate("() => { window.forgeExtractDocument = window.originalExtractor; window.Worker = NativeWorker; }")
    assert page.evaluate("documentWorkers") == [2, 2]
    assert page.locator(".af b").all_text_contents() == [
        "first.docx", ".env.report.DOCX", "third.docx", "fourth.docx", "probe.typ", "LICENSE"]
    assert "Forge document fixture" in page.evaluate(
        "bytes => forgeExtractDocument(new File([new Uint8Array(bytes)], 'test.docx'), 'docx', undefined, 1_050_000)",
        list(data))


def check_command_reports(page, russian):
    for command, kind, en, ru in [
        ("/model", "model", "Model for all sessions", "Модель для всех сессий"),
        ("/reasoning", "reasoning", "Reasoning effort for all sessions", "Reasoning effort для всех сессий"),
        ("/context", "context", "Current window", "Текущее окно"),
        ("/status", "status", "shell slots", "свободно слотов Bash"),
    ]:
        page.fill("#input", command)
        with page.expect_response(lambda r: "/api/slash?" in r.url) as reply:
            page.dblclick("#send-btn")
        data = reply.value.json()
        assert data["ok"] and data["report"]["kind"] == kind, data
        page.locator(".notice").filter(has_text=ru if russian else en).last.wait_for(state="attached")
    print("PASS model, reasoning, context and status reports")


def check_downloads(page):
    from zipfile import ZipFile

    page.dblclick("#files-btn")
    with page.expect_download() as download:
        page.locator("#files-list a").filter(has_text="main.rs").click()
    file = download.value
    assert file.failure() is None and file.suggested_filename == "main.rs"
    assert file.path().read_bytes() == b"fn main() {}\n"

    page.click("#files-zip")
    for mode in ("source", "full"):
        with page.expect_download() as download:
            page.locator("#zip-" + mode).click()
        file = download.value
        assert file.failure() is None and file.suggested_filename == "demo.zip"
        with ZipFile(file.path()) as archive:
            assert archive.testzip() is None
            assert archive.read("main.rs") == b"fn main() {}\n"
            assert ("target/output.bin" in archive.namelist()) == (mode == "full")
    page.click("#files-close")
    assert not page.evaluate("document.activeElement.id === 'input'")
    print("PASS authenticated browser downloads, source and full ZIP contents and CRC")


def browser_context(browser, width, locale):
    mobile = width < 900
    return browser.new_context(locale=locale, viewport={"width": width, "height": 844},
                               is_mobile=mobile and browser.browser_type.name != "firefox",
                               has_touch=mobile)


def check_lost_receipt(page):
    prompt = "Retry an acknowledged request"
    path = "/home/demo/src/main.rs explain the file"
    document = {"name": "retry.txt", "mimeType": "text/plain", "buffer": b"Attachment preserved"}
    page.evaluate("""() => {
        const original = window.fetch;
        window.fetch = async (...args) => {
            const response = await original.apply(window, args);
            if (response.url.endsWith('/prompt') && response.status === 202) {
                window.fetch = original;
                throw new TypeError('Lost receipt');
            }
            return response;
        };
    }""")

    def send(tab, text, attach):
        tab.bring_to_front()
        tab.fill("#input", text)
        if attach:
            tab.locator("#attach-input").set_input_files(document)
        tab.wait_for_selector("#attach-row .af")
        tab.wait_for_selector('#app[data-state="idle"]')
        with tab.expect_request(lambda r: r.url.endswith("/prompt"), timeout=10000) as request:
            tab.dblclick("#send-btn")
        body = request.value.post_data_json
        assert text in body["text"] and "Attachment preserved" in body["text"]
        return body["request_id"]

    first = send(page, prompt, True)
    page.wait_for_function("msg => document.querySelector('#input').value === msg", arg=prompt)
    page.wait_for_selector("#attach-row .af")
    other = page.context.new_page()
    try:
        other.goto(page.url)
        other.locator(".msg.user").filter(has_text=prompt).first.wait_for()
        assert send(other, prompt, True) == first
        other.wait_for_selector('#app[data-state="idle"]')
        assert other.locator(".msg.user").filter(has_text=prompt).count() == 1
    finally:
        other.close()
    page.bring_to_front()
    assert send(page, prompt, False) != first, "A confirmed request ID was reused"
    page.locator(".msg.user").filter(has_text=prompt).nth(1).wait_for()
    assert send(page, path, True)
    page.locator(".msg.user").filter(has_text=path).first.wait_for()
    page.wait_for_selector('#app[data-state="idle"]')
    print("PASS lost receipt, cross-tab retry, intentional repeat and absolute path with attachment")


def check_shared_session(page):
    other = page.context.new_page()
    with other.expect_request(lambda r: "/events?" in r.url):
        other.goto(page.url)
    other.fill("#input", "Draft in the other tab")
    page.bring_to_front()
    page.fill("#input", "PERM")
    with page.expect_response(lambda r: r.url.endswith("/prompt")) as posted:
        page.dblclick("#send-btn")
    assert posted.value.status == 202
    for tab in (page, other):
        tab.bring_to_front()
        tab.wait_for_selector("#perm-bar")
    other.keyboard.press("Escape")
    for tab in (other, page):
        tab.bring_to_front()
        tab.wait_for_selector("#perm-bar", state="hidden")
        tab.wait_for_selector('#app[data-state="idle"]')
        assert tab.locator("#transcript .msg.user").filter(has_text="PERM").count() == 1
    assert other.input_value("#input") == "Draft in the other tab"
    other.bring_to_front()
    other.dblclick("#files-btn")
    other.wait_for_selector("#files-list a")
    page.bring_to_front()
    page.dblclick("#drawer-btn")
    page.click("#logout-btn")
    for tab in (page, other):
        tab.bring_to_front()
        tab.wait_for_selector("#token")
        assert tab.evaluate("""() => ['#transcript','#sessions','#projects','#files-list','#perm-opts','#attach-row']
            .every(s=>!document.querySelector(s).childElementCount)
            && !document.querySelector('#input').value && !document.querySelector('#token').value""")
    print("PASS concurrent streams, shared permission, independent drafts and logout across tabs")


def check_startup_failures(context, base):
    for asset in ("boot.js", "app.css", "forge_client_bg.wasm", "forge_client.js"):
        tab = context.new_page()
        tab.route("**/" + asset, lambda route: route.fulfill(status=404, body="missing"))
        tab.goto(base)
        tab.wait_for_selector("#boot-hint.boot-failed", timeout=5000)
        assert tab.locator("#app").is_hidden() and tab.locator("#login").is_hidden()
        tab.close()

    tab = context.new_page()
    tab.add_init_script("""
      const native = window.fetch.bind(window);
      const schedule = window.setTimeout.bind(window);
      window.setTimeout = (cb, ms, ...args) => schedule(cb, ms === 15000 ? 500 : ms, ...args);
      window.fetch = async (input, options) => {
        const response = await native(input, options);
        const path = new URL(input.url || input, location.href).pathname;
        if (path.endsWith(".wasm")) await new Promise(resolve => schedule(resolve, 900));
        return response;
      };
    """)
    tab.goto(base)
    tab.wait_for_selector("#app:not([hidden])", timeout=5000)
    tab.close()

    tab = context.new_page()
    tab.add_init_script("""
      delete window.BroadcastChannel;
      const native = window.fetch.bind(window);
      let release;
      const gate = new Promise(resolve => release = resolve);
      window.fetch = async (input, options) => {
        const response = await native(input, options);
        const path = new URL(input.url || input, location.href).pathname;
        if (path.endsWith(".wasm")) await gate;
        if (path === "/api/bootstrap" && response.ok) {
          window.dispatchEvent(new StorageEvent("storage", {key:"forge.logout", newValue:"1"}));
          release();
        }
        return response;
      };
    """)
    tab.goto(base)
    tab.wait_for_selector("#token", timeout=5000)
    assert tab.locator("#app").is_hidden() and not tab.locator("#transcript").text_content()
    tab.close()
    print("PASS unavailable startup assets, delayed WASM and logout during initialization")


def live_reconnect(port, width, documents, locale, engine="chromium", executable=None):
    from fixture import TOKEN
    with sync_playwright() as pw:
        browser = getattr(pw, engine).launch(executable_path=executable)
        context = browser_context(browser, width, locale)
        errors = []
        context.on("weberror", lambda e: errors.append(str(e.error)))
        page = context.new_page()
        base = f"http://127.0.0.1:{port}/"
        startup = []
        page.on("request", lambda request: startup.append(request.url))
        page.goto(base)
        page.wait_for_selector("#token")
        assert sum(name.endswith("forge_client_bg.wasm") for name in startup) == 1, startup
        assert sum(name.endswith("/api/bootstrap") for name in startup) == 1, startup
        assert not any(name.endswith(".woff2") or "forge_documents" in name for name in startup), startup
        page.fill("#token", TOKEN)
        page.press("#token", "Enter")
        page.dblclick("#open-projects")
        page.locator("#projects .row-btn").first.click()
        page.wait_for_selector("#input")
        assert not page.evaluate("document.activeElement.id === 'input'")
        page.fill("#input", "LONG reconnect")
        with page.expect_response(lambda r: r.url.endswith("/prompt")) as posted:
            page.dblclick("#send-btn")
        assert posted.value.status == 202
        page.wait_for_selector(".assistant.streaming")
        page.close()
        import time
        time.sleep(3)
        page = context.new_page()
        page.add_init_script("""
          const get = window.fetch.bind(window);
          const gate = new Promise(resolve => window.releaseBootstrap = resolve);
          window.historyRequests = 0;
          window.historyFetched = new Promise(resolve => {
            window.fetch = async (input, options) => {
              const path = new URL(input.url || input, location.href).pathname;
              const response = await get(input, options);
              if (path === "/api/bootstrap") await gate;
              if (path.endsWith("/history")) {
                window.historyRequests++;
                resolve();
              }
              return response;
            };
          });
        """)
        page.goto(base)
        assert page.evaluate("""async () => {
          await Promise.race([window.historyFetched, new Promise(r => setTimeout(r, 5000))]);
          return window.historyRequests === 1 && document.getElementById("app").hidden
            && !document.getElementById("transcript").textContent;
        }""")
        page.evaluate("window.releaseBootstrap()")
        page.locator("#transcript").get_by_text("End of long answer.", exact=True).wait_for()
        page.locator(".assistant.streaming").wait_for(state="detached")
        text = page.inner_text("#transcript")
        assert text.count("LONG reconnect") == 1 and text.count("Paragraph ") == 240
        assert page.evaluate("window.historyRequests") == 1
        print("PASS one WASM request and one history fetch gated by bootstrap")
        check_command_reports(page, locale.split("-")[0].lower() == "ru")
        check_downloads(page)
        check_lost_receipt(page)
        if documents:
            check_documents(page, pw)
            print("PASS PDF, DOCX and XLSX on the live server")
        check_startup_failures(context, base)
        page.bring_to_front()
        check_shared_session(page)
        assert not errors, errors
        print("PASS login, project, 202, tab closed during streaming, 240 paragraphs restored")
        browser.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--browser", choices=("chromium", "firefox", "webkit"), default="chromium")
    parser.add_argument("--executable", type=Path, help="Path to the selected Playwright browser")
    parser.add_argument("--locale", default="en-US", help="Browser locale for this run")
    source = parser.add_mutually_exclusive_group()
    source.add_argument("--pkg", type=Path)
    source.add_argument("--compare", type=Path, nargs="+",
                        help="Rotate package directories between trials to reduce ordering bias")
    parser.add_argument("--runs", type=int, help="Trials per package (default: 3, live: 1)")
    parser.add_argument("--documents", action="store_true", help="Test DOCX, XLSX and PDF (uses Chromium to generate the PDF)")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--live-port", type=int, help="Local port from process_test.py --serve")
    mode.add_argument("--render", action="store_true",
                      help="Run the Markdown, MathML and layout probe instead of SSE timings")
    mode.add_argument("--ui", action="store_true", help="Exercise navigation and the mobile composer")
    parser.add_argument("--shots", type=Path, help="Output directory for UI screenshots")
    parser.add_argument("--width", type=int, default=390)
    parser.add_argument("--screenshot", type=Path,
                        help="Save the final mixed Markdown example from --render as a PNG")
    parser.add_argument("--timings-only", action="store_true",
                        help="Skip post-timing DOM checks when measuring an older build")
    args = parser.parse_args()
    if args.runs is None:
        args.runs = 1 if args.live_port is not None else 3
    if args.runs < 1 or args.width < 1 or not __debug__:
        parser.error("enable Python assertions and use positive --runs and --width")
    if args.live_port is not None:
        if not 1 <= args.live_port <= 65535:
            parser.error("invalid --live-port")
        if args.runs != 1 or args.compare or args.pkg or args.timings_only or args.shots or args.screenshot:
            parser.error("--live-port runs once against the server's own assets without screenshots")
        return live_reconnect(args.live_port, args.width, args.documents, args.locale,
                              args.browser, args.executable)
    if args.compare and (args.ui or args.shots or args.screenshot):
        parser.error("--compare supports timing and rendering probes")
    if args.screenshot and not args.render:
        parser.error("--screenshot requires --render")
    if args.shots and not args.ui:
        parser.error("--shots requires --ui")
    if args.ui and args.timings_only:
        parser.error("--timings-only requires an SSE or render probe")

    with sync_playwright() as pw:
        browser = getattr(pw, args.browser).launch(executable_path=args.executable)
        packages = args.compare or [args.pkg or STATIC / "pkg"]
        for i in range(args.runs * len(packages)):
            trial, slot = divmod(i, len(packages))
            package = packages[(slot + trial) % len(packages)]
            context = browser_context(browser, args.width, args.locale)
            page = context.new_page()
            errors = []
            page.on("pageerror", lambda e: errors.append(str(e)))
            base = serve_assets(context, package, documents=args.documents)
            if args.ui:
                from ui_probe import exercise, UI_MOCK
                page.add_init_script(UI_MOCK)
            else:
                page.add_init_script(MOCK)
            page.goto(base)
            page.wait_for_function("typeof window.send === 'function'", timeout=15000)
            def emit(values):
                if args.compare:
                    values.update(package=str(package), trial=trial + 1)
                print(json.dumps(values, ensure_ascii=False), flush=True)

            if args.ui:
                russian = args.locale.split("-")[0].lower() == "ru"
                assert page.locator("html").get_attribute("lang") == ("ru" if russian else "en")
                assert page.locator("#input").get_attribute("placeholder") == ("Сообщение" if russian else "Message")
                assert page.locator("#input").get_attribute("aria-label") == ("Сообщение" if russian else "Message")
                exercise(page, args.width, args.shots)
            elif args.render:
                probe = Path(__file__).with_name("render_probe.js").read_text(encoding="utf-8")
                report = page.evaluate(probe)
                emit(report)
                if args.screenshot:
                    page.screenshot(path=args.screenshot)
                if not args.timings_only:
                    assert not report["failures"], report
            else:
                emit(page.evaluate(BENCH, args.timings_only))
            assert not page.evaluate("""performance.getEntriesByType('resource').some(
                item => /forge_documents|document-worker/.test(item.name))""")
            if args.documents:
                check_documents(page, pw)
                print("document worker OK", flush=True)
            assert not errors, errors
            context.close()
        browser.close()


if __name__ == "__main__":
    main()
