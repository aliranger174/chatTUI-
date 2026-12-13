# Architecture

This document describes the implementation currently present in the Rust source tree. It follows a process from startup through input handling, model streaming, optional tool execution, history persistence, rendering, and shutdown. Runtime behavior is defined by the code; configuration examples and limits below reflect the defaults and checks implemented there.

## System overview

`chat-tui` is a single-process terminal chat client. A Tokio runtime runs the asynchronous API, model-list, filesystem, and web work. The foreground thread owns terminal input and drawing. The `App` value is the shared application state: configuration, the active session, transcript cells, the composer, current streaming state, sandbox policy, overlays, and any pending background work.

```mermaid
flowchart TD
    Main[main.rs startup and terminal loop] --> Config[Config: config file, environment, CLI]
    Main --> Sessions[SessionManager: JSON history]
    Config --> App[App: state and commands]
    Sessions --> App
    App --> UI[ui: render transcript, composer, status, overlays]
    App --> Api[ApiClient: same-model retries]
    Api --> Backend[ChatBackend protocol adapter]
    Backend --> Remote[OpenAI-compatible, Anthropic, or Gemini endpoint]
    Api --> Events[bounded StreamEvent channel]
    Events --> App
    App --> Tools[tools: registered model-call schemas]
    Tools --> Sandbox[sandbox: permissions and local tools]
    Tools --> Web[web: approved public HTTPS]
    Sandbox --> Files[workspace file operations]
    Sandbox --> Shell[Unix shell worker and optional Linux isolation]
    App --> Sessions
```

The application is divided into these boundaries:

| Area | Responsibility |
| --- | --- |
| `main.rs` | Load state, parse workspace CLI options, own terminal setup/restoration, dispatch keyboard and paste events, and drive the render loop. |
| `context.rs` | Request-only token estimates, model budgets, stale-result pruning, and rolling summary preparation. |
| `config.rs`, `paths.rs` | Provider registry, credentials, model defaults, HTTP timeouts, agent limits, sandbox settings, and the shared per-user data-directory path. |
| `app/` | Application state and user actions: composer, slash commands, provider/model pickers, overlays, request preparation, stream consumption, and agent rounds. |
| `api/` | Protocol-neutral chat types and orchestration, failure classification, SSE framing, and provider-specific request/response adapters. |
| `tools/` | Tool schemas sent to models, provider schema conversions, and web-tool dispatch. |
| `sandbox/` | Workspace file operations, application permissions, shell supervision, sensitive-name checks, and Linux Landlock/seccomp setup. |
| `session/` | Persistent conversations and atomic JSON snapshots. |
| `ui/` | Ratatui rendering, transcript formatting, markdown subset, reasoning display, status rows, and overlays. |
| `clipboard.rs`, `code.rs` | Fenced-code extraction and best-effort system/terminal clipboard support. |

## Process startup and shutdown

1. The `#[tokio::main]` entry point loads `Config`. `paths.rs` resolves the user's home directory and names `~/.chatTUI` as the shared app-data directory. Config is read only from `~/.chatTUI/config.json`; a `config.json` beside the executable or in the current working directory is ignored. A present but unreadable or invalid file is a startup error. If none exists, defaults and provider environment variables are used.
2. CLI parsing runs after file/environment configuration. `--sandbox`, `--target`, and `--workspace` take a directory path and set the initial workspace. `--help` prints usage and exits. Unknown flags are errors; non-flag positional arguments are ignored.
3. `SessionManager::load` uses `~/.chatTUI/sessions.json`, falling back to `./sessions.json` only if no home directory can be determined. It reads and validates stored history, creates a first session when needed, and clamps the selected-session index to the available range. The first-session save creates `~/.chatTUI` when the directory does not yet exist.
4. `App::new` resolves the configured permission mode and OS-isolation mode, validates the optional target directory, creates the `Sandbox`, rebuilds transcript cells from the active session, and may start an asynchronous model-list fetch for a custom provider without a configured model.
5. Terminal setup enables raw mode, the alternate screen, bracketed paste, and mouse capture (so the wheel scrolls the transcript instead of reaching the app as Up/Down keys; text selection needs Shift+drag, or Option+drag in iTerm2). Each successful setup step is tracked so partial setup failures can unwind. A panic hook restores the terminal when a panic occurs on the terminal-owning thread. Release builds unwind, so a panic in a background task becomes a task error that the app reports as a failed request or tool.
6. The main loop polls app-side work, draws the screen only when needed (after input, and every tick while a request, tool, model fetch, clipboard job, retry countdown or quit hint is active, plus one tick after), polls terminal input for up to 50 ms, then drains queued events. It accepts only key presses and repeats (not key releases), scrolls the transcript three lines per wheel notch when no overlay is open, forwards paste events to the composer, and checks the quit state.
7. On exit, the terminal guard disables mouse capture and bracketed paste, leaves the alternate screen, disables raw mode, and shows the cursor. `/quit` and double `Ctrl+C` request exit. If a tool is still running, shutdown first interrupts it and waits for its outcome to be recorded; the runtime is not dropped while that tool outcome is unknown.

