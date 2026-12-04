<p align="center">
  <img src="assets/banner.svg" alt="τέλεια — a minimal TUI coding agent" width="720">
</p>

<h1 align="center">τέλεια (teleia)</h1>

<p align="center">A terminal coding agent in one Rust binary: streaming chat, a tool-call loop, SQLite sessions, MCP and LSP servers.</p>

<p align="center">
  <a href="https://github.com/foolish-dev/teleia/actions/workflows/ci.yml"><img alt="ci" src="https://github.com/foolish-dev/teleia/actions/workflows/ci.yml/badge.svg?branch=dev"></a>
  <a href="LICENSE"><img alt="license: MIT" src="https://img.shields.io/badge/license-MIT-blue"></a>
</p>

<p align="center">
  <a href="https://buymeacoffee.com/cardoffoolm"><img src="assets/bmc-banner.svg" alt="Buy me a coffee — support τέλεια" width="320"></a>
</p>

teleia is a TUI coding agent for people who live in a terminal. It talks to a local
[ogre](https://github.com/foolish-dev/ogre) server (llama.cpp) by default, or to one of twenty cloud providers picked from the model name. The model calls tools
(read, write, edit, bash, grep, git and more) in a loop until it stops asking, with a per-call
permission gate. Every message is written to SQLite as it arrives, so a session survives a crash
or a restart. There is no daemon: one binary, `teleia`.

<p align="center">
  <img src="assets/screenshot.svg" alt="τέλεια TUI session" width="780">
</p>

## Features

- **Providers.** Local ogre (or Ollama) plus Anthropic, OpenAI, Google, xAI, DeepSeek, Mistral, Groq,
  OpenRouter, Cohere, Perplexity, Together, Fireworks, Cerebras, Hyperbolic, Nvidia, AI21,
  Anyscale, Lepton, DeepInfra and SambaNova. Claude models use Anthropic's native Messages API
  with prompt caching; the rest use the OpenAI-compatible `/chat/completions` endpoint. The
  `/model` dropdown lists 210 cloud models plus whatever the local server has installed.
- **39 built-in tools**, MCP tools and five `lsp_*` tools in one dispatch loop (up to 100 tool
  rounds per turn).
- **Permission modes.** PLAN (inspect only), BUILD (ask before every call) and AUTO (no prompts).
- **Sessions in SQLite.** Messages persist as they stream. Sessions can be resumed, named,
  loaded, deleted and compacted.
- **Context management.** A per-model token budget with automatic compaction at 85%, a
  `/context` breakdown, and per-result trimming of large tool output.
- **Vim-style editing.** Insert, Normal, Visual, Replace, Search and Command (`:`) modes.
- **Reasoning.** Reasoning models stream their thinking into a separate dimmed block. `/effort`
  sets the reasoning-effort tier.
- **Themes.** `tokyo-night` (default), `catppuccin`, `dracula`, plus `grogu`, a live palette
  written by the [grogu](https://github.com/foolish-dev/grogu) theming tool.
- **Ollama pre-flight.** With an Ollama endpoint, missing models are offered for `ollama pull`
  with a progress bar.
- **Self-update.** `teleia --self-update` downloads the latest release and checks it against
  `SHA256SUMS`. Startup also checks for a newer release and says so in the chat.
- **Small extras.** Desktop notifications when a turn finishes, clipboard copy and paste, mouse
  drag-select, a token counter, `/loop`, prompt templates, and a welcome banner that matches
  your OS.

## Install

Prebuilt binaries are published on
[GitHub Releases](https://github.com/foolish-dev/teleia/releases) for Linux (x86_64, aarch64,
armv7, i686, riscv64, ppc64le, s390x), macOS (Intel and Apple Silicon), Windows (x86_64, ARM64,
i686; MSVC, plus x86_64 MinGW) and FreeBSD x86_64.

```sh
# Linux / macOS: installs `teleia` into ~/.local/bin
curl -fsSL https://raw.githubusercontent.com/foolish-dev/teleia/dev/install.sh | sh
```

```powershell
# Windows (PowerShell): installs teleia.exe into %USERPROFILE%\.local\bin
irm https://raw.githubusercontent.com/foolish-dev/teleia/dev/install.ps1 | iex
```

```sh
# from source, any platform with Rust
cargo install --git https://github.com/foolish-dev/teleia teleia-cli
```

The installers pick the release asset for your platform and verify it against the release's
`SHA256SUMS`. If no prebuilt exists for your platform they build from source with cargo. They
also add the install directory to your PATH if it is missing.

Installer options (environment variables; on Windows set `$env:NAME = 'value'` first):

| Variable | Default | Effect |
| --- | --- | --- |
| `PREFIX` | `~/.local/bin` | install directory |
| `TAG` | `latest` | release tag to install |
| `FROM_SOURCE=1` | off | skip the prebuilt and build with cargo |
| `BRANCH` | `dev` | branch for a source build |
| `NO_PATH=1` | off | don't edit shell rc / user PATH |
| `NO_OLLAMA_HINT=1` | off | skip the post-install hint |
| `AUTO_INSTALL=1` | off | install rustup without asking if cargo is missing |
| `NO_AUTO_INSTALL=1` | off | never offer to install rustup |

To upgrade later, run `teleia --self-update`.

## Quick start

```sh
# local ogre (127.0.0.1:11435), default model hf.co/FoolDev/Thanatos-27B-HERETIC:Q4_K_M
teleia

# a cloud model: uses $ANTHROPIC_API_KEY, or asks for the key and saves it
teleia --model claude-sonnet-4-6

# resume the previous session
teleia --resume
```

Inside the TUI, type a request and press `Enter`. `/help` lists the slash commands.
`Shift+Tab` cycles the permission mode.

## Command-line flags

| Flag | Description |
| --- | --- |
| `--model NAME` | Model to use. Without it, teleia restores the last-used model, else the default. |
| `--base-url URL` | Override the provider endpoint picked from the model name. Local models go to ogre at `http://127.0.0.1:11435/v1`; pass `http://127.0.0.1:11434/v1` for Ollama. |
| `--api-key KEY` | API key for a cloud provider. Overrides the env var and the saved key. |
| `--theme NAME` | `tokyo-night`, `catppuccin`, `dracula` or `grogu`. |
| `--no-pull` | Skip the Ollama pre-flight that pulls missing models. |
| `--pull-yes`, `-y`, `--yes` | Pull missing models without asking. |
| `--plan` | Start in PLAN mode. |
| `--auto` | Start in AUTO mode. Conflicts with `--plan`. |
| `--resume`, `-r`, `--continue` | Resume the most recent session. |
| `--self-update`, `--upgrade` | Download, verify and install the latest release, then exit. |
| `--version`, `--help` | Standard clap flags. |

## Providers and models

The model name selects the provider:

1. A `[llms.NAME]` entry in the config file whose name equals the model wins.
2. An explicit `provider:model` selector (for example `groq:llama-3.3-70b-versatile`) routes to
   that provider. The prefix is stripped before the request is sent.
3. Any other name containing `:` is an Ollama `family:tag` (`gpt-oss:20b`, `deepseek-r1:8b`)
   and stays local.
4. An untagged name is matched by prefix against the table below.
5. Everything else goes to the local ogre server.

| Prefix (untagged names) | Provider | Key env var |
| --- | --- | --- |
| `claude-` | Anthropic | `ANTHROPIC_API_KEY` |
| `gpt-`, `o1`, `o3`, `o4` | OpenAI | `OPENAI_API_KEY` |
| `gemini-` | Google | `GEMINI_API_KEY` |
| `grok-` | xAI | `XAI_API_KEY` |
| `deepseek-` | DeepSeek | `DEEPSEEK_API_KEY` |
| `mistral-`, `codestral-`, `open-codestral-`, `ministral-`, `pixtral-`, `magistral-`, `devstral-`, `voxtral-`, `mathstral-`, `open-mistral-`, `open-mixtral-` | Mistral | `MISTRAL_API_KEY` |
| `command-` | Cohere | `COHERE_API_KEY` |
| `sonar` | Perplexity | `PERPLEXITY_API_KEY` |
| `jamba-` | AI21 | `AI21_API_KEY` |
| selector only: `groq:` | Groq | `GROQ_API_KEY` |
| selector only: `openrouter:` | OpenRouter | `OPENROUTER_API_KEY` |
| selector only: `together:` | Together | `TOGETHER_API_KEY` |
| selector only: `fireworks:` | Fireworks | `FIREWORKS_API_KEY` |
| selector only: `cerebras:` | Cerebras | `CEREBRAS_API_KEY` |
| selector only: `hyperbolic:` | Hyperbolic | `HYPERBOLIC_API_KEY` |
| selector only: `nvidia:` | Nvidia | `NVIDIA_API_KEY` |
| selector only: `anyscale:` | Anyscale | `ANYSCALE_API_KEY` |
| selector only: `lepton:` | Lepton | `LEPTON_API_KEY` |
| selector only: `deepinfra:` | DeepInfra | `DEEPINFRA_API_KEY` |
| selector only: `sambanova:` | SambaNova | `SAMBANOVA_API_KEY` |

Selectors are case-insensitive. `mistral:` is special because `mistral` is also an Ollama
family: `mistral:mistral-large-latest` goes to Mistral's API, while `mistral:7b` stays local.

**API keys.** Resolution order is `--api-key`, then the provider env var, then a key saved by
teleia. When a cloud model has no key and stdin is a terminal, teleia asks for it with hidden
input and saves it in its SQLite store under `api_key:<ENV_VAR>`. `/keys` shows which providers
have a key. `/key PROVIDER` enters or replaces one. Switching to a cloud model with `/model`
also opens the key prompt; `Enter` on an empty prompt keeps the saved key.

**Ollama pre-flight.** When the endpoint looks like Ollama (`11434` or `ollama` in the URL),
teleia checks that the active model and its two default models
(`hf.co/FoolDev/Thanatos-27B-HERETIC:Q4_K_M`, `hf.co/FoolDev/Janus-35B-HERETIC:latest`) are
cached. It offers to pull any that are missing. A "no" is remembered for those models;
`--pull-yes` overrides it. Non-interactive stdin counts as "yes".

ogre (the default, `:11435` or `ogre` in the URL) has no registry pull. If the active model is
not in its store, teleia prints how to add it (`ogre pull <hf-repo> <file.gguf>`). ogre resolves
`hf.co/FoolDev/Thanatos-27B-HERETIC:Q4_K_M` to the store file
`hf.co_FoolDev_Thanatos-27B-HERETIC.gguf` (tag dropped, `/` → `_`).

## Permission modes

`Shift+Tab` cycles PLAN → BUILD → AUTO. The mode persists across launches.

| Mode | Behaviour | Set with |
| --- | --- | --- |
| PLAN | Read-only built-ins run unprompted: file reads, `list`/`glob`/`grep`/`tree`, metadata, `diff`, `sha256`, the `lsp_*` queries, and `git status`/`diff`/`log` when no path looks like a flag. `fetch`, `web_search`, `env`, `lint`, `typecheck` and `test` ask first. Every other built-in and every MCP tool is blocked. | `/plan`, `:plan`, `--plan` |
| BUILD (default) | Every tool call asks: `y`/`Enter` allow, `n`/`Esc` deny, `a` allow all. | `/build`, `/ask`, `:build` |
| AUTO | Every tool call runs without asking. | `/auto`, `:auto`, `--auto` |

`a` in BUILD switches the session to AUTO. In PLAN, `a` approves only the current call.

## Slash commands

Commands autocomplete as you type; `Tab` accepts.

| Command | Description |
| --- | --- |
| `/model [NAME]` | Show or switch the model. |
| `/effort [off\|low\|medium\|high\|xhigh\|max\|leetcode]` | Reasoning effort, sent as `reasoning_effort`. `xhigh` and `leetcode` go on the wire as `max`. |
| `/key PROVIDER`, `/keys` | Enter a provider key; list key status. |
| `/plan`, `/build` (`/ask`), `/auto` | Permission mode. |
| `/context [N\|off]` | Show the token breakdown, or set or clear the compaction budget. |
| `/compact` | Summarize the conversation into a fresh session. The old one becomes `prev`. |
| `/autocompact [on\|off]` | Compact and retry automatically on overflow. On by default. |
| `/loop N PROMPT` | Submit `PROMPT` N times (1 to 100). |
| `/prompt [NAME]` | Insert a template: `review`, `debug`, `explain`, `refactor`, `test`, `docs`, `security`, `perf`, `commit`, `plan`. |
| `/save NAME`, `/load NAME` | Name the current session; load a named one. |
| `/delete NAME` (`/rm`) | Delete a name, and the transcript once no name points at it. |
| `/list` | List session names. |
| `/reset` | Start a new session. The old one becomes `prev`. |
| `/clear` | Clear the scrollback (the session is kept). |
| `/show` (`/info`) | Session id, model and names. |
| `/tools`, `/mcps`, `/lsps` | Tool inventory, MCP servers, LSP servers. |
| `/mcps enable\|disable NAME` | Show or hide one MCP server's tools. Persisted. |
| `/theme [NAME]` | Show or switch the theme. |
| `/thinking [on\|off]` | Show or hide the reasoning stream (also `Ctrl+T`). |
| `/notify [on\|off]` | Desktop notifications. |
| `/transparent [on\|off]` | Use the terminal background instead of the theme's. |
| `/copy` | Copy the last assistant reply. |
| `/cd PATH`, `/pwd` | Change or show the working directory. |
| `/update` | Show the result of the startup release check. |
| `/version`, `/help`, `/quit` (`/exit`) | |

## Keys and modes

The status bar and the input border show the active mode.

**Insert** (default)

| Key | Action |
| --- | --- |
| `Enter` | Submit. |
| `Tab` | Accept the menu item or ghost suggestion. |
| `Shift+Tab` | Cycle the permission mode. |
| `Esc` | Close the menu, then clear the selection, then go to Normal. |
| `Up` / `Down` | Menu navigation, input history, or scroll by one line. |
| `PageUp` / `PageDown` | Scroll 5 lines. |
| `Ctrl+A` / `Ctrl+E`, `Home` / `End` | Line start / end. |
| `Ctrl+U` / `Ctrl+W` | Clear input / delete word before cursor. |
| `Ctrl+T` | Toggle the reasoning stream (any mode). |
| `Ctrl+C` | Clear the input; quit when it is already empty. |

**While a turn streams**, `Esc` or `Ctrl+C` interrupts it. You can keep typing, but `Enter` is ignored
until the turn ends.

**Normal** (`Esc`)

| Key | Action |
| --- | --- |
| `i` `a` `I` `A` | Back to Insert. |
| `h` `l` `w` `b` `e` `0` `$` | Cursor motions in the input. |
| `x` `X` `D` `dd` `r<c>` `R` | Edit the input; `R` enters Replace mode. |
| `u` / `Ctrl+R` | Undo / redo input edits. |
| `j` `k` | Scroll 1 line. `Ctrl+D` / `Ctrl+U` scroll 12. |
| `gg` / `G` | Oldest / newest; `G` resumes following the output. |
| `/` `n` `N` `*` `#` | Search the scrollback. |
| `v` / `V` / `Ctrl+V` | Visual mode: charwise, linewise, blockwise. |
| `y` | Copy the last assistant reply. |
| `:` | Command mode. |

**Visual**: `h` `j` `k` `l`, `0`, `$` move the selection; `y` copies it; `Esc` cancels.

**Command** (`:`): vim-style aliases for the slash commands, for example `:q`, `:w NAME`, `:e NAME`,
`:ls`, `:bd NAME`, `:enew`, `:colo NAME`, `:cd`. Commands with no slash equivalent are `:!CMD`
(run a shell command and show the output), `:r FILE` (show a file in the chat) and `:noh`
(clear highlights). A trailing `!` is ignored.

**Mouse**: drag in the chat to select and copy; middle-click pastes; the wheel scrolls 3 lines.
Copying tries `wl-copy` on Wayland, otherwise the system clipboard via `arboard`, then tmux, then
OSC 52.

## Tools

The model sees each tool's JSON schema. `/tools` lists the live set.

| Group | Tools |
| --- | --- |
| Files | `read` `write` `edit` `multi_edit` `apply_patch` `rm` `cp` `mv` `mkdir` `touch` `symlink` `stat` `du` `realpath` |
| Search and listing | `list` `glob` `grep` `tree` `diff` `which` `wc` `head` `tail` |
| Code | `lint` `format` `typecheck` `test` (the toolchain is chosen by file extension: cargo, ruff/flake8, pytest, eslint, npm, go, shellcheck) |
| Git | `git` with `status`, `diff`, `log`, `add`, `commit` |
| Data | `json` `replace` `base64` `hexdump` `sha256` |
| System and web | `bash` `env` `date` `fetch` `web_search` |
| Session | `todo_write` |

Notes:

- `edit` replaces a unique substring and fails if the match is not unique, unless `replace_all` is set.
- `bash` runs `bash -lc` and is killed after 120 s by default (`TELEIA_BASH_TIMEOUT_SECS`).
- `fetch` is an HTTP GET with a 10 s timeout and a 1 MiB cap. `web_search` uses DuckDuckGo and
  needs no key.
- Tool output longer than 12,000 characters is trimmed (head and tail kept) in the model's copy.
  The TUI still shows all of it.

The same tools are available outside the TUI through `teleia-tools-bin`:
`teleia-tools-bin defs` prints the definitions as JSON, and `teleia-tools-bin run NAME` reads
JSON arguments on stdin.

## Sessions

The store is a SQLite file, created readable by its owner only:

| OS | Path |
| --- | --- |
| Linux and others | `$HOME/.local/share/teleia/teleia.sqlite` |
| macOS | `~/Library/Application Support/teleia/teleia.sqlite` |
| Windows | `%APPDATA%\teleia\teleia.sqlite` |

`$XDG_DATA_HOME/teleia/teleia.sqlite` takes precedence on every OS when `XDG_DATA_HOME` is set.

- Each launch's session is named `last` and gets a timestamp name `s-YYYY-MM-DD-HHMMSS`.
  `/reset` and `/compact` move `last` to `prev`, so `/load prev` reaches the previous session.
- Sessions that never got past the system prompt are removed at startup.
- Preferences persist in the same store: model, theme, permission mode, reasoning effort,
  notification, transparency and thinking toggles, context budget, disabled MCP servers, saved
  API keys, and the last 500 inputs for `Up`/`Down` recall.

**Context budget.** teleia estimates the tokens sent per turn and compacts before a turn passes
85% of the budget. For ogre or Ollama it reads the model's `num_ctx` from `/api/show`. If it can't, it uses 262,144 for
Qwen/Janus/Thanatos models and 32,768 for other local models. Hosted models have no default budget, except
`fable`/`mythos` models, which get 1,000,000. Provider context-overflow errors are caught, and
with `/autocompact on` the turn compacts and retries. `/context N` sets the budget; `/context off`
turns it off.

## Configuration

Optional file: `$XDG_CONFIG_HOME/teleia/config.toml`, otherwise `~/.config/teleia/config.toml`
on Linux, `~/Library/Application Support/teleia/config.toml` on macOS and
`%APPDATA%\teleia\config.toml` on Windows. A parse error prints a warning and teleia starts
with an empty config.

```toml
# A custom OpenAI-compatible endpoint, selected with --model my-llama or /model my-llama.
[llms.my-llama]
base_url    = "https://api.groq.com/openai/v1"
api_key_env = "GROQ_API_KEY"   # or: api_key = "..."

# An MCP server, spawned at startup. `env` applies to this child only.
[mcps.filesystem]
command = "npx"
args    = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]

[mcps.filesystem.env]
EXAMPLE_VAR = "value"

# An LSP server. With root_patterns set, it starts only if a matching file
# (shell globs allowed) exists in the launch directory or one of its parents.
[lsps.rust]
command       = "rust-analyzer"
args          = []
root_patterns = ["Cargo.toml"]
```

| Table | Keys |
| --- | --- |
| `[llms.NAME]` | `base_url` (required), `api_key_env`, `api_key` |
| `[mcps.NAME]` | `command` (required), `args`, `env` |
| `[lsps.NAME]` | `command` (required), `args`, `root_patterns` |

**MCP.** teleia speaks newline-delimited JSON-RPC over stdio (protocol `2024-11-05`):
`initialize`, `tools/list`, `tools/call`, `resources/list` and `resources/read`. Server tools join
the built-ins. If any server lists resources, a `mcp_read_resource` tool is added. A server that
fails to start is reported in `/mcps` and does not stop startup.

**LSP.** Each server gets `initialize` / `initialized`. Five tools reach the model:
`lsp_diagnostics`, `lsp_hover`, `lsp_definition`, `lsp_references` and `lsp_symbols`. Positions
are 1-based. Requests time out after 30 s.

### Environment variables

| Variable | Default | Effect |
| --- | --- | --- |
| `TELEIA_BASH_TIMEOUT_SECS` | `120` | Timeout for the `bash` tool and `:!CMD`. |
| `TELEIA_MCP_TIMEOUT_SECS` | `600` | Timeout for one MCP `tools/call` or `resources/read`. |
| `TELEIA_INHERIT_PROVIDER_KEYS` | unset | When non-empty, child processes keep the provider API key variables (see Security). |
| `TELEIA_TRANSPARENT` | unset | `1`, `on` or `true` turns on transparency when no saved preference exists. |
| `XDG_DATA_HOME`, `XDG_CONFIG_HOME` | | Override the store and config locations. |
| `RUST_LOG` | | `tracing` log filter; logs go to stderr. |
| provider key variables | | See [Providers and models](#providers-and-models). |

### grogu theming

[grogu](https://github.com/foolish-dev/grogu) writes a palette into teleia's store
(`grogu_palette`) and sends `SIGUSR1` to repaint a running teleia (Unix only). `/theme grogu`
switches back to that palette after you try a built-in theme. A palette must have the ten core
colours (`bg`, `bg_hl`, `fg`, `dim`, `red`, `green`, `yellow`, `blue`, `purple`, `cyan`). The ten
extended colours are optional and fall back to the nearest core colour. Compositor and terminal
setup for a floating, translucent teleia window is in [docs/RICE.md](docs/RICE.md).

## Security

teleia runs commands and edits files on the model's behalf, as your user. There is no sandbox.

- BUILD mode asks before every tool call; AUTO asks for none. In PLAN mode, MCP tools are always
  blocked, because a server can give any tool a harmless-sounding name.
- Every process teleia spawns for a tool (`bash`, `cargo`, `git` and others) has the provider
  API key variables in the table above removed from its environment. This prevents accidental
  leaks, for example a repository's `build.rs` reading `ANTHROPIC_API_KEY`. It does not stop
  hostile code, which can still read teleia's own environment or your files.
  `TELEIA_INHERIT_PROVIDER_KEYS=1` turns this off.
- Saved API keys are stored in plain text in the SQLite store, which is created owner-only.
- `git` tool calls pass paths after `--`, so a path cannot be read as an option.

## Layout

```text
crates/
  teleia-cli        the `teleia` binary: TUI, MCP client, LSP client, config, self-update
  teleia-agent      turn loop, permission gate, compaction, system prompt
  teleia-llm        streaming clients (OpenAI-compatible + Anthropic), provider routing, Ollama pull
  teleia-tools      the 39 built-in tools and their dispatcher
  teleia-tools-bin  the same tools as a stdin/stdout CLI
  teleia-store      SQLite sessions, names, preferences, input history
Karpathy.md         coding guidelines appended to the system prompt
install.sh, install.ps1
```

## Development

CI runs on Linux, macOS and Windows with stable Rust (`rust-toolchain.toml`) and
`RUSTFLAGS=-D warnings`:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo build --all-targets --locked
cargo test --all-targets --locked
```

Run from a clone with `cargo run --release`. Pushing a `v*` tag builds the release binaries
and `SHA256SUMS` and publishes a GitHub release (`.github/workflows/release.yml`).

## License

MIT. See [LICENSE](LICENSE).

`Karpathy.md` is vendored from
[multica-ai/andrej-karpathy-skills](https://github.com/multica-ai/andrej-karpathy-skills).
