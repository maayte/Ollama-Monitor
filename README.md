# Ollama Monitor

A native macOS app and a terminal dashboard for [Ollama](https://ollama.com), built on one shared core. It sits in front of your local Ollama as a transparent proxy and shows each chat and completion request's tokens, time to first token and throughput, plus live hardware telemetry (Apple Silicon GPU on macOS, NVIDIA GPU on Linux).

![The desktop app: live feed with two requests still streaming, rolling metrics, hardware and per-model panels](assets/desktop-dashboard.png)

## This fork

Forked from [Ward-Software-Defined-Systems/Ollama-Monitor](https://github.com/Ward-Software-Defined-Systems/Ollama-Monitor). The proxy, parser, database and terminal dashboard originate there; this fork split that code into a library both front ends share, so the app reuses the same proxy, parser, schema and service layer instead of reimplementing them. On top of that it adds:

- **A native macOS app** (`src-tauri`): Tauri 2 with the system web view and a static vanilla-JS UI — no bundler, no npm runtime dependencies. Ships as `.app` and `.dmg`.
- **Unprivileged telemetry on macOS** through [`macmon`](https://github.com/vladkens/macmon): GPU residency, GPU/CPU/chip power, temperatures and the Neural Engine without sudo (upstream asks for a sudo password).
- **Requests while they are still running** in the desktop feed, so a long prompt — minutes to first token is normal for a big one — doesn't look like an idle dashboard.
- **A dashboard built for a window**: both columns fill the height, a per-model session panel with compact columns, and no hypothetical-cost panel in the app (the terminal keeps it).

The terminal dashboard and headless mode behave as upstream, down to its screen-snapshot tests.

## Features

- **Live request feed**: the latest requests (up to 30, as many as fit, newest first) with completion time, model, prompt and generated tokens, time to first token, tokens per second and stop reason. A `~` marks counts that had to be estimated (see [Capture accuracy](#capture-accuracy)). A request that fails is a red row: `failed (HTTP 429)` when Ollama (or ollama.com, for a `:cloud` model) answered with an error status, `proxy (HTTP 502)` when the proxy answered itself, usually because Ollama wasn't reachable. Failed requests don't count in the rolling metrics, cost or lifetime totals.
- **Models** (terminal dashboard): every installed model, local and `:cloud`, with its type, format, quantization, context length and state, sorted loaded, then cloud, then not-loaded. The panel has room for three rows, so on a machine with many models the loaded ones come first. `▸` marks the model the last request went to.
- **Rolling metrics**: requests, tokens, mean and p95 tokens per second, and mean time to first token over the last 1, 5 and 15 minutes and the whole session.
- **Hypothetical cost** (terminal dashboard): your session's token counts priced at list rates for Claude Fable 5.1, Fable 5, Opus 5.5, Opus 5, Opus 4.8 and Gemini 3.1 Pro. The desktop app leaves this panel out.
- **Hardware**: system CPU and memory, CPU and memory of Ollama's processes (the app, the server and its model runners), and GPU telemetry: GPU residency, GPU/CPU/chip power and temperatures on macOS (unprivileged with `macmon`, see below), GPU utilization and VRAM in use on Linux with an NVIDIA GPU.
- **History**: lifetime request and token totals across sessions, kept in a local SQLite database along with every failed request's status.
- **Desktop app (macOS)**: the same dashboard in a native window — live feed, rolling metrics, hardware and a per-model breakdown — plus a **History** view over everything the database has stored (daily/weekly charts, per-model totals, session list, CSV export), a **Models** table (search, size, memory in use, unload countdown), **Settings** (endpoints, launch at login, failure notifications), a menu-bar item with live tok/s, pause/reset from the tray, and native notifications for failed requests. Requests still running appear as live rows above the feed (elapsed time, streamed tokens, live time to first token and decode rate), so a long prompt — minutes to first token is normal for a big one — doesn't look like an idle dashboard. It runs without sudo: with [`macmon`](https://github.com/vladkens/macmon) installed it shows GPU residency, GPU/CPU/chip power, temperatures and the Neural Engine from macmon; otherwise GPU utilisation and GPU memory come from IOKit and the ANE figure is `n/a`.

## How it works

Ollama returns per-request stats (token counts, durations, stop reason) only in the response to the client that made the request; there's nothing a separate program can subscribe to. So Ollama-Monitor runs a reverse proxy in front of Ollama:

```
client ──▶ :11435 ollama-monitor ──▶ :11434 ollama
                  │ copies each response as it streams past
                  ▼
            parses the final stats ──▶ SQLite + dashboard
```

Point your clients at the proxy's port instead of Ollama's. Responses pass through unchanged. So do requests, with one exception: for OpenAI-compatible requests that don't set `stream: false`, the proxy adds `stream_options.include_usage: true` so that Ollama reports token counts. Clients ignore the extra final chunk this produces. Requests sent straight to Ollama's own port aren't seen.

It also polls Ollama's `/api/version`, `/api/tags` and `/api/ps` every 2 seconds for the model list. Hardware figures come from [`sysinfo`](https://crates.io/crates/sysinfo) and, for the GPU, from macOS's [`macmon`](https://github.com/vladkens/macmon) if installed (unprivileged: GPU residency, ANE and chip power, temperatures), else `powermetrics` (which needs sudo) with IOKit's `ioreg` as the unprivileged fallback, or Linux's `nvidia-smi` (which doesn't need sudo).

**Privacy:** the database stores only per-request metadata (model, token counts, timings, and for a failed request its endpoint and status code), never prompt or response text, and the monitor's log doesn't contain them either. Error messages are response text too: they go to the client and nowhere else. The monitor talks only to the Ollama server you point it at; the cost figures come from a pricing table compiled into the binary.

**Security:** the proxy has no authentication of its own. It also sends its own `Host` header upstream, so Ollama's DNS-rebinding protection (while it listens on localhost, Ollama accepts only local host names) doesn't cover requests that come through the proxy. Ollama's `Origin` (CORS) check still applies.

## Requirements

- Ollama running (the desktop app, `ollama serve` or the Linux systemd service), by default on port 11434.
- The terminal dashboard builds and runs on macOS and Linux.
  - macOS: Apple Silicon is recommended. With [`macmon`](https://github.com/vladkens/macmon) installed the GPU figures need no sudo; without it the terminal app asks for sudo (`powermetrics`) and the desktop app falls back to IOKit.
  - Linux: the GPU figures come from `nvidia-smi`, so they need the NVIDIA driver; with other GPUs they show `n/a`. Building needs a C compiler (`sudo apt install build-essential` on Ubuntu) for the bundled SQLite.
- The desktop app needs macOS 12 or newer.
- Rust 1.94 or newer, to build.
- Node.js (for the Tauri CLI), to build the desktop app.
- Optional on macOS: [`macmon`](https://github.com/vladkens/macmon) (`brew install macmon`). When present, the GPU figures come from it unprivileged and the terminal app skips its sudo prompt; without it the terminal app asks for sudo (powermetrics) and the desktop app falls back to IOKit.

## Install

Clone the repository, then from its directory:

```sh
cargo build --release          # binary at target/release/ollama-monitor
cargo install --path .         # or: put ollama-monitor on your PATH via ~/.cargo/bin
```

For the desktop app (macOS):

```sh
npx @tauri-apps/cli@latest build   # Ollama Monitor.app + .dmg in target/release/bundle
npx @tauri-apps/cli@latest dev     # or run it unpackaged during development
```

The first build compiles the GUI's dependencies and takes a few minutes. The app, the TUI and headless mode share one database, so switching between them loses nothing.

## Usage

```sh
ollama-monitor                 # terminal dashboard
ollama-monitor --no-tui        # headless: one line per request on stderr
```

![The terminal dashboard](assets/Ollama-Monitor.png)

Or launch **Ollama Monitor.app** from `target/release/bundle/macos/` (or the .dmg). It starts the same proxy on `:11435` and shows the dashboard in a window; closing the window keeps it running in the menu bar, and quitting stops the proxy too. Its Settings pane changes the endpoints (the proxy restarts with them), and the History view charts everything the database has stored — export it as CSV from there.

Then point your clients at `http://127.0.0.1:11435` instead of Ollama's `:11434`:

```sh
curl http://localhost:11435/api/chat -d '{"model": "qwen3:14b", "messages": [{"role": "user", "content": "hi"}]}'
```

The terminal app on macOS asks for your sudo password at launch — used only to start `powermetrics` for the GPU active-residency and Neural Engine figures — unless `macmon` is installed, in which case it needs no sudo at all. Run it as your normal user, not under `sudo`, so the proxy never runs as root. If sudo fails, those two figures show `n/a` and everything else still works. If the proxy's address is taken or malformed, the terminal app exits straight away with the error, before asking for the password. The desktop app never prompts for sudo and shows a banner instead of exiting when the proxy port is taken; its GPU figures come from IOKit unprivileged (utilisation, wired GPU memory, chip name), with the Neural Engine showing `n/a`. On Linux there is no prompt: `nvidia-smi` runs unprivileged, and without it the GPU figures show `n/a`.

`--no-tui` runs headless instead: one summary line per completed or failed request on stderr (alongside the log's info lines), still recorded to the database. Headless mode never prompts for sudo and skips the hardware and model polling.

To let other machines or VMs use the proxy, bind it to all interfaces with `--proxy-listen 0.0.0.0:11435`. The proxy has no authentication of its own, so this exposes your Ollama to that network, just as `OLLAMA_HOST=0.0.0.0` would.

To capture clients you can't reconfigure, move Ollama to another port and give its usual port to the proxy:

```sh
OLLAMA_HOST=127.0.0.1:11400 ollama serve
ollama-monitor --proxy-listen 127.0.0.1:11434 --ollama-url http://127.0.0.1:11400
```

On Linux, where Ollama usually runs as a systemd service, move it with `sudo systemctl edit ollama`, adding `[Service]` and `Environment="OLLAMA_HOST=127.0.0.1:11400"`, then `sudo systemctl restart ollama`.

Everything that talks to `:11434` then goes through the proxy, the `ollama` CLI included. Uploads such as `ollama create` from a local model file stream straight through to Ollama.

### Flags

| flag | default | purpose |
|---|---|---|
| `--proxy-listen <ADDR>` | `127.0.0.1:11435` | where the proxy listens: an IP and port (`[::1]:11435` for IPv6), not a host name |
| `--ollama-url <URL>` | `http://127.0.0.1:11434` (env `OLLAMA_URL`) | upstream Ollama; Ollama's own `OLLAMA_HOST` isn't read |
| `--config <PATH>` | `config.toml` in the config directory (see [Files](#files)) | optional config file |
| `--db <PATH>` | `usage.db` in the data directory (see [Files](#files)) | SQLite database |
| `--no-tui` | off | headless mode |

### Keys

| key | action |
|---|---|
| `q` or `Ctrl-C` | quit |
| `r` | reset the session: clear the feed, rolling metrics and cost (the database keeps everything) |
| `p` | pause the feed, rolling metrics, cost and `▸` marker. Requests that arrive while paused are still saved (and, if they completed, counted in the lifetime totals), but never enter those panels, even after you resume. The header, models and hardware keep updating |

## Capture accuracy

| request type | what's measured |
|---|---|
| Ollama native (`/api/chat`, `/api/generate`), streaming or not | exact: token counts and durations come from Ollama itself. Time to first token is Ollama's model-load plus prompt-processing time, so it leaves out time spent queued |
| OpenAI-compatible streaming (`/v1/chat/completions`, `/v1/completions`) | exact token counts; timings measured at the proxy |
| OpenAI-compatible, non-streaming | exact token counts. Tokens per second is end to end (it includes prompt processing), so it understates decode speed, and time to first token shows 0, which pulls the mean down |
| OpenAI-compatible streams that end without a usage chunk: `:cloud` models when Ollama's cloud relay drops it ([ollama/ollama#15169](https://github.com/ollama/ollama/issues/15169)), or a stream cut off early | estimated, marked with `~`: generated tokens are counted from streamed chunks and prompt tokens show as 0, so the cost panel undercounts them. A cut-off stream's stop reason shows `unknown` |

Not recorded: Ollama-native streams that end before their final stats line (when the client disconnects mid-answer, for example), model load and unload calls (an empty prompt or `keep_alive: 0`, like the preload `ollama run` sends), and every other endpoint (embeddings, model management), which simply passes through. A tracked request that ends without usable stats is noted in the log as `no parsable stats in response`.

Failed requests, those answered with a 4xx or 5xx status by Ollama or by the proxy itself, have no stats to record. They're saved to the `failed_requests` table instead and shown as red feed rows, with their status code and, for OpenAI-compatible requests, the model the request asked for. Native requests show `?` as the model, because the proxy passes their bodies through without reading them. An error that arrives after a response has started, inside a stream that began with status 200, isn't counted as a failure: that request is recorded with estimated counts or, like any cut-off stream, not at all.

## Configuration

Prices live in [`pricing.toml`](pricing.toml) and are compiled in. To change one, add an override to the config file: `~/Library/Application Support/ollama-monitor/config.toml` on macOS, `~/.config/ollama-monitor/config.toml` on Linux (create the directory if needed). For example, to price Gemini at its rate for prompts over 200K tokens:

```toml
[pricing.providers.google.models.gemini-3-1-pro]
input_per_mtok_usd  = 4.00
output_per_mtok_usd = 18.00
```

Overrides are matched by model key; the provider name only groups them. Each entry needs both rates, and if any entry is malformed the whole override table is ignored, with a warning in the log. Only the six models above have a column, so other keys have no effect. A config file that isn't valid TOML stops startup with the parse error.

The cost panel (terminal dashboard only) is a rough comparison, not a quote. It applies list prices to your local model's token counts (a frontier model would tokenize the same text differently), and it ignores prompt caching, batch discounts and long-context pricing tiers.

## Files

| file | macOS | Linux |
|---|---|---|
| database | `~/Library/Application Support/ollama-monitor/usage.db` | `~/.local/share/ollama-monitor/usage.db` |
| log (terminal app) | `~/Library/Application Support/ollama-monitor/ollama-monitor.log` | `~/.local/share/ollama-monitor/ollama-monitor.log` |
| log (desktop app) | `~/Library/Application Support/ollama-monitor/ollama-monitor-gui.log` | `~/.local/share/ollama-monitor/ollama-monitor-gui.log` |
| config (optional) | `~/Library/Application Support/ollama-monitor/config.toml` | `~/.config/ollama-monitor/config.toml` |
| desktop settings | `~/Library/Application Support/ollama-monitor/gui-settings.json` | `~/.config/ollama-monitor/gui-settings.json` |

On Linux the two directories follow `XDG_DATA_HOME` and `XDG_CONFIG_HOME` when those are set to absolute paths.

The log stays in the data directory whatever `--db` and `--config` say. It's appended to and never rotated, so clear it out now and then while the monitor isn't running. Set `OLLAMA_MONITOR_LOG=ollama_monitor=debug` (or `=trace`) for more detail from the monitor itself; `trace` includes the raw `powermetrics` or `nvidia-smi` output. A bare `debug` or `trace` also turns on the HTTP libraries' logging, which is noisy.

The database is plain SQLite; [ARCHITECTURE.md](ARCHITECTURE.md#persistence) describes the schema. For example, lifetime totals per model (on Ubuntu, `sudo apt install sqlite3` first and use the Linux path):

```sh
sqlite3 ~/Library/Application\ Support/ollama-monitor/usage.db \
  "SELECT model_id, COUNT(*), SUM(prompt_tokens), SUM(gen_tokens) FROM inference_records GROUP BY model_id"
```

and failed requests by who answered and with what status:

```sh
sqlite3 ~/Library/Application\ Support/ollama-monitor/usage.db \
  "SELECT source, status, COUNT(*) FROM failed_requests GROUP BY source, status"
```

## Troubleshooting

| symptom | check |
|---|---|
| exits at startup with `bind …: Address already in use` | Something else, often another ollama-monitor, holds the proxy port. Stop it or pick another `--proxy-listen`. |
| exits with `invalid --proxy-listen value` | Give an IP and port such as `127.0.0.1:11435`; host names like `localhost` aren't accepted. |
| header shows `server: ● unreachable` | Is Ollama running (`curl http://localhost:11434/api/version`)? The `err:` text after the status names the call that failed. |
| no requests appear | Clients are probably still talking to `:11434`; `curl http://localhost:11435/api/version` should answer through the proxy. Also check the header for `[PAUSED]`, and that the client uses an endpoint that's [recorded](#capture-accuracy). |
| red `failed (HTTP …)` rows | Ollama, or ollama.com for a `:cloud` model, turned the request down; 404, for example, means it doesn't know the model. The error message went to the client, which is where to read it: the monitor keeps only the status. |
| red `proxy (HTTP …)` rows | The proxy answered the request itself. 502 means it couldn't reach Ollama at `--ollama-url`, and the log says why (`upstream request failed`); 413 means an OpenAI-compatible request body was over the proxy's 64 MiB limit. |
| "Permission denied" on the log or database at startup | An earlier run under `sudo` left root-owned files. macOS: `sudo chown -R "$USER":staff ~/Library/Application\ Support/ollama-monitor`; Linux: `sudo chown -R "$USER": ~/.local/share/ollama-monitor`. |
| GPU, ANE or VRAM shows `n/a` | Expected for the first couple of seconds. After that, the log says `powermetrics exited` (macOS) if sudo wasn't available or powermetrics failed, `spawn macmon failed` (macOS) if macmon was configured but can't be run, or `spawn nvidia-smi failed` / `nvidia-smi exited` (Linux) if the NVIDIA driver isn't installed. Intel and AMD GPUs aren't read, so layers Ollama places on them (Vulkan, ROCm) don't show in the VRAM figure. Run with `OLLAMA_MONITOR_LOG=ollama_monitor=trace` to see the raw output. |
| sudo prompt fails (macOS) | Run `sudo -v` first, or use `--no-tui`. The desktop app never needs sudo. |
| the desktop app shows a red banner instead of the dashboard | The proxy port is taken (often by another ollama-monitor or the terminal app) or the database couldn't be opened; the banner says which. Free the port or fix the path, then click **Retry**. The app keeps running either way. |
| desktop app: GPU shows utilisation but ANE says `n/a` | The app never runs `powermetrics`. With `macmon` installed it shows ANE (and power/temps) from macmon; without macmon the ANE figure has no unprivileged source. |

## Development

```sh
cargo test
cargo fmt --all --check && cargo clippy --all-targets --locked -- -D warnings
cargo test screen_snapshot -- --nocapture         # print the dashboard at 120x36 and 160x44 from fixtures
cargo test live_ollama -- --ignored --nocapture   # render the dashboard with your local Ollama's models (read-only)
cargo test live_sysinfo -- --ignored --nocapture  # print one real CPU, memory and process sample (no sudo)
cargo test live_gpu -- --ignored --nocapture      # one real IOKit GPU reading (macOS, no sudo)
cargo test live_macmon -- --ignored --nocapture   # one real macmon reading (macOS, needs macmon installed)
```

The desktop UI has a mock harness for browser-side checks: `open src-tauri/ui-test/mock.html` loads the real `app.js` with stubbed Tauri APIs and fixed data (refresh it after UI edits; it never ships in the bundle). `cargo clippy` also covers `src-tauri`.

GitLab CI ([`.gitlab-ci.yml`](.gitlab-ci.yml)) is inherited from upstream and does not run on this fork; run the commands above, or add a workflow for your own CI. [ARCHITECTURE.md](ARCHITECTURE.md) covers the module layout, data flow and design decisions, including how the two front ends share one core ([Front ends](ARCHITECTURE.md#front-ends-terminal-and-desktop)).

Ollama-Monitor shares its dashboard with [LMS-Monitor](https://github.com/Ward-Software-Defined-Systems/LMS-Monitor), a sibling project for LM Studio.

## License

MIT, see [LICENSE](LICENSE).

Ollama-Monitor is an independent project, not affiliated with or endorsed by Ollama, Anthropic or Google.
