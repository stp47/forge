"""Exercise the actual Linux binary over loopback, with a local streaming provider."""
import argparse
import base64
import gzip
import hashlib
import re
import http.client
import json
import math
import os
import sqlite3
import statistics
import subprocess
import tempfile
import time
import uuid
from pathlib import Path

from fixture import DEV, ROOT, SERVER, STATIC, TOKEN, Server, write_fixture_project


class Client:
    def __init__(self, server):
        self.server = server
        self.http = http.client.HTTPConnection("127.0.0.1", server.port, timeout=15)

    def send(self, path, body=None, headers=None):
        fields = {"Authorization": f"Bearer {TOKEN}"} if headers is None else headers.copy()
        if body is not None:
            fields.update({"Origin": self.server.base, "Content-Type": "application/json"})
        self.http.request("GET" if body is None else "POST", path,
                          None if body is None else json.dumps(body).encode(), fields)
        return self.http.getresponse()

    def request(self, path, body=None, status=200, headers=None):
        response = self.send(path, body, headers)
        raw = response.read()
        if response.status != status:
            raise AssertionError((path, response.status, status, raw[:240]))
        return response.headers, raw

    def api(self, path, body=None, status=200):
        return json.loads(self.request("/api/" + path, body, status)[1])

    def session(self):
        return "sessions/" + self.api("sessions", {"project": "demo"}, 201)["id"]

    def idle(self, path):
        end = time.monotonic() + 15
        while time.monotonic() < end:
            page = self.api(path + "/history")
            if page["phase"] == "idle":
                return page
            time.sleep(.005)
        raise TimeoutError("turn still active")

    def replay(self, path, after, end, query=False):
        headers = {"Authorization": f"Bearer {TOKEN}", "Accept-Encoding": "gzip"}
        if query:
            path += f"?after_seq={after}"
        else:
            headers["Last-Event-ID"] = str(after)
        with self.send("/api/" + path, headers=headers) as response:
            assert response.status == 200 and not response.getheader("Content-Encoding")
            assert response.getheader("Cache-Control") == "no-store"
            seen = []
            seq = None
            deadline = time.monotonic() + 15
            for line in response:
                if time.monotonic() > deadline:
                    raise TimeoutError("SSE replay stalled")
                if line.startswith(b"id:"):
                    seq = int(line[3:])
                if line.startswith(b"data:"):
                    event = json.loads(line[5:])
                    assert seq == event["seq"] == after + len(seen) + 1
                    seen.append(event)
                    if seq == end:
                        break
            assert seq == end
        self.http.close()
        return seen


