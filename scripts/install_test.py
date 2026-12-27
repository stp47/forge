"""Exercise the documented commands in a disposable Debian release container only."""

import http.client
import json
import os
from pathlib import Path
import pwd
import re
import socket
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
APP = Path("/forge")
CONFIG = Path("/etc/forge")
UNIT = Path("/etc/systemd/system/forge.service")
SESSIONS = Path("/var/lib/forge/sessions")
TOKEN = CONFIG / "web_token"
SETTINGS = CONFIG / "env.sh"
ENV = CONFIG / "forge.env"
CHECK = ["/usr/bin/python3", "-I", "-B", "scripts/check_install.py"]


def documented(*sections, **variables):
    guide = (ROOT / "docs/installation.md").read_text()
    blocks = []
    for section in sections:
        part = guide.split(f"\n## {section}\n", 1)[1].split("\n## ", 1)[0]
        block = re.search(r"^```bash\n(.+?)\n```", part, re.M | re.S)
        assert block, section
        blocks.append(block[1])
    script = 'sudo() { "$@"; }\n' + "\n".join(blocks)
    subprocess.run(["bash", "-euo", "pipefail", "-c", script], cwd=ROOT, check=True,
                   env={**os.environ, **variables})


def snapshot():
    entries = {}
    for folder in (APP, CONFIG, UNIT, SESSIONS.parent, Path("/projects"), Path("/toolchains")):
        for path in (folder, *folder.rglob("*")):
            info = path.lstat()
            entries[path] = (info.st_ino, info.st_size, info.st_ctime_ns, info.st_mtime_ns)
    return entries


def check(error=None):
    before = snapshot()
    result = subprocess.run(CHECK, cwd=ROOT, capture_output=True, timeout=20)
    assert snapshot() == before, "the installation check modified deployment files"
    assert b"private-test-key" not in result.stdout + result.stderr
    token = TOKEN.read_bytes()
    assert not token or token not in result.stdout + result.stderr
    if error:
        assert result.returncode == 1 and error.encode() in result.stderr, result
    else:
        assert result.returncode == 0 and b"[SKIP]" not in result.stdout, result


def negative_checks():
    for path, replacement, error in (
        (SETTINGS, b"FORGE_LLM_BASE_URL=\nFORGE_LLM_MODEL=test", "Forge configuration"),
        (SETTINGS, b"FORGE_LLM_MODEL=\xff", "expected UTF-8"),
        (SETTINGS, SETTINGS.read_bytes() + b"FORGE_TOKEN=private-test-key\n", "Forge configuration"),
        (TOKEN, b"", "web_token"),
        (TOKEN, b"short", "web_token"),
        (TOKEN, b"x" * 513, "Forge configuration"),
        (SETTINGS, SETTINGS.read_bytes() + b"FORGE_CONTEXT_LIMIT=12\n", "FORGE_CONTEXT_LIMIT"),
        (ENV, ENV.read_bytes().replace(b"127.0.0.1", b"0.0.0.0"), "Forge configuration"),
        (ENV, ENV.read_bytes().replace(b"COOKIE_SECURE=1", b"COOKIE_SECURE=private-test-key"), "FORGE_COOKIE_SECURE"),
        (ENV, ENV.read_bytes().replace(b"/projects", b"/home/forge"), "FORGE_PROJECTS_DIR"),
        (ENV, ENV.read_bytes().replace(b"/projects", b"/tmp/projects"), "FORGE_PROJECTS_DIR"),
        (ENV, ENV.read_bytes().replace(b"/projects", b"/var/../projects"), "FORGE_PROJECTS_DIR"),
        (SETTINGS, SETTINGS.read_bytes() + b"FORGE_TEMPERATURE=NaN\n", "FORGE_TEMPERATURE"),
        (SETTINGS, SETTINGS.read_bytes() + b"FORGE_LLM_TIMEOUT_SECS=1m\n", "FORGE_LLM_TIMEOUT_SECS"),
        (SETTINGS, SETTINGS.read_bytes().replace(b"private-test-key", b"private-test-key invalid"), "FORGE_LLM_API_KEY"),
        (ENV, ENV.read_bytes() + b"FORGE_BIND=127.0.0.1:42\n", "Deployment settings"),
        (ENV, ENV.read_bytes() + b"LD_PRELOAD=invalid\n", "Deployment settings"),
        (ENV, ENV.read_bytes().replace(b"/projects", b"/toolchains"), "Forge configuration"),
        (UNIT, b"[Service]\nUser=root\n", "Service unit"),
        (APP / "current/forge", b"changed", "Release binary"),
        (APP / "current/static/boot.js", b"changed", "Release binary"),
    ):
        original = path.read_bytes()
        stamp = path.stat().st_mtime_ns
        try:
            path.write_bytes(replacement)
            check(error)
        finally:
            path.write_bytes(original)
            os.utime(path, ns=(stamp, stamp))
    TOKEN.chmod(0o644)
    check("Deployment settings")
    TOKEN.chmod(0o600)
    for folder in (SESSIONS, Path("/projects"), Path("/toolchains")):
        folder.chmod(0o755)
        check("Deployment settings")
        folder.chmod(0o700)
    link = APP / "current"
    original = link.readlink()
    link.unlink()
    link.symlink_to("/tmp")
    check("Release binary")
    link.unlink()
    link.symlink_to(original)
    SESSIONS.rmdir()
    check("Deployment settings")
    assert not SESSIONS.exists()
    account = pwd.getpwnam("forge")
    SESSIONS.mkdir(mode=0o700)
    os.chown(SESSIONS, account.pw_uid, account.pw_gid)
    SESSIONS.parent.chmod(0o700)
    try:
        check("FORGE_DATA_DIR")
    finally:
        SESSIONS.parent.chmod(0o755)
    for name in (".lock", "forge.db", "forge.db-wal", "forge.db-shm", "forge.db-journal"):
        path = SESSIONS / name
        path.touch(mode=0o600, exist_ok=False)
        try:
            check(f"FORGE_DATA_DIR/{name}")
        finally:
            path.unlink()
    check()
    print("PASS read-only checks, invalid settings, credentials, permissions, overlaps and changed files")


