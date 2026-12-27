# Architecture and configuration

[Installation](installation.md) · [Model settings](#model-settings) · [Access and isolation](#access-and-isolation) · [Limits](#limits) · [Recovery](#recovery)

## Components

| Path | Responsibility |
| --- | --- |
| [server](../crates/server/src) | HTTP, authentication, sessions, SQLite, model requests and tools |
| [protocol](../crates/protocol/src) | Shared types for requests, events, command reports and usage |
| [client](../crates/client/src), [templates](../crates/client/web) and [static assets](../static) | Browser UI, streaming Markdown, MathML and English/Russian labels |
| [documents](../crates/documents/src) | On-demand WebAssembly worker for document text extraction |
| [web](../crates/web/README.md) | Search and page retrieval adapters |
| [pulldown-latex](../vendor/pulldown-latex/README.md) | Streaming LaTeX parser, native MathML writer and optional browser compatibility |

## Session lifecycle

A session accepts one turn at a time. Before returning HTTP 202 or contacting the model, Forge commits the prompt, request ID and running state. Retrying the same request ID in that session returns its receipt. A server task owns the turn. Browsers load history in pages and reconnect to the event stream using sequence numbers.

For HTTP/1.x and unknown protocols, Forge allows four live event streams per browser login. Additional tabs request missed events until a stream is available. This leaves connections free for navigation and commands.

The client paces live answers and expanded reasoning on animation frames, adapting to bursts within a target window of up to 280 ms. On supported browsers, new prose fades from 52% to full opacity over 100 ms using CSS Custom Highlights. Reduced motion, forced colors and sustained slow frames disable the effect. History loads immediately, and completion flushes any remaining text. Pacing does not affect persistence or scroll position.

The UI uses the first English or Russian entry in [browser preferences](https://developer.mozilla.org/en-US/docs/Web/API/Navigator/languages), defaulting to English. Each tab localizes structured reports. Server diagnostics stay in English. Messages, tool output and model context retain their original text.

Send slash commands without `request_id`. Only prompts support deduplication. Clients calling `POST /api/slash` should check `ok` and dispatch on `report.kind` when present. The `output` field carries raw text such as patches and error details. A successful structured response can have an empty `output`.

## Prompt attachments

The browser sends filenames and extracted text. It reads UTF-8 and BOM-marked UTF-16 files. A WebAssembly worker extracts text from unencrypted PDFs and Office files (`.doc`, `.docx`, `.xls`, `.xlsx`, `.ppt`, `.pptx` and supported OOXML variants). It never executes macros. Scans require a text layer. See [filename rules](../crates/client/src/attach.rs) for the full list.

Original files stay in the browser. The combined size limit is 256 MiB per prompt. Parsing can require several times the file size in memory. Up to two workers process documents in parallel and preserve selection order. Documents over 8 MiB run alone and load in chunks. Excel workbooks in OOXML format stream Markdown into a bounded buffer. On large PDFs, pages with embedded images skip table detection to reduce memory use. Table cells may appear as plain text.

Attachments, filenames and delimiters share the smaller of 35% of the context window or half the input budget. Forge estimates new text at three UTF-8 bytes per token. Sending a prompt can trigger normal history compaction before the model call. The latest request stays intact. The complete JSON-encoded prompt string must fit within 7 MiB. Forge allows 120 seconds to receive an authenticated JSON request body.

## Project files

The file drawer loads the current project in pages of 256 entries. Downloads use the browser session. Browsing and downloading leave model context unchanged. Refresh to see changes.

- **Source files** excludes `.git` and applies inherited and nested `.gitignore` rules. It is unavailable inside excluded directories.
- **Full directory** includes ignored files, build caches and Git metadata. Both modes can include hidden files and secrets. The visibility toggle affects only the listing.

Forge streams regular files and ZIPs directly from disk. It skips symbolic links and special files and refuses to cross nested mounts. Downloads are live reads. If a file changes during transfer, refresh and retry. Use UTF-8 names without control characters, bidirectional overrides or backslashes. ZIP entries also exclude colons. Unsupported names or unreadable files can interrupt an archive.

A ZIP can contain up to 100,000 entries, 16 MiB of paths and 96 directory levels. Source mode reads up to 256 KiB per ignore file and 4 MiB in total. The server allows four concurrent listings, eight file downloads and two ZIP streams.

## Model settings

At startup Forge reads [model settings](installation.md#configure-the-model) as key-value pairs without running a shell. Nonempty process variables take precedence. In a manual launch `FORGE_ENV_FILE` selects the settings file and `FORGE_TOKEN_FILE` selects the login token. The [systemd unit](../deploy/forge.service) supplies both paths through credentials. Keep `FORGE_TOKEN` out of the model settings.

- `FORGE_LLM_BASE_URL` and `FORGE_LLM_MODEL` are required. Set the base URL (such as `https://model.example/v1`) or full `/chat/completions` endpoint and the exact model ID. Use HTTPS for remote providers. Keep credentials out of URLs.
- Set `FORGE_LLM_API_KEY` to the provider's bearer token (visible ASCII without spaces). To reuse a different variable, set `FORGE_LLM_KEY_ENV` to its **name** (letters, digits and underscores). Forge then reads only that variable. If the key is empty or missing, Forge omits the Authorization header.
- Set `FORGE_CONTEXT_LIMIT` to a window supported by every model you use. Forge cannot discover it.
- `FORGE_LLM_REASONING_EFFORT` accepts `auto`, `none`, `minimal`, `low`, `medium`, `high`, `xhigh` and `max`. The default `auto` omits the field. Check which values your provider accepts. `FORGE_TEMPERATURE` defaults to 0.2. Forge clamps finite values to 0–2.

The endpoint must accept POST directly and support tool calls. Forge accepts SSE or a complete JSON response. Tool calls and JSON responses require a terminal `finish_reason`. A text-only stream may end with `[DONE]`.

Before the first event, transient failures allow up to four HTTP attempts. After a stream interruption, each agent can recover twice per run within its step budget. Forge retries unchanged input after reasoning or usage alone, continues from saved text and discards incomplete tool batches in full. Earlier tool results stay in context. Recovery can incur additional provider charges. Cancelling the turn stops retries. Disconnecting the browser does not.

SQLite persists the global `/model` and `/reasoning` overrides. Changing a configured default clears its override. Changing endpoints clears both. Each turn keeps its original model and effort, including retries, subagents and summaries.

## Memory and context

The optional project index `.forge/MEMORY.md` holds up to 4096 UTF-8 bytes of notes shared across sessions. Forge sends updates to the model as historical context between prompts. Link larger topic files from the index. Keep secrets out of project notes.

Forge reuses an encoded prefix and appends messages. Each request transmits the full working context. The provider controls caching. `/context` reports cache hits weighted by measured input tokens and shows coverage separately. Matching prefixes alone cannot predict billing.

By default the input budget reserves 6.5536% of the window for output and 1.6384% for estimation error, each rounded up. This leaves 918,080 input tokens in a 1,000,000-token window. The reserve does not cap generation. Compaction prioritizes recent user instructions, answers and complete tool batches. It requests a summary from the current model and falls back to local excerpts. The UI transcript remains available.

## Tools

| Tool | Purpose |
| --- | --- |
| `read` | Read a UTF-8 file or list a directory. Use `scratch/` for saved output. |
| `search` | Find paths by glob, text by pattern, or both. Directory walks skip hidden and ignored entries. |
| `edit` | Create or replace a file, or apply ordered exact replacements. Read existing files first. |
| `bash` | Run a sandboxed command. See [Parallel Bash](#parallel-bash). |
| `view_image` | Read PNG, JPEG, GIF or WebP images from the project or `scratch/`. |
| [`web_search` and `web_fetch`](../crates/web/README.md) | Search the web and retrieve pages using the server network. |
| `subagent` | Delegate an independent read-only task with its own brief and no parent transcript. |
| `ask_user` | Request a decision from the user. |
| `recall` | Retrieve archived messages from this session after compaction. |

For `recall`, use `query` for a case-insensitive literal, `user_only` for user messages, or `id` to read one record. A filtered page can be empty and still have a `before` cursor. Retrieval appends a tool result and leaves the existing prefix intact.

## HTTP listener

The server listens on one TCP socket. `FORGE_BIND` defaults to `127.0.0.1:8787` and accepts IPv4 or bracketed IPv6 with a port. The supplied systemd unit disables wildcard addresses. Manual launches require `FORGE_ALLOW_PUBLIC=1` for a wildcard. This guard does not prevent binding a specific public IP.

`FORGE_COOKIE_SECURE` controls the browser cookie's `Secure` attribute and the expected scheme for `Origin` checks against `Host`. The default is HTTP (`0`). HTTPS (`1`) requires external TLS termination. Forwarded headers cannot override either setting. See [remote access](installation.md#remote-access).

## Access and isolation

Anyone with the login token can read all sessions, approve commands and modify projects. The [installation guide](installation.md#prepare-a-fresh-host) generates 64 random hex characters. Custom tokens must contain 16–512 printable ASCII characters excluding spaces, double quotes, commas, semicolons and backslashes.

Browser login exchanges the token for a revocable [HttpOnly cookie](https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/Set-Cookie) with `SameSite=Strict`. The server keeps up to 16 logins in memory for up to 30 days. Logout revokes that login and cancels pending JSON uploads. Accepted tasks keep running. Restarting clears all logins. API clients use `Authorization: Bearer <token>`.

[Bubblewrap](https://github.com/containers/bubblewrap) isolates shell processes. A writable shell can modify the current project, its per-session scratch directory (`$FORGE_SCRATCH`) and shared toolchains (`/toolchains` by default). A modified tool can affect other projects. Keep secrets out of these directories and review commands that use untrusted code or web content.

Shell networking is off by default. With `FORGE_SANDBOX_NET=1`, the main shell can use the host network and reach internal services when the project is writable. Model requests and web tools use the server network independently. Prompts, selected files and tool results can leave the host.

Forge asks before running Bash or changing files by default. Approvals cover one call or the current session. Bash, targeted edits and full file writes have separate grants. `/yolo` automates approvals within the same sandbox. Bash and file changes proposed alongside `ask_user` are rejected. The model can issue new calls after receiving the answer.

`/readonly` blocks file changes and runs Bash offline with read-only mounts for the project and shared tools. Commands share temporary storage in `$FORGE_CHECKS` for one turn. Subagents always have read-only access. Their Bash is available when the parent session is read-only, has a session-wide Bash grant or uses YOLO. Each assignment gets its own offline workspace. Internal Git inspection is offline and can refuse repositories with unsafe filters.

The main agent keeps the same system prompt and tool definitions across access changes. A change to effective workspace access adds a short environment record before the next request. Compaction retains the latest record. Approval settings stay on the server.

## Parallel Bash

The model can mark adjacent independent Bash calls in a single response with `parallel: true` on each call. Every other tool and unmarked Bash call separates groups. Within a group, extra calls wait for a free slot. Each group finishes before the next starts. Commands must use distinct output paths and avoid competing for shared caches. Forge relies on the model to identify independent work. The scheduler does not infer dependencies or stop siblings when one command fails.

Forge validates Bash arguments and collects approvals before dispatch. Commands requiring manual approval must fit the 16 KiB preview. An amber ring marks a pending command. It fills when the sandbox process starts. The UI shows completions as they arrive. The model receives results in call order.

Each command has its own sandbox and timeout. The timer starts at dispatch within the agent and includes waiting for a shared server slot. Set `FORGE_MAX_SHELLS_PER_AGENT=1` to serialize Bash within each agent. Limits count shell invocations, including a script as one invocation, regardless of how many processes it starts.

## Limits

The [service unit](../deploy/forge.service) sets `CPUWeight=25` to lower scheduling priority under contention and `MemoryHigh=75%` to apply memory pressure above the threshold. Neither sets a hard cap. See [systemd resource controls](https://manpages.debian.org/bookworm/systemd/systemd.resource-control.5.en.html).

| Variable | Default | Scope |
| --- | ---: | --- |
| `FORGE_CONTEXT_LIMIT` | 1000000 | Effective total window, 8000–4000000. Verify against the endpoint |
| `FORGE_COMPACT_AT` | Input budget | Optional soft trigger in input tokens, 4096 through context limit, capped by the budget |
| `FORGE_MAX_TOKENS` | omitted | Optional positive output cap including reasoning. Leaves the estimation margin and an input minimum of half the window bounded to 4096–32768 tokens |
| `FORGE_MAX_STEPS` | 6000 | Shared model steps per prompt |
| `FORGE_TURN_TIMEOUT_SECS` | 86400 | Active elapsed time per prompt, including tools and retries |
| `FORGE_PERMISSION_TIMEOUT_SECS` | 604800 | Cumulative permission and question waits per prompt |
| `FORGE_LLM_TIMEOUT_SECS` | 600 | Separate waits for headers and model progress, clamped to 30–3600 s. Comments and usage snapshots do not extend the deadline. Active streams can last up to the turn deadline |
| `FORGE_MAX_SHELLS` | 15 | Concurrent Bash and internal Git launches across the server, range 1–64 |
| `FORGE_MAX_SHELLS_PER_AGENT` | 6 | Concurrent Bash calls per main agent or individual subagent, range 1–64, capped by the server limit |
| `FORGE_TOOLCHAINS_DIR` | `/toolchains` if present | Dedicated shared tools directory. An explicit path must already exist |
| `FORGE_SANDBOX_NET` | false | Allow networking for the main shell with write access. Read-only shells and internal Git stay offline |
| `FORGE_BASH_TIMEOUT_SECS` | 120 | One shell command without an explicit timeout, including queue and startup |
| `FORGE_BASH_MAX_TIMEOUT_SECS` | 3600 | Maximum shell timeout requested by the model |
| `FORGE_SUBAGENT_MAX_STEPS` | 128 | Per delegation, within the shared turn budget |
| `FORGE_SUBAGENT_TIMEOUT_SECS` | 1800 | Delegation timeout including waits for a server slot |
| `FORGE_MAX_SUBAGENTS` | 5 | Concurrent subagents per server, range 1–8 |

Turn budgets reset on each prompt. Waiting for approval or an answer pauses active time. Server concurrency limits apply across sessions.

## Recovery

Forge stores `forge.db` on local disk in `FORGE_DATA_DIR` (default `/var/lib/forge/sessions`). SQLite uses WAL and `synchronous=FULL` with a dedicated writer. Separate read-only connections serve chat history and model memory. Projects live separately under `FORGE_PROJECTS_DIR` (default `/projects`).

Stop Forge before copying the entire data directory, including WAL and scratch files. Back up projects, tools and `/etc/forge` separately. Protect backups as secrets. Restore the original owners and permissions. This release accepts existing databases at schema version 5 only. JSONL exports are transcripts and cannot restore a session.

On restart, Forge closes interrupted turns and marks missing tool outcomes unknown. Inspect the project before retrying a command that might have run. Resume with a new prompt.