def assets(client):
    import brotli
    if DEV:
        def fonts(folder):
            return {p.name for p in (folder / "font").glob("*.woff2")}
        assert fonts(STATIC) == fonts(ROOT / "static"), "development fonts differ from source"
    index, html = client.request("/")
    assert "must-revalidate" in index["Cache-Control"]
    assert html == (STATIC / "index.html").read_bytes()
    script = re.search(rb'<script id="wasm" [^>]+>([^<]+)</script>', html)[1]
    digest = base64.b64encode(hashlib.sha256(script).digest()).decode()
    policy = index["Content-Security-Policy"].split("script-src ")[1].split(";")[0]
    assert f"'sha256-{digest}'" in policy and "'unsafe-inline'" not in policy
    versions = {}
    pending = [html]
    while pending:
        for path in re.findall(rb"/assets/[0-9a-f]{32}/[a-zA-Z0-9_./-]+", pending.pop()):
            path = path.decode()
            _, _, version, name = path.split("/", 3)
            if name in versions:
                assert versions[name] == path
                continue
            versions[name] = path
            headers, raw = client.request(path)
            assert raw == (STATIC / name).read_bytes()
            assert version == hashlib.sha256(raw).hexdigest()[:32]
            assert headers["Cache-Control"] == "public, max-age=31536000, immutable"
            if name.endswith((".css", ".js")):
                pending.append(raw)
    assert set(versions) == {p.relative_to(STATIC).as_posix() for p in STATIC.rglob("*")
                             if p.is_file() and p.suffix not in (".br", ".gz", ".html")}, versions
    wrong = "/assets/" + "0" * 32 + "/pkg/forge_client_bg.wasm"
    missing, _ = client.request(wrong, status=404)
    assert missing["Cache-Control"] == "no-store"
    for accept, encoding, decode in [("gzip", "gzip", gzip.decompress), ("br", "br", brotli.decompress)]:
        headers = {"Accept-Encoding": accept}
        reply, raw = client.request("/", headers=headers)
        assert reply["Content-Encoding"] == encoding and decode(raw) == html
        assert reply["ETag"] != index["ETag"] and reply["Vary"].lower() == "accept-encoding"
        headers["If-None-Match"] = reply["ETag"]
        cached, body = client.request("/", status=304, headers=headers)
        assert not body and cached["ETag"] == reply["ETag"]
        assert cached["Cache-Control"] == index["Cache-Control"]
        assert cached["Content-Security-Policy"] == index["Content-Security-Policy"]
    for name in ("forge_client", "forge_documents"):
        filename = f"pkg/{name}_bg.wasm"
        path = versions[filename]
        data = (STATIC / filename).read_bytes()
        etags = {}
        for accept, coding, decode in [("gzip, br", "br", brotli.decompress),
                                       ("gzip", "gzip", gzip.decompress),
                                       ("br;q=0.5, gzip", "gzip", gzip.decompress),
                                       ("br;q=0, gzip", "gzip", gzip.decompress),
                                       ("br;q=0, gzip;q=0", None, lambda body: body)]:
            headers = {"Accept-Encoding": accept}
            reply, raw = client.request(path, headers=headers)
            assert reply.get_content_type() == "application/wasm"
            assert reply["Content-Encoding"] == coding and decode(raw) == data
            assert "accept-encoding" in reply["Vary"].lower()
            tag = reply["ETag"]
            assert tag and etags.get(coding, tag) == tag
            etags[coding] = tag
            headers["If-None-Match"] = tag
            cached, _ = client.request(path, headers=headers, status=304)
            assert "immutable" in cached["Cache-Control"]
        assert len(set(etags.values())) == 3
    fonts_dir = ROOT / "static/font"
    assert (fonts_dir / "newcm-math-8.1.1.woff2").is_file()
    assert (fonts_dir / "jetbrains-mono-2.305.woff2").is_file()
    for path in fonts_dir.glob("*.woff2"):
        font, raw = client.request(versions["font/" + path.name], headers={"Accept-Encoding": "br, gzip"})
        assert font.get_content_type() == "font/woff2" and not font["Content-Encoding"]
        assert raw == path.read_bytes()
    print("PASS versioned asset graph, WASM compression, ETags and fonts", flush=True)


def project_files(client, login, project):
    from io import BytesIO
    from urllib.parse import quote
    from zipfile import ZipFile

    base = "/api/projects/demo/"
    folder = project / "notes"
    folder.mkdir()
    content = bytes(range(256)) * 2049
    name = "deck + Ω #1.pdf"
    (folder / name).write_bytes(content)
    (folder / ".gitignore").write_text("*.tmp\n!keep.tmp\n")
    (folder / "keep.tmp").write_bytes(b"")
    (folder / "ignored.tmp").write_bytes(b"ignored")
    (folder / "link").symlink_to(name)
    os.mkfifo(folder / "fifo")
    headers, raw = client.request(base + "files?path=notes", headers=login)
    listing = json.loads(raw)
    assert headers["Cache-Control"] == "no-store" and listing["partial"]
    assert {e["name"] for e in listing["entries"]} == {name, "ignored.tmp", "keep.tmp"}
    headers, body = client.request(base + "download?path=" + quote("notes/" + name), headers=login)
    assert headers["Content-Disposition"].endswith("filename*=UTF-8''" + quote(name)) and body == content
    for mode in ("source", "full"):
        headers, body = client.request(base + "download?path=notes&zip=" + mode, headers=login)
        assert headers.get_filename() == "notes.zip" and not headers.get("Content-Encoding")
        with ZipFile(BytesIO(body)) as archive:
            assert archive.testzip() is None and archive.read(name) == content
            expected = {name, ".gitignore", "keep.tmp"}
            if mode == "full":
                expected.add("ignored.tmp")
            assert set(archive.namelist()) == expected
    print("PASS authenticated files, UTF-8 download, ZIP filters, special files and CRC", flush=True)


