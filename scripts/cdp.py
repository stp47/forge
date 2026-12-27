"""Chromium DevTools helpers for the live UI suite."""

import base64
import json
from pathlib import Path
import subprocess
import time

from fixture import stop_process


class Browser:
    def __init__(self, executable: str, profile: Path, width: int = 1280, height: int = 900):
        profile.mkdir(parents=True, exist_ok=True)
        self.log = profile.parent / "chrome.log"
        with self.log.open("ab") as log:
            self.proc = subprocess.Popen(
                [
                    executable,
                    "--headless",
                    "--lang=en-US",
                    "--disable-gpu",
                    "--disable-dev-shm-usage",
                    "--disable-crash-reporter",
                    "--disable-breakpad",
                    "--disable-extensions",
                    "--disable-background-networking",
                    "--disable-sync",
                    "--metrics-recording-only",
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--hide-scrollbars",
                    f"--user-data-dir={profile}",
                    "--remote-debugging-port=0",
                    f"--window-size={width},{height}",
                ],
                stdout=log,
                stderr=subprocess.STDOUT,
            )
        active = profile / "DevToolsActivePort"
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            if active.exists():
                text = active.read_text().split("\n")
                if len(text) >= 2 and text[0].strip():
                    self.port = int(text[0])
                    self.ws_path = text[1].strip()
                    break
            time.sleep(0.1)
        else:
            self.proc.kill()
            self.proc.wait()
            raise SystemExit(f"chromium did not expose a debugging port; see {self.log}")
        self.next_id = 0
        self.events: list[dict] = []
        self.ws = None

    def connect(self) -> None:
        import websocket

        deadline = time.monotonic() + 15
        while True:
            try:
                self.ws = websocket.create_connection(
                    f"ws://127.0.0.1:{self.port}{self.ws_path}", timeout=120, suppress_origin=True
                )
                return
            except OSError:
                if time.monotonic() > deadline or self.proc.poll() is not None:
                    raise
                time.sleep(0.1)

    def call(self, method: str, params: dict | None = None, session: str | None = None) -> dict:
        self.next_id += 1
        message = {"id": self.next_id, "method": method, "params": params or {}}
        if session:
            message["sessionId"] = session
        self.ws.send(json.dumps(message))
        while True:
            raw = self.ws.recv()
            if not raw:
                raise SystemExit("the DevTools websocket closed")
            message = json.loads(raw)
            if message.get("id") == self.next_id:
                if "error" in message:
                    raise RuntimeError(f"{method}: {message['error']}")
                return message.get("result", {})
            if message.get("method") in {
                "Page.fileChooserOpened", "Log.entryAdded", "Runtime.consoleAPICalled",
                "Runtime.exceptionThrown", "Network.responseReceived", "Network.loadingFinished",
            }:
                self.events.append(message)

    def stop(self) -> None:
        try:
            if self.ws:
                self.ws.close()
        except Exception:
            pass
        stop_process(self.proc)