def check_browser_login(client, token):
    host = "forge.example:9443"
    body = json.dumps({"token": token})
    headers = {"Host": host, "Content-Type": "application/json"}
    for origin in [f"http://{host}", "https://forge.example", "https://other.example:9443"]:
        client.request("POST", "/api/login", body, {
            **headers, "Connection": "close", "Origin": origin, "X-Forwarded-Proto": "http",
            "X-Forwarded-Host": origin.split("//")[1],
        })
        response = client.getresponse()
        assert response.status == 403 and not response.getheader("Set-Cookie")
        response.read()
        client.close()
    client.request("POST", "/api/login", body, {**headers, "Origin": f"https://{host}"})
    response = client.getresponse()
    cookie = response.getheader("Set-Cookie")
    assert response.status == 200 and cookie and "Secure" in cookie.split("; ")
    response.read()
    client.request("GET", "/api/bootstrap", headers={"Host": host, "Cookie": cookie.split(";")[0]})
    response = client.getresponse()
    assert response.status == 200 and response.read()


def check_service():
    account = pwd.getpwnam("forge")
    release = (APP / "current").resolve(strict=True)
    env = dict(line.split("=", 1) for line in ENV.read_text().splitlines())
    creds = Path("/run/forge-test-credentials")
    creds.mkdir(mode=0o700)
    os.chown(creds, account.pw_uid, account.pw_gid)
    for name, src in (("FORGE_ENV_FILE", SETTINGS), ("FORGE_TOKEN_FILE", TOKEN)):
        path = creds / src.name
        path.write_bytes(src.read_bytes())
        path.chmod(0o400)
        os.chown(path, account.pw_uid, account.pw_gid)
        env[name] = str(path)
    env.update(FORGE_STATIC_DIR="static", FORGE_ALLOW_PUBLIC="0", CREDENTIALS_DIRECTORY=str(creds))
    command = [release / "forge"]
    opts = dict(cwd=release, env=env, user=account.pw_uid, group=account.pw_gid,
                extra_groups=[], umask=0o077)
    SESSIONS.rmdir()
    result = subprocess.run([*command, "--check-config"], **opts, capture_output=True, timeout=5)
    assert result.returncode == 2 and not SESSIONS.exists()
    SESSIONS.mkdir(mode=0o700)
    os.chown(SESSIONS, account.pw_uid, account.pw_gid)
    subprocess.run([*command, "--check-config"], **opts, check=True, timeout=5)
    provider = creds / SETTINGS.name
    provider.write_bytes(SETTINGS.read_bytes() + b"FORGE_TOKEN=private-test-key\n")
    for args in (["--check-config"], []):
        result = subprocess.run([*command, *args], **opts, capture_output=True, timeout=5)
        assert result.returncode == 2 and b"FORGE_TOKEN" in result.stderr
        assert b"private-test-key" not in result.stderr + result.stdout
    provider.write_bytes(SETTINGS.read_bytes())
    for args in (["--check-config", "invalid"], ["--check-config", "-"]):
        result = subprocess.run([*command, *args], **opts, input=b"{}", capture_output=True, timeout=5)
        assert result.returncode == 2
    assert not list(SESSIONS.iterdir())
    with subprocess.Popen(command, **opts) as service:
        try:
            for _ in range(100):
                assert service.poll() is None, "installed server exited"
                client = http.client.HTTPConnection(env["FORGE_BIND"], timeout=3)
                try:
                    client.request("GET", "/api/bootstrap", headers={
                        "Authorization": "Bearer " + TOKEN.read_text().strip()})
                    response = client.getresponse()
                    assert response.status == 200 and response.read()
                    check_browser_login(client, TOKEN.read_text().strip())
                    client.request("GET", "/pkg/forge_client_bg.wasm")
                    response = client.getresponse()
                    assert response.status == 200 and response.read().startswith(b"\0asm")
                    subprocess.run(CHECK, cwd=ROOT, capture_output=True, check=True, timeout=20)
                    assert service.poll() is None
                    break
                except ConnectionRefusedError:
                    time.sleep(.05)
                finally:
                    client.close()
            else:
                raise TimeoutError("installed server never became ready")
        finally:
            service.terminate()
            try:
                service.wait(timeout=10)
            except subprocess.TimeoutExpired:
                service.kill()
                raise
        assert service.returncode == 0


