# Web tools

Configure optional providers in `/etc/forge/env.sh` and restart Forge. These tools run on the server independently of Bash networking. See [Access and isolation](../../docs/architecture.md#access-and-isolation).

| Tool | Configuration |
| --- | --- |
| `web_search` | Set `FORGE_SEARCH_BASE` to the Keenable Pro HTTPS API base and `KEENABLE_API_KEY` to its key. |
| `web_fetch` | Direct HTTP works without a key. Set `EXA_API_KEY` to try Exa Contents first and enable `highlights_for`. |

Search can retry on the provider’s public endpoint after HTTP 401 or 402. If the provider rejects a filter, Forge can retry without filters and reports the change. Full-page reads fall back to direct HTTP if Exa fails. Highlights require Exa.

For the next page, reuse the URL and options with the returned `start_char`. A continuation can reuse a snapshot for five minutes. Start at character 1 for a fresh read. The server allows eight concurrent web calls with a 60-second timeout per call, including queue time.

## Change a provider

Implement `SearchProvider::search` or `FetchProvider::fetch` in [src/providers](src/providers). Read settings in `WebConfig::load` and connect the adapter in `Providers::new`. Return a `SearchOutcome` or `Document` with its source. To preserve direct reads, replace only the remote backend of `Contents`.

Keep provider details inside this crate. Review the [test providers](src/tests.rs) and run `cargo test --locked -p forge-web`.
