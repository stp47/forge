# Install Forge on Debian

This guide targets Debian 12 on **amd64** with systemd. The Linux release includes the server and browser assets. You need `sudo` and a Chat Completions endpoint with tool calling. For untrusted workloads, use a dedicated VM and review [access and isolation](architecture.md#access-and-isolation).

For a new installation, follow the steps in **one Bash session** on the server. Stop if a command fails. For an existing installation, go to [Upgrade](#upgrade).

## Install dependencies

Confirm that `dpkg --print-architecture` prints `amd64`. The checker uses Python 3.11 or later and the standard library.

```bash
sudo apt-get update &&
  sudo apt-get install --no-install-recommends \
    ca-certificates curl git bubblewrap python3 nano
```

## Get a verified release

If you [built from source](build.md#release), skip this section and work from the verified checkout.

Choose the Linux archive and matching checksum under **Releases**. GitHub’s automatic source archives lack the built assets. Replace `OWNER/REPOSITORY` and the example tag. Verify the publisher and tag before running code as root. The checksum detects corruption but cannot authenticate the publisher.

```bash
repo=OWNER/REPOSITORY
tag=v0.1.0
archive="forge-$tag-linux-x86_64-gnu.tar.gz"
base="https://github.com/$repo/releases/download/$tag"
work=$(mktemp -d) && cd "$work" &&
  curl -fL --proto '=https' --proto-redir '=https' -o "$archive" "$base/$archive" &&
  curl -fL --proto '=https' --proto-redir '=https' -o "$archive.sha256" "$base/$archive.sha256" &&
  sha256sum -c "$archive.sha256" &&
  tar -xzf "$archive" &&
  cd "${archive%.tar.gz}" &&
  python3 -I -B scripts/build.py --verify
```

Stay in the extracted directory. Keep the matching archive or checkout for maintenance.

## Prepare a fresh host

Run this section **once**. The account, group and paths below must be unused. These commands create a dedicated account, storage directories and a random 64-character login token. Keep interactive login disabled and the account out of supplementary groups.

```bash
sudo useradd --system --user-group --no-create-home --home-dir /nonexistent \
  --shell /usr/sbin/nologin forge &&
  sudo mkdir -m 755 /forge /var/lib/forge &&
  sudo mkdir -m 700 /etc/forge /var/lib/forge/sessions /projects /toolchains &&
  sudo chown forge:forge /var/lib/forge/sessions /projects /toolchains &&
  sudo install -m 600 .env.example /etc/forge/env.sh &&
  sudo install -m 600 deploy/forge.env /etc/forge/forge.env &&
  sudo /usr/bin/python3 -I -B -c 'import os, secrets; os.umask(0o077); open("/etc/forge/web_token", "x").write(secrets.token_hex(32))'
```

## Test Bubblewrap

Test Bubblewrap as the service user. Success is silent. If it fails, check the host’s user namespace and mount policies before continuing. Bash and Git inspection depend on them.

```bash
(cd / && sudo -u forge -- /usr/bin/bwrap --unshare-user --unshare-pid --unshare-net \
  --ro-bind /usr /usr --ro-bind /lib /lib --ro-bind /lib64 /lib64 \
  --dev /dev --proc /proc --chdir / -- /usr/bin/true)
```

## Configure the model

```bash
sudo nano /etc/forge/env.sh
```

Replace the example values with your provider’s base URL, exact model ID, API key and supported context window in tokens. Leave the key empty only for an endpoint that accepts unauthenticated requests.

```dotenv
FORGE_LLM_BASE_URL=https://model.example/v1
FORGE_LLM_MODEL=your-model-id
FORGE_LLM_API_KEY=your-provider-key
FORGE_CONTEXT_LIMIT=128000
```

Keep the remaining defaults for the first run. See [model settings](architecture.md#model-settings) and [optional web providers](../crates/web/README.md).

## Install the service unit

Review [forge.service](../deploy/forge.service) and [forge.env](../deploy/forge.env). The unit runs as `forge` and uses systemd credentials for the provider settings and login token. Keep the token exclusively in `/etc/forge/web_token`.

The default listener is `127.0.0.1:8787`. To customize the listener, cookie policy or storage paths, edit `/etc/forge/forge.env`. Keep the [five settings](../deploy/forge.env), one unquoted `KEY=value` per line. Use separate absolute paths without spaces or symlinks. Create custom directories on persistent storage, for example under `/srv`, owned by `forge` with mode `0700`. The unit hides home directories and provides private temporary directories.

```bash
sudo install -m 644 deploy/forge.service /etc/systemd/system/forge.service
```

## Stage and check a release

Copy the binary and assets into a new release directory. This leaves `/forge/current` untouched.

```bash
release=$(sudo mktemp -d /forge/release.XXXXXXXX) &&
  sudo install -m 755 target/release/forge "$release/forge" &&
  sudo cp -R --preserve=timestamps --no-preserve=mode,ownership static "$release/static" &&
  sudo find "$release/static" -type d -exec chmod 755 {} + -o -type f -exec chmod 644 {} + &&
  sudo chmod 755 "$release" &&
  sudo /usr/bin/python3 -I -B scripts/check_install.py --release "$release"
```

Proceed only if all checks pass (exit code `0`). The [checker](../scripts/check_install.py) verifies the installed files against the release manifest, inspects the stock unit, account and credentials, then runs `forge --check-config -` as the service user. It passes credentials through a pipe. It writes no files, opens no database and starts no service.

Existing database, journal and lock files must be readable and writable by `forge`, without symbolic or hard links. The check inspects their metadata only. It does not test database contents, systemd overrides, sandbox execution, port availability or the model provider. Test the running service separately below.

## Activate the release

Keep the service stopped. Use the `release` variable from the previous step. The rename switches the binary and assets together.

```bash
sudo ln -sT "$release" "$release.next" &&
  sudo mv -Tf "$release.next" /forge/current &&
  sudo systemd-analyze verify /etc/systemd/system/forge.service
```

## Start and verify

For a first installation, enable the service at boot and start it now.

```bash
sudo systemctl daemon-reload &&
  sudo systemctl enable --now forge &&
  sudo systemctl status forge --no-pager
```

Check the HTTP listener separately. Adjust the address if you changed it.

```bash
curl -sS --noproxy '*' --retry 4 --retry-connrefused \
  -o /dev/null -w '%{http_code}\n' http://127.0.0.1:8787/api/bootstrap
```

Expect `active (running)` and **HTTP 401**. The server requires authentication. For startup errors, see [Troubleshooting](#troubleshooting).

## Remote access

Keep the HTTP port off the public internet. For a browser on the server, open `http://127.0.0.1:8787`. For another device, choose one of the following options.

**SSH forwarding.** Run this on your computer with your SSH login. Keep the connection open and browse to `http://127.0.0.1:8787`.

```bash
ssh -N -o ExitOnForwardFailure=yes -L 127.0.0.1:8787:127.0.0.1:8787 user@server
```

**HTTPS reverse proxy.** Serve Forge at the root of a dedicated hostname. Accept only that host, preserve the original `Host` (including any nonstandard port) and `Origin`, allow 8 MiB request bodies and stream SSE without buffering. Set `FORGE_COOKIE_SECURE=1` in `/etc/forge/forge.env` and run `sudo systemctl restart forge` before signing in through HTTPS. The upstream connection remains HTTP.

For example, add this location to an existing HTTPS server block in [NGINX](https://nginx.org/en/docs/http/ngx_http_proxy_module.html).

```nginx
location / {
    proxy_pass http://127.0.0.1:8787;
    proxy_set_header Host $http_host;
    proxy_buffering off;
    client_max_body_size 8m;
}
```

**Private listener.** Set `FORGE_BIND=10.0.0.2:8787` or `FORGE_BIND=[fd00::2]:8787` in `/etc/forge/forge.env` and restart the service. Ensure the address is ready when Forge starts. Restrict access with the host firewall and use an encrypted connection. Leave `FORGE_COOKIE_SECURE=0` when the browser uses HTTP.

## Sign in and test

On the **server**, display the login token in a private terminal. **It grants access to every project.** Keep it out of URLs and logs.

```bash
sudo cat /etc/forge/web_token
printf '\n'
```

1. Open `http://127.0.0.1:8787` (or your configured URL) and sign in with the login token. Keep the provider API key on the server.
2. Double-tap the Forge logo. Enter `demo` in **New project**, tap **+**, then tap **+** beside the project to start a session.
3. Type `/status` and double-tap **Send**. This checks the session without calling the model.
4. Send `Reply with OK.` to test the provider. This may incur charges.

## Upgrade

[Verify the new release](#get-a-verified-release). Keep the previous archive, configuration and storage directories. Skip host preparation. Compare the units with `sudo diff -u /etc/systemd/system/forge.service deploy/forge.service`. Exit code `1` means they differ. Review any changes, including [deployment settings](../deploy/forge.env).

Wait for active tasks to finish. Record the current release and stop Forge.

```bash
previous=$(readlink /forge/current) && sudo systemctl stop forge
```

1. [Back up the data](architecture.md#recovery) and the existing unit. If the unit changed, [install the new unit](#install-the-service-unit) before running the checker. Use `sudo systemctl edit forge` for local overrides.
2. [Stage and check](#stage-and-check-a-release), then [activate](#activate-the-release). Stop on any error.
3. Start Forge and repeat the [HTTP check](#start-and-verify). Reload open tabs and sign in again.

```bash
sudo systemctl daemon-reload &&
  sudo systemctl start forge &&
  sudo systemctl status forge --no-pager
```

**Rollback.** Stop Forge. Restore the previous unit and compatible configuration. Set `release=$previous` in the same shell and repeat activation and step 3. Switching the link restores only program files. Check database compatibility before starting an older binary.

## Maintenance

To check `/forge/current` while Forge is running, use the matching extracted release or verified checkout.

```bash
sudo /usr/bin/python3 -I -B scripts/check_install.py
```

Keep files in `/etc/forge` owned by root with mode `0600`. Restart Forge after edits. If the login token leaks, stop Forge, replace `/etc/forge/web_token` with a fresh random token and restart. Use `secrets.token_hex(32)` as in [host preparation](#prepare-a-fresh-host).

Systemd retries failed service processes after five seconds, with up to three starts per minute. Manual stops and configuration errors (exit code `2`) do not trigger retries. Restarting Forge leaves interrupted tasks for manual recovery.

## Troubleshooting

| Symptom | Check |
| --- | --- |
| Service fails to start | Read `sudo journalctl -u forge -n 50 --no-pager`. Check the bind address, port and file ownership. |
| Start limit reached | Fix the error, run `sudo systemctl reset-failed forge`, then `sudo systemctl start forge`. |
| Login fails behind a proxy | Check the browser URL, `Host`, `Origin` and [cookie policy](architecture.md#http-listener). |
| Chat works but Bash fails | Repeat the [Bubblewrap test](#test-bubblewrap) and check the host’s namespace policy. |