def main():
    if not __debug__ or os.getuid() != 0 or sys.argv[1:] != ["--disposable-container"]:
        sys.exit("requires a fresh disposable Debian container and --disposable-container")
    for path in (APP, CONFIG, UNIT, SESSIONS.parent, Path("/projects"), Path("/toolchains")):
        if os.path.lexists(path):
            sys.exit(f"expected a clean container, found {path}")
    if any(entry.pw_name == "forge" for entry in pwd.getpwall()):
        sys.exit("expected a clean container without a forge account")
    for template in ("forge.service", "forge.env"):
        assert not (ROOT / "deploy" / template).stat().st_mode & 0o111
    documented("Prepare a fresh host", "Install the service unit")
    token = TOKEN.read_bytes()
    assert len(token) == 64 and TOKEN.stat().st_mode & 0o777 == 0o600
    SETTINGS.write_text("FORGE_LLM_BASE_URL=http://127.0.0.1:1/v1\nFORGE_LLM_MODEL=test\n"
                        "FORGE_LLM_API_KEY=private-test-key\n")
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    ENV.write_text(ENV.read_text().replace(":8787", f":{port}").replace("COOKIE_SECURE=0", "COOKIE_SECURE=1"))
    documented("Stage and check a release", "Activate the release")
    previous = (APP / "current").readlink()
    check()
    negative_checks()
    saved = {path: path.read_bytes() for path in (TOKEN, ENV, SETTINGS, UNIT)}
    documented("Stage and check a release", "Activate the release")
    assert (APP / "current").readlink() != previous and previous.is_dir()
    assert all(path.read_bytes() == value for path, value in saved.items()) and token == saved[TOKEN]
    check()
    check_service()
    documented("Activate the release", "Maintenance", release=str(previous))
    assert (APP / "current").readlink() == previous
    print("PASS manual deployment, upgrade, rollback, config-only mode, server, HTTPS login, origin and WASM")


if __name__ == "__main__":
    main()
