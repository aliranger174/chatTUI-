# chatTUI

`chatTUI` is a small, fast terminal chat client for OpenAI, Anthropic, Google
Gemini, custom OpenAI-compatible endpoints, and native Ollama. It is built
in Rust and designed for people who prefer a focused keyboard workflow over a
browser window.

The app uses `ratatui` for the interface, `crossterm` for terminal input,
`tokio` for asynchronous work, and `reqwest` for HTTP. All chat and summary
requests go through the Rust `genai` library.

## What You Get

- Live responses as the selected model generates them
- An always-on composer with a `Working` / `Thinking` status row while streaming
- Scrollable conversation view with drag-to-copy selection
- Automatic context compaction, `/compact [focus]`, and a bottom context usage indicator
- Local conversation history saved as JSON
- History drawer for returning to previous chats
- Three built-in providers — OpenAI, Anthropic, Google Gemini
- Custom OpenAI-compatible gateways and optional keyless Ollama
- A `/model` picker with manual entry and remembered choices per provider
- Retries on the same model for temporary failures before output starts
- Markdown-friendly response output with shaded code boxes
- Copy any code block from a response to the clipboard (`ctrl+g` or `/code`)
- Tool-using runs collapse their steps into one `Worked for …` row above the final answer
- Animated reasoning view for thinking models
  (see [Reasoning Models](#reasoning-models))
- Configurable reasoning effort for supported models (`auto`, `off`, `low`,
  `medium`, `high`, `xhigh`, `max`)
- A single native Rust binary with no Python or OpenAI SDK dependency

## Before You Start

You need:

- Rust and Cargo from [rustup.rs](https://rustup.rs/)
- A key for [OpenAI](https://platform.openai.com/),
  [Anthropic](https://www.anthropic.com/), [Gemini](https://ai.google.dev/),
  or an OpenAI-compatible gateway. Native Ollama accepts a keyless configuration.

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

chatTUI reads `~/.chatTUI/config.json`. You can also set a built-in provider's
key through the environment. Use `/model` to choose a model or enter
`/model <id>` directly. If you send a message before choosing, chatTUI
keeps your draft and opens the picker if the provider has any required key.
Press Enter again after choosing to send the draft.

### Example configuration

Keep the entries you use and replace the placeholders in this example.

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
      "protocol": "ollama",
      "base_url": "http://127.0.0.1:11434"
    }
  ],
  "provider": "groq",
  "temperature": 0.7,
  "reasoning_effort": "auto",
  "bash_timeout": "5:00"
}
```

### The 3 Main Providers

Each provider has a built-in endpoint. Supply a key and choose the model
with `/model`, or put a `model` in your configuration.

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

Choose the protocol that matches the endpoint. The built-in OpenAI provider
uses the Responses API. OpenAI-compatible custom gateways use Chat Completions
by default and can set `type` to `responses`. Native Ollama uses `/api/chat`
and `/api/tags`. Set the Ollama server root as its base URL.

| Field | Description |
| --- | --- |
| `id` | Unique id used with `/provider <id>` and the `provider` field (lowercase recommended) |
| `name` | Optional display name (defaults to the id) |
| `protocol` | Defaults to `openai-compatible`. Set `ollama` for the native Ollama API |
| `type` | For OpenAI-compatible custom providers, `completions` (default) or `responses`. Native Ollama keeps its existing API |
| `base_url` | Endpoint prefix, such as `https://api.groq.com/openai/v1` or `http://127.0.0.1:11434` |
| `api_key` | Required for OpenAI-compatible endpoints. Optional for native Ollama. A nonempty `{ID}_API_KEY` environment variable takes precedence |
| `model` | Optional model ID. Leave it out to choose with `/model` |

For a custom endpoint that supports Responses, set `type` on that provider:

```json
{
  "custom_providers": [
    {
      "id": "responses-gateway",
      "base_url": "https://api.example.test/v1",
      "api_key": "your-api-key",
      "type": "responses"
    }
  ]
}
```

**Example — one custom provider:**
```json
{
  "custom_providers": [
    {
      "id": "ollama",
      "name": "Ollama (local)",
      "protocol": "ollama",
      "base_url": "http://127.0.0.1:11434",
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
      "protocol": "ollama",
      "base_url": "http://127.0.0.1:11434",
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

Set `provider` explicitly to start on a keyless Ollama profile. Otherwise
chatTUI selects the first provider with a key, checking OpenAI, Anthropic,
Gemini, then custom providers in file order. With no keys it starts on OpenAI.
If you set `provider`, an unknown or ambiguous name stops startup with an error.
Missing keys and unsupported model or effort settings leave your draft in the composer.

### Provider compatibility

All providers use `genai`. chatTUI ignores the old `genai_providers` setting,
so you can remove it from `config.json`. Existing Ollama entries using `/v1`
stay OpenAI-compatible until you change the protocol and base URL.

OpenAI Responses streams finish with `response.completed`. Chat Completions
gateways can close a text reply cleanly after `finish_reason: "stop"`, even if
they omit `[DONE]`. Chat Completions tool calls require `[DONE]` and must stream
`delta.tool_calls`. chatTUI rejects complete `message.tool_calls` snapshots.
Both OpenAI request types support a query string in the base URL for chat and
summaries.

chatTUI expects one streamed answer at a time. It preserves repeated Gemini
text fragments and requires complete function calls. Anthropic content blocks
must arrive in order and close before the message ends. Native Ollama can
split calls across frames when each call has a distinct ID. Send calls
without IDs together in one frame.

The integration has been tested locally with simulated providers only.
See [provider limits and upgrade checks](docs/architecture.md#genai-integration)
for details on tool calls, buffering and size checks.

### Configuration Fields

| Field | Description | Default |
| --- | --- | --- |
| `openai_api_key` | API key for OpenAI | `None` (or `OPENAI_API_KEY` env) |
| `anthropic_api_key` | API key for Anthropic | `None` (or `ANTHROPIC_API_KEY` env) |
| `gemini_api_key` | API key for Google Gemini | `None` (or `GEMINI_API_KEY` env) |
| `custom_providers` | OpenAI-compatible or native Ollama endpoints | `[]` |
| `provider` | Startup provider ID | First provider with a key, otherwise OpenAI |
| `temperature` | Optional sampling temperature | Provider default |
| `reasoning_effort` | `auto`, `off`, `low`, `medium`, `high`, `xhigh`, or `max`, depending on the model | `auto` |
| `model` | Model override for the startup provider | Choose with `/model` |
| `remembered_models` | Saved choices keyed by provider ID for profiles without an explicit model | `{}` |
| `base_url` | Endpoint override for the startup provider | Provider default |
| `connect_timeout_secs` | Max seconds to wait while establishing an API connection | `15` |
| `idle_timeout_secs` | Seconds without answer text, reasoning or tool progress. Keep-alive traffic does not reset the timer | `90` |
| `context_window` | Global context window in tokens. `/context <tokens>` saves it and overrides model-specific limits | Unset |
| `context.model_windows` | Exact `provider/model` keys mapped to context sizes in tokens | `{}` |
| `sandbox.enabled` | Master switch for agent tool execution | `true` |
| `sandbox.workspace_root` | Agent target directory. Empty means unset — it never defaults to the current directory or the crate. Same as `--sandbox <dir>` | `""` |
| `sandbox.permission_mode` | Initial mode for `/permissions`. Choose `read-only`, `ask` or `auto`. Unknown values fall back to `read-only` | `ask` unless a legacy flag overrides it |
| `sandbox.auto_approve` | Legacy flag used only when `permission_mode` is unset. `true` selects Auto and `false` selects Ask First with shell disabled | Unset |
| `sandbox.allow_shell` | Master switch for the `bash` tool in every permission mode | `true` |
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

### Retries and timeouts

A temporary failure before answer or reasoning output can trigger another
attempt on the same model. chatTUI makes up to three attempts and shows a
countdown between them. The idle timer tracks progress, so keep-alive traffic
alone cannot keep a request open. A failed stream leaves partial text visible.

### Environment Variables (Alternative)

Environment variables work for built-in providers and for custom IDs already
declared in `config.json`.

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
| `Esc` | Cancel a drag, close a popup, interrupt a running stream, or clear the composer, in that order |
| `Ctrl+Backspace` | Delete previous word |
| `Ctrl+T` | Inspect tool activity — write/edit diffs, shell commands, web requests and results |
| `Ctrl+G` | Browse and copy code blocks |
| `Ctrl+R` | Show / hide model reasoning |
| `Ctrl+O` | Browse work rows: `Up` / `Down` choose, `Enter` expands or collapses, `Esc` returns to the composer |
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
| `/effort` | Choose `auto`, `off`, `low`, `medium`, `high`, `xhigh`, or `max` with the picker or `/effort <level>` |
| `/provider` | Select API provider (`/provider <name>` sets one directly) |
| `/agent` | Toggle agent mode (file, shell, and any enabled web tools) |
| `/web` | Toggle agent web tools for this run (off at startup) |
| `/network` | Toggle shell network access for this run (on at startup) |
| `/permissions` | Choose Read Only, Ask First or Auto in the picker, or set a mode directly with `/permissions read-only`, `/permissions ask` or `/permissions auto` |
| `/sandbox` | Show the agent target directory and security settings; `/sandbox <path>` sets it |
| `/quit` | Exit chatTUI |

Type `/` to open the command palette, then `Tab` to complete.

### Clipboard

**Hold the left mouse button and drag over visible transcript text.**
Release to copy the highlighted text automatically. You can drag in either
direction. The transcript stays still during the drag while the model keeps
streaming. The footer briefly shows the result. A click or a blank selection
leaves the clipboard alone.

The copy joins wrapped lines and skips prompt markers and code box borders.
It keeps line breaks and indentation as displayed. For a whole code block,
including lines outside the viewport and original tabs, use `Ctrl+G` or `/code`.
Press `Esc` to cancel a drag without interrupting the model. Scrolling,
typing, resizing and focus loss also cancel it. The composer, popups and
approval cards are outside transcript selection.

Both actions try system clipboard tools such as `pbcopy` on macOS, `clip` on
Windows and `wl-copy`, `xclip` or `xsel` on Linux. Over SSH or when no tool
succeeds, chatTUI sends OSC 52 to the terminal, with tmux/screen wrappers
when applicable. This fallback is limited to 100,000 bytes. Paste to confirm
that your terminal accepted it. You may need to enable OSC 52 support.

## Reasoning Models

Choose `auto`, `off`, `low`, `medium`, `high`, `xhigh`, or `max` with
`/effort`. Use `/effort <level>` for a direct change during this run, or set
`reasoning_effort` in `config.json` for future runs. The footer shows your
choice. Agent follow-ups use it too. `Ctrl+R` only controls the display.

Support depends on the provider and model. For example, chatTUI rejects
`xhigh` and `max` for Gemini and Ollama. On Gemini 3, `/effort off` requests
minimal thinking. If chatTUI detects an unsupported setting before sending,
it keeps the draft in the composer. To restore provider defaults, select
`/effort auto`.

Some providers stream reasoning separately. chatTUI also recognizes leading
`<think> … </think>` blocks in local model output. The status row shows elapsed
time while reasoning arrives. The transcript previews the latest lines,
then collapses the finished block to a summary such as `Thought for 12 seconds`.

Press `Ctrl+R` at any time to expand or collapse completed reasoning blocks.

A run that uses tools shows its steps as they happen. When the run ends,
even after `Esc`, an error, or an automatic stop, the commentary, reasoning, and tool steps
collapse under one muted `Worked for 27m 11s ›` row, dated with the local
completion time. Click the row (or press `Ctrl+O` and `Enter`) to expand it; each
row expands independently. Scroll with the mouse wheel or Page Up and Page Down.
Any partial reply and the reason for an error or automatic stop stay visible
below the row. Plain chats stay open.

Press `Esc` during thinking to stop generation and finish the reasoning block.
It collapses by default; `Ctrl+R` can reveal the retained reasoning. Any answer
text already received stays visible. Reasoning-only replies also remain in
reasoning blocks when generation completes or fails.

Displayed reasoning stays out of ordinary message text. Provider signatures
and signed thinking blocks attached to tool calls can be replayed when required.

## Context Management

Before every chat request and agent follow-up, the app checks a conservative
context estimate against the model budget. It reserves 8,192 output tokens,
2,048 tokens for tool activity, and a 5% safety margin. Older tool-result
bodies are omitted first. If the request is still too large, chatTUI replaces
large `write_file` bodies in the outgoing context with labeled byte counts,
largest first. It keeps paths, call IDs and paired results together and
leaves signed batches intact. A single bounded summary call can then compact
older work. The full writes and results stay in the saved conversation.

Use `/compact` to request compaction explicitly, or `/compact preserve test
failures` to supply a focus. Summary notes and their original-message cursor
are stored separately in the session and survive restart. Notes are sent as
fallible reference data, never as system instructions. An interrupted or failed
summary stops the request and leaves previous notes and history intact.
An oversized current task stops with instructions to shorten it or increase
the configured window. If the provider rejects the context before output or
the converted request exceeds 8 MiB, chatTUI can retry once. It omits the
remaining large unsigned write bodies or attempts a summary of older work.

The bottom footer shows `ctx`, tokens used and the window, a percentage once
usage is available, and preparation, pruning or compaction status.
`reported` identifies the last provider prompt count. `~` identifies an estimate.
Summary notices show counts, token cost when returned,
and elapsed milliseconds without printing message contents.

Use `/context` to inspect usage and the current window. `/context 65536`
sets a global 65,536-token override, updates the footer immediately, and saves
`"context_window": 65536` at the top level of the config file loaded at startup.
If the file is missing, chatTUI creates `~/.chatTUI/config.json`. Saving
requires a home directory. The setting overrides model-specific windows.
Choose a value supported by the models you use. Invalid values and failed
saves leave the active limit unchanged. Existing config settings are preserved;
runtime environment credentials are not copied into the file. Limits must leave
room for the output/tool reserves and safety margin.

If no window is configured, chatTUI assumes 128,000 tokens and marks the
window `assumed`. To set a limit for one model, use an exact provider/model
key and leave the global `context_window` unset.

```json
{
  "context": {
    "model_windows": {
      "groq/your-model-id": 65536,
      "openai/your-model-id": 128000
    }
  }
}
```

Summary calls use the same model, allow no tools, and have a 2,048-token
output cap and a 120-second deadline. They can add API cost.

## Models And Endpoints

No built-in model is preselected. When a provider has no configured model,
chatTUI saves your choice from the picker or `/model <id>` in
`remembered_models` under that provider's ID. If saving fails, you can
still use the selected model for this run.

A top-level `model` or `base_url` takes precedence for the startup provider.
Next come `{ID}_MODEL` and `{ID}_BASE_URL`, then the custom entry's settings.
Switching away and back restores the configured model and endpoint. Choosing
another model with `/model` leaves an explicit default unchanged.

### The `/model` Picker

Run `/model` to open the provider's model list. Move with `↑↓` or
`PgUp` / `PgDn`. Press `Enter` to confirm, `r` to refresh, or `Esc` to close.
The list is cached for five minutes. If listing fails, close the picker and
enter the model ID directly.

`/model <id>` still sets a model directly. When a fetched list is cached, the
id is resolved against it — exact match (case-insensitive), then a unique
prefix, then a unique suffix — so both `/model acmeai/acme-model-1` and the
shorthand `/model acme-model-1` find `AcmeAI/acme-model-1`. Anything
ambiguous or unknown is set exactly as typed.

### Tool calls and incomplete replies

chatTUI checks the whole response before running any tool. If an OpenAI-compatible
stream cuts off during a tool call, chatTUI keeps the text already shown and
skips the entire batch. When it can identify each requested tool, it records
empty arguments (`{}`) and an error for each call. It asks the same model to
send complete calls. Repeated failures stop the loop.

Conflicting call IDs, unrecognized tools and provider errors stop the turn.
Valid calls must be saved before execution and still go through the usual
permissions and approvals.

When `write_file` is available, chatTUI lets the provider or SDK choose the
output limit. Anthropic writes stream their arguments as they are generated.
Other chat requests use 8,192 output tokens and summaries use 2,048.
The model's context and generation limits still apply. A provider can end
generation before a file is complete. Partial writes never run.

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
in Auto. Read Only blocks both tools. Neither tool uses a
browser or changes shell isolation.

**Privacy:** Bing receives the approved search terms, not your chat history or
model API key. A fetched site receives the URL path and query string, never
your chat provider credential. Tool arguments and results are saved in the
conversation and sent to the chat provider as context. Don't approve private code, secrets
or signed URLs. Web content is untrusted. Use `/permissions ask` if you also
want to review file changes and shell commands that follow. For research without
shell access or automatic file changes, set `sandbox.permission_mode` to
`"ask"` and `sandbox.allow_shell` to `false`. `Esc` interrupts a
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
- **Permissions** — Open `/permissions` with the current mode highlighted.
  Use `↑` and `↓` to browse, `Enter` to apply, or `Esc` to cancel.
  **Read Only** allows reading and listing permitted project files.
  **Ask First** (the default) asks before file changes and shell commands.
  **Auto** allows permitted file changes and protected offline commands
  without prompting. Network requests, web tools and Full Access still
  require approval each time. Changing modes clears file edit grants and
  respects `sandbox.allow_shell`. Switching conversations or workspaces
  restores the configured mode. On non-Unix platforms the `bash` tool fails closed
  rather than running without cancellable process-group cleanup.
- **Context-aware file tools:** `read_file` serves numbered windows of at
  most 1,000 lines (250 by default), so large files are paged through
  instead of flooding the conversation. Reads and exact edits are limited to
  1 MiB. `write_file` can create or replace larger UTF-8 files with no
  separate file-size cap. The entire tool batch shares an 8 MiB budget,
  including encoded arguments, IDs, names and signatures. The converted
  provider request has its own 8 MiB limit. Directory listings and shell
  output are bounded.
  `write_file` / `edit_file` replace files atomically and report changes as
  `+added -removed` line counts. Concurrent processes can still change a
  path or symlink between validation and use; do not treat the file tools
  as a security boundary against an adversarial workspace owner.
- **Agent loop** — The agent stops after three identical failing rounds or
  four consecutive rounds where every tool failed. There is no fixed round
  limit for a run making progress. Every stop is
  announced in the transcript with its reason. `Esc` aborts a model request,
  declines queued tool calls and stops an in-flight shell command; the UI
  keeps the round active until an in-flight file operation has finished.

When kernel isolation is unavailable or disabled, this system is accurately
described as *workspace-restricted tool execution*, not a sandbox; with
isolation active, the shell boundary is kernel-enforced for writes and process
access, and for network access when `/network` is off.

## Saved Data

Conversation history is saved in `~/.chatTUI/sessions.json`. Without a home
directory it falls back to `./sessions.json` in the working directory.

The history file contains your saved messages. Back it up if you need to keep
your conversations, and protect it if they contain private information.
Saves are atomic (temp file + rename), so a crash cannot leave a truncated
history behind; write failures are shown in the transcript, and unsaved
changes remain in memory. History files are limited to 64 MiB. If the file
contains invalid JSON at startup, chatTUI preserves it under a unique
`sessions.json.corrupt-*` name and starts fresh. If it cannot preserve the
file, or cannot read it at all, startup fails rather than overwriting it.
Older history can contain incomplete calls. For replay, invalid argument
JSON becomes `{}` and missing results get an interruption note. The original
history stays intact, and each repair is announced in the transcript.

## Troubleshooting

**The app says the API key is missing**

Set the active provider's key — `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, or
`GEMINI_API_KEY` for the built-ins, or the `api_key` of your custom provider
in `config.json` (its `{ID}_API_KEY` environment variable works too).

**The model is rejected**

Use `/model` to choose another available model or `/model <id>` to enter
one directly. Update any explicit default in the file or environment if
you want the new choice to persist.

**The request fails or times out**

Check your connection, quota, base URL, protocol and API key. Native Ollama
uses the server root with `"protocol": "ollama"` and allows an empty key.

**A key was exposed**

Revoke it at the provider it belongs to and create a replacement.

## License

See [LICENSE](LICENSE).