The main loop calls `receive_token`, `receive_models`, and `receive_clipboard` before each draw. These methods poll channels or completed task handles rather than blocking the UI on unfinished network, shell, filesystem, or clipboard work.

## Configuration and runtime defaults

`Config` is deserialized with serde defaults, then combined with environment values. Built-in providers are registered in this order: OpenAI, Anthropic, Gemini. If a provider is not specified, the first built-in with a nonempty key wins; OpenAI is the fallback. The built-in model defaults are `gpt-4o-mini`, `claude-sonnet-4-5`, and `gemini-2.5-flash`.

The built-in key variables are `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, and `GEMINI_API_KEY`. Custom provider entries under `custom_providers` are always OpenAI-compatible and can supply an `id`, optional display `name`, `base_url`, optional `api_key`, and optional `model`. A custom provider's `{ID}_API_KEY` environment value overrides its file key. Empty IDs, built-in ID collisions, and later duplicate custom IDs do not add providers. Provider lookup accepts case-insensitive exact IDs/names and unambiguous prefixes.

`config.json` can contain API keys as ordinary plaintext JSON. The application reads the user-level file from `~/.chatTUI/config.json` and remembers the loaded path. `/context <tokens>` atomically saves only the top-level `context_window` value to that file, preserving other settings and unknown keys without serializing environment credentials or other runtime state. Without a loaded file, it creates the user-level file; without a home directory the save fails with an error. New files use restrictive Unix permissions; existing file permissions are preserved. Failed saves do not update the active limit. The application does not provide an encrypted credential store. The application does not automatically migrate files from other locations.

For a selected provider, `{ID}_BASE_URL` and `{ID}_MODEL` environment variables are used when setting a provider or filling an empty configured value. Provider switching updates the endpoint, model, and active API key, invalidates the prior model cache, and can begin a background model fetch. A custom provider without a pinned model chooses from the live endpoint catalog: first a `free/` model if offered, then its configured default if present, then the first case-insensitively sorted model. That automatic lookup fails quietly; an explicit user model choice is not overwritten.

Relevant defaults are:

| Setting | Default and runtime effect |
| --- | --- |
| Temperature | Unset: the provider's own default applies (the only value reasoning models accept). A configured `temperature` is sent as-is. |
| `reasoning_effort` | `auto`; supported values are `auto`, `off`, `low`, `medium`, and `high`. `auto` leaves provider defaults unchanged. |
| `context_window` | Unset; a top-level token count overrides the per-model and default windows. Without either, every model is assumed to have 128,000 tokens. `/context <tokens>` validates, applies and saves it. |
| Connect timeout | 15 seconds; clamped to at least one second when constructing a client. |
| Model-progress idle timeout | 90 seconds without answer text or tool-call progress; SSE heartbeat traffic does not reset it. It is not a total-generation timeout. |
| `sandbox.enabled` | `true`, while no workspace is implicitly selected. |
| `sandbox.permission_mode` | Unset; derived from legacy switches. The default `auto_approve=true`, `allow_shell=true` resolves to `full-auto`. |
| `sandbox.os_isolation` | `auto`; apply Linux isolation when available and report any missing layer. |
| Agent mode | Enabled in the app state. Tools are still unavailable until the sandbox is enabled and a workspace is explicitly set. |
| Manual approval | Off. Configured `ask-before-*` modes and all web requests still require approval. |
| Shell network | On for this app run; `/network` toggles it. |
| Web tools | Off until `/web` enables them. |
| Shell timeout | 300 seconds by default. Top-level `bash_timeout` in `M:SS` takes precedence over legacy `sandbox.shell_timeout_secs`; enforcement clamps the result to at least one second. |

Unknown permission-mode values fail closed to `read-only` and add a transcript error. Unknown OS-isolation values fall back to `auto` and are reported. Only `/context <tokens>` writes its setting back to configuration; provider, model, workspace, toggles, and approval changes are session-local unless the user edits `config.json` themselves.

## Terminal input and `App` state

`App` keeps the active conversation as persisted `Session` messages plus a presentation-oriented `cells` list. It also holds the live assistant `response`, pending model events, pending tool calls, stream/task handles, composer text and byte cursor, prompt recall state, model catalog, current overlay, and per-run agent health counters.

The keyboard handler gives priority to global controls and open overlays, then transcript scrolling and approval prompts, and finally the composer. An overlay owns ordinary keys while open. Global controls include `Esc`, `Ctrl+T` (tool details), `Ctrl+H` (history), `Ctrl+G` (code blocks), and `Ctrl+R` (reasoning display). The composer supports Unicode-character cursor movement, word movement, home/end, multiline paste, prompt history, newline via Alt+Enter (Shift+Enter too on terminals that report it), slash completion with Tab, and submit with Enter. Its byte limit is 1 MiB and its visible height is capped at eight wrapped rows.

Slash commands dispatch locally rather than becoming model messages. Only a known command name runs; text that starts with a path such as `/usr/bin/foo` is sent as an ordinary message, and a mistyped command is reported and left in the composer. While a response streams, only `/quit`, `/help` and a bare `/context` run:

| Command | Effect |
| --- | --- |
| `/help` | Open keyboard shortcuts and command list. |
| `/new` | Create a new conversation, unless a run is active or the current conversation is already empty. |
| `/compact [focus]` | Summarize older tasks without appending a user turn or generating an ordinary answer. |
| `/context [tokens]` | Show context usage and the window, or validate and persist a global context-window override. The footer updates immediately. |
| `/history`, `/code`, `/model`, `/provider` | Open the corresponding picker. `/model <id>` and `/provider <id>` can also be set directly. |
| `/effort` | Open the effort picker; `/effort <level>` (`auto`, `off`, `low`, `medium`, or `high`) sets a level directly. |
| `/agent` | Toggle agent mode. The mode does not bypass sandbox or permission gates. |
| `/network`, `/web` | Toggle shell network access or web tools for the current app run. Neither accepts arguments. |
| `/approve`, `/approve auto`, `/approve manual` | Toggle or set manual approval for eligible local side-effecting tools. |
| `/sandbox` | Show status; `/sandbox <path>` selects and canonicalizes a workspace. |
| `/quit` | Request application exit. |

The model picker fetches the active provider's model list in the background and caches it for five minutes; `r` refreshes it. It needs an API key. Direct `/model <id>` uses a case-insensitive exact match, then a unique prefix or suffix from the cache, and otherwise keeps the argument as typed. The provider picker shows configured endpoints and whether a key is available; switching providers does not rewrite session history.

`/effort` opens a centered overlay card with the active level preselected. Up/Down move through the five choices and wrap at either end; Enter applies the selected level and closes the card, while Escape closes it without changing the value. `/effort <level>` sets a value directly. Both forms change the in-memory setting for the current run and do not write back to `config.json`.

The `Esc` action closes an overlay first, interrupts a running stream second, and clears composer text otherwise. `Ctrl+C` must be pressed twice within two seconds to request exit. During a tool round, the UI remains alive until the current operation is resolved and queued calls have replay-safe results.

During a model request, `App::interrupt` aborts the stream task and drops its event receiver so queued or later deltas cannot reach the transcript. It clears streaming, elapsed-time, retry, pending-call, and agent-health state, then commits any accumulated response through `finish_partial`. An interruption before output creates no assistant message; repeating an interruption does not commit the same response twice. An in-flight tool follows the cancellation rules described below.

## Sending a message and constructing model context

When Enter submits ordinary text, the app trims it, ignores an empty result, enforces the 1 MiB composer limit, records it in prompt recall, adds a user transcript cell, and appends it to the current session. The history save is attempted immediately; a save failure is made visible, but normal chat streaming still proceeds.

`App::start_stream` then:

1. Requires an active provider API key. If none is present, the selected provider's key-variable name is shown in an error.
2. Reconstructs protocol-neutral API messages from the saved transcript. Message content is replayed exactly as saved; reasoning is kept in its own field and never replayed, so a literal `<think>` in any message is ordinary text. Tool-call arguments that are malformed or exceed their limit are replaced with `{}` for replay, with a notice. Provider signatures are carried into the reconstructed tool calls.
3. Normalizes the reconstructed history through `pair_history_tools`: assistant messages with empty content (such as reasoning-only turns) are omitted when they have no tool calls. Assistant turns with tool calls remain eligible for replay even when their text is empty. Results are paired immediately with the assistant turn that requested them (call ids within a turn are unique, because duplicates and empty ids are rejected when the stream arrives), missing results are backfilled with a cautious “may have run” result, and orphan results are excluded from the outgoing request. These transformations leave saved history unchanged.
4. Determines whether agent tools can be offered. This requires agent mode, both sandbox enable switches, and a selected workspace. If enabled, it adds the agent system prompt only when the reconstructed history has no system message. Tool schemas are supplied for file and shell tools; web schemas are added only when web access checks pass. The runtime permission layer still enforces every tool call, including calls the model makes without an advertised schema.
5. Resolves the model context window using the top-level `context_window` override first, then exact `context.model_windows` provider/model overrides, or a visibly assumed 128,000-token default for every model; there is no built-in per-model table. It reserves 8,192 output tokens, 2,048 tool tokens, and 5% safety headroom. Each request is budgeted from its own estimate; provider-reported prompt usage is shown in the footer but does not change the budget.
6. Spawns background context preparation, followed by `ApiClient::stream_request`, with a bounded 64-event stream channel and a separate bounded context-update channel. The UI stays responsive during summarization and `Esc` aborts the entire task. Each backend still checks the actual serialized body against the separate 8 MiB limit. Configured reasoning effort remains attached to ordinary agent requests and their retries.

### Request-only compaction

`context.rs` keeps the saved transcript separate from the API projection. Optional serde-defaulted session metadata stores one rolling summary and an original-message cursor at a user turn or the start of a complete tool round. Request reconstruction skips covered messages, pins the latest user request even when its older tool rounds were covered, retains active system messages, and places summary notes in an explicitly fallible reference user/assistant exchange. Notes never become trusted system instructions.

Budget checks run before every request, including agent continuation after tool results. The fast path keeps the request unchanged. Above the threshold, older tool-result bodies outside the protected recent tail become explicit omission markers; calls, result IDs and provider signatures remain paired. The protected tail is token-budgeted and always includes the latest user request and the latest complete tool round. A task that cannot fit stops with an actionable error rather than silently losing active work.

If pruning is insufficient, one summary call folds older tasks and the previous notes together. It sees the unpruned older history, with each tool result clipped to a 1,500-byte excerpt so test results and failures can be kept. It uses the same model, no tools, automatic reasoning defaults, a 2,048-token output cap, a 32 KiB text bound, and a 120-second deadline, without retry. The summary request itself must fit its input budget. Only successful complete notes and a verified final projection can advance the cursor. The app saves metadata independently of original messages, rolling it back in memory if persistence fails. A failed summary ends the request with an error that includes its cause, for automatic and manual compaction alike; prior notes and history are unchanged and no reduced request is sent.

Provider context-limit rejections before output use a typed error and permit one further compact-and-retry attempt: the retry compacts again from the same saved history and earlier notes, forcing a summary even though the estimate fit, and its error never suggests `/compact`. Normal output is capped to the reserved output capacity by each adapter. A summary/update channel carries only aggregate reports and reference notes for persistence; diagnostics show counts, cost and elapsed time, never conversation contents. The footer distinguishes provider-reported prompt usage from estimates and marks assumed windows, pruning and compaction.

## API orchestration and provider adapters

`api::types` defines provider-neutral `Message`, `Role`, `CompletionRequest`, `ReasoningEffort`, `ToolDefinition`, `ToolCall`, `TokenUsage`, `Failure`, and `StreamEvent`. A backend translates one request into its vendor dialect and sends back text deltas, completed tool calls, notices, retry state, or errors. `ApiClient` owns the retry policy; provider adapters only report how an attempt failed. No request is ever sent to a model the user did not select.

### One send

`ApiClient` sends to the selected model only. On a transient failure it makes up to three attempts, using short exponential delays with clock-derived jitter, and announces each retry. Every other failure ends the request with a visible error; the user can choose another model with `/model`. An active response is governed by the backend's progress-idle timeout rather than a blanket whole-request timeout.

Failure classes are:

| Class | Typical causes | Orchestration |
| --- | --- | --- |
| `Transient` | Connection/header/stream failure before output, idle gap before output, HTTP 408/429/5xx, a "busy/overloaded" message. | Retry the same model up to three attempts, then report the error. |
| `ContextLimit` | Provider context/request rejection before output. | Return a typed error; the app permits one compact-and-retry attempt. |
| `Fatal` | Rejected credentials, a rejected request or unknown/inaccessible model (e.g. HTTP 400/403/404), serialized request cap, malformed protocol data, or stream failure after output began. | End the send with a visible error. |

Backends must not expose executable tool calls until that model attempt completes successfully. Once a backend has emitted answer text, a later stream failure is fatal so a retry cannot splice a second answer into the first. Tool calls are buffered per attempt and discarded on failure.

### Wire protocols

| Backend | Request and authentication | Response behavior |
| --- | --- | --- |
| OpenAI-compatible (`openai_compatible.rs`) | `POST {base_url}/chat/completions`, bearer key; model listing via `GET {base_url}/models`. Custom gateways use this adapter. `reasoning_effort` is omitted for `auto`; other levels map to the OpenAI-style field, including `off` as `none`. | Parses OpenAI-style SSE deltas, reasoning fields, and indexed tool-call fragments. Reasoning fields are sent as separate reasoning events, never mixed into the answer text. Supports gateways returning complete `message.tool_calls` instead of deltas. Calls are emitted after `[DONE]`, or a clean close with a completion reason. |
| Anthropic (`anthropic.rs`) | `POST {base_url}/messages`, `x-api-key`, `anthropic-version: 2023-06-01`; system content is a top-level field, `max_tokens` defaults to 8192 for chat and 2048 for summaries, and tools become Anthropic tool definitions. Explicit `off` sends disabled thinking. `low`/`medium`/`high` omit temperature and use a fixed thinking budget (1,024/2,048/4,096 tokens) on Claude 4.5 model IDs, which reject adaptive thinking, and adaptive thinking with `output_config.effort` on Claude 4.6 model IDs. Other model IDs reject explicit effort. Thinking blocks stored with a tool call are replayed unmodified before it, as the API requires. | Reads content-block text, thinking deltas and incremental tool JSON. Thinking text streams as separate reasoning events and counts as progress for the idle timeout. The thinking blocks (including redacted ones) before each `tool_use` are kept verbatim in that call's signature. Tool calls are published only after clean message completion; missing `message_stop` with tool activity is an error. |
| Gemini (`gemini.rs`) | `POST {base_url}/models/{model}:streamGenerateContent?alt=sse`, `x-goog-api-key`; system instruction, `contents`, and function declarations use Gemini shapes. `gemini-2.5-flash` uses thinking budgets (off: 0; low/medium/high: 1,000/2,000/8,000); `gemini-2.5-pro` uses those budgets but cannot disable reasoning. Gemini 3+ maps off/low/medium/high to `minimal`/`low`/`medium`/`high` thinking levels. Other model families reject explicit effort rather than guessing. | Handles cumulative text frames, skips `thought: true` parts, collects function calls, and preserves opaque `thoughtSignature` values for replay. Calls are published only on a clean completion marker. |

The shared `SseReader` incrementally frames `data:` lines, retains partial lines between network chunks, flushes a final unterminated line, and bounds a line at 2 MiB. Backends skip unparseable JSON data lines; they are not progress, so a stream of only junk still ends at the idle timeout. Model-list and error bodies are separately bounded at 1 MiB and read with time limits.

## Stream events and transcript updates

The app drains available `StreamEvent`s on each UI tick:

- `Delta` appends to the live assistant buffer. A 2 MiB response cap stops the request and discards pending calls if exceeded.
- `ToolCall` is validated for count, ID/name length, argument/signature size, duplicate IDs, and aggregate request size before it is accepted. Invalid JSON arguments are marked as truncated so the user and model receive an explicit tool error instead of running a call with guessed arguments.
- `Notice` becomes a transcript notice, including retries and history repair.
- `Retry` creates a countdown state for the status row; new content or request end clears it.
- `Error` commits any partial assistant text, ends streaming, clears pending calls and agent health state, then adds a visible error cell.

After a clean channel close, pending tool calls cause the assistant turn, full tool-call records, arguments, and provider signatures to be persisted before execution. If saving that intent fails, none of those tools run; error results are recorded where possible. Without pending calls, the app commits the accumulated response as an assistant message and ends the run.

When the channel closes, the app checks how the stream task ended. A task that crashed ends the request with a visible error, like an `Error` event, instead of looking like a clean close.

`finish_partial` takes the live reasoning and answer, pushes a reasoning cell and an answer cell as present, and saves one assistant message with the answer as `content` and the reasoning in its own `reasoning` field. A reasoning-only turn has empty content. After interruption, normal completion, or an error, reasoning remains a completed block that collapses by default and respects the current `Ctrl+R` expansion setting. Any partial answer remains visible.

## Agent tools, permissions, and execution

The model-facing tool registry contains seven tools: `read_file`, `write_file`, `edit_file`, `list_files`, `bash`, `web_search`, and `fetch_url`. `ToolKind` maps them to read, write, edit, shell, or web capabilities. Tool schemas are converted into OpenAI-compatible function tools, Anthropic tool definitions, or Gemini function declarations.

Before execution, the app checks that agent tools are still enabled and that a target exists. Web calls also pass web-access checks and strict local argument/URL parsing before they can be shown for approval. The executor repeats capability checks, parses JSON strictly, and refuses unknown tool names. Approval does not override a mode that forbids a capability: for `ask-before-*` modes it changes only that approved call's execution copy into the corresponding allowing mode.

Approval rules:

| Tool class | Approval behavior |
| --- | --- |
| Local reads (`read_file`, `list_files`) | Never prompt. |
| Writes, edits, shell | `/approve manual` prompts when the configured mode permits that capability. An `ask-before-*` mode prompts for its named kind even when manual approval is off. A forbidden kind is denied without prompting. |
| Web (`fetch_url`, `web_search`) | Every request requires an explicit `y`, independent of manual mode. Web is never granted unattended by a permission mode. Read-only mode disables web access. |

An approval prompt parks the tool round without blocking redraws or input. `y` and `n` are accepted only on an unmodified key press; repeats and chords do not answer. Tab pages through long URL/query/shell command text. Characters that are invisible or reorder text (zero-width spaces, bidi controls, tag characters, Hangul fillers, BOM) are shown as `\u{…}` and tabs as `\t`, so the card shows what will actually run; ZWNJ and ZWJ are kept for Persian, Arabic and emoji text. Calls in a round run sequentially in model order, each on a Tokio task; the terminal loop polls task completion. Every result, including permission errors and user denials, is appended as a tool message so the next model request sees the outcome.

### Local file tools

`Sandbox::set_target` expands `~`, requires an existing directory, and stores its canonical path. No process-CWD default is used. File paths are joined to that root (or checked as absolute paths), lexically normalized, and checked against the deepest existing canonical ancestor. Escapes via `..` and existing symlink targets are rejected. A symlink can still be changed between validation and I/O; this is an acknowledged race rather than a handle-relative filesystem guarantee.

The sensitive-name policy applies to all workspace-relative components: dotenv-style names (`.env`, `.env.*`, `*.env`), common private-key file names/extensions, and Git internals. Reads of `.git/config` and `.git/credentials` are denied; all writes under `.git/` are denied. Extra case-insensitive exact names or dot-prefixed suffixes can be added in config. Directory listings omit sensitive names.

| Operation | Behavior and limits |
| --- | --- |
| `read_file` | UTF-8 regular files up to 1 MiB. Returns numbered windows, default 250 lines and maximum 1000, from a 1-based offset. Individual displayed lines are clipped at 1000 characters; output is capped at 20,000 bytes. |
| `write_file` | Creates parents, checks workspace containment again, and replaces atomically using a unique same-directory temporary file, flush/sync, and rename. Content is capped at 1 MiB. Link/non-file targets and multiply linked existing files are refused. |
| `edit_file` | Reads a bounded file, requires a nonempty exact `old_string` appearing exactly once, applies one replacement, then uses the same atomic write path. |
| `list_files` | Lists one directory, sorts entries, labels files/directories, hides sensitive names, and caps at 1000 entries and approximately 20,000 output bytes. |

### Shell tool

On Unix, `bash` runs `sh -c` with the workspace as its working directory. It requires a target, `sandbox.allow_shell`, and a permission mode that allows shell. The process gets a filtered environment allowlist (including `PATH` and common build variables, excluding application API-key variables), null stdin, separate capped stdout/stderr readers, a dedicated process group, and a hard timeout. A blocking worker owns process creation, waiting, and process-group kill so the async UI remains responsive. Nonzero exit status is an error and keeps diagnostic stderr visible. A small denylist and sensitive-name command scan are advisory text checks, not shell-language security boundaries.

On non-Unix platforms, shell execution currently returns an unavailable error rather than starting an unsupervised process. On Linux, `os_isolation` controls additional kernel restrictions installed in the child immediately before `exec`:

| Mode | Behavior |
| --- | --- |
| `auto` | Independently attempt Landlock and seccomp. Applied layers remain active; missing layers are reported in shell output. If network is off and seccomp cannot be applied, refuse to run. |
| `require` | Refuse to spawn unless both filesystem and syscall isolation apply. |
| `off` | Do not apply kernel isolation. If shell networking is off, refuse to run because that setting could not be enforced. |

Landlock leaves reads and execution allowed across the filesystem, but restricts filesystem modifications to the workspace and selected scratch roots: `/tmp`, `/dev/shm`, `$TMPDIR`, `$CARGO_HOME`, and `$CARGO_TARGET_DIR` when present. Specific device nodes get write-only access. Seccomp blocks listener/bind/accept operations and dangerous process/kernel operations; when shell networking is off it additionally blocks IP socket creation and network connect/send/receive calls. With networking enabled, IP and Unix sockets may be used (while bind/listen/accept remain denied). The syscall filter has verified tables for x86_64, little-endian AArch64, and little-endian ARM EABI; unsupported Linux architectures report the filter unavailable.

These controls do not make the shell workspace-only. Shell reads outside the workspace remain possible by design. When networking is enabled, accessible Unix sockets can reach local services. Targeted same-user process signals remain possible. If isolation is off or unavailable, the command may run with broader process privileges; `auto` reports the missing protection, while `require` fails closed. The separate file tools have stronger workspace path checks, but those checks do not confine arbitrary shell syntax.

### Web tools

Web access is a separate opt-in capability from shell networking. `/web` enables it for the app run; it also requires an enabled sandbox, a selected workspace, a non-read-only permission mode, and per-call user approval. Requests use a dedicated credential-free HTTPS transport, not the model-provider client or shell.

`fetch_url` accepts only an absolute HTTPS URL on port 443 with a fully qualified DNS hostname, no credentials, no whitespace/control characters, and a bounded URL length. Each redirect is revalidated; DNS is resolved once for each hop, all returned addresses must be public, and the connection is pinned to those addresses. Cross-origin redirects are stopped for a new approval; same-origin redirects are limited to three. Responses must be UTF-8 HTML, plain text, Markdown, or JSON, are capped at 512 KiB, and complete within 15 seconds. HTML scripts/styles/templates are omitted, terminal control characters are neutralized, text is normalized, and returned content is capped at 12 KiB.

`web_search` sends a validated 1–400-byte single-line query to Bing's public HTML search page and parses up to five organic result links locally. It does not visit the result URLs; the user must approve a separate `fetch_url` call. Search results and fetched content are explicitly labeled as untrusted reference material. URLs, queries, arguments, and tool results are still stored in the conversation history.

## Tool rounds, cancellation, and agent stopping

After persisting a tool-bearing assistant message, the app creates a `ToolRound` containing the calls in order, the next index, approval answer/page state, a single in-flight task handle, a cancellation flag, and failure count. A call's output/error is displayed and saved before the next call begins. If saving a result fails, the round is cancelled so later side effects do not proceed; the calls after it are recorded as not run because the result could not be saved, not as a user interrupt.

`Esc` or quit during an in-flight round sets cancellation. Shell workers observe the flag and kill their process group. Web tasks are aborted; the recorded result warns that the remote service may already have received the request. A filesystem operation already running is allowed to finish so the app records its real outcome. Calls not yet started receive explicit interrupted tool results. Switching away from or deleting the current session first ends a paused round so its results cannot be written into another conversation.

When all calls in a round finish, the app applies health guards:

1. Identical rounds are fingerprinted from sorted tool names and arguments. Three identical failing rounds in sequence stop the agent.
2. Four consecutive rounds in which every call failed stop the agent.

There is no fixed round limit: a run that keeps making progress continues until the model stops calling tools or the user presses `Esc`.

Otherwise, the app starts a new request with the saved assistant tool-call message and its tool results included. This repeats until the model returns no tools, a guard stops progress, the user interrupts, persistence fails, or a new request cannot start. A normal answer or stop commits any buffered assistant response and resets per-run health state.

## Sessions and persistence

`SessionManager` stores a `Store { sessions, current }` JSON document. Sessions are newest-first; each has a monotonically increasing ID, a title, and ordered messages. Titles begin as “New conversation” and are set from the first line of the first user message, truncated to 42 Unicode characters. Messages preserve role, content, tool call IDs/calls, optional provider signature, and the `is_error` bit on tool results. Sessions optionally store a separate rolling summary and original-message cursor; missing metadata defaults to no compaction for older history files.

Reasoning is stored in the assistant message's optional `reasoning` field, apart from `content`, and rebuilding transcript cells restores it as a collapsible block. Histories saved before 0.2.18 kept it as leading `<think>…</think>` blocks inside `content`; on load these are moved to the new field once. Expansion is controlled by the app's current `show_thinking` value, which defaults to false and is not stored per message.

History is plain JSON on disk, not encrypted. It contains conversation text and tool arguments/results, which may include workspace-derived data and web queries/results.

Every session mutation saves a compact (unindented) full JSON snapshot; re-selecting the open conversation saves nothing. Saves run on the terminal thread, so a large history makes each save slower. Two chatTUI instances sharing one `~/.chatTUI` overwrite each other's history: the last save wins. The history file is limited to 64 MiB on load and save. Saves (and `/context` config writes) use one shared helper that creates a unique same-directory temporary file with restrictive Unix permissions, preserve existing target permissions when possible, write and sync it, atomically rename it over the snapshot, then sync the parent directory on Unix. Incomplete temporary files are removed on error. A corrupt JSON history is hard-linked to a unique `sessions.json.corrupt-*` name before the original is removed and a fresh session is created; if preservation fails, startup fails rather than overwriting the only copy. Oversized history fails startup with an instruction to archive it.

User messages are saved before a request but a failed save does not stop ordinary chat. Assistant partials and tool results are saved as they are committed. Tool intents have a stricter ordering: the assistant tool-call record must save successfully before execution begins, preventing an unrecorded side effect. Save failures are surfaced in transcript cells and the app notes that unsaved changes remain only in memory.

## Rendering and auxiliary UI features

The root layout (`ui::render`) renders a scrollable transcript above the bottom pane. The bottom pane can contain slash suggestions, a working/approval/thinking/retry status row, a growing composer, and a context footer. The footer shows the active model and configured reasoning effort on the left and the context summary on the right. A full-screen overlay takes precedence over the approval card; closing it reveals the pending approval again.

The transcript is rebuilt from `Cell` values and the in-flight response on each drawn frame; only the visible rows are passed to the widget, so very long transcripts scroll correctly. The process directory shown in the header is read once. Its header displays app version, provider/model, current process directory, and sandbox target state. User turns use a prompt prefix; assistant turns are parsed with `pulldown-cmark` and rendered as headings (H1/H2 underlined), paragraphs that keep single line breaks, bullet and numbered lists with nested indents, quotes, inline emphasis/strikethrough/code, links (label only), and code boxes exactly as wide as the transcript (tabs shown as four spaces). The copy-code overlay extracts code blocks with the same parser, so ``` and ~~~ fences and longer fences around nested ones are handled the same way in both. Long words are hard-split by terminal cells, never inside a grapheme. Errors, notices, tool calls, and tool results have compact distinct styles. Successful file-read results are hidden from the visible transcript because the model already receives them in context; errors retain several lines.