def exercise(server, pause):
    client = Client(server)
    client.request("/api/bootstrap", headers={}, status=401)
    headers, _ = client.request("/api/login", {"token": TOKEN}, headers={})
    cookie = headers["Set-Cookie"]
    assert all(x in cookie.lower() for x in ("httponly", "samesite=strict", "path=/", "max-age=2592000"))
    login = {"Cookie": cookie.split(";")[0]}
    client.request("/api/bootstrap", headers=login)
    client.request("/api/bootstrap", headers={"Authorization": "Bearer invalid"}, status=401)
    client.request("/api/sessions/..%2F..%2Finvalid", status=400)
    client.request("/pkg/..%2F..%2FCargo.toml", status=404)
    assets(client)
    assert "uptime_s" in client.api("status")
    assert client.api("slash", {"command": "/status"})["ok"]
    client.request("/api/sessions", {"project": "bad name"}, 400)
    client.request("/api/slash", {"command": "x" * (8 * 1024 * 1024)}, 413)
    client.api("projects", {"name": "demo"}, 201)
    path = client.session()
    project = server.projects / "demo"
    subprocess.run(["git", "init", "-q", str(project)], check=True)
    (project / "untracked.txt").write_text("x\n")
    assert b"untracked.txt" in client.request("/api/" + path + "/diff")[1]

    prompt = {"request_id": uuid.uuid4().hex, "text": "HOLD"}
    with client.send("/api/" + path + "/prompt", prompt) as response:
        assert response.status == 202
    client.http.close()
    assert server.model.started.wait(10)
    project_files(client, login, project)
    seq = client.api(path + "/prompt", prompt, 202)["seq"]
    client.request("/api/" + path + "/prompt", {"text": "busy"}, 409)
    client.http.close()
    server.model.resume.set()
    if pause:
        time.sleep(pause)
    page = client.idle(path)
    events = page["events"]
    kinds = [e["kind"]["type"] for e in events]
    assert kinds.count("user_message") == kinds.count("message_done") == 1 and "error" not in kinds
    assert server.model.requests == 1
    for query in (False, True):
        assert client.replay(path + "/events", seq, page["through"], query) == [
            e for e in events if e["seq"] > seq]
    print("PASS lost receipt, offline completion, one model request, SSE replay", flush=True)

    interrupted = client.session()
    request = {"request_id": uuid.uuid4().hex, "text": "INTERRUPT"}
    start = client.api(interrupted + "/prompt", request, 202)["seq"]
    client.http.close()
    continued = client.idle(interrupted)
    parts = continued["events"]
    kinds = [e["kind"]["type"] for e in parts]
    assert kinds.count("user_message") == 1 and kinds.count("message_done") == 2
    assert "error" not in kinds and server.model.requests == 3
    assert client.replay(interrupted + "/events", start, continued["through"]) == [
        e for e in parts if e["seq"] > start]
    client.http.close()
    server.stop()
    assert server.proc.returncode == 0
    server.start()
    client.request("/api/bootstrap", headers=login, status=401)
    assert client.api(path + "/prompt", prompt, 202)["seq"] == seq
    assert client.idle(path)["events"] == events and server.model.requests == 0
    assert client.api(interrupted + "/prompt", request, 202)["seq"] == start
    assert client.idle(interrupted)["events"] == parts and server.model.requests == 0
    print("PASS offline stream recovery, SSE replay and restart without resubmission", flush=True)
    print("PASS SIGTERM, login expiry, durable receipt and complete history", flush=True)

    pending = {"request_id": uuid.uuid4().hex, "text": "HOLD"}
    next_seq = client.api(path + "/prompt", pending, 202)["seq"]
    assert server.model.started.wait(10)
    client.http.close()
    server.proc.kill()
    server.proc.wait(timeout=10)
    server.stop()
    server.start()
    recovered = client.idle(path)
    assert recovered["events"][:len(events)] == events
    tail = [e["kind"]["type"] for e in recovered["events"] if e["seq"] >= next_seq]
    assert tail.count("user_message") == 1 and ("error" in tail or "system_notice" in tail), tail
    assert client.api(path + "/prompt", pending, 202)["seq"] == next_seq
    assert server.model.requests == 0
    client.api(path + "/prompt", {"text": "resume"}, 202)
    final = client.idle(path)
    assert server.model.requests == 1 and final["through"] > recovered["through"]
    assert any(e["kind"]["type"] == "message_done" for e in final["events"]
               if e["seq"] > recovered["through"])
    client.http.close()
    print("PASS SIGKILL during generation, recovery without resubmission, manual resume")
    db = sqlite3.connect((server.data / "forge.db").as_uri() + "?mode=ro", uri=True)
    try:
        db.execute("BEGIN")
        assert db.execute("PRAGMA journal_mode").fetchone() == ("wal",)
        assert db.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
        assert db.execute("PRAGMA foreign_key_check").fetchone() is None
        assert db.execute("SELECT 1 FROM pending UNION ALL SELECT 1 FROM staged_results").fetchone() is None
        assert db.execute("""
            SELECT 1 FROM sessions s
            WHERE s.seq <> coalesce((SELECT max(seq) FROM events WHERE session=s.id), 0)
        """).fetchone() is None
        assert db.execute("""
            SELECT 1 FROM (
                SELECT first, seq, lag(seq, 1, 0) OVER (PARTITION BY session ORDER BY seq) AS prev
                FROM events
            ) WHERE first <> prev + 1 OR first > seq
        """).fetchone() is None
    finally:
        db.close()
    print("PASS SQLite WAL integrity, foreign keys and contiguous event ranges after recovery")


