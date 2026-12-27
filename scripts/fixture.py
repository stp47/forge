"""Local Forge server, streaming model and project fixtures for integration tests."""

import http.server
import json
import os
from pathlib import Path
import socket
import subprocess
import threading
import time
import urllib.request

ROOT = Path(__file__).resolve().parent.parent
TOKEN = "browser-token-0123456789"
SERVER = Path(os.environ.get("FORGE_BROWSER_SERVER", str(ROOT / "target/debug/forge")))
DEV = os.environ.get("FORGE_TEST_DEV") == "1"
STATIC = ROOT / ("target/forge-dev/static" if DEV else "static")


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class MockModel:
    KEY = "fixture"

    def __init__(self) -> None:
        self.started = threading.Event()
        self.resume = threading.Event()
        self.requests = 0
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                if self.headers.get("Authorization") != f"Bearer {outer.KEY}":
                    self.send_error(401)
                    return
                try:
                    length = int(self.headers.get("Content-Length", "0"))
                    body = json.loads(self.rfile.read(max(0, length)))
                    if not isinstance(body, dict) or not isinstance(body.get("messages"), list):
                        raise ValueError("missing messages")
                except ValueError:
                    self.send_error(400, "Invalid chat completion request")
                    return
                outer.requests += 1
                if outer.last_user(body.get("messages", [])) == "HOLD":
                    outer.started.set()
                    if not outer.resume.wait(60):
                        return
                chunks = outer.chunks(body)
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.send_header("content-length", str(sum(len(chunk) for _, chunk in chunks)))
                self.end_headers()
                for delay, chunk in chunks:
                    if delay:
                        time.sleep(delay)
                    try:
                        self.wfile.write(chunk)
                        self.wfile.flush()
                    except (BrokenPipeError, ConnectionResetError):
                        return

            def log_message(self, *args: object) -> None:
                return

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, args=(0.05,), daemon=True)
        self.thread.start()

    @property
    def base(self) -> str:
        return f"http://127.0.0.1:{self.server.server_port}/v1"

    @staticmethod
    def last_user(messages: list) -> str:
        for message in reversed(messages):
            if message.get("role") == "user":
                content = message.get("content")
                if isinstance(content, list):
                    return " ".join(
                        part.get("text", "") for part in content if isinstance(part, dict)
                    )
                return content or ""
        return ""

    @staticmethod
    def has_tool_result(messages: list) -> bool:
        for message in reversed(messages):
            role = message.get("role")
            if role == "user":
                return False
            if role == "tool":
                return True
        return False

    def chunks(self, body: dict) -> list[tuple[float, bytes]]:
        messages = body.get("messages") or []
        text = self.last_user(messages)
        out: list[tuple[float, bytes]] = []

        def delta(piece: dict, finish: str | None = None, delay: float = 0.0) -> None:
            data = json.dumps({"choices": [{"delta": piece, "finish_reason": finish}]})
            out.append((delay, f"data: {data}\n\n".encode()))

        rich = (
            "Here is the answer.\n\n"
            "| step | meaning |\n| --- | --- |\n| 1 | table |\n| 2 | code |\n\n"
            '```rust\nfn main() { println!("ok"); }\n```\n\n'
            "Formula: $E = mc^2$ and a block\n\n$$\\int_0^1 x^2 dx = \\frac{1}{3}$$\n\n"
            "Text with a footnote[^1].\n\n[^1]: bottom footnote.\n"
        )
        if text == "INTERRUPT":
            delta({"content": "first part"})
            return out
        if "PERM" in text:
            answer = rich
        elif "LONG" in text:
            answer = long_answer_text()
        else:
            answer = " ".join(["word"] * 6)
        pace = 0.004 if "LONG" in text else 0.0
        for index in range(0, len(answer), 40):
            delta({"content": answer[index : index + 40]}, delay=pace)
        if "PERM" in text and not self.has_tool_result(messages):
            delta(
                {
                    "tool_calls": [
                        {
                            "index": 0,
                            "id": "browser-bash",
                            "function": {
                                "name": "bash",
                                "arguments": '{"command":"echo ok"}',
                            },
                        }
                    ]
                },
                delay=2.0,
            )
            delta({}, "tool_calls")
        else:
            delta({}, "stop")
        out.append((0.0, b"data: [DONE]\n\n"))
        return out

    def stop(self) -> None:
        self.resume.set()
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()


def stop_process(proc: subprocess.Popen | None) -> None:
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


class Server:
    def __init__(self, data: Path, projects: Path, binary: Path = SERVER):
        self.binary = binary
        self.port = free_port()
        self.base = f"http://127.0.0.1:{self.port}"
        self.data = data
        self.projects = projects
        self.log = data.parent / "server.log"
        self.proc: subprocess.Popen | None = None
        self.model = None

    def start(self) -> None:
        env = {k: v for k, v in os.environ.items()
               if not k.startswith("FORGE_") and not k.lower().endswith("_proxy")}
        self.model = MockModel()
        env_file = self.data.parent / "env.sh"
        env_file.write_text(
            f"FORGE_LLM_BASE_URL={self.model.base}\n"
            "FORGE_LLM_MODEL=local-test\n"
            f"FORGE_LLM_API_KEY={self.model.KEY}\n"
        )
        env_file.chmod(0o600)
        env.update(
            FORGE_BIND=f"127.0.0.1:{self.port}",
            FORGE_TOKEN=TOKEN,
            FORGE_TOKEN_FILE="/nonexistent/token",
            FORGE_ENV_FILE=str(env_file),
            FORGE_DATA_DIR=str(self.data),
            FORGE_PROJECTS_DIR=str(self.projects),
            FORGE_STATIC_DIR=str(STATIC),
        )
        with self.log.open("ab") as log:
            self.proc = subprocess.Popen([str(self.binary)], env=env, stdout=log,
                                         stderr=subprocess.STDOUT)
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            try:
                with urllib.request.urlopen(f"{self.base}/favicon.svg", timeout=1):
                    return
            except Exception:
                if self.proc.poll() is not None:
                    raise SystemExit(
                        f"the server exited with {self.proc.returncode}; see {self.log}"
                    )
                time.sleep(0.2)
        raise SystemExit(f"the server did not come up; see {self.log}")

    def stop(self) -> None:
        stop_process(self.proc)
        if self.model is not None:
            self.model.stop()


def long_answer_text() -> str:
    out = ["Long answer"]
    for i in range(1, 241):
        out.append(f"Paragraph {i}: some text with code, emphasis and a link x.")
        if i % 40 == 0:
            out.append(
                "fn handler() -> Result<(), Box<dyn std::error::Error>> {"
                "    let payload = build()?;    send(payload)?;    Ok(())}"
            )
            out.append("keyvaluea1b2")
    out.append("End of long answer.")
    return "\n\n".join(out)


def write_fixture_project(projects: Path) -> None:
    demo = projects / "demo"
    demo.mkdir(parents=True, exist_ok=True)
    (demo / "main.rs").write_bytes(b"fn main() {}\n")
