# Forge

Forge is a self-hosted coding agent for one user on Linux. Start a task from your phone or desktop and reconnect to the same session later. The Rust server runs the agent and saves history in SQLite. The WebAssembly client renders streaming Markdown, code, tables and LaTeX.

[Install on Debian](docs/installation.md) · [Build from source](docs/build.md) · [Architecture and configuration](docs/architecture.md)

## Getting started

Use a Chat Completions endpoint with tool calling. Forge listens on localhost by default. See [remote access](docs/installation.md#remote-access) to connect from another device.

- Double-tap the Forge logo to open the project menu. Use **+** to create a project or session. Double-tap **×** to delete a session.
- Double-tap **Send** to submit a prompt. Double-tap the down arrow to jump to the latest message.
- Double-tap the project or session title to browse [project files](docs/architecture.md#project-files). Tap a file to download it or **ZIP** to archive the current folder.

Once accepted, a task can continue with the tab closed. Approvals and questions wait within the [configured limits](docs/architecture.md#limits). After a server restart, review interrupted work and send a new prompt to continue.

## Chat commands

| Command | Action |
| --- | --- |
| `/status` | Show server, session and Git status |
| `/context` | Inspect the last model input, token usage and cache metrics |
| `/diff` | Show unstaged changes to tracked Git files |
| `/model [ID]` | Show or set the model for all sessions |
| `/reasoning [level]` | Show or set reasoning effort for all sessions |
| `/readonly` | Toggle read-only access and offline Bash for this session |
| `/yolo` | Toggle automatic approval of Bash and file changes for this session |

Use `reset` with `/model` or `/reasoning` to restore its configured default. Changes apply to new requests.

Change [access](docs/architecture.md#access-and-isolation) between tasks. The logo is green by default, amber for read-only and outlined in red for YOLO. Each switch clears remembered approvals. Leave read-only before enabling YOLO. Only read-only survives a restart.

## Project

[Web providers](crates/web/README.md) · [LaTeX parser](vendor/pulldown-latex/README.md) · [Security policy](SECURITY.md) · [MIT license](LICENSE) · [Third-party notices](THIRD-PARTY.md)