Reasoning arrives from providers as its own stream event and is kept in a separate buffer, so the answer text is never searched for tags. Local reasoning models that write `<think>…</think>` at the very start of their answer are handled too: only leading blocks count as reasoning, and a `<think>` later in an answer stays plain text. A live block animates and shows only a short tail; completed blocks collapse to a "Thought for 12 seconds", "Thought for 2 minutes 5 seconds" or "Thought for 1 hour 15 minutes" summary, timed from the first reasoning token until the answer starts (or until the turn ends) and saved with the message as `reasoning_secs`; chats saved before 0.2.18 have no time and show just "Thought". `Ctrl+R` toggles completed blocks. The status row shows only `Thinking (elapsed • esc to interrupt)`, without the reasoning text. Gemini's explicit thought parts are skipped.

Overlays cover shortcuts, conversation history, code blocks, model catalog, providers, reasoning effort, tool details, and approval. They render as centered cards over the current screen; opening one gives it keyboard priority until it closes. The effort card displays all five choices and marks the current configured value as active. History can select and delete sessions; deleting needs `d` twice on the same row. code blocks can be extracted from completed and in-flight assistant text. Clipboard work first tries native clipboard programs on a worker with per-command and total time budgets. If none succeeds, it sends OSC 52 from the terminal loop (with tmux/screen wrappers when needed); that fallback is reported as unverified. Tool details are derived from transcript cells and expose write/edit summaries, list results, web activity, and shell command/output without duplicating separate state. A non-empty `NO_COLOR` environment variable removes all colours from the drawn screen.

