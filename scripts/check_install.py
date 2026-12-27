"""Check a manual Forge installation against the unpacked release. No changes are made."""

import argparse
import grp
import hashlib
import json
import os
from pathlib import Path
import pwd
import re
import stat
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
APP = Path("/forge")
CONFIG = Path("/etc/forge")
UNIT = Path("/etc/systemd/system/forge.service")
UNAVAILABLE_STORAGE = (
    "/forge", "/boot", "/dev", "/efi", "/etc", "/home", "/proc", "/root", "/run", "/sys",
    "/tmp", "/usr", "/var/tmp",
)


def require(ok, message):
    if not ok:
        raise ValueError(message)


def trusted(path, *, directory=False, mode=None):
    info = path.lstat()
    correct_type = stat.S_ISDIR(info.st_mode) if directory else stat.S_ISREG(info.st_mode)
    require(correct_type, f"unexpected file type or symlink: {path}")
    require(info.st_uid == 0 and not info.st_mode & 0o022, f"check root ownership and permissions: {path}")
    if mode is not None:
        require(stat.S_IMODE(info.st_mode) == mode, f"expected mode {mode:04o}: {path}")
    return info


def verify_file(path, expected, mode):
    info = trusted(path, mode=mode)
    with path.open("rb") as stream:
        require(hashlib.file_digest(stream, "sha256").hexdigest() == expected,
                f"{path} differs from this release")
    return info


def release_files(candidate):
    trusted(APP, directory=True, mode=0o755)
    if candidate is None:
        link = APP / "current"
        require(link.is_symlink() and link.lstat().st_uid == 0, f"expected a root-owned link: {link}")
        candidate = link.readlink()
    require(candidate.parent == APP and candidate.name.startswith("release."),
            "expected /forge/release.*")
    trusted(candidate, directory=True, mode=0o755)
    source = ROOT / "target/forge-release.json"
    document = json.loads(source.read_bytes())
    manifest = document.get("contents") if isinstance(document, dict) else None
    require(isinstance(manifest, dict) and isinstance(manifest.get("binary"), str)
            and isinstance(manifest.get("static"), dict) and "static/index.html" in manifest["static"],
            f"invalid release manifest: {source}")
    verify_file(candidate / "forge", manifest["binary"], 0o755)
    assets = candidate / "static"
    trusted(assets, directory=True, mode=0o755)
    remaining = manifest["static"]
    for path in assets.rglob("*"):
        if path.is_dir():
            trusted(path, directory=True, mode=0o755)
            continue
        name = path.relative_to(candidate).as_posix()
        require(name in remaining, f"unexpected asset: {path}")
        info = verify_file(path, remaining.pop(name), 0o644)
        if path.suffix in (".br", ".gz"):
            require(info.st_mtime_ns >= path.with_suffix("").stat().st_mtime_ns,
                    f"stale compressed asset: {path}")
    if remaining:
        raise ValueError(f"missing asset: {next(iter(remaining))}")
    return candidate


def service():
    for folder in (UNIT.parent.parent, UNIT.parent):
        trusted(folder, directory=True)
    trusted(UNIT, mode=0o644)
    require(UNIT.read_bytes() == (ROOT / "deploy/forge.service").read_bytes(),
            f"{UNIT} differs from the release unit; compare it with deploy/forge.service")
    account = pwd.getpwnam("forge")
    require(account.pw_uid and account.pw_gid, "forge must be an unprivileged user")
    require(account.pw_shell in ("/usr/sbin/nologin", "/sbin/nologin", "/bin/false", "/usr/bin/false"),
            "disable interactive login for the forge service account")
    require(grp.getgrgid(account.pw_gid).gr_name == "forge"
            and set(os.getgrouplist("forge", account.pw_gid)) == {account.pw_gid},
            "use the dedicated forge group without supplementary groups")
    return account


def bubblewrap():
    path = Path("/usr/bin/bwrap")
    info = trusted(path)
    require(info.st_mode & stat.S_IXOTH and os.access(path, os.X_OK), f"check execute permissions on {path}")


def private_file(path):
    info = trusted(path, mode=0o600)
    require(info.st_nlink == 1 and info.st_size <= 65536, f"check size and link count of {path}")
    try:
        return path.read_bytes().decode("utf-8")
    except UnicodeDecodeError:
        raise ValueError(f"expected UTF-8 in {path}") from None