def measure(server):
    client = Client(server)
    client.api("projects", {"name": "demo"}, 201)
    for _ in range(128):
        path = client.session()
    samples = {}
    for i in range(32):
        seq = client.api(path + "/prompt", {"text": f"short answer {i}"}, 202)["seq"]
        page = client.idle(path)
        kinds = [e["kind"]["type"] for e in page["events"] if e["seq"] >= seq]
        assert kinds.count("user_message") == kinds.count("message_done") == 1 and "error" not in kinds
    assert server.model.requests == 32
    proc = Path(f"/proc/{server.proc.pid}")

    def cpu_ticks():
        fields = (proc / "stat").read_text().rsplit(")", 1)[1].split()
        return int(fields[11]) + int(fields[12])

    start_cpu = cpu_ticks()
    for key, route in [("list", "sessions"), ("history", path + "/history")]:
        times = []
        for i in range(420):
            start = time.perf_counter_ns()
            client.request("/api/" + route)
            if i >= 20:
                times.append((time.perf_counter_ns() - start) / 1000)
        samples[key] = [round(statistics.median(times), 1),
                        round(sorted(times)[math.ceil(.95 * len(times)) - 1], 1)]
    client.http.close()
    cpu_ms = (cpu_ticks() - start_cpu) * 1000 / os.sysconf("SC_CLK_TCK")
    peak = next(int(line.split()[1]) for line in (proc / "status").read_text().splitlines()
                if line.startswith("VmHWM:"))
    return {"latency_us_p50_p95": samples, "server_cpu_ms": cpu_ms, "peak_rss_kib": peak}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--offline-seconds", type=int, default=0)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--compare", nargs="+", type=Path)
    mode.add_argument("--serve", type=int, metavar="SECONDS",
                      help="Serve a temporary local fixture for client_perf.py --live-port")
    parser.add_argument("--rounds", type=int, help="Trials per binary with --compare (default: 5)")
    args = parser.parse_args()
    if args.rounds is not None and not args.compare:
        parser.error("--rounds requires --compare")
    if args.offline_seconds and (args.compare or args.serve):
        parser.error("--offline-seconds applies only to the recovery test")
    if args.rounds is None:
        args.rounds = 5 if args.compare else 1
    if not __debug__ or args.rounds < 1 or args.offline_seconds < 0 or (args.serve is not None and args.serve < 1):
        parser.error("enable assertions and use valid counts")
    for run in range(args.rounds):
        for binary in (args.compare or [SERVER])[::1 if run % 2 == 0 else -1]:
            with tempfile.TemporaryDirectory(prefix="forge-process-") as work:
                root = Path(work)
                server = Server(root / "sessions", root / "projects", binary.resolve())
                server.data.mkdir(mode=0o700)
                server.projects.mkdir()
                try:
                    server.start()
                    if args.serve is not None:
                        write_fixture_project(server.projects)
                        demo = server.projects / "demo"
                        (demo / ".gitignore").write_text("target/\n")
                        (demo / "target").mkdir()
                        (demo / "target" / "output.bin").write_bytes(bytes(range(256)))
                        print(f"python3 scripts/client_perf.py --live-port {server.port}", flush=True)
                        time.sleep(args.serve)
                    elif args.compare:
                        print(json.dumps({"binary": str(binary), "run": run + 1,
                                          **measure(server)}), flush=True)
                    else:
                        exercise(server, args.offline_seconds)
                except BaseException:
                    if server.log.exists():
                        print(server.log.read_text()[-1600:])
                    raise
                finally:
                    server.stop()


if __name__ == "__main__":
    main()
