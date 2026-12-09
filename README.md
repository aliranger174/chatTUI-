# chatTUI

`chatTUI` is a small, fast terminal chat client for OpenAI, Anthropic, Google
Gemini, and any custom OpenAI-compatible endpoint you add yourself. It is built
in Rust and designed for people who prefer a focused keyboard workflow over a
browser window.

The app uses `ratatui` for the interface, `crossterm` for terminal input,
`tokio` for asynchronous work, and `reqwest` for native SSE streaming.

## What You Get

- Live responses as the selected model generates them
- An always-on composer with a `Working` / `Thinking` status row while streaming
- Scrollable conversation view
- Automatic context compaction, `/compact [focus]`, and a bottom context usage indicator
- Local conversation history saved as JSON
- History drawer for returning to previous chats
- Three built-in providers — OpenAI, Anthropic, Google Gemini
- Custom OpenAI-compatible endpoints (Ollama, Groq, OpenRouter, …) configured
  directly in `config.json` with your own base URL and key
- `/model` picker that lists the models the API actually offers (`GET /models`)
  and marks the active one
- Automatic fallback: if a model rejects the request or is at high demand,
  chatTUI switches to another available model and announces the switch
- Markdown-friendly response output with shaded code boxes
- Copy any code block from a response to the clipboard (`ctrl+g` or `/code`)
- Animated reasoning view for thinking models
  (see [Reasoning Models](#reasoning-models))
- Configurable reasoning effort for supported models (`auto`, `off`, `low`,
  `medium`, `high`)
- A single native Rust binary with no Python or OpenAI SDK dependency

## Before You Start

You need:

- Rust and Cargo from [rustup.rs](https://rustup.rs/)
- An API key for at least one provider: [OpenAI](https://platform.openai.com/),
  [Anthropic](https://www.anthropic.com/), [Google Gemini](https://ai.google.dev/),
  or any OpenAI-compatible gateway (e.g. Groq, OpenRouter, a local Ollama)

Check your Rust installation:

```bash
rustc --version
cargo --version
```

## Install

Clone the repository and enter the project directory:

```bash
git clone https://github.com/AmirRanger149/chatTUI.git
cd chatTUI
```

Build the optimized release binary:

```bash
cargo build --release
```

Or run directly while developing:

```bash
cargo run
```

The optimized binary lands at `target/release/chat-tui`.

## Command-Line Flags

```text
chat-tui [--sandbox <dir>] [--help]
```

| Flag | Action |
| --- | --- |
| `--sandbox <dir>` | Set the agent target directory — the root the file tools are confined to. Required before the agent can read or write anything |
| `--target <dir>` | Alias for `--sandbox` |
| `--workspace <dir>` | Alias for `--sandbox` |
| `--help`, `-h` | Print the flag list and exit |

The directory must already exist. An unknown flag is an error, not a silent
no-op. This is the same setting as `sandbox.workspace_root` in `config.json`,
and you can show or change it at any time from inside the app with
`/sandbox <dir>`.

```bash
# Run the agent against a specific project
./target/release/chat-tui --sandbox ~/code/my-project
```

## Configuration (`config.json`)

`chatTUI` looks for `config.json` in the application directory or the current working directory.

There are two kinds of providers:

- **The 3 main providers** — `openai`, `anthropic`, `gemini` — are built in.
  You only set their API keys.
- **Custom providers** — any other OpenAI-compatible endpoint — are defined by
  you under `custom_providers`, with the base URL and API key right in
  `config.json`.

### Full & Complete `config.json` Template

Create a `config.json` file in your root folder:

```json
{
  "openai_api_key": "sk-openai-your-key-here",
  "anthropic_api_key": "sk-ant-your-key-here",
  "gemini_api_key": "AIza-your-key-here",
  "custom_providers": [
    {
      "id": "groq",
      "name": "Groq",
      "base_url": "https://api.groq.com/openai/v1",
      "api_key": "gsk-your-groq-key-here",
      "model": "your-model-id"
    },
    {
      "id": "ollama",
      "name": "Ollama (local)",
      "base_url": "http://127.0.0.1:11434/v1"
    }
  ],
  "provider": "groq",
  "temperature": 0.7,
  "reasoning_effort": "auto",
  "bash_timeout": "5:00"
}
```

### The 3 Main Providers

Each of these only needs a key — the endpoints and default models are built in.

**For OpenAI:**
```json
{
  "provider": "openai",
  "openai_api_key": "sk-openai-your-key-here"
}
```

**For Anthropic:**
```json
{
  "provider": "anthropic",
  "anthropic_api_key": "sk-ant-your-key-here"
}
```

**For Gemini:**
```json
{
  "provider": "gemini",
  "gemini_api_key": "AIza-your-key-here"
}
```

### Custom Providers (`custom_providers`)

Any OpenAI-compatible API can be added under `custom_providers`. Each entry is
a `POST /chat/completions` endpoint with your base URL and key:

| Field | Description |
| --- | --- |
| `id` | Unique id used with `/provider <id>` and the `provider` field (lowercase recommended) |
| `name` | Optional display name (defaults to the id) |
| `base_url` | OpenAI-compatible base URL, e.g. `https://api.groq.com/openai/v1` |
| `api_key` | API key; the `{ID}_API_KEY` environment variable is the fallback |
| `model` | Optional default model; when omitted, chatTUI picks one from the endpoint's live model list (a `free/` model first) |

**Example — one custom provider:**
```json
{
  "custom_providers": [
    {
      "id": "ollama",
      "name": "Ollama (local)",
      "base_url": "http://127.0.0.1:11434/v1",
      "model": "your-model-id"
    }
  ],
  "provider": "ollama"
}
```

**Example — several custom providers side by side:**
```json
{
  "custom_providers": [
    {
      "id": "groq",
      "name": "Groq",
      "base_url": "https://api.groq.com/openai/v1",
      "api_key": "gsk-your-groq-key-here",
      "model": "your-model-id"
    },
    {
      "id": "ollama",
      "name": "Ollama (local)",
      "base_url": "http://127.0.0.1:11434/v1",
      "model": "your-model-id"
    },
    {
      "id": "openrouter",
      "name": "OpenRouter",
      "base_url": "https://openrouter.ai/api/v1",
      "api_key": "sk-or-your-openrouter-key-here"
    }
  ]
}
```

Switch between all providers with the `/provider` popup (custom entries are
marked `· custom`) or directly with `/provider openai|anthropic|gemini|<custom-id>`.

> **Note:** If only one provider has an API key in `config.json`, chatTUI will
> automatically set that provider as the active default on startup. If several
> keys are present, the first provider in the list that has a key (OpenAI,
> Anthropic, Gemini, then your custom providers in file order) is selected by
> default and you can switch between them anytime using the `/provider`
> command — or set `provider` explicitly.

### Configuration Fields

| Field | Description | Default |
| --- | --- | --- |
| `openai_api_key` | API key for OpenAI | `None` (or `OPENAI_API_KEY` env) |
| `anthropic_api_key` | API key for Anthropic | `None` (or `ANTHROPIC_API_KEY` env) |
| `gemini_api_key` | API key for Google Gemini | `None` (or `GEMINI_API_KEY` env) |
| `custom_providers` | Your own OpenAI-compatible endpoints (see table above) | `[]` |
| `provider` | Active provider id (`openai`, `anthropic`, `gemini`, or a custom id) | First provider with a key |
| `temperature` | Sampling temperature for responses | `0.7` |
| `reasoning_effort` | Requested reasoning level: `auto`, `off`, `low`, `medium`, or `high`. Provider and model support varies | `auto` |
| `model` | Optional model name override for the active provider | Provider default |
| `base_url` | Optional endpoint override for the active provider | Provider default |
| `connect_timeout_secs` | Max seconds to wait while establishing an API connection | `15` |
| `idle_timeout_secs` | Max seconds without meaningful model output (answer text or tool-call data); keep-alive chunks do not reset it. This is *not* a cap on total generation time | `90` |
| `context_window` | Global context window in tokens; `/context <tokens>` sets and saves it, overriding model-specific limits | Unset |
| `context.model_windows` | Exact `provider/model` keys mapped to context sizes in tokens; overrides the built-in or assumed limit | `{}` |
| `agent.max_rounds` | Backstop ceiling for agent tool rounds. A safety net only — healthy runs keep going as long as they make progress; broken loops are stopped earlier by the stagnation and consecutive-failure guards | `50` |
| `sandbox.enabled` | Master switch for agent tool execution | `true` |
| `sandbox.workspace_root` | Agent target directory. Empty means unset — it never defaults to the current directory or the crate. Same as `--sandbox <dir>` | `""` |
| `sandbox.permission_mode` | `read-only`, `workspace-write`, `ask-before-write`, `ask-before-shell` or `full-auto`. An unknown value fails closed to `read-only` and says so in the transcript. Set `ask-before-shell` explicitly to require shell approval | derived from the two legacy flags below (`true`/`true` defaults to `full-auto`) |
| `sandbox.auto_approve` | Legacy flag, consulted only when `permission_mode` is unset | `true` |
| `sandbox.allow_shell` | Master switch for the `bash` tool (also a legacy flag when `permission_mode` is unset) | `true` |
| `bash_timeout` | Hard timeout for `bash`, as a string in `M:SS` format. The command's process group is killed on expiry | `"5:00"` |
| `sandbox.shell_timeout_secs` | Legacy timeout in seconds; used only when `bash_timeout` is absent. Clamped to at least 1 second | `300` |
| `sandbox.os_isolation` | `auto` (confine when the Linux kernel supports it, warn honestly otherwise), `require` (refuse to run `bash` when unavailable) or `off` | `auto` |
| `sandbox.extra_sensitive_names` | Extra file names appended to the built-in sensitive-file policy. An entry starting with `.` matches any name ending with it; anything else must equal the name (case-insensitively) | `[]` |

### Bash timeout

Set the top-level `bash_timeout` in `config.json` using minutes and two-digit
seconds, for example:

```json
{ "bash_timeout": "0:30" }
```

`"0:30"` means 30 seconds, `"2:30"` means 2 minutes 30 seconds, and
`"5:00"` is the default. Seconds must be between `00` and `59`, and the
total must be at least one second; invalid values cause a configuration error.
Existing `sandbox.shell_timeout_secs` settings continue to work. If both are
present, `bash_timeout` takes precedence. This is a **hard runtime limit**,
not an inactivity timer: the command is stopped even if it is producing output.

> **Retries & timeouts.** Transient failures (network errors, timeouts,
> HTTP 408/429/5xx) retry the *same* model up to three times with
> exponential backoff — announced in the transcript and shown as an animated
> `Retrying in …s` countdown above the composer — before falling back to
> another model as described below. New retry/fallback attempts stop after
> five minutes without an answer. Model-specific failures (missing or
> overloaded models) skip straight to model fallback. A stream has no
> fixed total duration, but must produce answer text or tool-call progress
> within the configured idle timeout; keep-alives alone do not count. A lone
> malformed SSE line from a gateway no longer kills the stream. Oversized
> responses and requests are rejected rather than accumulated without bound.

> **Endpoints & models.** Each provider's endpoint/model can be overridden
> with `{ID}_BASE_URL` / `{ID}_MODEL` environment variables (e.g.
> `ANTHROPIC_BASE_URL`, `GEMINI_MODEL`, `GROQ_BASE_URL`) — this works for
> custom providers too.

### Environment Variables (Alternative)

You can also export environment variables instead of creating a `config.json`:

```bash
# The 3 main providers
export OPENAI_API_KEY="sk-..."
export ANTHROPIC_API_KEY="sk-ant-..."
export GEMINI_API_KEY="AIza..."

# Custom providers: {ID}_API_KEY, built from the uppercased id
export GROQ_API_KEY="gsk-..."
export OPENROUTER_API_KEY="sk-or-..."

# Optional endpoint/model overrides for any provider
export GROQ_BASE_URL="https://api.groq.com/openai/v1"
export GEMINI_MODEL="your-model-id"

cargo run --release
```

## Using chatTUI

The composer is always focused — just start typing and press `Enter` to send.

### Keyboard

| Key | Action |
| --- | --- |
| `Enter` | Send the message (inside a popup: open / apply the highlighted entry) |
| `Shift+Enter` / `Alt+Enter` | Newline in the composer |
| `Esc` | Close a popup, then interrupt a running stream, then clear the composer |
| `Ctrl+H` | Conversation history |
| `Ctrl+T` | Inspect tool activity — write/edit diffs, shell commands, web requests and results |
| `Ctrl+G` | Browse and copy code blocks |
| `Ctrl+R` | Show / hide model reasoning |
| `PgUp` / `PgDn` | Scroll the transcript (inside a popup: page through the list) |
| `Up` / `Down` | Recall previous prompts (inside a popup or the slash palette: move the selection) |
| `←` / `→` | Move the cursor one letter |
| `Ctrl+←` / `Ctrl+→`, `Alt+B` / `Alt+F` | Jump a whole word |
| `Home` / `End` | Jump to the start / end of the composer |
| `Ctrl+U` | Clear the composer |
| `Tab` | Complete the highlighted slash command |
| `y` / `n` | Approve / decline the tool call the agent is paused on |
| `d` | Delete the highlighted conversation (history popup) |
| `r` or `R` | Re-fetch the model list (model picker) |
| `?` | Keyboard shortcuts (only while the composer is empty) |
| `Ctrl+C` ×2 | Quit (waits for an in-flight tool to stop and record its outcome) |

### Slash commands

| Command | Action |
| --- | --- |
| `/help` | Show keyboard shortcuts |
| `/new` | Start a new conversation |
| `/compact [focus]` | Summarize older context, retaining the latest user request and recent tool rounds and all saved history |
| `/context [tokens]` | Show context usage, or set and save the global token window in `config.json` |
| `/history` | Browse saved conversations |
| `/code` | Browse and copy code blocks |
| `/model` | Pick a model from the API's live list (`/model <id>` sets one directly) |
| `/effort` | Choose reasoning effort (`auto`, `off`, `low`, `medium`, `high`); `/effort <level>` sets one directly |
| `/provider` | Select API provider (`/provider <name>` sets one directly) |
| `/agent` | Toggle agent mode (file, shell, and any enabled web tools) |
| `/web` | Toggle agent web tools for this run (off at startup) |
| `/network` | Toggle shell network access for this run (on at startup) |
| `/approve` | Toggle tool approval — `/approve auto` or `/approve manual` |
| `/sandbox` | Show the agent target directory and security settings; `/sandbox <path>` sets it |
| `/quit` | Exit chatTUI |

Type `/` to open the command palette, then `Tab` to complete.

### Clipboard

`ctrl+g` / `/code` copies through your system clipboard when a clipboard tool
is available — `pbcopy` on macOS, `clip` on Windows, `wl-copy` / `xclip` /
`xsel` on Linux — so the copy is verified. Otherwise chatTUI falls back to the
terminal's OSC 52 sequence (with tmux/screen passthrough, and automatically
over SSH), which is best-effort: if pasting comes up empty, install `wl-copy`
(Wayland) or `xclip` (X11), or enable OSC 52 clipboard support in your
terminal.

## Reasoning Models

Set `reasoning_effort` in `config.json` to `auto`, `off`, `low`, `medium`, or
`high`. `auto` leaves the provider's default behavior unchanged. The selected
level is included in each request, including agent follow-up requests, and is
shown with the active model at the bottom left of the app. It is a request
control, separate from the `Ctrl+R` reasoning display below. Use `/effort` to
open the effort picker, or `/effort <level>` to set a level directly for the
current run. Runtime changes do not write back to `config.json`.

The built-in adapters translate levels to their native request fields.
Gemini 2.5 Flash/Pro use thinking token budgets, while Gemini 3+ uses
`thinkingLevel`; Gemini 2.5 Pro cannot disable reasoning, and Gemini 3+'s
`off` maps to its lowest `minimal` level. Anthropic effort
levels use adaptive thinking on known Claude 4.5/4.6 model IDs; unknown or
older models report that explicit effort is unsupported. OpenAI-compatible
custom endpoints may not support the optional `reasoning_effort` field and
can reject it; `auto` omits that field.

Some models expose their private chain of thought by wrapping it in
`<think> … </think>` before the actual answer (others stream it in a
`reasoning_content` field). chatTUI understands both shapes and gives them
their own animated treatment instead of dumping raw tags into the transcript.

**While the model is thinking**, the status row above the composer turns into a
shimmering indicator with a live preview of the thought being written:

```text
✻ Thinking (7s • esc to interrupt)  comparing the two approaches
```

The transcript shows the reasoning as a dim, italic block behind a `┃` rule,
kept to the last few lines so it never pushes the answer off screen.

**Once the answer starts**, the block collapses into a single quiet summary line:

```text
✻ Thought for 84 words  ▸ ctrl+r
```

Press `Ctrl+R` at any time to expand or collapse completed reasoning blocks.

Press `Esc` during thinking to stop generation and finish the reasoning block.
It collapses by default; `Ctrl+R` can reveal the retained reasoning. Any answer
text already received stays visible. Reasoning-only replies also remain in
reasoning blocks when generation completes or fails.

Notes:

- Reasoning is never replayed back to the API on later turns, so it does not
  consume context or confuse the model.
- Interrupting a stream mid-thought (`Esc`) still leaves a tidy, collapsible block.
- Models that do not emit `<think>` tags are unaffected — you get the usual
  `• Working` indicator and plain markdown output.

## Context Management

Before every chat request and agent follow-up, the app checks a conservative
context estimate against the model budget. It reserves 8,192 output tokens,
2,048 tokens for tool activity, and a 5% safety margin. Older tool-result
bodies are omitted first. If that is insufficient, a single bounded model
call summarizes older work while retaining the latest user request and
complete recent tool rounds. The saved transcript and visible tool results
stay intact.

Use `/compact` to request compaction explicitly, or `/compact preserve test
failures` to supply a focus. Summary notes and their original-message cursor
are stored separately in the session and survive restart. Notes are sent as
fallible reference data, never as system instructions. An interrupted or failed
summary does not replace the previous notes. Automatic requests can use an
explicitly announced recent-history fallback only when it fits the budget.
An oversized current task stops with instructions to shorten it or increase
the configured window. A provider context rejection permits one compact-and-retry
attempt, never an unbounded retry loop.

The bottom footer shows `ctx`, tokens used and the window, a percentage once
usage is available, and preparation, pruning, compaction or fallback status.
`reported` identifies the last provider prompt count; `~` identifies an estimate.
Provider counts anchor the next estimate only while its request prefix and tool
schemas still match. Summary notices show counts, token cost when returned,
and elapsed milliseconds without printing message contents.

Use `/context` to inspect usage and the current window. `/context 65536`
sets a global 65,536-token override, updates the footer immediately, and saves
`"context_window": 65536` at the top level of the config file loaded at startup.
If no file was loaded, it creates `~/.chatTUI/config.json` (or `./config.json`
when no home directory is available). The value survives restart and applies
to the selected model and fallback models, ahead of model-specific overrides.
Choose a value supported by the models you use. Invalid values and failed
saves leave the active limit unchanged. Existing config settings are preserved;
runtime environment credentials are not copied into the file. Limits must leave
room for the output/tool reserves and safety margin.

Built-in window entries cover the default GPT-4o, Claude 4.5 and Gemini 2.5
models. Other models, including custom gateways, use a conservative assumed
32,768-token window, visibly marked `assumed`. Configure the actual limit for
an unknown model or override a built-in entry with an exact provider/model key
when no global `context_window` override is set:

```json
{
  "context": {
    "model_windows": {
      "groq/your-model-id": 65536,
      "openai/gpt-4o-mini": 128000
    }
  }
}
```

These checks use estimates, not a tokenizer guarantee. Usage parsing includes
OpenAI prompt/completion counts, Anthropic cached and uncached input, and
Gemini prompt and thought/output counts. A provider that omits usage keeps the
estimate label. Summary calls have no tools or model fallback, a 2,048-token
output cap and a 120-second deadline. They add API cost only when compaction
is needed or requested. The separate 8 MiB serialized-request cap still applies.

## Models And Endpoints

Each provider has a default model, and you can change it with `{ID}_MODEL`,
the `model` value in your config (or config file `model` override for the
active provider), or `/model`. The model name must be available through the
provider; retrieve current model IDs from its `GET /models` endpoint.

A custom endpoint must support:

```text
POST /chat/completions
```

and, for the `/model` picker and automatic fallback:

```text
GET /models
```

### Availability-Based Default (Custom Providers)

Some gateways serve a rotating list of models — including free models
published under a `free/` namespace — so a hardcoded default model can
disappear or be replaced. When a
custom provider's entry omits `model` (at startup, or after switching to it
with `/provider`), chatTUI fetches its live `GET /models` list in the
background and sets the default model from what is actually available:

1. the first free model (`free/…`), or
2. the first model in the live list.

The pick is announced in the transcript (e.g.
`mygateway default set to available free model: free/your-model`).
An explicit choice always wins — a model set with `{ID}_MODEL`, the entry's
`model` field, or `/model` is never overridden — and if the fetch fails the
send-time fallback still covers it. The fetched list doubles as the cached
list shown by the `/model` picker. Pin a `model` in the entry whenever you
want a stable default instead.

### The `/model` Picker

Run `/model` with no argument and chatTUI queries the endpoint's `GET /models`,
then shows what is actually available in a popup: your current model is marked
`· active` and preselected, `↑↓` (or `PgUp` / `PgDn`) move through the list,
and `Enter` switches to the highlighted model. Press `r` to refetch the list
from the API and `esc` to close. The list is cached for five minutes so
reopening the picker is instant.

`/model <id>` still sets a model directly. When a fetched list is cached, the
id is resolved against it — exact match (case-insensitive), then a unique
prefix, then a unique suffix — so both `/model acmeai/acme-model-1` and the
shorthand `/model acme-model-1` find `AcmeAI/acme-model-1`. Anything
ambiguous or unknown is set exactly as typed.

### Automatic Model Fallback

When a send fails because of the model — a bad request against it, a
model that no longer exists, throttling, or the classic "currently
experiencing high demand" overload — chatTUI fetches the endpoint's model
list, picks another available model (preferring one from the same family,
e.g. another `AcmeAI/…`), and retries. Every switch is announced in the
transcript, so you always know which model answered:

```text
⚠ AcmeAI/acme-model-2 is unavailable — the model rejected the request (HTTP 429: rate limit exceeded)
  switching to AcmeAI/acme-model-1
```

Up to three fallbacks are tried per message, and the request is only retried
before any output has been written — a stream that breaks mid-answer is
reported as-is instead of being spliced onto a second model. Authentication
failures are reported immediately, since a different model cannot fix those.

## Optional web tools

Web tools start **off**. With agent mode on and a target set (`/sandbox <dir>`),
enter **`/web`** to turn them on. Enter `/web` again to turn them off. The toggle
is not saved in `config.json`. `/sandbox` shows current availability.

- **`web_search`** runs in chatTUI, not in the model provider. After you
  approve, it sends the query to `https://www.bing.com/search` and reads the
  public results page. It returns up to five titles, public HTTPS links and
  available snippets without visiting the links. This needs **no Bing API
  key** or provider-hosted search support. A custom OpenAI-compatible model
  that can call `fetch_url` can call `web_search` the same way. A text-only
  model that cannot issue tool calls cannot invoke either tool automatically.
- **`fetch_url`** reads a known public HTTPS page directly, without a search
  or a search key. Use it separately to read a result.

Bing's public page is not a supported search API: it can change layout, rate-
limit requests or serve a challenge instead of results. In those cases chatTUI
reports the failure; it does not solve challenges or switch search services.

For example, ask **“Fetch https://doc.rust-lang.org/book/ and summarize the
introduction.”** Review the URL or search query (`Tab` pages through long
values): `y` sends the request; `n` declines. Both tools **always ask**, even
in `full-auto`; `read-only` mode does not allow them. Neither tool uses a
browser or changes shell isolation.

**Privacy:** Bing receives the approved search terms, not your chat history or
model API key. A fetched site receives the URL path and query string, never
your chat provider credential. Tool arguments and results are saved in the
conversation and sent to the chat provider as context. Don't approve private code, secrets
or signed URLs. Web content is untrusted: use `/approve manual` if you also
want to review file changes and shell commands that follow. For research without
shell access or automatic file changes, set `sandbox.permission_mode` to
`"ask-before-write"` and `sandbox.allow_shell` to `false`. `Esc` interrupts a
request but cannot retract data already sent.

**Limits:** Fetches require HTTPS on port 443, a public DNS hostname and a
certificate trusted by the client's bundled roots. No proxy, cookies or
model-supplied headers are used. Local/special-use addresses and mixed DNS
answers are refused; checked addresses are pinned. Up to three same-origin
redirects are revalidated; a new origin needs a separate approval. Fetches
accept uncompressed UTF-8 HTML, plain text, Markdown or JSON. Searches do
not follow redirects. Both tools have a 15-second deadline, cap responses at
512 KiB and limit tool output to 12 KiB. Neither executes JavaScript or loads
embedded resources locally.

## Shell Network Access

Shell network access is **on by default**. Enter `/network` to turn it off,
and again to turn it back on; `/sandbox` displays the current state. The
setting lasts for the current app run and is not saved to `config.json`.
It applies to agent shell commands and their child processes, not the
separately controlled `/web` tools or chat-provider connections.

Network-enabled commands can connect to public and local services, including
Unix sockets. The existing filesystem and process isolation still applies;
listening and binding sockets remain blocked under syscall isolation. When
networking is off, shell commands are refused if syscall isolation cannot be
applied or `sandbox.os_isolation` is `off`, rather than running with network
access unexpectedly.

Package downloads may also need writable cache and install directories. The
filesystem restrictions still apply: for example, set `CARGO_HOME` to an
existing writable scratch directory before launching chatTUI if Cargo's usual
home is outside the permitted roots. Installing packages outside the workspace
can require a workspace-local destination or a permitted scratch directory.

## Agent Tools: Security Model

Agent mode (`/sandbox <dir>` or `--sandbox <dir>`) gives the model file tools
and a shell, plus the [web tools](#optional-web-tools) when `/web` is on.
What is actually enforced — and what is not:

- **File tools (`read_file`, `write_file`, `edit_file`, `list_files`) are
  workspace-restricted.** Paths must resolve inside the target directory,
  including through symlinks; `..` traversal and absolute escapes are
  refused. Sensitive files are refused for reading and writing: dotenv files
  (`.env`, `*.env`), key material (`*.pem`, `*.key`, `*.p12`, `*.pfx`,
  `*.jks`, SSH private keys), `.git/config`, and every write under `.git/`.
  Add names via `sandbox.extra_sensitive_names` in `config.json`.
- **The `bash` tool has a hard timeout** (default 5 minutes,
  configured with `bash_timeout`; the command's process group is killed when
  it expires) and a **reduced environment** — credential-like variables such
  as API keys are not passed to shell commands. A command that intentionally
  leaves its process group (for example, daemonizes) may evade group cleanup;
  do not treat the timeout as complete process-tree isolation.
- **Kernel-level isolation for shell commands** (Linux, on by default via
  `sandbox.os_isolation: "auto"`): before a command runs, the kernel is
  told to confine it — Landlock rules allow reads everywhere but restrict
  *writes* to the workspace plus a small set of scratch roots (`/tmp`,
  `$TMPDIR`, `/dev/shm`, `$CARGO_HOME`, `$CARGO_TARGET_DIR`), and a seccomp
  filter denies network sockets and connections when `/network` is off, and
  denies `ptrace`/process-memory injection,
  kernel-module loading, and namespace/mount tricks. Seccomp syscall tables
  cover x86_64, little-endian aarch64, and 32-bit little-endian ARM EABI,
  including the Raspberry Pi Zero W. On other Linux architectures the syscall
  filter is reported unavailable. The restrictions cannot be undone by the
  command. When a facility or architecture is unavailable, `"auto"` warns
  and keeps any other layer that did apply; `"require"` refuses to run instead;
  `"off"` restores the previous, unrestricted behavior when network is on;
  with network off shell execution is refused if syscall isolation cannot apply.
- **What isolation does not cover, by design:** reads outside the workspace
  stay possible (toolchains must read system files), so secret-*read*
  protection remains the application-level sensitive-file policy described
  above; Unix-socket connections are allowed when networking is on, so local
  services are reachable; a kernel vulnerability could defeat any in-process
  sandbox; and if your user account can access privileged host resources
  (e.g. a container-daemon socket), remove that access on the host — no
  in-process sandbox can close it.
- **Permissions:** `sandbox.permission_mode` selects `read-only`,
  `workspace-write`, `ask-before-write`, `ask-before-shell` or `full-auto`.
  When unset, the legacy `auto_approve` / `allow_shell` flags decide: the
  default (`true` / `true`) means `full-auto`, so shell commands run without
  approval once an agent target is set. Set `sandbox.permission_mode` to
  `"ask-before-shell"` to require confirmation for each shell command.
  An unknown value fails closed to `read-only` and says so in the transcript.
  `ask-*` modes pause the agent on an approval card showing exactly what is
  about to run — the full shell command, or the file plus its `+added
  -removed` line counts, with `ctrl+t` opening the diff or command output.
  `y` runs the call, `n` declines it and tells the model why so it does not
  simply repeat it. Approving grants only what that mode asks about, so it
  can never widen a mode that forbids the action outright. Separately,
  `/approve manual` asks before *every* mutating call (write, edit, shell)
  even under an allow mode; `/approve auto` (the default) leaves the decision
  to the permission mode. On non-Unix platforms the `bash` tool fails closed
  rather than running without cancellable process-group cleanup.
- **Context-aware file tools:** `read_file` serves numbered windows of at
  most 1,000 lines (250 by default), so large files are paged through
  instead of flooding the conversation. File reads and writes are capped at
  1 MiB each; directory listings and shell output are capped.
  `write_file` / `edit_file` replace files atomically and report changes as
  `+added -removed` line counts. Concurrent processes can still change a
  path or symlink between validation and use; do not treat the file tools
  as a security boundary against an adversarial workspace owner.
- **Agent loop:** the agent keeps working for as long as it makes
  progress — there is no fixed step cap. It is stopped by specific guards
  instead: the same failing tool call 3 rounds in a row (stagnation), 4
  consecutive rounds where every tool errored, or a generous backstop
  ceiling (`agent.max_rounds` in `config.json`, default 50). Every stop is
  announced in the transcript with its reason. `Esc` aborts a model request,
  declines queued tool calls and stops an in-flight shell command; the UI
  keeps the round active until an in-flight file operation has finished.

When kernel isolation is unavailable or disabled, this system is accurately
described as *workspace-restricted tool execution*, not a sandbox; with
isolation active, the shell boundary is kernel-enforced for writes and process
access, and for network access when `/network` is off.

## Saved Data

Conversation history is stored in the platform data directory for the
application id `chat-tui`. On Linux that is:

```text
~/.local/share/chat-tui/sessions.json
```

macOS and Windows use their equivalent platform data directory for the same
application id. If no platform data directory can be resolved at all, it
falls back to `./sessions.json` in the working directory.

The history file contains your saved messages. Back it up if you need to keep
your conversations, and protect it if they contain private information.
Saves are atomic (temp file + rename), so a crash cannot leave a truncated
history behind; write failures are shown in the transcript, and unsaved
changes remain in memory. History files are limited to 64 MiB. If the file
contains invalid JSON at startup, chatTUI preserves it under a unique
`sessions.json.corrupt-*` name and starts fresh. If it cannot preserve the
file, or cannot read it at all, startup fails rather than overwriting it.
Corrupted tool calls from an interrupted or truncated
stream are repaired automatically on replay (truncated arguments become
`{}`, missing tool results are backfilled), and each repair is announced in
the transcript.

## Troubleshooting

**The app says the API key is missing**

Set the active provider's key — `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, or
`GEMINI_API_KEY` for the built-ins, or the `api_key` of your custom provider
in `config.json` (its `{ID}_API_KEY` environment variable works too).

**The model is rejected**

Type `/model` to pick from the list the API actually offers. If a request is
rejected by a model that is overloaded or no longer available, chatTUI
automatically retries with another available model and tells you in the
transcript.

**The request fails or times out**

Check your network connection, API quota, endpoint URL (`base_url` in the
custom provider's entry), and API key. A custom endpoint must support
OpenAI-compatible streaming responses.

**A key was exposed**

Revoke it at the provider it belongs to and create a replacement.

## License

See [LICENSE](LICENSE).