def configuration(account):
    trusted(Path("/etc"), directory=True)
    trusted(CONFIG, directory=True, mode=0o700)
    path = CONFIG / "forge.env"
    expected = {line.partition("=")[0] for line in (ROOT / "deploy/forge.env").read_text().splitlines()}
    result = {}
    for number, line in enumerate(private_file(path).split("\n"), 1):
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        key, _, value = line.partition("=")
        require(key in expected and key not in result and re.fullmatch(r"[\w./:\[\]-]+", value),
                f"expected a unique, unquoted deployment setting in {path} at line {number}")
        result[key] = value
    require(result.keys() == expected, f"missing settings in {path}: {sorted(expected - result.keys())}")
    for key, value in result.items():
        if key.endswith("_DIR"):
            folder = Path(value)
            require(folder.is_absolute() and str(folder) == value and ".." not in folder.parts
                    and folder != Path("/") and not any(folder.is_relative_to(p) for p in UNAVAILABLE_STORAGE),
                    f"{key} must name a persistent writable path accessible to the service")
            require(folder.resolve(strict=True) == folder, f"{key} must not contain symlinks")
            info = folder.lstat()
            require(stat.S_ISDIR(info.st_mode) and stat.S_IMODE(info.st_mode) == 0o700
                    and (account is None or info.st_uid == account.pw_uid),
                    f"expected a private directory owned by forge (0700): {folder}")
    data = {"settings": private_file(CONFIG / "env.sh"), "token": private_file(CONFIG / "web_token")}
    return result, json.dumps(data, ensure_ascii=False).encode()


def check_config(release, account, config):
    env, payload = config
    result = subprocess.run(
        [release / "forge", "--check-config", "-"], cwd=release,
        env={**env, "FORGE_STATIC_DIR": "static", "FORGE_ALLOW_PUBLIC": "0",
             "FORGE_ENV_FILE": str(CONFIG / "env.sh"), "FORGE_TOKEN_FILE": str(CONFIG / "web_token")},
        user=account.pw_uid, group=account.pw_gid, extra_groups=[],
        input=payload, capture_output=True, timeout=15,
    )
    if result.returncode not in (0, 2):
        raise ValueError(f"forge --check-config failed with status {result.returncode}")
    if result.returncode == 2:
        known = set(env) | {"FORGE_TOKEN", "FORGE_TEMPERATURE", "FORGE_LLM_TIMEOUT_SECS", "FORGE_SANDBOX_NET"}
        known.update(line.partition("=")[0] for line in (ROOT / ".env.example").read_text().splitlines())
        keys = known.intersection(re.findall(r"\bFORGE_[A-Z_]+\b", result.stderr.decode(errors="replace")))
        hint = ", ".join(sorted(keys)) or "/etc/forge/forge.env, /etc/forge/env.sh and directory access"
        if b"web_token" in result.stderr:
            hint = "/etc/forge/web_token"
        elif match := re.search(rb"FORGE_DATA_DIR/(?:\.lock|forge\.db(?:-wal|-shm|-journal)?)\b", result.stderr):
            hint = f"permissions and links for {match[0].decode()}"
        elif not keys:
            for key, path in env.items():
                if key.endswith("_DIR") and os.fsencode(path) in result.stderr:
                    hint = f"directory access for {key}"
                    break
        raise ValueError(f"Forge rejected the configuration; check {hint}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", type=Path, help="check a staged /forge/release.* before activation")
    args = parser.parse_args()
    if os.geteuid() != 0:
        parser.error("use sudo to inspect root-owned credentials")
    errors = []

    def check(label, function, *params):
        try:
            result = function(*params)
        except (OSError, ValueError, KeyError, RuntimeError, subprocess.SubprocessError) as error:
            errors.append(label)
            print(f"[FAIL] {label}: {error}", file=sys.stderr)
            return None
        print(f"[PASS] {label}")
        return result

    release = check("Release binary and assets", release_files, args.release)
    account = check("Service unit and account", service)
    config = check("Deployment settings and private credentials", configuration, account)
    if not errors:
        check("Forge configuration and directory access", check_config, release, account, config)
    else:
        print("[SKIP] Forge configuration requires the checks above")
    check("Bubblewrap executable", bubblewrap)
    return int(bool(errors))


if __name__ == "__main__":
    sys.exit(main())