class Page:
    def __init__(self, browser: Browser, width: int, height: int, dpr: float, mobile: bool):
        self.browser = browser
        target = browser.call("Target.createTarget", {"url": "about:blank"})
        self.target = target["targetId"]
        attached = browser.call(
            "Target.attachToTarget", {"targetId": self.target, "flatten": True}
        )
        self.sid = attached["sessionId"]
        self.dismissed_choosers = 0
        for domain in ("Page", "Runtime", "Network", "Log"):
            self.send(f"{domain}.enable")
        self.resize(width, height, dpr, mobile)

    def send(self, method: str, params: dict | None = None) -> dict:
        return self.browser.call(method, params, self.sid)

    def resize(self, width: int, height: int, dpr: float = 1.0, mobile: bool = False) -> None:
        self.width, self.height, self.dpr, self.mobile = width, height, dpr, mobile
        self.send(
            "Emulation.setDeviceMetricsOverride",
            {
                "width": width,
                "height": height,
                "deviceScaleFactor": dpr,
                "mobile": mobile,
            },
        )
        self.send(
            "Emulation.setTouchEmulationEnabled",
            {"enabled": mobile, "maxTouchPoints": 5 if mobile else 1},
        )

    def theme(self, scheme: str) -> None:
        self.send(
            "Emulation.setEmulatedMedia",
            {"features": [{"name": "prefers-color-scheme", "value": scheme}]},
        )

    def goto(self, url: str) -> None:
        try:
            previous = self.eval("performance.timeOrigin")
        except RuntimeError:
            previous = None
        self.send("Page.navigate", {"url": url})
        self.wait(f"performance.timeOrigin !== {previous!r}")
        self.wait("document.readyState === 'complete'")

    def eval(self, expression: str, await_promise: bool = True):
        result = self.send(
            "Runtime.evaluate",
            {
                "expression": expression,
                "awaitPromise": await_promise,
                "returnByValue": True,
                "userGesture": True,
            },
        )
        if result.get("exceptionDetails"):
            raise RuntimeError(
                f"js error: {result['exceptionDetails'].get('text')} "
                f"{result['exceptionDetails'].get('exception', {}).get('description', '')}"
            )
        return result.get("result", {}).get("value")

    def wait(self, expression: str, timeout: float = 30.0, label: str | None = None):
        deadline = time.monotonic() + timeout
        last = None
        while time.monotonic() < deadline:
            try:
                value = self.eval(expression)
                if value:
                    return value
            except RuntimeError as e:
                last = e
            time.sleep(0.1)
        raise RuntimeError(f"timed out waiting for {label or expression}" + (f": {last}" if last else ""))

    def shot(self, path: Path, full: bool = False) -> None:
        result = self.send(
            "Page.captureScreenshot",
            {"format": "png", "captureBeyondViewport": full},
        )
        path.write_bytes(base64.b64decode(result["data"]))

    def center(self, selector: str) -> dict:
        box = self.eval(
            "(() => { const el = document.querySelector(%s); if (!el) return null;"
            " const r = el.getBoundingClientRect();"
            " return { x: r.left + r.width / 2, y: r.top + r.height / 2 }; })()"
            % json.dumps(selector)
        )
        if not box:
            raise RuntimeError(f"no element matches {selector}")
        return box

    def tap(self, selector: str) -> float:
        box = self.center(selector)
        for kind, buttons in (("mousePressed", 1), ("mouseReleased", 0)):
            self.send(
                "Input.dispatchMouseEvent",
                {
                    "type": kind,
                    "x": box["x"],
                    "y": box["y"],
                    "button": "left",
                    "buttons": buttons,
                    "clickCount": 1,
                },
            )
        return time.monotonic()

    def double_tap(self, selector: str, between=None, gap: float = 0.08) -> float:
        first = self.tap(selector)
        time.sleep(gap)
        if between is not None:
            between()
        return round((self.tap(selector) - first) * 1000, 1)

    def touch_tap(self, selector: str, sleep: float = 0.06) -> None:
        box = self.center(selector)
        self.send(
            "Input.dispatchTouchEvent",
            {"type": "touchStart", "touchPoints": [box]},
        )
        time.sleep(0.02)
        self.send("Input.dispatchTouchEvent", {"type": "touchEnd", "touchPoints": []})
        time.sleep(sleep)

    def enter(self) -> None:
        base = {
            "key": "Enter",
            "code": "Enter",
            "windowsVirtualKeyCode": 13,
            "nativeVirtualKeyCode": 13,
        }
        self.send("Input.dispatchKeyEvent", {**base, "type": "keyDown", "text": "\r"})
        self.send("Input.dispatchKeyEvent", {**base, "type": "keyUp"})

    def events(self):
        for event in self.browser.events:
            if event.get("sessionId") == self.sid:
                yield event.get("method"), event.get("params", {})

    def file_choosers(self) -> int:
        events = [params for method, params in self.events() if method == "Page.fileChooserOpened"]
        for params in events[self.dismissed_choosers :]:
            try:
                self.send(
                    "Page.handleFileChooser",
                    {"action": "cancel", "backendNodeId": params["backendNodeId"]},
                )
            except RuntimeError:
                pass
        self.dismissed_choosers = len(events)
        return len(events)

    def console_errors(self) -> list[str]:
        out = []
        for method, params in self.events():
            if method == "Log.entryAdded" and params["entry"]["level"] == "error":
                out.append(params["entry"]["text"])
            elif method == "Runtime.consoleAPICalled" and params["type"] == "error":
                out.append(
                    " ".join(str(a.get("value", a.get("description", ""))) for a in params["args"])
                )
            elif method == "Runtime.exceptionThrown":
                out.append(params["exceptionDetails"].get("text", "exception"))
        return out

    def network(self) -> list[dict]:
        out: dict[str, dict] = {}
        for method, params in self.events():
            if method == "Network.responseReceived":
                response = params["response"]
                out[params["requestId"]] = {
                    "url": response["url"],
                    "status": response["status"],
                    "encoding": response.get("headers", {}).get("content-encoding")
                    or response.get("headers", {}).get("Content-Encoding"),
                    "bytes": 0,
                }
            elif method == "Network.loadingFinished":
                if params["requestId"] in out:
                    out[params["requestId"]]["bytes"] = params.get("encodedDataLength", 0)
        return list(out.values())