Shared UI helpers use grapheme-aware terminal cell widths, wrapping, clipping, borders, and elapsed-time formatting so non-ASCII text and narrow terminals fit the layout.

## Resource limits and failure boundaries

| Resource | Limit or behavior |
| --- | --- |
| Composer and paste | 1 MiB of UTF-8 bytes. |
| Serialized provider request | 8 MiB maximum per backend request. |
| Model answer text | 2 MiB maximum in the app response buffer. |
| Tool calls per assistant turn | 32. |
| One tool argument JSON string | 2 MiB. |
| Provider HTTP error/model-list body | 1 MiB. |
| SSE line | 2 MiB. |
| Tool output | 20,000 bytes; shell stdout and stderr are independently captured with caps before formatting. |
| Session history | 64 MiB on disk. |
| Web body/output | 512 KiB body, 12 KiB returned text, 15-second end-to-end deadline. |
| Shell | 300-second default hard timeout, at least one second after configuration clamping; Unix process group is killed at timeout. |

The API stream intentionally has no fixed total duration if it continues making progress. The app also does not persist provider configuration changes, manage API keys in an OS keychain, or enforce shell read confinement to the selected workspace.

## Build and test shape

This is the `chat-tui` `0.2.20` Rust 2021 Cargo binary. `Cargo.toml` declares Tokio, reqwest with Rustls, crossterm, ratatui, serde/serde_json, HTML parsing, Markdown parsing (`pulldown-cmark`, without its default features), Unicode width/segmentation, and supporting libraries. Provider HTTP uses Rustls rather than a system OpenSSL backend. The release profile enables LTO, one codegen unit, and symbol stripping; panics unwind. Tests are colocated with modules under `#[cfg(test)]`; they exercise the state machine, API adapters and parsing, history, sandbox behavior, terminal rendering, and Linux isolation paths. The `http` dev dependency supports in-memory HTTP response tests for web handling.

Reasoning regression tests cover Esc priority, task abortion and queued-event disposal, preservation of reasoning and partial answers, repeated interruption, and reasoning-only completion/error paths. Replay tests check omission of empty assistant turns while retaining tool calls, signatures, and literal user/tool content. Ratatui `TestBackend` assertions exercise interruption followed by transcript reconstruction, confirm that the live thinking indicator disappears, and verify default collapse and the `Ctrl+R` expansion preference.

## Source map

| Path | Main contents |
| --- | --- |
| `src/main.rs` | Entry point, event loop, keyboard dispatch, terminal lifecycle. |
| `src/context.rs`, `src/app/context.rs` | Request budgets, projection and summaries; background preparation, persisted compaction metadata and footer usage state. |
| `src/config.rs` | Configuration, providers, environment resolution, timeout parsing, and config-file precedence. |
| `src/paths.rs` | Resolves the shared `~/.chatTUI` per-user data directory. |
| `src/app/mod.rs` | `App`, transcript cell/state types, defaults, interruption and persistence reporting. |
| `src/app/commands.rs` | Slash commands, submit dispatch, runtime toggles. |
| `src/app/composer.rs` | Cursor-aware editing, paste, prompt recall. |
| `src/app/models.rs`, `src/app/providers.rs` | Model catalog/default resolution and provider selection. |
| `src/app/overlay.rs` | Overlay state actions, session selection, code extraction, clipboard task handling, tool details. |
| `src/app/streaming.rs` | Request preparation, stream event consumption, tool approvals/execution, history repair, agent loop. |
| `src/api/client.rs`, `src/api/error.rs`, `src/api/types.rs` | Shared chat types, same-model retry orchestration, failure policy. |
| `src/api/sse.rs`, `src/api/providers/` | SSE framing and OpenAI-compatible, Anthropic, and Gemini adapters. |
| `src/tools/mod.rs` | Tool registry, schemas, and provider schema conversions. |
| `src/tools/web/` | URL/search validation, public DNS pinning, HTTPS transport, HTML/text extraction, Bing search. |
| `src/sandbox/permissions.rs` | Capability classes and configured permission modes. |
| `src/sandbox/mod.rs`, `src/sandbox/os_isolation.rs` | Workspace tools, file/process controls, shell supervision, Landlock and seccomp. |
| `src/session/manager.rs` | Session model, loading, quarantine, atomic history save. |
| `src/ui/` | Screen layout, composer, transcript, markdown, reasoning/status rows, overlays, theme helpers. |
| `src/code.rs`, `src/clipboard.rs` | Fenced-code extraction and clipboard fallbacks. |
