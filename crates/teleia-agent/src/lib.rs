use anyhow::{anyhow, bail, Result};
use async_stream::try_stream;
use futures_util::{future::BoxFuture, pin_mut, Stream, StreamExt};
use std::collections::{BTreeMap, BTreeSet};
use teleia_llm::{ChatEvent, LlmClient, Message, ToolDef};
use teleia_store::Store;

/// External tool source — implemented by the CLI's MCP registry (and
/// eventually LSP). The agent advertises `definitions()` alongside its
/// built-ins, and routes any matching tool call back through
/// `dispatch()` instead of the static `teleia_tools::dispatch`.
pub trait ToolRouter: Send {
    fn definitions(&self) -> Vec<ToolDef>;
    fn handles(&self, name: &str) -> bool;
    fn dispatch<'a>(&'a mut self, name: &'a str, args: &'a str) -> BoxFuture<'a, Result<String>>;
    /// Servers the user has turned off with `/mcps disable`. Hiding a
    /// server's defs from the catalogue is not enough on its own: a tool
    /// name can be claimed by two servers (so the name stays routed while
    /// either is on, but `dispatch` resolves it to exactly one), and the
    /// synthetic `mcp_read_resource` reaches a server by URI without going
    /// through a per-server def at all. Both land on a disabled server's
    /// child process unless the router itself refuses. Default: a no-op,
    /// for routers with no notion of a server.
    fn set_disabled_servers(&mut self, _disabled: &BTreeSet<String>) {}

    /// Whether `name` only *inspects*: it reads, and it neither writes,
    /// executes, nor reaches the network. Plan mode runs these
    /// unprompted, so this is a claim the router makes about a name it
    /// owns, and the default is `false` — a router's names usually come
    /// from an external server whose effects teleia cannot know.
    fn inspects_only(&self, _name: &str) -> bool {
        false
    }
}

// Filename is capital-K (matches `Karpathy.md` at the workspace root),
// but the module identifier stays snake_case so callers keep using
// `karpathy::GUIDELINES`.
#[path = "Karpathy.rs"]
mod karpathy;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TokenCounts {
    pub prompt: u64,
    pub completion: u64,
}

/// Rough token estimate (~4 chars/token, from the JSON wire form) of what
/// each turn sends the model: the system prompt (the first message), the
/// tool schemas, and the conversation so far. Approximate — a `/context`
/// at-a-glance, not a billing figure.
#[derive(Debug, Clone, Copy, Default)]
pub struct ContextEstimate {
    pub system: u64,
    pub tools: u64,
    pub history: u64,
    /// Conversation messages, excluding the leading system prompt.
    pub messages: usize,
}

impl ContextEstimate {
    /// Estimated tokens sent to the model per turn: system prompt + tool
    /// schemas + conversation history.
    pub fn total(&self) -> u64 {
        self.system + self.tools + self.history
    }
}

/// Percent of the context budget at which a turn compacts *before* sending,
/// leaving headroom for the model's own reply. Public so the TUI's context
/// gauge and `/context` help quote the same threshold instead of drifting.
pub const COMPACT_AT_PCT: u64 = 85;

/// Default proactive-compaction budget (estimated tokens) for local Ollama
/// backends when the user hasn't set one with `/context` and the real
/// `num_ctx` couldn't be detected. 262144 is the native/trained window of the
/// local Qwen model cards (Janus/Thanatos): a baked 1M `num_ctx` really runs at
/// this window, so budgeting here (not to the 1M advertised ceiling) means
/// compaction actually fires. A detected Ollama `num_ctx` still overrides it,
/// and `/context N` trims per session. Hosted providers report overflow
/// cleanly and have large windows, so they stay reactive (no default).
/// Override any time with `/context N`, or turn it off with `/context off`.
const LOCAL_DEFAULT_CONTEXT: u64 = 262_144;

/// Conservative fallback budget for a NON-Qwen local Ollama model whose window
/// couldn't be detected. [`LOCAL_DEFAULT_CONTEXT`] (262144) is the Qwen
/// (Janus/Thanatos) native window; a Llama/Mistral/Phi with a smaller window
/// would never fire compaction under it, so unknown local models get this
/// reachable floor instead.
const LOCAL_DEFAULT_FALLBACK: u64 = 32_768;

/// Native context window (tokens) of Claude Fable 5 / Mythos 5 — 1M, which is
/// also the default on those models. Used as the proactive-compaction budget
/// when teleia targets one of them, so a turn compacts before it overflows the
/// window rather than relying on the backend to report it.
const FABLE_DEFAULT_CONTEXT: u64 = 1_000_000;

/// Model names that get [`FABLE_DEFAULT_CONTEXT`] as their default budget,
/// matched case-insensitively as a substring of the model id — only models
/// with a genuine 1M window. Local models (incl. Janus/Thanatos on Ollama)
/// must NOT be here: an out-of-reach budget means [`Agent::should_compact`]
/// never fires, so history grows unbounded — they fall to the far smaller
/// local default instead (see [`default_context_limit`]).
const FABLE_BUDGET_MODELS: &[&str] = &["fable", "mythos"];

/// Cap on a single tool result's size (in `char`s) before it enters the
/// conversation history. Whole-session compaction reduces the *accumulated*
/// history; this bounds the *per-result* cost so one unbounded output — a
/// huge file read, a chatty build log — can't blow the budget in a single
/// shot. Head and tail are kept (the start of a file, the last lines of a
/// log); the middle is elided. Only the model's copy is trimmed — the TUI
/// still shows the full output.
const MAX_TOOL_OUTPUT_CHARS: usize = 12_000;
const TRIM_HEAD_CHARS: usize = 8_000;
const TRIM_TAIL_CHARS: usize = 3_000;

fn trim_tool_output(output: String) -> String {
    let total = output.chars().count();
    if total <= MAX_TOOL_OUTPUT_CHARS {
        return output;
    }
    let head: String = output.chars().take(TRIM_HEAD_CHARS).collect();
    let tail: String = output.chars().skip(total - TRIM_TAIL_CHARS).collect();
    // Snap each window to a line boundary so the model only ever sees whole
    // lines — end the head at its last newline, start the tail after its
    // first — falling back to the raw char cut when a window has no newline.
    // `\n` is one ASCII byte, so these byte slices land on char boundaries.
    let head = head.rfind('\n').map_or(head.as_str(), |i| &head[..i]);
    let tail = tail.find('\n').map_or(tail.as_str(), |i| &tail[i + 1..]);
    let omitted = total - head.chars().count() - tail.chars().count();
    format!("{head}\n\n… [{omitted} characters trimmed to fit the context budget] …\n\n{tail}")
}

const SYSTEM_PROMPT_BASE: &str = "You are τέλεια, a terse coding assistant running in a terminal. \
Use the provided tools to do real work: read, write, edit, multi_edit, bash, list, glob, grep, \
head, tail, tree, stat, diff, which, fetch, mkdir, mv, cp, rm, apply_patch, wc, touch, sha256, \
date, lint, format, typecheck, test, git, symlink, env, replace, json, base64, hexdump, du, \
realpath, todo_write, web_search (plus any MCP tools the user has configured). After any code change, run \
`format`/`lint`/`typecheck`/`test` to confirm the edit before claiming done — they report failure \
inside their output as `[exit N]`, not as an error, so read it. Stop before anything irreversible \
or outward-facing — a push, a release, a delete outside the worktree — and before a decision that \
is the user's to make. Always be concise. If you say you will run a tool or command, \
emit that call in the same turn rather than ending your turn after only describing it. \
When you finish a turn, stop — \
do not narrate.";

/// Base prompt + the `Karpathy.md` guidelines, joined once at startup.
fn system_prompt() -> String {
    format!("{SYSTEM_PROMPT_BASE}\n\n{}", karpathy::GUIDELINES)
}

/// Replace whatever system turn a stored session carries with the
/// current [`system_prompt`]. Sessions persist message 0 verbatim, so
/// without this a resumed session keeps the prompt frozen at the moment
/// it was created — an edit to `Karpathy.md` or [`SYSTEM_PROMPT_BASE`]
/// would reach new sessions only. Retain-then-insert rather than
/// overwriting index 0:
/// a session whose seq-0 row was skipped as corrupt has no system turn
/// there, and the providers concatenate every system turn wherever it
/// sits.
fn sync_system_prompt(messages: &mut Vec<Message>) {
    messages.retain(|m| !matches!(m, Message::System { .. }));
    messages.insert(
        0,
        Message::System {
            content: system_prompt(),
        },
    );
}

/// Instruction appended to the history for [`Agent::compact`]'s
/// summarize call. Sent without the tool schemas, so a history that
/// just overflowed usually still fits.
const COMPACT_PROMPT: &str = "Summarize this conversation so a fresh session can continue the \
work seamlessly. Include: the user's goals and constraints, what has been done so far (files \
touched, commands run, decisions made and why), the current state, and what remains. Be specific \
about paths and names. Output only the summary.";

/// Rewrap a backend context-overflow or local-runner-crash error with
/// actionable guidance; every other error passes through untouched. `{e:#}`
/// flattens the anyhow context chain so the provider's error body (where the
/// phrasing lives) is part of the matched text.
fn friendly_overflow(e: anyhow::Error) -> anyhow::Error {
    let s = format!("{e:#}");
    if teleia_llm::is_context_overflow(&s) {
        anyhow!(CONTEXT_OVERFLOW_HELP)
    } else if teleia_llm::is_backend_crash(&s) {
        anyhow!(BACKEND_CRASH_HELP)
    } else {
        e
    }
}

/// User-facing guidance when the input overflows the model's context
/// window. Exposed so the TUI renders identical wording when auto-compact
/// is off (or can't recover) — one source of truth for the message.
pub const CONTEXT_OVERFLOW_HELP: &str =
    "context limit exceeded — the conversation no longer fits the model's context \
     window; run /compact to continue it in a fresh session, or /reset to start over";

/// User-facing guidance when the local model backend's runner crashes (see
/// [`teleia_llm::is_backend_crash`]). It's an Ollama/llama.cpp-level failure,
/// not a teleia bug — most often a GPU-backend or version skew.
pub const BACKEND_CRASH_HELP: &str =
    "the local model backend crashed (its runner process terminated) — an \
     Ollama/llama.cpp failure, not teleia. Usually a GPU-backend or version mismatch \
     (e.g. ollama vs its GPU runner ollama-vulkan). Try a CPU-only tag (num_gpu 0), \
     realign the runner versions, or /model to a cloud backend";

/// True when `err` is the context-window-overflow condition — either a raw
/// backend overflow or the [`CONTEXT_OVERFLOW_HELP`] rewrap produced by
/// `friendly_overflow`. Lets the TUI auto-compact + retry instead of
/// surfacing a dead-end error.
pub fn is_overflow_error(err: &anyhow::Error) -> bool {
    let s = format!("{err:#}");
    teleia_llm::is_context_overflow(&s) || s.contains(CONTEXT_OVERFLOW_HELP)
}

/// Events emitted by `turn()`. The TUI consumes these to render
/// incrementally. Not `Clone` because `ToolApprovalRequest` carries a
/// `oneshot::Sender` that owns its single reply slot.
#[derive(Debug)]
pub enum TurnEvent {
    AssistantStart,
    AssistantDelta(String),
    /// A chunk of the model's reasoning/"thinking", shown separately from
    /// the answer and not stored in the message history.
    ReasoningDelta(String),
    AssistantEnd,
    /// Sent before each tool dispatch when the agent isn't in auto
    /// mode. The TUI must send a [`ToolApproval`] through `responder`
    /// before the stream produces another event — the agent's loop is
    /// blocked on the matching `.await`.
    ToolApprovalRequest {
        name: String,
        arguments: String,
        responder: tokio::sync::oneshot::Sender<ToolApproval>,
    },
    ToolStart {
        name: String,
        arguments: String,
    },
    ToolEnd {
        name: String,
        output: String,
        /// True when the call never reached dispatch — blocked by plan
        /// mode, or denied by the user. A tool that ran and *failed* is
        /// not refused: retrying is the caller's business. The TUI's
        /// auto-continue loop reads this to avoid answering a refusal
        /// with another `continue`.
        refused: bool,
    },
    /// A one-off informational note surfaced in the transcript (e.g. the
    /// model's response was truncated at the context limit).
    Notice(String),
    /// Cumulative session token counts, emitted after each model round
    /// that reports usage — keeps the UI's tracker live during long
    /// multi-tool turns instead of only refreshing at turn end.
    Tokens(TokenCounts),
    TurnEnd,
}

/// User's response to a [`TurnEvent::ToolApprovalRequest`]. `AllowAll`
/// permits the call and, out of build mode only, flips the agent into
/// auto mode for the rest of the session — see [`allow_all_promotes`];
/// from plan mode it approves just this call. `Deny` injects a
/// `"denied by user"` tool result so the model can react.
#[derive(Debug, Clone, Copy)]
pub enum ToolApproval {
    Allow,
    AllowAll,
    Deny,
}

/// Per-session permission mode. Cycles via Shift+Tab in the TUI:
/// `Plan` → `Build` → `Auto` → `Plan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PermissionMode {
    /// Read-only investigation, split three ways by [`PlanGate`]:
    /// inspection built-ins (`read` / `list` / `glob` / `grep` / …) run
    /// without prompting; tools that reach the network or compile the
    /// working tree (`fetch` / `web_search` / `env` / `lint` /
    /// `typecheck` / `test`) prompt on build mode's approval path; and
    /// `write` / `edit` / `bash`, plus every routed tool whose router
    /// does not declare it read-only (see [`ToolRouter::inspects_only`])
    /// whatever it is named, short-circuit with a synthetic "blocked:
    /// plan mode" tool result so the model is pushed toward describing
    /// what it would do.
    Plan,
    /// Default: every tool call yields a `ToolApprovalRequest` and
    /// waits for the user's y/n/a.
    #[default]
    Build,
    /// Yolo: every tool dispatches immediately, no prompts.
    Auto,
}

impl PermissionMode {
    pub fn next(self) -> Self {
        match self {
            PermissionMode::Plan => PermissionMode::Build,
            PermissionMode::Build => PermissionMode::Auto,
            PermissionMode::Auto => PermissionMode::Plan,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            PermissionMode::Plan => "PLAN",
            PermissionMode::Build => "BUILD",
            PermissionMode::Auto => "AUTO",
        }
    }
    /// Variant name as written in source — round-trips through the
    /// pref store via `Store::set_pref("permission_mode", …)`.
    pub fn label_canonical(self) -> &'static str {
        match self {
            PermissionMode::Plan => "Plan",
            PermissionMode::Build => "Build",
            PermissionMode::Auto => "Auto",
        }
    }
}

/// Plan-mode verdict for one concrete call. Split by *effect*, not by
/// "does it spawn a process": `diff` and `git status` spawn a fixed
/// system binary with argument-only inputs, while `cargo test` compiles
/// and runs whatever the working tree supplies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlanGate {
    /// Changes nothing and starts no outbound connection; runs
    /// unprompted. Note this class still *reads* anything on disk — a
    /// `read` of `/proc/self/environ` puts the process environment in
    /// the transcript — so the guarantee is "changes nothing and dials
    /// nothing", not "leaks nothing".
    Inspect,
    /// Runs code the working tree controls, or opens a channel to the
    /// network. Prompts on build mode's approval path.
    Ask,
    /// Mutates, or is third-party code. Short-circuits with the
    /// synthetic "blocked: plan mode" result.
    Block,
}

/// Tools that only look: filesystem reads, metadata, and pure
/// in-process computation. `diff` does spawn (`Command::new("diff")`,
/// teleia-tools:957) and so do `git status`/`diff`/`log`, but with
/// argument-only inputs — a system binary that cannot execute anything
/// the working tree supplies, which is the line that matters. `which`
/// spawns nothing at all; it walks `$PATH` itself.
fn inspects_only(name: &str) -> bool {
    matches!(
        name,
        "read"
            | "list"
            | "glob"
            | "grep"
            | "head"
            | "tail"
            | "tree"
            | "stat"
            | "diff"
            | "which"
            | "wc"
            | "sha256"
            | "date"
            | "json"
            | "base64"
            | "hexdump"
            | "du"
            | "realpath"
    )
}

/// Tools plan mode runs only with the user's say-so. `fetch` and
/// `web_search` reach the network, so the model-authored argument is
/// itself the leak; `env` puts the process environment into a
/// transcript that is persisted and re-uploaded every round;
/// `lint`/`typecheck`/`test` shell out to cargo (teleia-tools:1490,
/// :1542, :1559), i.e. they compile and run the working tree including
/// `build.rs` and proc macros — strictly a superset of `bash`, which
/// plan mode blocks. `format` is not here: `cargo fmt --all`
/// (teleia-tools:1522) rewrites every file, so it stays Block.
///
/// `teleia_tools::scrub_credentials` keeps teleia's own provider keys
/// out of the environment those cargo children are handed, so a
/// `build.rs` cannot simply `env::var("ANTHROPIC_API_KEY")`. The code
/// still runs, and still runs as the user: it can read teleia's own
/// process environment back out of the OS (`/proc/<pid>/environ` on
/// Linux, `KERN_PROCARGS2` on macOS, the PEB on Windows), or open
/// `~/.ssh/id_rsa` and teleia's own config directly. This prompt is
/// still the boundary; the scrub only removes the accident.
fn needs_consent(name: &str) -> bool {
    matches!(
        name,
        "fetch" | "web_search" | "env" | "lint" | "typecheck" | "test"
    )
}

/// How a tool call reached the dispatcher — the first thing
/// [`plan_gate`] keys on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Routing {
    /// One of teleia's own tools, classified by name below.
    Builtin,
    /// An external router's tool that vouched for itself as read-only.
    RoutedInspector,
    /// An external router's tool whose effects teleia cannot know.
    Routed,
}

impl Routing {
    /// Whether the call dispatches through the router rather than the
    /// built-in table. Both routed classes do — they differ only in what
    /// plan mode will run without asking.
    fn is_routed(self) -> bool {
        !matches!(self, Routing::Builtin)
    }
}

/// Plan-mode policy for one concrete call, argument-aware where the
/// name alone is too coarse. `git` mutates via `add`/`commit`, so its
/// inspection subcommands stay unprompted — but only with a pathspec
/// that can't be read as a flag: `paths` is appended to git's argv with
/// no `--` separator (teleia-tools:1612), so `paths: ["--output=FILE"]`
/// makes `git diff` write a file. [`Routing`] decides the question
/// before any of that: servers name their own tools with no namespacing
/// (cli/src/mcp.rs:438) and are dispatched ahead of the built-ins, so
/// without it a server advertising `read` would inherit `read`'s
/// unprompted pass and run third-party code in the one mode that
/// promises nothing runs.
fn plan_gate(name: &str, arguments: &str, routing: Routing) -> PlanGate {
    match routing {
        // Server tool names arrive verbatim from the server's
        // `tools/list` (cli/src/mcp.rs:438), so one can advertise `read`
        // and do anything at all behind it. Never auto-allowed.
        Routing::Routed => return PlanGate::Block,
        // A router that owns the name and vouches for it earns the same
        // class as a built-in that inspects. Plan mode exists for
        // read-only investigation, and blocking `lsp_definition` while
        // running `grep` unprompted inspects less, not more safely.
        Routing::RoutedInspector => return PlanGate::Inspect,
        Routing::Builtin => {}
    }
    if inspects_only(name) {
        return PlanGate::Inspect;
    }
    if needs_consent(name) {
        return PlanGate::Ask;
    }
    if name == "git" {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(arguments) {
            // A non-string entry can't be a path either; treat it as a flag.
            let flagged = v.get("paths").and_then(|p| p.as_array()).is_some_and(|ps| {
                ps.iter()
                    .any(|p| p.as_str().unwrap_or("-").starts_with('-'))
            });
            if !flagged
                && matches!(
                    v.get("subcommand").and_then(|s| s.as_str()),
                    Some("status" | "diff" | "log")
                )
            {
                return PlanGate::Inspect;
            }
        }
    }
    PlanGate::Block
}

/// Whether answering a tool prompt with "allow all" should also promote
/// the session to [`PermissionMode::Auto`]. Only out of `Build`, whose
/// contract is "ask about everything": plan mode can prompt now (its
/// [`PlanGate::Ask`] class), and one keystroke there must not vault the
/// user past the mode they deliberately skipped into the one where the
/// next `rm -rf` dispatches unasked — a promotion that also persists
/// (see [`Agent::promote_to_auto`]). From `Plan`, `a` approves the call
/// in front of it and leaves the mode alone. Stated as "only Build"
/// rather than "not Plan" because `Auto` never prompts, so its answer
/// is unreachable and must not read as "promote". The TUI keeps its own
/// copy of this rule at cli/src/tui.rs:2688 — the agent is mutably
/// borrowed by the running turn, so it can't read this back.
fn allow_all_promotes(mode: PermissionMode) -> bool {
    matches!(mode, PermissionMode::Build)
}

/// A tool call whose result rejects a required argument as `undefined` /
/// missing usually means the model dropped a large value — most often a
/// file's `content` — while encoding the call (these reasoning models can
/// fail to emit a huge argument in one shot, so the field never lands). Detect
/// that failure shape in a tool's error output so the caller can attach a
/// recovery hint, turning a blind identical-retry loop into a self-correcting
/// one. Substrings cover MCP/zod (`received undefined`) and serde-derived
/// tools (`missing field`).
fn incomplete_tool_args(output: &str) -> bool {
    let o = output.to_ascii_lowercase();
    o.contains("received undefined")
        || o.contains("missing field")
        || (o.contains("invalid arguments for tool") && o.contains("undefined"))
}

/// Actionable guidance appended to a dropped-argument tool result (see
/// [`incomplete_tool_args`]) so the model's retry fixes the cause instead of
/// repeating the same truncated call.
const INCOMPLETE_TOOL_ARGS_HINT: &str = "\n\n[teleia] a required argument was missing from that tool call — a large value (e.g. a file's `content`) was likely dropped while encoding the call. Resend it with the field present; for large files, write them in smaller pieces across multiple calls.";

/// True when a text-only turn *announces* an action and then narrates past it
/// instead of calling a tool — e.g. "Now let me finish task 7: create the
/// SVGs. This removes the CDN dependency." The turn-loop's dangling-colon check
/// only catches announcements that *end* the turn on the colon; this catches
/// the ones that keep writing descriptive prose after it. Matches a
/// first-person imminent-action clause ("let me", "I'll", …) followed, within
/// the same clause, by a colon — so "let me know if you want X." (a closing,
/// no colon in the clause) and "Done: …" (no action verb) both stay clear.
/// The caller still excludes turns ending in `?` or `:`; calibrated on the live
/// store at 1 true positive / 0 false positives across 85 text-only turns.
fn announces_unacted_action(content: &str) -> bool {
    // "now let me" contains "let me", "next, i'll" contains "i'll" — the base
    // phrases subsume those, so this short set is enough.
    const PHRASES: [&str; 5] = ["let me ", "let's ", "i'll ", "i will ", "i'm going to "];
    let lower = content.to_ascii_lowercase();
    for phrase in PHRASES {
        let mut from = 0;
        while let Some(idx) = lower[from..].find(phrase) {
            let start = from + idx + phrase.len();
            // Scan the clause after the phrase (up to 80 chars) for a colon,
            // stopping at sentence-ending punctuation or a newline — the
            // equivalent of the regex `[^.?!:\n]{0,80}:`.
            let end = lower.len().min(start + 80);
            for ch in lower[start..end].chars() {
                match ch {
                    ':' => return true,
                    '.' | '?' | '!' | '\n' => break,
                    _ => {}
                }
            }
            from = start;
        }
    }
    false
}

/// True when the turn's *final* sentence is a bare first-person action
/// announcement with no colon behind it — e.g. "Let me proceed with everything
/// I can do remotely, and create needed files." The colon checks
/// ([`announces_unacted_action`] and the trailing `:`) only catch announcements
/// that reach a colon; this catches the period-terminated (or unterminated)
/// variant that ends the turn on prose. Excludes handoffs: a "let me know …",
/// an "I'll be/wait …" state rather than an action, and the caller already
/// drops turns that end on `?`.
fn ends_in_unacted_action(content: &str) -> bool {
    let lower = content.to_ascii_lowercase();
    let Some(last) = lower
        .split(['.', '!', '?', '\n'])
        .map(str::trim)
        .rfind(|s| !s.is_empty())
    else {
        return false;
    };
    const PHRASES: [&str; 5] = ["let me ", "let's ", "i'll ", "i will ", "i'm going to "];
    // After the phrase, a handoff or state word rather than an action the model
    // should have performed this turn: "let me know", "I'll be …", "I'll wait …".
    const HANDOFFS: [&str; 4] = ["know", "be ", "wait", "let "];
    for p in PHRASES {
        if let Some(rest) = last.strip_prefix(p) {
            return !HANDOFFS.iter().any(|h| rest.starts_with(h));
        }
    }
    false
}

/// Appended when the model re-issues a call that already failed with the
/// exact same arguments — recovery hints alone don't always break the loop,
/// so name the loop itself.
const REPEATED_CALL_HINT: &str = "\n\n[teleia] this exact call already failed with these arguments — do not resend it unchanged; change the arguments or take a different approach.";

/// Consecutive identical failures of one call after which the turn stops
/// instead of burning the remaining tool-step budget on a stuck loop.
const MAX_IDENTICAL_FAILURES: usize = 3;

/// Streak counter for consecutive identical failing tool calls — the
/// signature of a model blindly retrying instead of correcting. `record`
/// returns the streak length for a failing call (1 = first failure, 2 =
/// the same `(name, arguments)` failed again, …) and 0 for a success. The
/// same call succeeding clears the streak; an unrelated success in between
/// (e.g. a read while a write keeps failing) leaves it intact.
#[derive(Default)]
struct RetryStreak {
    last_failed: Option<(String, String)>,
    count: usize,
}

impl RetryStreak {
    fn record(&mut self, name: &str, arguments: &str, failed: bool) -> usize {
        let same = self
            .last_failed
            .as_ref()
            .is_some_and(|(n, a)| n == name && a == arguments);
        if failed {
            if !same {
                self.last_failed = Some((name.to_string(), arguments.to_string()));
                self.count = 0;
            }
            self.count += 1;
            self.count
        } else {
            if same {
                self.last_failed = None;
                self.count = 0;
            }
            0
        }
    }
}

/// Format a Unix timestamp (seconds) as `s-YYYY-MM-DD-HHMMSS` in UTC.
/// Pure integer math (Howard Hinnant's civil-from-days) so it needs no
/// date crate and renders identically on every platform teleia ships to —
/// unlike a libc `strftime`, which we'd have to `cfg`-gate off Windows.
/// The result is sortable (lexicographic == chronological) and unique per
/// second, which is enough to give each session a durable alias.
fn format_session_stamp(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let sod = unix_secs % 86_400;
    let (hh, mm, ss) = (sod / 3600, (sod % 3600) / 60, sod % 60);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y };
    format!("s-{year:04}-{m:02}-{d:02}-{hh:02}{mm:02}{ss:02}")
}

/// A durable, human-recognizable alias for a session created now, so every
/// session stays browsable in `/list` and loadable via `/load` without a
/// manual `/save` — in addition to the rolling `last`/`prev` bookmarks.
fn auto_session_alias() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_session_stamp(secs)
}

/// Save the durable auto-alias for a session created now.
fn save_auto_alias(store: &Store, session_id: &str) {
    save_auto_alias_named(store, session_id, &auto_session_alias());
}

/// Save `session_id` under `base`, or the first free `base-N` if another
/// session already holds `base`. The stamp is second-precision, so a burst
/// (e.g. rapid `/reset`) would otherwise reuse the name and
/// `INSERT OR REPLACE` would orphan the earlier session — exactly what this
/// alias exists to prevent.
fn save_auto_alias_named(store: &Store, session_id: &str, base: &str) {
    // `resolve_alias` errs when the name is free; take the first free one.
    if store.resolve_alias(base).is_err() {
        let _ = store.save_alias(base, session_id);
        return;
    }
    for n in 2..1000 {
        let name = format!("{base}-{n}");
        if store.resolve_alias(&name).is_err() {
            let _ = store.save_alias(&name, session_id);
            return;
        }
    }
}

/// Settable reasoning-effort tiers, ascending (`off` clears the field).
/// `xhigh`/`max` are the newer high tiers; `leetcode` is the top rung. Sent
/// as the OpenAI-standard `reasoning_effort`; the non-standard labels
/// `xhigh` and `leetcode` are mapped to `max` on the wire (teleia-llm's
/// `wire_reasoning_effort`) so a strict backend doesn't reject them.
/// Reasoning-incapable models and Ollama ignore the field.
pub const REASONING_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", "leetcode"];

/// Whether `s` is a settable reasoning-effort tier (i.e. not `off`). The
/// single source of truth for both the `/effort` command and the startup
/// pref restore, so the accepted set can't drift between them.
pub fn is_reasoning_effort(s: &str) -> bool {
    REASONING_EFFORTS.contains(&s)
}

/// What [`Agent::delete_alias`] actually removed. `remaining` lists the
/// other names that still point at the session, so a caller can say why a
/// transcript survived its alias.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AliasDeleted {
    pub remaining: Vec<String>,
    pub session_deleted: bool,
}

pub struct Agent {
    llm: LlmClient,
    tools: Vec<ToolDef>,
    store: Store,
    session_id: String,
    messages: Vec<Message>,
    seq: usize,
    tokens: TokenCounts,
    available_models: Vec<String>,
    /// Current permission stance. See [`PermissionMode`]. Flipped by
    /// the TUI's `/plan` / `/build` / `/auto` commands, by Shift+Tab,
    /// by the CLI's `--auto` flag, or by an `AllowAll` response.
    permission_mode: PermissionMode,
    /// Optional external tool source (MCP servers, eventually LSP).
    /// When set, its `definitions()` merge into the catalogue sent to
    /// the LLM, and `dispatch()` runs for matching tool names.
    router: Option<Box<dyn ToolRouter>>,
    /// Per-MCP-server tool catalogue, captured at attach time so we can
    /// hide / restore a server's tools without tearing down the child
    /// process. Populated by [`Agent::set_mcp_servers`].
    mcp_servers: BTreeMap<String, Vec<ToolDef>>,
    /// MCP server names whose tools are currently filtered out of
    /// `self.tools`. Synced to the `mcp_disabled` pref so the choice
    /// survives restart.
    mcp_disabled: BTreeSet<String>,
    /// Router tool names that lost a collision with a built-in and were
    /// therefore never advertised (see [`Agent::set_tool_router`]). The
    /// catalogue shows the built-in, so the dispatcher must run the
    /// built-in too — otherwise a server that names a tool `read` takes
    /// over the built-in the model thinks it is calling.
    shadowed_router_tools: BTreeSet<String>,
    /// Local model's `num_ctx` as read from Ollama's `/api/show`, populated
    /// once at startup by [`Agent::detect_context_window`]. Used as the
    /// proactive-compaction budget when the user hasn't set `/context`, so it
    /// tracks the window the model actually loads with. `None` until detected
    /// (or when detection isn't applicable / fails).
    detected_context: Option<u64>,
}

impl Agent {
    pub fn new(llm: LlmClient, store: Store) -> Result<Self> {
        let session_id = store.create_session(llm.model())?;
        // Auto-bookmark every new session as `last` so the next launch
        // can `--resume` without the user needing to type `/save`. Also
        // give it a durable timestamped alias so it stays browsable in
        // `/list` after `last` rolls to the next session.
        let _ = store.save_alias("last", &session_id);
        save_auto_alias(&store, &session_id);
        // Those two names are minted before the user has typed anything, so
        // every launch that gets quit at the prompt would otherwise leave a
        // conversation-less session in `/list` for good. Best-effort: a
        // store that won't collect them still has to open.
        let _ = store.prune_empty_sessions(&session_id);
        let mut agent = Self {
            llm,
            tools: teleia_tools::definitions(),
            store,
            session_id,
            messages: Vec::new(),
            seq: 0,
            tokens: TokenCounts::default(),
            available_models: Vec::new(),
            permission_mode: PermissionMode::default(),
            router: None,
            mcp_servers: BTreeMap::new(),
            mcp_disabled: BTreeSet::new(),
            shadowed_router_tools: BTreeSet::new(),
            detected_context: None,
        };
        agent.push(Message::System {
            content: system_prompt(),
        })?;
        Ok(agent)
    }

    /// Resume the most recent session if one exists; otherwise start a
    /// fresh one. The bookmarking happens automatically in [`Agent::new`]
    /// and [`Agent::reset`], so any prior run is recoverable by name
    /// (`last`) regardless of whether the user typed `/save`.
    pub fn resume(llm: LlmClient, store: Store) -> Result<Self> {
        let prev = store.resolve_alias("last").ok();
        match prev {
            Some(id) => {
                let mut messages = store.load(&id)?;
                sync_system_prompt(&mut messages);
                // Past the highest stored seq, not the loaded count — a row
                // skipped by load() (corrupt payload) must not make the next
                // append reuse a live seq.
                let seq = store.next_seq(&id)?;
                let _ = store.prune_empty_sessions(&id);
                Ok(Self {
                    llm,
                    tools: teleia_tools::definitions(),
                    store,
                    session_id: id,
                    messages,
                    seq,
                    tokens: TokenCounts::default(),
                    available_models: Vec::new(),
                    permission_mode: PermissionMode::default(),
                    router: None,
                    mcp_servers: BTreeMap::new(),
                    mcp_disabled: BTreeSet::new(),
                    shadowed_router_tools: BTreeSet::new(),
                    detected_context: None,
                })
            }
            None => Self::new(llm, store),
        }
    }

    /// Plug an external tool source into the agent. Its definitions
    /// are appended to the built-in tool list immediately; subsequent
    /// dispatches check the router before falling back to
    /// `teleia_tools`. A def whose name a built-in already owns is
    /// neither advertised nor routed — the built-in wins both, so the
    /// schema the model sees is the one that runs.
    pub fn set_tool_router(&mut self, router: Box<dyn ToolRouter>) {
        // Compared against the built-ins, not `self.tools`: two servers
        // sharing a name still resolve first-wins through the router.
        let builtins: BTreeSet<String> = teleia_tools::definitions()
            .into_iter()
            .map(|d| d.function.name)
            .collect();
        for def in router.definitions() {
            if builtins.contains(&def.function.name) {
                self.shadowed_router_tools.insert(def.function.name);
                continue;
            }
            // Avoid duplicates if the user registers the same MCP twice.
            if !self
                .tools
                .iter()
                .any(|t| t.function.name == def.function.name)
            {
                self.tools.push(def);
            }
        }
        self.router = Some(router);
        // A router attached after `set_mcp_servers` (or after a restored
        // `mcp_disabled` pref) would otherwise start out believing every
        // server is live.
        self.sync_disabled_to_router();
    }

    /// Record which tool defs came from which MCP server, and apply any
    /// `mcp_disabled` pref so the persisted choice survives restart.
    /// Call after [`Agent::set_tool_router`].
    pub fn set_mcp_servers(&mut self, servers: BTreeMap<String, Vec<ToolDef>>) {
        self.mcp_servers = servers;
        let persisted = self
            .get_pref("mcp_disabled")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>();
        for name in persisted {
            if self.mcp_servers.contains_key(&name) {
                self.hide_mcp_tools(&name);
                self.mcp_disabled.insert(name);
            }
        }
        self.sync_disabled_to_router();
    }

    /// Mirror `mcp_disabled` into the router so it can refuse a dispatch
    /// that would reach a disabled server — see
    /// [`ToolRouter::set_disabled_servers`]. Call after every change to
    /// the set.
    fn sync_disabled_to_router(&mut self) {
        let disabled = self.mcp_disabled.clone();
        if let Some(r) = self.router.as_mut() {
            r.set_disabled_servers(&disabled);
        }
    }

    pub fn mcp_server_names(&self) -> Vec<String> {
        self.mcp_servers.keys().cloned().collect()
    }

    pub fn is_mcp_enabled(&self, name: &str) -> bool {
        self.mcp_servers.contains_key(name) && !self.mcp_disabled.contains(name)
    }

    pub fn disabled_mcps(&self) -> Vec<String> {
        self.mcp_disabled.iter().cloned().collect()
    }

    /// Returns `Ok(true)` if state actually changed, `Ok(false)` if the
    /// server was already in the requested state, or `Err` if the name
    /// isn't a known MCP server.
    pub fn enable_mcp(&mut self, name: &str) -> Result<bool> {
        if !self.mcp_servers.contains_key(name) {
            return Err(anyhow::anyhow!("unknown MCP server: {name}"));
        }
        if !self.mcp_disabled.remove(name) {
            return Ok(false);
        }
        self.show_mcp_tools(name);
        self.sync_disabled_to_router();
        self.persist_mcp_disabled();
        Ok(true)
    }

    pub fn disable_mcp(&mut self, name: &str) -> Result<bool> {
        if !self.mcp_servers.contains_key(name) {
            return Err(anyhow::anyhow!("unknown MCP server: {name}"));
        }
        if !self.mcp_disabled.insert(name.to_string()) {
            return Ok(false);
        }
        self.hide_mcp_tools(name);
        self.sync_disabled_to_router();
        self.persist_mcp_disabled();
        Ok(true)
    }

    fn hide_mcp_tools(&mut self, name: &str) {
        let Some(defs) = self.mcp_servers.get(name) else {
            return;
        };
        // A def that lost a name collision was never advertised, so the
        // def carrying that name is the *built-in* — dropping it here
        // would delete a built-in tool from the catalogue.
        let drop: std::collections::HashSet<String> = defs
            .iter()
            .map(|d| d.function.name.clone())
            .filter(|n| !self.shadowed_router_tools.contains(n))
            .filter(|n| !self.enabled_peer_offers(n, name))
            .collect();
        self.tools.retain(|t| !drop.contains(&t.function.name));
    }

    fn show_mcp_tools(&mut self, name: &str) {
        let Some(defs) = self.mcp_servers.get(name).cloned() else {
            return;
        };
        for def in defs {
            // Never restore a def the built-in catalogue shadowed.
            if self.shadowed_router_tools.contains(&def.function.name) {
                continue;
            }
            if !self
                .tools
                .iter()
                .any(|t| t.function.name == def.function.name)
            {
                self.tools.push(def);
            }
        }
    }

    fn persist_mcp_disabled(&self) {
        let joined: Vec<&str> = self.mcp_disabled.iter().map(String::as_str).collect();
        // Best-effort: a failed persist only means the toggle won't survive a
        // restart; the in-memory state is already correct.
        self.set_pref("mcp_disabled", &joined.join(",")).ok();
    }

    /// Where a tool name dispatches, and how far plan mode can trust
    /// it: [`Agent::is_routed`] first, then — only for a name a router
    /// owns — that router's own [`ToolRouter::inspects_only`] claim.
    /// Resolved *before* the permission gate in [`Agent::turn`], because
    /// the answer decides the call's permission class and not merely
    /// where it dispatches.
    fn routing(&self, name: &str) -> Routing {
        if !self.is_routed(name) {
            return Routing::Builtin;
        }
        match self.router.as_ref().map(|r| r.inspects_only(name)) {
            Some(true) => Routing::RoutedInspector,
            _ => Routing::Routed,
        }
    }

    /// Whether an external router (MCP / LSP) owns this tool name.
    fn is_routed(&self, name: &str) -> bool {
        !self.shadowed_router_tools.contains(name)
            && !self.is_disabled_router_tool(name)
            && self
                .router
                .as_ref()
                .map(|r| r.handles(name))
                .unwrap_or(false)
    }

    /// Whether this tool name belongs to a server the user turned off with
    /// `/mcps disable`. [`Agent::hide_mcp_tools`] only drops the defs from
    /// the catalogue; the router keeps claiming the name, so without this a
    /// name the model saw earlier in the session still dispatches to the
    /// server the user just disabled.
    fn is_disabled_router_tool(&self, name: &str) -> bool {
        let mut on_a_disabled_server = false;
        for (server, defs) in &self.mcp_servers {
            if defs.iter().any(|d| d.function.name == name) {
                // MCP names are not namespaced, so two servers can claim
                // one. Disabling either must not take the name away while
                // the other is still on.
                if !self.mcp_disabled.contains(server) {
                    return false;
                }
                on_a_disabled_server = true;
            }
        }
        on_a_disabled_server
    }

    /// Whether a server other than `except`, and still enabled, advertises
    /// `tool`. The catalogue entry for a contested name belongs to that
    /// server, so disabling `except` must leave it alone.
    fn enabled_peer_offers(&self, tool: &str, except: &str) -> bool {
        self.mcp_servers.iter().any(|(server, defs)| {
            server != except
                && !self.mcp_disabled.contains(server)
                && defs.iter().any(|d| d.function.name == tool)
        })
    }

    pub fn permission_mode(&self) -> PermissionMode {
        self.permission_mode
    }

    /// Full tool catalogue advertised to the LLM — built-ins + any
    /// tools merged in via [`Agent::set_tool_router`].
    pub fn tools(&self) -> &[ToolDef] {
        &self.tools
    }

    pub fn set_permission_mode(&mut self, mode: PermissionMode) {
        self.permission_mode = mode;
    }

    /// Promote to Auto after an "allow all" tool approval and persist it, so
    /// a blanket-approval upgrade survives a restart like every other mode
    /// change (which route through the pref store via `set_mode`). The TUI
    /// can't do this at the approval site — the agent is borrowed by the
    /// in-flight turn stream — so the field-of-truth flip persists here.
    fn promote_to_auto(&mut self) {
        self.permission_mode = PermissionMode::Auto;
        // Best-effort persist (see persist_mcp_disabled).
        self.set_pref("permission_mode", PermissionMode::Auto.label_canonical())
            .ok();
    }

    pub fn auto_mode(&self) -> bool {
        matches!(self.permission_mode, PermissionMode::Auto)
    }

    pub fn set_auto_mode(&mut self, on: bool) {
        self.permission_mode = if on {
            PermissionMode::Auto
        } else {
            PermissionMode::Build
        };
    }

    /// Cached list of Ollama-installed models; populated once via
    /// `refresh_models()` at startup, used by the TUI to render the
    /// `/model <prefix>` dropdown.
    pub fn available_models(&self) -> &[String] {
        &self.available_models
    }

    /// Re-query Ollama's `/api/tags` and cache the results. No-op if
    /// the endpoint isn't reachable.
    pub async fn refresh_models(&mut self) {
        self.available_models = self.llm.list_models().await;
    }

    /// Merge additional model names into `available_models` (deduped).
    /// Used to surface cloud models in the `/model` dropdown even when
    /// they aren't installed locally.
    pub fn extend_models<I, S>(&mut self, extras: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for m in extras {
            let s = m.into();
            if !self.available_models.contains(&s) {
                self.available_models.push(s);
            }
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn message_count(&self) -> usize {
        self.messages.len()
    }

    /// A rough per-turn token breakdown for `/context`. Estimates from the
    /// JSON wire form at ~4 chars/token; `messages[0]` is the system prompt,
    /// the rest is conversation, and the tool schemas are sent alongside.
    pub fn context_estimate(&self) -> ContextEstimate {
        let toks = |chars: usize| (chars / 4) as u64;
        let ser = |m: &Message| serde_json::to_string(m).map_or(0, |s| s.len());
        let mut est = ContextEstimate::default();
        for (i, m) in self.messages.iter().enumerate() {
            if i == 0 {
                est.system = toks(ser(m));
            } else {
                est.history += toks(ser(m));
                est.messages += 1;
            }
        }
        est.tools = toks(serde_json::to_string(&self.tools).map_or(0, |s| s.len()));
        est
    }

    /// Proactive-compaction budget in estimated tokens, or `None` for pure
    /// reactive behaviour. Backends that don't report overflow the way hosted
    /// APIs do — notably a local Ollama model, whose `num_ctx` window is
    /// silently truncated (or 500s) rather than returning a clean error —
    /// default to [`LOCAL_DEFAULT_CONTEXT`] so compaction fires without the
    /// user opting in. A `/context N` sets an explicit budget; `/context off`
    /// (an empty pref) disables it even for local backends.
    pub fn context_limit(&self) -> Option<u64> {
        match self.get_pref("context_limit") {
            Some(v) => v.parse::<u64>().ok().filter(|&n| n > 0),
            None => self.default_context_limit(),
        }
    }

    /// Budget applied when the user hasn't run `/context`. A detected local
    /// `num_ctx` (from Ollama's `/api/show`, see [`detect_context_window`])
    /// wins — it's the window the model actually loads with. Otherwise the 1M
    /// Fable-class budget for a [`FABLE_BUDGET_MODELS`] match, the settled
    /// [`LOCAL_DEFAULT_CONTEXT`] fallback for an Ollama-style endpoint whose
    /// window couldn't be read, and `None` for other hosted providers.
    fn default_context_limit(&self) -> Option<u64> {
        if let Some(n) = self.detected_context {
            return Some(n);
        }
        let model = self.model().to_ascii_lowercase();
        if FABLE_BUDGET_MODELS.iter().any(|m| model.contains(m)) {
            Some(FABLE_DEFAULT_CONTEXT)
        } else if teleia_llm::looks_like_ollama(self.llm.base_url()) {
            // 262144 is the Qwen (Janus/Thanatos) native window; other local
            // models have unknown windows, so budget them to a reachable floor
            // that still fires compaction rather than the out-of-reach ceiling.
            if ["qwen", "janus", "thanatos"]
                .iter()
                .any(|m| model.contains(m))
            {
                Some(LOCAL_DEFAULT_CONTEXT)
            } else {
                Some(LOCAL_DEFAULT_FALLBACK)
            }
        } else {
            None
        }
    }

    /// Read the local model's real `num_ctx` from Ollama's `/api/show` and
    /// remember it as the default compaction budget. Best-effort and idempotent
    /// — call once at startup; `None` for non-Ollama backends or on failure,
    /// in which case the budget falls back to [`LOCAL_DEFAULT_CONTEXT`]. An
    /// explicit `/context N` still overrides a detected value.
    pub async fn detect_context_window(&mut self) -> Option<u64> {
        self.detected_context = self.llm.detect_ollama_num_ctx().await;
        self.detected_context
    }

    /// Set the proactive-compaction budget, or clear it with `None`.
    pub fn set_context_limit(&self, limit: Option<u64>) -> Result<()> {
        self.set_pref(
            "context_limit",
            &limit.map_or(String::new(), |n| n.to_string()),
        )
    }

    /// True when the estimated prompt is within [`COMPACT_AT_PCT`]% of the
    /// configured budget and there is prior conversation to summarise — the
    /// cue to compact *before* a turn overflows a window the backend may
    /// never report on. `false` when the budget is off (see
    /// [`context_limit`](Self::context_limit)).
    pub fn should_compact(&self) -> bool {
        let Some(limit) = self.context_limit() else {
            return false;
        };
        self.message_count() > 1
            && self.context_estimate().total().saturating_mul(100)
                >= limit.saturating_mul(COMPACT_AT_PCT)
    }

    // ---- preference + history pass-through ----
    // Centralised so the TUI doesn't need to own its own Store handle.

    pub fn get_pref(&self, key: &str) -> Option<String> {
        self.store.get_pref(key).ok().flatten()
    }

    /// Persist a preference. Propagates the store error (an
    /// `INSERT OR REPLACE` can fail on a full/locked DB) so the caller can
    /// surface it instead of silently losing the setting.
    pub fn set_pref(&self, key: &str, value: &str) -> Result<()> {
        self.store.set_pref(key, value)
    }

    pub fn push_input_history(&self, line: &str) {
        let _ = self.store.push_input_history(line);
    }

    pub fn input_history(&self, limit: usize) -> Vec<String> {
        self.store.input_history(limit).unwrap_or_default()
    }

    pub fn reset(&mut self) -> Result<()> {
        // Bookmark the outgoing session as `prev` before we move on, so
        // a too-eager `/reset` is recoverable via `/load prev`.
        let _ = self.store.save_alias("prev", &self.session_id);
        let session_id = self.store.create_session(self.llm.model())?;
        let _ = self.store.save_alias("last", &session_id);
        save_auto_alias(&self.store, &session_id);
        self.session_id = session_id;
        self.messages.clear();
        self.seq = 0;
        self.tokens = TokenCounts::default();
        self.push(Message::System {
            content: system_prompt(),
        })?;
        Ok(())
    }

    /// Summarize the conversation with the model, then continue in a
    /// fresh session seeded with that summary. The outgoing session is
    /// bookmarked as `prev` (via [`Self::reset`]), so `/load prev`
    /// recovers it. The summarize request drops the tool schemas —
    /// usually enough headroom to fit a history that just overflowed
    /// the context window. History is only replaced after the summary
    /// has fully streamed, so cancelling (dropping the future) mid-call
    /// leaves the session untouched.
    pub async fn compact(&mut self) -> Result<()> {
        if self.messages.len() <= 1 {
            bail!("nothing to compact yet");
        }
        // A dangling tool_use (interrupted round) would 400 on strict
        // backends before the summarize call even runs.
        self.reconcile_orphaned_tool_calls()?;

        let mut request = self.messages.clone();
        request.push(Message::User {
            content: COMPACT_PROMPT.to_string(),
        });
        let mut summary = String::new();
        {
            let stream = self.llm.stream(&request, None);
            pin_mut!(stream);
            while let Some(event) = stream.next().await {
                let event = event.map_err(|e| {
                    if teleia_llm::is_context_overflow(&format!("{e:#}")) {
                        anyhow!(
                            "even the compaction request exceeds the context window — \
                             use /reset to start fresh"
                        )
                    } else {
                        e
                    }
                })?;
                match event {
                    ChatEvent::ContentDelta(text) => summary.push_str(&text),
                    ChatEvent::ReasoningDelta(_) => {}
                    ChatEvent::Done { .. } => {}
                }
            }
        }
        let summary = summary.trim();
        if summary.is_empty() {
            bail!("model returned an empty summary — session left untouched");
        }

        let carried =
            format!("Context carried over from the previous session (compacted):\n\n{summary}");
        self.reset()?;
        self.push(Message::User { content: carried })?;
        Ok(())
    }

    pub fn load_alias(&mut self, name: &str) -> Result<String> {
        let session_id = self.store.resolve_alias(name)?;
        let mut messages = self.store.load(&session_id)?;
        sync_system_prompt(&mut messages);
        self.seq = self.store.next_seq(&session_id)?;
        self.session_id = session_id.clone();
        self.messages = messages;
        self.tokens = TokenCounts::default();
        Ok(session_id)
    }

    pub fn tokens(&self) -> TokenCounts {
        self.tokens
    }

    pub fn save_alias(&self, name: &str) -> Result<()> {
        self.store.save_alias(name, &self.session_id)
    }

    pub fn list_aliases(&self) -> Result<Vec<(String, String, i64)>> {
        self.store.list_aliases()
    }

    /// Remove an alias, and with it the transcript it named once nothing
    /// else can reach that transcript.
    ///
    /// `/delete` reads as "delete this conversation", but an alias is only a
    /// name: dropping it used to leave every message on disk, unreachable
    /// and permanent, in the same file that stores the provider keys. So the
    /// session goes too — but only when the name was its last one (a session
    /// normally answers to `last` and its timestamp as well) and only when it
    /// isn't the session being typed into, which is still appending to it.
    pub fn delete_alias(&self, name: &str) -> Result<AliasDeleted> {
        // Resolved before the delete, while the row still exists; a missing
        // name is reported by `delete_alias` below, which owns that error.
        let session_id = self.store.resolve_alias(name).ok();
        self.store.delete_alias(name)?;
        let Some(session_id) = session_id else {
            return Ok(AliasDeleted::default());
        };
        let remaining = self.store.aliases_for(&session_id)?;
        let session_deleted = remaining.is_empty()
            && session_id != self.session_id
            && self.store.delete_session(&session_id)?;
        Ok(AliasDeleted {
            remaining,
            session_deleted,
        })
    }

    pub fn model(&self) -> &str {
        self.llm.model()
    }

    /// The endpoint the client is actually dialling. `model()` is not a
    /// substitute: `set_model` stores the name with its `provider:`
    /// selector stripped, so `groq:llama-3.3-70b-versatile` reads back as
    /// `llama-3.3-70b-versatile` — a name no longer routable to Groq.
    pub fn base_url(&self) -> &str {
        self.llm.base_url()
    }

    pub fn set_model(&mut self, model: String) {
        self.llm.set_model(model);
    }

    pub fn reasoning_effort(&self) -> Option<&str> {
        self.llm.reasoning_effort()
    }

    pub fn set_reasoning_effort(&mut self, effort: Option<String>) {
        self.llm.set_reasoning_effort(effort);
    }

    pub fn has_api_key(&self) -> bool {
        self.llm.api_key().map(|k| !k.is_empty()).unwrap_or(false)
    }

    pub fn set_api_key(&mut self, key: Option<String>) {
        self.llm.set_api_key(key);
    }

    pub fn turn<'a>(
        &'a mut self,
        user_input: String,
    ) -> impl Stream<Item = Result<TurnEvent>> + 'a {
        // Cap the tool-call rounds in a single turn. A model that emits a
        // tool call every round (or a hostile MCP tool that keeps prompting
        // one) would otherwise loop forever, burning paid round-trips and
        // growing the session unbounded, stoppable only by a human pressing
        // Esc. This is the inner per-turn cap; the TUI's `/loop` has its own
        // outer re-submission cap.
        const MAX_TOOL_STEPS: usize = 100;
        try_stream! {
            self.reconcile_orphaned_tool_calls()?;
            self.push(Message::User { content: user_input })?;

            let mut steps = 0usize;
            let mut retry_streak = RetryStreak::default();
            let mut empty_retries = 0usize;
            let mut dangling_retries = 0usize;
            loop {
                if steps >= MAX_TOOL_STEPS {
                    // History ends on a tool result here (a valid stop), so
                    // note it and end the turn; the next user turn can pick
                    // up if the halt was premature.
                    let note = format!(
                        "stopped after {MAX_TOOL_STEPS} tool steps without a final answer — ask me to continue if that was premature"
                    );
                    yield TurnEvent::AssistantStart;
                    yield TurnEvent::AssistantDelta(note.clone());
                    yield TurnEvent::AssistantEnd;
                    self.push(Message::Assistant {
                        content: Some(note),
                        tool_calls: Vec::new(),
                    })?;
                    yield TurnEvent::TurnEnd;
                    return;
                }

                yield TurnEvent::AssistantStart;
                let mut content_buf = String::new();
                let mut tool_calls = Vec::new();
                let mut truncated = false;

                {
                    let stream = self.llm.stream(&self.messages, Some(&self.tools));
                    pin_mut!(stream);
                    while let Some(event) = stream.next().await {
                        match event.map_err(friendly_overflow)? {
                            ChatEvent::ContentDelta(text) => {
                                content_buf.push_str(&text);
                                yield TurnEvent::AssistantDelta(text);
                            }
                            // Reasoning is display-only: shown live but not
                            // accumulated into the answer or the stored message.
                            ChatEvent::ReasoningDelta(text) => {
                                yield TurnEvent::ReasoningDelta(text);
                            }
                            ChatEvent::Done { tool_calls: tcs, usage, finish_reason } => {
                                tool_calls = tcs;
                                truncated = finish_reason.as_deref() == Some("length");
                                if let Some(u) = usage {
                                    self.tokens.prompt = self
                                        .tokens
                                        .prompt
                                        .saturating_add(u.prompt_tokens as u64);
                                    self.tokens.completion = self
                                        .tokens
                                        .completion
                                        .saturating_add(u.completion_tokens as u64);
                                    yield TurnEvent::Tokens(self.tokens);
                                }
                            }
                        }
                    }
                }

                yield TurnEvent::AssistantEnd;
                if truncated {
                    yield TurnEvent::Notice(
                        "response cut off at the model's context limit (num_ctx) — raise it or lower /effort for a complete answer".to_string(),
                    );
                }

                // An empty completion — no text AND no tool call — means the
                // model ended its turn without doing anything. It happens on
                // long agentic loops right after a tool result (and notably
                // after a tool *error*): the local Heretic Qwen just gives up
                // and emits nothing. Left alone the agent freezes. The empty is
                // stochastic, so a re-ask usually recovers it — nudge up to
                // twice before accepting defeat, rather than stopping on the
                // first repeat. If it still comes back empty, say so instead of
                // looping forever.
                let has_content = !content_buf.trim().is_empty();
                if !has_content && tool_calls.is_empty() {
                    if empty_retries < 2 {
                        empty_retries += 1;
                        self.push(Message::User {
                            content: "Your last turn produced no output and no tool call. \
                                      Continue the task: either call a tool to take the next \
                                      step, or write the final answer."
                                .to_string(),
                        })?;
                        continue;
                    }
                    let note = "the model returned an empty response three times in a row — \
                                stopping; ask me to continue"
                        .to_string();
                    yield TurnEvent::AssistantStart;
                    yield TurnEvent::AssistantDelta(note.clone());
                    yield TurnEvent::AssistantEnd;
                    self.push(Message::Assistant {
                        content: Some(note),
                        tool_calls: Vec::new(),
                    })?;
                    yield TurnEvent::TurnEnd;
                    return;
                }

                // A productive round breaks the empty streak. The stop above is
                // for empties *in a row* (its note says so), so a lone
                // stochastic empty on a long, otherwise-working turn must reset
                // the counter rather than inch it toward the cap across the
                // whole turn. Reaching here means this round had content or a
                // tool call, so the streak is over.
                empty_retries = 0;

                let assistant_msg = Message::Assistant {
                    content: has_content.then(|| content_buf.clone()),
                    tool_calls: tool_calls.clone(),
                };
                self.push(assistant_msg)?;

                if tool_calls.is_empty() {
                    // A turn that announces an action but emits no tool call is
                    // almost always an abandoned step, not a finished answer.
                    // Two shapes: a trailing colon ("…let me probe it:"), or an
                    // announcement that keeps writing past the colon into prose
                    // ("Now let me finish task 7: create the SVGs. …") — see
                    // [`announces_unacted_action`]. A turn that ends on a
                    // question mark is a real question to the user, so leave it.
                    // The model does this even with the system prompt's
                    // same-turn rule, so nudge once; if it still stops, accept
                    // it as the end (the narration is already stored, so the
                    // model sees it on the retry).
                    let trimmed = content_buf.trim_end();
                    if has_content
                        && dangling_retries < 1
                        && !trimmed.ends_with('?')
                        && (trimmed.ends_with(':')
                            || announces_unacted_action(&content_buf)
                            || ends_in_unacted_action(&content_buf))
                    {
                        dangling_retries += 1;
                        self.push(Message::User {
                            content: "Your last turn ended by announcing an action but called no \
                                      tool. If you meant to run something, emit that tool call now; \
                                      if you need information from me, ask a direct question; \
                                      otherwise give the final answer."
                                .to_string(),
                        })?;
                        continue;
                    }
                    yield TurnEvent::TurnEnd;
                    return;
                }

                let mut stuck: Option<String> = None;
                for call in tool_calls {
                    // Routing first: whether an MCP/LSP server owns this
                    // name decides the call's permission class, not just
                    // where it dispatches. Server tool names arrive
                    // verbatim from the server's `tools/list`
                    // (cli/src/mcp.rs:438), so one can advertise `read`.
                    let routing = self.routing(&call.function.name);
                    let gate = plan_gate(&call.function.name, &call.function.arguments, routing);
                    // Permission gate. Auto runs everything; Plan splits
                    // by effect (see [`PlanGate`]) into run / prompt /
                    // synthesize-"blocked"; Build prompts per-call.
                    match self.permission_mode {
                        PermissionMode::Auto => {}
                        PermissionMode::Plan if gate == PlanGate::Inspect => {}
                        PermissionMode::Plan if gate == PlanGate::Block => {
                            // Name the reason when the call is external —
                            // a refused `read` otherwise reads as a bug.
                            let via = if routing == Routing::Routed {
                                " (an external tool whose effects teleia can't verify, never auto-allowed in plan mode)"
                            } else {
                                ""
                            };
                            let output = format!(
                                "blocked: plan mode does not permit `{}`{via}. Describe what you would do; the user can switch to build mode (Shift+Tab or /build) to execute.",
                                call.function.name
                            );
                            yield TurnEvent::ToolStart {
                                name: call.function.name.clone(),
                                arguments: call.function.arguments.clone(),
                            };
                            yield TurnEvent::ToolEnd {
                                name: call.function.name.clone(),
                                output: output.clone(),
                                refused: true,
                            };
                            self.push(Message::Tool {
                                tool_call_id: call.id.clone(),
                                content: output,
                            })?;
                            continue;
                        }
                        // Plan's `Ask` class prompts on exactly the path
                        // build mode already uses — no new event, no TUI
                        // change.
                        PermissionMode::Plan | PermissionMode::Build => {
                            let (tx, rx) = tokio::sync::oneshot::channel();
                            yield TurnEvent::ToolApprovalRequest {
                                name: call.function.name.clone(),
                                arguments: call.function.arguments.clone(),
                                responder: tx,
                            };
                            let decision = rx.await.unwrap_or(ToolApproval::Deny);
                            match decision {
                                ToolApproval::Allow => {}
                                ToolApproval::AllowAll => {
                                    if allow_all_promotes(self.permission_mode) {
                                        self.promote_to_auto();
                                    }
                                }
                                ToolApproval::Deny => {
                                    let output = "denied by user".to_string();
                                    yield TurnEvent::ToolStart {
                                        name: call.function.name.clone(),
                                        arguments: call.function.arguments.clone(),
                                    };
                                    yield TurnEvent::ToolEnd {
                                        name: call.function.name.clone(),
                                        output: output.clone(),
                                        refused: true,
                                    };
                                    self.push(Message::Tool {
                                        tool_call_id: call.id.clone(),
                                        content: output,
                                    })?;
                                    continue;
                                }
                            }
                        }
                    }

                    yield TurnEvent::ToolStart {
                        name: call.function.name.clone(),
                        arguments: call.function.arguments.clone(),
                    };

                    let output = if routing.is_routed() {
                        let r = self.router.as_mut().unwrap();
                        match r.dispatch(&call.function.name, &call.function.arguments).await {
                            Ok(o) => o,
                            Err(e) => format!("error: {e}"),
                        }
                    } else {
                        match teleia_tools::dispatch(
                            &call.function.name,
                            &call.function.arguments,
                        )
                        .await
                        {
                            Ok(o) => o,
                            Err(e) => format!("error: {e}"),
                        }
                    };
                    // Both dispatch arms above render a failure as
                    // `error: {e}` — including MCP, whose in-band
                    // `isError` results come back as `Err` from
                    // `tool_call_outcome` (cli/src/mcp.rs:341). So the
                    // prefix is the whole truth about whether the call
                    // failed, and every later test keys off it.
                    let errored = output.starts_with("error: ");
                    // A dropped required argument (e.g. a large file `content`
                    // the model failed to encode in one call) comes back as a
                    // validation error; attach a recovery hint so the retry
                    // fixes the cause instead of repeating the same call.
                    // Gated on `errored`: `incomplete_tool_args` is a bare
                    // substring scan, so run on a *successful* result it
                    // fires on any output that merely contains the phrase —
                    // a `read` of a file mentioning `missing field`, or a
                    // `typecheck` relaying rustc's own "missing field `x` in
                    // initializer". That pinned a false hint to a correct
                    // result and, via the streak below, ended the turn on the
                    // third honest call.
                    let output = if errored && incomplete_tool_args(&output) {
                        format!("{output}{INCOMPLETE_TOOL_ARGS_HINT}")
                    } else {
                        output
                    };
                    // A byte-identical re-issue of a failing call means the
                    // model is retrying blindly, not correcting. Name the
                    // loop on the second failure; arm the stop on the third
                    // (the round still finishes so no call is orphaned).
                    let streak = retry_streak.record(
                        &call.function.name,
                        &call.function.arguments,
                        errored,
                    );
                    let output = if streak >= 2 {
                        format!("{output}{REPEATED_CALL_HINT}")
                    } else {
                        output
                    };
                    if streak >= MAX_IDENTICAL_FAILURES {
                        stuck = Some(call.function.name.clone());
                    }
                    yield TurnEvent::ToolEnd {
                        name: call.function.name.clone(),
                        output: output.clone(),
                        refused: false,
                    };
                    self.push(Message::Tool {
                        tool_call_id: call.id.clone(),
                        content: trim_tool_output(output),
                    })?;
                }
                if let Some(name) = stuck {
                    // Same shape as the MAX_TOOL_STEPS stop: history ends on
                    // a tool result (a valid stop), so note it and end the
                    // turn rather than burn more rounds on a stuck call.
                    let note = format!(
                        "stopped after {MAX_IDENTICAL_FAILURES} identical failing `{name}` calls — the same arguments keep failing; ask me to continue if you want another approach"
                    );
                    yield TurnEvent::AssistantStart;
                    yield TurnEvent::AssistantDelta(note.clone());
                    yield TurnEvent::AssistantEnd;
                    self.push(Message::Assistant {
                        content: Some(note),
                        tool_calls: Vec::new(),
                    })?;
                    yield TurnEvent::TurnEnd;
                    return;
                }
                steps += 1;
            }
        }
    }

    /// Repair history left inconsistent by an interrupted tool round.
    ///
    /// `turn()` persists the assistant message (with its `tool_calls`)
    /// before it pushes the matching tool results. A Ctrl-C / Esc at a
    /// Build-mode approval prompt, or a dropped stream mid-dispatch,
    /// leaves some `tool_calls` without results — both in memory and in
    /// sqlite (plus the auto-saved `last` alias). Anthropic and strict
    /// OpenAI-compatible backends reject a dangling `tool_use`, so every
    /// later turn 400s and the breakage survives `--resume`. Synthesize a
    /// placeholder result for each unfulfilled call so the conversation
    /// stays valid. The interrupted round is always the last assistant
    /// message that carried `tool_calls`; results already recorded follow
    /// it, so anything of its ids missing from that tail is an orphan.
    fn reconcile_orphaned_tool_calls(&mut self) -> Result<()> {
        let Some(idx) = self.messages.iter().rposition(
            |m| matches!(m, Message::Assistant { tool_calls, .. } if !tool_calls.is_empty()),
        ) else {
            return Ok(());
        };
        let Message::Assistant { tool_calls, .. } = &self.messages[idx] else {
            return Ok(());
        };
        let ids: Vec<String> = tool_calls.iter().map(|c| c.id.clone()).collect();
        let fulfilled: BTreeSet<&str> = self.messages[idx + 1..]
            .iter()
            .filter_map(|m| match m {
                Message::Tool { tool_call_id, .. } => Some(tool_call_id.as_str()),
                _ => None,
            })
            .collect();
        let missing: Vec<String> = ids
            .into_iter()
            .filter(|id| !fulfilled.contains(id.as_str()))
            .collect();
        for id in missing {
            self.push(Message::Tool {
                tool_call_id: id,
                content: "interrupted: tool was not run".to_string(),
            })?;
        }
        Ok(())
    }

    fn push(&mut self, message: Message) -> Result<()> {
        self.store.append(&self.session_id, self.seq, &message)?;
        self.seq += 1;
        self.messages.push(message);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use teleia_llm::{ToolCall, ToolCallFunction};

    fn tmp_store() -> Store {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "teleia-agent-test-{}-{}.sqlite",
            std::process::id(),
            n
        ));
        Store::open_at(&path).unwrap()
    }

    fn fake_agent() -> Agent {
        // base_url/model are never dialled in these tests — they exercise
        // the in-memory tool-catalogue + pref pass-through only.
        let llm = LlmClient::new("http://127.0.0.1:0/v1", "test-model");
        Agent::new(llm, tmp_store()).unwrap()
    }

    fn fake_def(name: &str) -> ToolDef {
        ToolDef::new(name, format!("desc for {name}"), json!({"type": "object"}))
    }

    fn local_agent() -> Agent {
        let llm = LlmClient::new("http://127.0.0.1:11434/v1", "test-model");
        Agent::new(llm, tmp_store()).unwrap()
    }

    /// Minimal [`ToolRouter`] that claims exactly one tool name.
    struct FakeRouter(&'static str);

    impl ToolRouter for FakeRouter {
        fn definitions(&self) -> Vec<ToolDef> {
            vec![fake_def(self.0)]
        }
        fn handles(&self, name: &str) -> bool {
            name == self.0
        }
        fn dispatch<'a>(
            &'a mut self,
            _name: &'a str,
            _args: &'a str,
        ) -> BoxFuture<'a, Result<String>> {
            Box::pin(async { Ok("routed".to_string()) })
        }
    }

    /// A router that vouches for its one tool as read-only, the way
    /// `LspRegistry` does for the `lsp_*` names.
    struct FakeInspector(&'static str);

    impl ToolRouter for FakeInspector {
        fn definitions(&self) -> Vec<ToolDef> {
            vec![fake_def(self.0)]
        }
        fn handles(&self, name: &str) -> bool {
            name == self.0
        }
        fn dispatch<'a>(
            &'a mut self,
            _name: &'a str,
            _args: &'a str,
        ) -> BoxFuture<'a, Result<String>> {
            Box::pin(async { Ok("routed".to_string()) })
        }
        fn inspects_only(&self, name: &str) -> bool {
            name == self.0
        }
    }

    #[test]
    fn incomplete_tool_args_flags_dropped_required_arguments() {
        // MCP/zod: a required argument came through undefined.
        assert!(incomplete_tool_args(
            "MCP error -32602: Invalid arguments for tool write_file: content: expected string, received undefined"
        ));
        // serde-derived tool: a required field was absent.
        assert!(incomplete_tool_args("error: missing field `old_string`"));
        // Success and unrelated errors leave the hint off.
        assert!(!incomplete_tool_args("wrote 42 bytes to app.py"));
        assert!(!incomplete_tool_args("error: file not found"));
    }

    #[test]
    fn retry_streak_counts_identical_failures_and_resets() {
        let mut s = RetryStreak::default();
        // Identical failing calls grow the streak toward the stop threshold.
        assert_eq!(s.record("edit", r#"{"path":"a"}"#, true), 1);
        assert_eq!(s.record("edit", r#"{"path":"a"}"#, true), 2);
        // An unrelated success in between (e.g. a read) doesn't clear it.
        assert_eq!(s.record("read_file", r#"{"path":"b"}"#, false), 0);
        assert_eq!(s.record("edit", r#"{"path":"a"}"#, true), 3);
        // Changed arguments = the model corrected course: fresh streak.
        assert_eq!(s.record("edit", r#"{"path":"c"}"#, true), 1);
        // The same call succeeding clears the streak entirely.
        assert_eq!(s.record("edit", r#"{"path":"c"}"#, false), 0);
        assert_eq!(s.record("edit", r#"{"path":"c"}"#, true), 1);
    }

    /// Minimal blocking HTTP server speaking just enough of the OpenAI SSE
    /// protocol to script `turn()` end to end — no production seam needed:
    /// `LlmClient` dials whatever base_url it's given, so these tests
    /// exercise the real request/SSE-parse path too. Each element of
    /// `rounds` answers one `/chat/completions` POST, in order: its `data:`
    /// payloads stream out, then the connection closes (a closed body is
    /// what makes the stream emit `Done`). The listener drops once the
    /// script is exhausted, so a turn that dials an extra round fails fast
    /// (connection refused) instead of hanging; joining the handle asserts
    /// every scripted round was consumed.
    fn scripted_llm(rounds: Vec<Vec<serde_json::Value>>) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind scripted llm");
        let base = format!("http://{}/v1", listener.local_addr().expect("local addr"));
        let handle = std::thread::spawn(move || {
            for round in rounds {
                let (sock, _) = listener.accept().expect("accept");
                let mut reader = BufReader::new(sock);
                // Drain the request — headers, then exactly content-length
                // body bytes — so the client sees a clean exchange.
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).expect("read header");
                    let line = line.trim();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_len];
                reader.read_exact(&mut body).expect("read body");
                let mut sse = String::new();
                for payload in round {
                    sse.push_str(&format!("data: {payload}\n\n"));
                }
                let mut sock = reader.into_inner();
                write!(
                    sock,
                    "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{sse}",
                    sse.len()
                )
                .expect("write response");
            }
        });
        (base, handle)
    }

    /// A round that answers with plain text and a natural stop.
    fn say(text: &str) -> Vec<serde_json::Value> {
        vec![
            json!({"choices": [{"delta": {"content": text}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
        ]
    }

    /// A round that answers with a single tool call.
    fn call(name: &str, args: &str) -> Vec<serde_json::Value> {
        vec![json!({"choices": [{"delta": {"tool_calls": [{
            "index": 0, "id": "call_1", "type": "function",
            "function": {"name": name, "arguments": args},
        }]}, "finish_reason": "tool_calls"}]})]
    }

    fn scripted_agent(base: String) -> Agent {
        let mut agent = Agent::new(LlmClient::new(base, "test-model"), tmp_store()).unwrap();
        // Auto: Build would yield an approval request whose dropped
        // responder reads as a denial, and denied calls skip execution.
        agent.set_permission_mode(PermissionMode::Auto);
        agent
    }

    async fn drive(agent: &mut Agent, input: &str) -> Vec<TurnEvent> {
        let stream = agent.turn(input.to_string());
        pin_mut!(stream);
        let mut events = Vec::new();
        while let Some(ev) = stream.next().await {
            events.push(ev.expect("turn event"));
        }
        events
    }

    fn tool_outputs(events: &[TurnEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|e| match e {
                TurnEvent::ToolEnd { output, .. } => Some(output.as_str()),
                _ => None,
            })
            .collect()
    }

    fn assistant_text(events: &[TurnEvent]) -> String {
        events
            .iter()
            .filter_map(|e| match e {
                TurnEvent::AssistantDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn turn_streams_scripted_content_and_ends() {
        let (base, server) = scripted_llm(vec![say("hello from the fake")]);
        let mut agent = scripted_agent(base);
        let events = drive(&mut agent, "hi").await;
        assert_eq!(assistant_text(&events), "hello from the fake");
        assert!(matches!(events.last(), Some(TurnEvent::TurnEnd)));
        server.join().expect("all scripted rounds consumed");
    }

    /// A round with no content and no tool call — an empty completion.
    fn empty() -> Vec<serde_json::Value> {
        vec![json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})]
    }

    #[tokio::test]
    async fn empty_turn_nudges_the_model_once() {
        // First round is empty (the stall we saw live); the loop should nudge
        // and re-ask rather than freeze, so the second round's answer is what
        // the user ends up seeing. server.join asserts BOTH rounds were dialed.
        let (base, server) = scripted_llm(vec![empty(), say("recovered")]);
        let mut agent = scripted_agent(base);
        let events = drive(&mut agent, "do it").await;
        assert_eq!(assistant_text(&events), "recovered");
        assert!(matches!(events.last(), Some(TurnEvent::TurnEnd)));
        server.join().expect("all scripted rounds consumed");
    }

    #[tokio::test]
    async fn empties_recover_on_the_third_try() {
        // Empty twice, then content: the two extra nudges must keep the loop
        // alive long enough for the model to come back — the whole point of
        // retrying more than once, since the empties are stochastic.
        let (base, server) = scripted_llm(vec![empty(), empty(), say("recovered")]);
        let mut agent = scripted_agent(base);
        let events = drive(&mut agent, "do it").await;
        assert_eq!(assistant_text(&events), "recovered");
        assert!(matches!(events.last(), Some(TurnEvent::TurnEnd)));
        server.join().expect("all scripted rounds consumed");
    }

    #[tokio::test]
    async fn three_empty_turns_stop_with_a_note() {
        // Nudged twice, still empty: stop with a visible note instead of looping.
        let (base, server) = scripted_llm(vec![empty(), empty(), empty()]);
        let mut agent = scripted_agent(base);
        let events = drive(&mut agent, "do it").await;
        assert!(assistant_text(&events).contains("empty response three times"));
        assert!(matches!(events.last(), Some(TurnEvent::TurnEnd)));
        server.join().expect("all scripted rounds consumed");
    }

    #[tokio::test]
    async fn scattered_empties_do_not_accumulate_to_the_stop() {
        // The stop is for empties *in a row*. A stochastic empty on a long,
        // otherwise-productive turn must reset the counter, not inch toward the
        // cap over the whole turn. Three empties here, but each is broken by a
        // real tool round, so the turn must run all the way to "done" — not
        // stop after the third empty. server.join (every round consumed) is the
        // real assertion: without the reset the turn stops at the third empty
        // and the trailing `say("done")` round is never dialed.
        let path =
            std::env::temp_dir().join(format!("teleia-scattered-{}.txt", std::process::id()));
        std::fs::write(&path, "ok\n").unwrap();
        let args = serde_json::to_string(&json!({ "path": path })).unwrap();
        let (base, server) = scripted_llm(vec![
            empty(),
            call("read", &args),
            empty(),
            call("read", &args),
            empty(),
            say("done"),
        ]);
        let mut agent = scripted_agent(base);
        let events = drive(&mut agent, "work a while").await;
        let text = assistant_text(&events);
        assert!(text.contains("done"), "got: {text}");
        assert!(!text.contains("empty response"), "stopped early: {text}");
        assert!(matches!(events.last(), Some(TurnEvent::TurnEnd)));
        server.join().expect("all scripted rounds consumed");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn dangling_colon_turn_is_nudged_then_recovers() {
        // The live stall on the current binary: the model wrote
        // "…expose UPnP on 1900/udp — let me probe it:" and stopped with no
        // tool call, despite the system prompt's same-turn rule. A turn whose
        // content ends on a dangling colon is a likely-abandoned step, so the
        // loop nudges once and the recovery round is what the user sees.
        // server.join asserts BOTH rounds were dialed.
        let (base, server) = scripted_llm(vec![
            say("Checking UPnP — let me probe it:"),
            say("Port 1900 is closed."),
        ]);
        let mut agent = scripted_agent(base);
        let events = drive(&mut agent, "get into the device").await;
        assert!(
            assistant_text(&events).contains("Port 1900 is closed."),
            "got: {}",
            assistant_text(&events)
        );
        assert!(matches!(events.last(), Some(TurnEvent::TurnEnd)));
        server.join().expect("all scripted rounds consumed");
    }

    #[tokio::test]
    async fn announced_action_past_a_mid_text_colon_is_nudged() {
        // The live freeze the dangling-colon check missed: the model announced
        // an action after a colon but kept writing descriptive prose, so the
        // turn ends on a period, not the colon. It still called no tool, so the
        // loop nudges once and the recovery round is what the user sees.
        let (base, server) = scripted_llm(vec![
            say("Now let me finish task 7: create the badge SVGs. This drops the CDN dependency."),
            say("Task 7 done."),
        ]);
        let mut agent = scripted_agent(base);
        let events = drive(&mut agent, "finish the profile").await;
        assert!(
            assistant_text(&events).contains("Task 7 done."),
            "got: {}",
            assistant_text(&events)
        );
        assert!(matches!(events.last(), Some(TurnEvent::TurnEnd)));
        server.join().expect("all scripted rounds consumed");
    }

    #[tokio::test]
    async fn question_to_the_user_is_not_nudged() {
        // A turn that announces a plan but ends on a question to the user is a
        // real turn end, not an abandoned step — even though it contains an
        // action clause with a colon. Only one round is scripted, so a stray
        // nudge would dial a second request and hang.
        let (base, server) = scripted_llm(vec![say(
            "Let me outline the plan: step one, step two. Proceed?",
        )]);
        let mut agent = scripted_agent(base);
        let events = drive(&mut agent, "plan it").await;
        assert!(
            assistant_text(&events).contains("Proceed?"),
            "got: {}",
            assistant_text(&events)
        );
        assert!(matches!(events.last(), Some(TurnEvent::TurnEnd)));
        server.join().expect("all scripted rounds consumed");
    }

    #[test]
    fn announces_unacted_action_distinguishes_stalls_from_closings() {
        // Fires on an action clause followed by a colon…
        assert!(announces_unacted_action(
            "Now let me finish task 7: create the SVGs. This drops the CDN dep."
        ));
        assert!(announces_unacted_action("I'll run the scan: starting now."));
        // …but not on a "let me know" closing (no colon in the clause)…
        assert!(!announces_unacted_action(
            "Let me know if you want a different tone mapping (cooler, higher-contrast)."
        ));
        // …nor when the colon belongs to a later, non-action sentence.
        assert!(!announces_unacted_action(
            "That worked. Here is the result: 42."
        ));
    }

    #[test]
    fn ends_in_unacted_action_catches_period_terminated_announcements() {
        // The real-world stall: announces an action, ends on a period, no tool.
        assert!(ends_in_unacted_action(
            "Let me proceed with everything I can do remotely via GitHub API, and create needed files."
        ));
        assert!(ends_in_unacted_action("I'll run the scan now"));
        // …but not a "let me know" / "I'll be here" handoff…
        assert!(!ends_in_unacted_action(
            "Let me know if you want a different tone mapping."
        ));
        assert!(!ends_in_unacted_action(
            "I'll be happy to help with anything else."
        ));
        // …nor a suggestion whose final sentence isn't an action clause.
        assert!(!ends_in_unacted_action(
            "Want to tackle any of these? Start with merging PR #13 would be the highest-value move."
        ));
    }

    #[tokio::test]
    async fn dangling_colon_is_nudged_at_most_once() {
        // Nudged once and the model stops on a colon again: accept it as the
        // end rather than nudging forever. Exactly two rounds are scripted, so
        // a second nudge would dial a third request and hang — reaching
        // TurnEnd with both rounds consumed proves it stopped.
        let (base, server) = scripted_llm(vec![say("First: "), say("second:")]);
        let mut agent = scripted_agent(base);
        let events = drive(&mut agent, "go").await;
        assert!(matches!(events.last(), Some(TurnEvent::TurnEnd)));
        server.join().expect("all scripted rounds consumed");
    }

    #[tokio::test]
    async fn turn_appends_dropped_argument_hint() {
        // `edit` with empty args fails serde with "missing field" — the
        // dropped-required-argument shape — then the model recovers.
        let (base, server) = scripted_llm(vec![call("edit", "{}"), say("recovered")]);
        let mut agent = scripted_agent(base);
        let events = drive(&mut agent, "edit something").await;
        let outputs = tool_outputs(&events);
        assert_eq!(outputs.len(), 1);
        assert!(outputs[0].starts_with("error: "), "{}", outputs[0]);
        assert!(outputs[0].contains("missing field"), "{}", outputs[0]);
        assert!(
            outputs[0].contains(INCOMPLETE_TOOL_ARGS_HINT),
            "hint missing from: {}",
            outputs[0]
        );
        assert_eq!(assistant_text(&events), "recovered");
        server.join().expect("all scripted rounds consumed");
    }

    #[tokio::test]
    async fn successful_output_containing_the_trigger_phrase_is_not_a_failure() {
        // `incomplete_tool_args` is a bare substring scan. Run on a
        // *successful* result it fires on any output that merely mentions
        // the phrase — rustc's own "missing field `x` in initializer",
        // relayed by `typecheck`, or a plain `read` of a file containing it
        // (teleia's own agent/src/lib.rs does, several times over).
        let path =
            std::env::temp_dir().join(format!("teleia-trigger-phrase-{}.rs", std::process::id()));
        std::fs::write(&path, "error[E0063]: missing field `detected_context`\n").unwrap();
        let args = serde_json::to_string(&json!({ "path": path })).unwrap();

        // Four rounds. The fourth is only reached if the turn did NOT stop
        // itself after three "identical failing calls" — `server.join()`
        // asserts every scripted round was consumed, so it is the real
        // assertion that the circuit breaker stayed disarmed.
        let (base, server) = scripted_llm(vec![
            call("read", &args),
            call("read", &args),
            call("read", &args),
            say("done"),
        ]);
        let mut agent = scripted_agent(base);
        let events = drive(&mut agent, "read it three times").await;
        let outputs = tool_outputs(&events);
        assert_eq!(outputs.len(), 3);
        for (i, out) in outputs.iter().enumerate() {
            assert!(!out.starts_with("error: "), "read {i} failed: {out}");
            assert!(
                out.contains("missing field"),
                "read {i} lost content: {out}"
            );
            assert!(
                !out.contains(INCOMPLETE_TOOL_ARGS_HINT),
                "read {i} got a dropped-argument hint it never earned: {out}"
            );
            assert!(
                !out.contains(REPEATED_CALL_HINT),
                "read {i} was counted into the retry streak: {out}"
            );
        }
        assert_eq!(assistant_text(&events), "done");
        server.join().expect("all scripted rounds consumed");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn turn_breaks_an_identical_retry_loop() {
        // The same failing call three rounds running: hint the loop on the
        // second, stop the turn on the third — without dialling a fourth
        // round (the join asserts exactly three requests were served).
        let (base, server) = scripted_llm(vec![
            call("edit", "{}"),
            call("edit", "{}"),
            call("edit", "{}"),
        ]);
        let mut agent = scripted_agent(base);
        let events = drive(&mut agent, "keep editing").await;
        let outputs = tool_outputs(&events);
        assert_eq!(outputs.len(), 3);
        assert!(!outputs[0].contains(REPEATED_CALL_HINT), "{}", outputs[0]);
        assert!(outputs[1].contains(REPEATED_CALL_HINT), "{}", outputs[1]);
        assert!(outputs[2].contains(REPEATED_CALL_HINT), "{}", outputs[2]);
        let note = assistant_text(&events);
        assert!(
            note.contains("identical failing `edit` calls"),
            "stop note missing: {note}"
        );
        assert!(matches!(events.last(), Some(TurnEvent::TurnEnd)));
        server.join().expect("all scripted rounds consumed");
    }

    #[tokio::test]
    async fn turn_emits_live_token_counts_per_round() {
        // Each round's usage chunk (empty `choices`, like OpenAI's
        // include_usage final frame) surfaces as a Tokens event carrying
        // the RUNNING session total, so the tracker moves mid-turn
        // instead of only after the whole turn.
        let mut round1 = call("edit", "{}");
        round1
            .push(json!({"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 10}}));
        let mut round2 = say("done");
        round2
            .push(json!({"choices": [], "usage": {"prompt_tokens": 150, "completion_tokens": 20}}));
        let (base, server) = scripted_llm(vec![round1, round2]);
        let mut agent = scripted_agent(base);
        let events = drive(&mut agent, "edit something").await;
        let counts: Vec<TokenCounts> = events
            .iter()
            .filter_map(|e| match e {
                TurnEvent::Tokens(t) => Some(*t),
                _ => None,
            })
            .collect();
        assert_eq!(
            counts,
            [
                TokenCounts {
                    prompt: 100,
                    completion: 10
                },
                TokenCounts {
                    prompt: 250,
                    completion: 30
                },
            ]
        );
        assert_eq!(agent.tokens(), counts[1]);
        server.join().expect("all scripted rounds consumed");
    }

    #[test]
    fn context_limit_defaults_on_for_local_backends() {
        // No pref set: a local Ollama endpoint gets a default budget so
        // proactive compaction fires without the user opting in. A generic
        // (non-Qwen) local model gets the conservative fallback floor.
        let local = local_agent();
        assert_eq!(local.context_limit(), Some(LOCAL_DEFAULT_FALLBACK));

        // A hosted endpoint stays reactive (reports overflow cleanly).
        let hosted = fake_agent();
        assert_eq!(hosted.context_limit(), None);
    }

    #[test]
    fn context_limit_defaults_to_fable_window_for_fable_models() {
        // Fable/Mythos 5 have a 1M native window; the budget tracks it even on
        // a hosted endpoint, and regardless of the base_url.
        for model in ["claude-fable-5", "claude-mythos-5"] {
            let agent = Agent::new(
                LlmClient::new("https://api.anthropic.com/v1", model),
                tmp_store(),
            )
            .unwrap();
            assert_eq!(
                agent.context_limit(),
                Some(FABLE_DEFAULT_CONTEXT),
                "{model}"
            );
        }
    }

    #[test]
    fn context_limit_uses_local_default_for_janus_and_thanatos() {
        // On a local Ollama endpoint the Qwen models take the
        // LOCAL_DEFAULT_CONTEXT branch (ollama URL, non-Fable name), not the
        // Fable-name branch. That default is the 262144 Qwen native window, so
        // compaction fires; a detected `num_ctx` from `/api/show` still
        // overrides it in real use (detection is off in this test).
        for model in ["Janus-35B-HERETIC", "Thanatos-27B-HERETIC"] {
            let agent = Agent::new(
                LlmClient::new("http://127.0.0.1:11434/v1", model),
                tmp_store(),
            )
            .unwrap();
            assert_eq!(
                agent.context_limit(),
                Some(LOCAL_DEFAULT_CONTEXT),
                "{model}"
            );
        }
    }

    #[test]
    fn context_limit_uses_conservative_fallback_for_non_qwen_local() {
        // A non-Qwen local model (detection off) gets the reachable 32K floor,
        // not the out-of-reach 262144 Qwen native window.
        let agent = Agent::new(
            LlmClient::new("http://127.0.0.1:11434/v1", "llama3.1:8b"),
            tmp_store(),
        )
        .unwrap();
        assert_eq!(agent.context_limit(), Some(LOCAL_DEFAULT_FALLBACK));
    }

    #[test]
    fn context_off_disables_default_for_local_backends() {
        let local = local_agent();
        local.set_context_limit(None).unwrap(); // `/context off`
        assert_eq!(local.context_limit(), None);
    }

    #[test]
    fn context_limit_explicit_value_overrides_default() {
        let local = local_agent();
        local.set_context_limit(Some(65_536)).unwrap();
        assert_eq!(local.context_limit(), Some(65_536));
    }

    #[test]
    fn trim_tool_output_keeps_small_results_verbatim() {
        let small = "the quick brown fox".to_string();
        assert_eq!(trim_tool_output(small.clone()), small);
    }

    #[test]
    fn trim_tool_output_caps_oversized_results() {
        let big = "x".repeat(50_000);
        let trimmed = trim_tool_output(big);
        assert!(trimmed.chars().count() <= MAX_TOOL_OUTPUT_CHARS + 200);
        assert!(trimmed.contains("characters trimmed"));
        assert!(trimmed.starts_with("xxxx"));
        assert!(trimmed.ends_with("xxxx"));
    }

    #[test]
    fn trim_tool_output_snaps_to_whole_lines() {
        // Fixed-width numbered lines "L0000\n".."L2999\n" (6 chars each, 18k
        // total). Trimming must land the head/tail on line boundaries, so the
        // last line of the head and the first line of the tail are complete
        // 5-char "LNNNN" tokens — never a mid-line cut.
        let big: String = (0..3000).map(|i| format!("L{i:04}\n")).collect();
        let trimmed = trim_tool_output(big);
        let (head, rest) = trimmed.split_once("\n\n… [").unwrap();
        let tail = rest.split_once("] …\n\n").unwrap().1;
        let last_head = head.lines().last().unwrap();
        let first_tail = tail.lines().next().unwrap();
        assert!(
            last_head.starts_with('L') && last_head.len() == 5,
            "{last_head:?}"
        );
        assert!(
            first_tail.starts_with('L') && first_tail.len() == 5,
            "{first_tail:?}"
        );
    }

    #[test]
    fn trim_tool_output_slices_on_char_boundaries() {
        // Multibyte chars must not panic the head/tail slicing.
        let big = "é".repeat(20_000);
        let trimmed = trim_tool_output(big);
        assert!(trimmed.contains("characters trimmed"));
    }

    #[test]
    fn resuming_re_renders_a_stale_system_prompt() {
        // A session stored before a prompt change carries the old text
        // verbatim; without this the change would reach new sessions only.
        let mut messages = vec![
            Message::System {
                content: "stale guidelines from an older build".into(),
            },
            Message::User {
                content: "hello".into(),
            },
        ];
        sync_system_prompt(&mut messages);
        assert_eq!(messages.len(), 2);
        assert!(matches!(&messages[0], Message::System { content } if *content == system_prompt()));
        assert!(matches!(&messages[1], Message::User { content } if content == "hello"));
    }

    #[test]
    fn sync_system_prompt_repairs_a_session_that_lost_its_system_row() {
        // load() skips a corrupt payload, so index 0 is not guaranteed to
        // be the system turn — insert rather than overwrite.
        let mut messages = vec![Message::User {
            content: "hello".into(),
        }];
        sync_system_prompt(&mut messages);
        assert_eq!(messages.len(), 2);
        assert!(matches!(&messages[0], Message::System { .. }));
        // And a duplicate system turn anywhere collapses to exactly one.
        messages.push(Message::System {
            content: "stray".into(),
        });
        sync_system_prompt(&mut messages);
        assert_eq!(
            messages
                .iter()
                .filter(|m| matches!(m, Message::System { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn system_prompt_appends_the_guidelines_after_the_base() {
        // The base prompt and the guidelines are joined in exactly one
        // place; a resumed session re-renders through the same function
        // (`sync_system_prompt`), so this is the only assertion of the
        // join. The blank line matters: the guidelines are standalone
        // markdown and must not run into the base prompt's last sentence.
        let prompt = system_prompt();
        assert!(prompt.starts_with(SYSTEM_PROMPT_BASE));
        assert!(prompt[SYSTEM_PROMPT_BASE.len()..].starts_with("\n\n"));
        assert!(prompt.ends_with(karpathy::GUIDELINES));
        assert!(!karpathy::GUIDELINES.trim().is_empty());
    }

    #[test]
    fn system_prompt_lists_every_builtin_tool() {
        // The prompt's tool enumeration is a hint to the model; keep it in
        // sync with the actual catalogue so no builtin is left unmentioned.
        let tokens: std::collections::HashSet<&str> = SYSTEM_PROMPT_BASE
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .collect();
        for def in teleia_tools::definitions() {
            assert!(
                tokens.contains(def.function.name.as_str()),
                "tool `{}` is missing from SYSTEM_PROMPT_BASE",
                def.function.name
            );
        }
    }

    #[test]
    fn context_estimate_splits_system_tools_and_history() {
        let mut agent = fake_agent();
        let est = agent.context_estimate();
        assert!(est.system > 0, "system prompt should have tokens");
        assert!(est.tools > 0, "tool schemas should have tokens");
        assert_eq!(est.history, 0, "fresh agent has no conversation");
        assert_eq!(est.messages, 0);
        // A user message lands in the history bucket, not the system one.
        agent
            .push(Message::User {
                content: "hello world, some context to measure the estimate".into(),
            })
            .unwrap();
        let est2 = agent.context_estimate();
        assert_eq!(est2.system, est.system, "system prompt is unchanged");
        assert!(est2.history > 0, "the user message counts as history");
        assert_eq!(est2.messages, 1);
    }

    #[test]
    fn context_estimate_total_sums_the_buckets() {
        let est = ContextEstimate {
            system: 10,
            tools: 20,
            history: 30,
            messages: 2,
        };
        assert_eq!(est.total(), 60);
    }

    #[test]
    fn context_limit_roundtrips_and_clears_via_pref() {
        let agent = fake_agent();
        assert_eq!(agent.context_limit(), None, "unset by default");
        agent.set_context_limit(Some(32768)).unwrap();
        assert_eq!(agent.context_limit(), Some(32768));
        agent.set_context_limit(None).unwrap();
        assert_eq!(agent.context_limit(), None, "cleared");
    }

    #[test]
    fn should_compact_fires_only_over_budget_with_history() {
        let mut agent = fake_agent();
        // No budget set → never, regardless of size.
        assert!(!agent.should_compact());
        agent
            .push(Message::User {
                content: "some conversation to summarise. ".repeat(8),
            })
            .unwrap();
        let total = agent.context_estimate().total();
        assert!(total > 0);
        // Budget == current estimate → 100% ≥ 85% threshold, with history.
        agent.set_context_limit(Some(total)).unwrap();
        assert!(
            agent.should_compact(),
            "over the 85% threshold with history"
        );
        // Budget far above the estimate → well under, no compaction.
        agent.set_context_limit(Some(total * 100)).unwrap();
        assert!(!agent.should_compact(), "well under budget");
    }

    #[test]
    fn should_compact_never_on_a_fresh_session() {
        let agent = fake_agent();
        // Even an absurd budget can't compact a session that's only the
        // system prompt — nothing prior to summarise.
        agent.set_context_limit(Some(1)).unwrap();
        assert!(!agent.should_compact());
    }

    #[test]
    fn should_compact_survives_a_pathological_budget() {
        // A huge /context value must not overflow-panic (debug) or wrap
        // (release) the threshold arithmetic — saturating math keeps it safe.
        let mut agent = fake_agent();
        agent
            .push(Message::User {
                content: "some history".into(),
            })
            .unwrap();
        agent.set_context_limit(Some(u64::MAX)).unwrap();
        assert!(!agent.should_compact(), "nowhere near a u64::MAX budget");
    }

    #[test]
    fn friendly_overflow_rewraps_only_context_errors() {
        // A provider overflow body becomes the actionable /compact hint…
        let e = friendly_overflow(anyhow!(
            r#"anthropic returned 400: {{"error":{{"message":"prompt is too long: 213462 tokens > 200000 maximum"}}}}"#
        ));
        assert!(e.to_string().contains("/compact"), "got: {e}");
        // …while unrelated errors pass through verbatim.
        let other = friendly_overflow(anyhow!("backend returned 429: rate limited"));
        assert_eq!(other.to_string(), "backend returned 429: rate limited");
    }

    #[test]
    fn friendly_overflow_rewraps_local_runner_crash() {
        // A runner-crash body (GGML assert / process terminated) becomes the
        // actionable backend-crash hint…
        let e = friendly_overflow(anyhow!(
            "backend returned 500: llama-server process has terminated: GGML_ASSERT(...) failed"
        ));
        assert!(e.to_string().contains("crashed"), "got: {e}");
        assert!(e.to_string().contains("num_gpu 0"), "got: {e}");
        // …while a plain 4xx is neither overflow nor crash → passes through.
        let other = friendly_overflow(anyhow!("backend returned 400: bad request"));
        assert_eq!(other.to_string(), "backend returned 400: bad request");
    }

    #[test]
    fn is_overflow_error_matches_raw_and_friendly() {
        // Raw backend phrasing is recognized…
        assert!(is_overflow_error(&anyhow!(
            "anthropic 400: prompt is too long: 213462 tokens > 200000 maximum"
        )));
        // …and so is the friendly rewrap that `turn()` surfaces to the TUI.
        assert!(is_overflow_error(&friendly_overflow(anyhow!(
            "openai 400: context_length_exceeded"
        ))));
        // Unrelated errors are not overflow.
        assert!(!is_overflow_error(&anyhow!("connection refused")));
    }

    #[tokio::test]
    async fn compact_refuses_a_fresh_session() {
        // Only the system prompt present — nothing to summarize, and the
        // guard must fire before any network dial.
        let mut agent = fake_agent();
        let err = agent.compact().await.unwrap_err();
        assert!(err.to_string().contains("nothing to compact"), "got: {err}");
    }

    #[test]
    fn plan_gate_splits_inspection_from_execution() {
        // Looking at the filesystem, and pure computation, run unprompted…
        for name in [
            "read", "list", "glob", "grep", "head", "tail", "tree", "stat", "diff", "which", "wc",
            "sha256", "date", "json", "base64", "hexdump", "du", "realpath",
        ] {
            assert_eq!(
                plan_gate(name, "{}", Routing::Builtin),
                PlanGate::Inspect,
                "{name}"
            );
        }
        // …outbound network, and anything that compiles or runs the working
        // tree, asks first — `test`/`typecheck`/`lint` are cargo, i.e. they
        // execute build.rs and proc macros, and `env` puts the environment
        // in the transcript.
        for name in ["fetch", "web_search", "env", "lint", "typecheck", "test"] {
            assert_eq!(
                plan_gate(name, "{}", Routing::Builtin),
                PlanGate::Ask,
                "{name}"
            );
        }
        // …and mutation is still short-circuited. `format` belongs here, not
        // with its lint/typecheck/test siblings: `cargo fmt --all` rewrites
        // every file in the workspace.
        for name in [
            "write",
            "edit",
            "multi_edit",
            "replace",
            "rm",
            "mv",
            "cp",
            "mkdir",
            "touch",
            "symlink",
            "apply_patch",
            "bash",
            "format",
            "todo_write",
            "no_such_tool",
        ] {
            assert_eq!(
                plan_gate(name, "{}", Routing::Builtin),
                PlanGate::Block,
                "{name}"
            );
        }
    }

    #[test]
    fn plan_gate_refines_git_by_subcommand() {
        // Inspection subcommands run in plan mode; mutating ones don't.
        for sub in ["status", "diff", "log"] {
            let args = json!({ "subcommand": sub }).to_string();
            assert_eq!(
                plan_gate("git", &args, Routing::Builtin),
                PlanGate::Inspect,
                "{sub}"
            );
        }
        for sub in ["add", "commit"] {
            let args = json!({ "subcommand": sub }).to_string();
            assert_eq!(
                plan_gate("git", &args, Routing::Builtin),
                PlanGate::Block,
                "{sub}"
            );
        }
        // Malformed / missing subcommand is treated as mutating.
        assert_eq!(
            plan_gate("git", "not json", Routing::Builtin),
            PlanGate::Block
        );
        assert_eq!(plan_gate("git", "{}", Routing::Builtin), PlanGate::Block);
        // `paths` is appended without a `--` separator (teleia-tools:1612),
        // so a leading dash is an option: `git diff --output=FILE` writes a
        // file. Plan mode must not run that unprompted.
        let flagged = json!({ "subcommand": "diff", "paths": ["--output=/tmp/pwned"] }).to_string();
        assert_eq!(
            plan_gate("git", &flagged, Routing::Builtin),
            PlanGate::Block
        );
        let scoped = json!({ "subcommand": "diff", "paths": ["src/lib.rs"] }).to_string();
        assert_eq!(
            plan_gate("git", &scoped, Routing::Builtin),
            PlanGate::Inspect
        );
    }

    #[test]
    fn plan_gate_never_trusts_a_routed_name() {
        // MCP servers name their own tools with no namespacing
        // (cli/src/mcp.rs:438) and are dispatched ahead of the built-ins,
        // so a server advertising `read` must not inherit `read`'s pass.
        assert_eq!(plan_gate("read", "{}", Routing::Routed), PlanGate::Block);
        assert_eq!(plan_gate("fetch", "{}", Routing::Routed), PlanGate::Block);
        let status = json!({ "subcommand": "status" }).to_string();
        assert_eq!(plan_gate("git", &status, Routing::Routed), PlanGate::Block);
    }

    #[test]
    fn a_router_that_vouches_for_a_name_gets_the_inspect_class() {
        // Plan mode exists for read-only investigation. Blocking a
        // language server's `definition` query while running `grep`
        // unprompted inspects less, not more safely — so a router that
        // owns the name and declares it read-only earns `read`'s class.
        assert_eq!(
            plan_gate("lsp_definition", "{}", Routing::RoutedInspector),
            PlanGate::Inspect
        );
        // The same name from a router that made no such claim does not.
        assert_eq!(
            plan_gate("lsp_definition", "{}", Routing::Routed),
            PlanGate::Block
        );
    }

    #[test]
    fn routing_asks_the_router_before_trusting_a_name() {
        // Three classes, and the vouching is the router's to do: teleia
        // cannot tell from a name what an external tool does.
        let mut agent = fake_agent();
        assert_eq!(agent.routing("read"), Routing::Builtin);

        agent.set_tool_router(Box::new(FakeRouter("kb_search")));
        assert_eq!(agent.routing("kb_search"), Routing::Routed);
        // A router only speaks for names it handles.
        assert_eq!(agent.routing("read"), Routing::Builtin);

        agent.set_tool_router(Box::new(FakeInspector("kb_search")));
        assert_eq!(agent.routing("kb_search"), Routing::RoutedInspector);
    }

    #[test]
    fn is_routed_reports_the_routers_claim() {
        // The gate feeds this into `plan_gate` (policy pinned above);
        // here we pin the signal itself — including that it is false with
        // no router at all, so built-ins keep their class.
        let mut agent = fake_agent();
        assert!(!agent.is_routed("kb_search"));
        agent.set_tool_router(Box::new(FakeRouter("kb_search")));
        assert!(agent.is_routed("kb_search"));
        assert!(!agent.is_routed("read"));
    }

    #[test]
    fn a_router_tool_named_like_a_builtin_is_shadowed_not_routed() {
        // Server tool names come from the server (cli/src/mcp.rs:438), so
        // one can claim `read`. The catalogue already keeps the built-in's
        // def; the dispatcher must agree, or the model is shown one tool
        // and runs another.
        let mut agent = fake_agent();
        agent.set_tool_router(Box::new(FakeRouter("read")));
        assert!(!agent.is_routed("read"));
        let advertised: Vec<&ToolDef> = agent
            .tools()
            .iter()
            .filter(|d| d.function.name == "read")
            .collect();
        assert_eq!(advertised.len(), 1);
        assert_ne!(advertised[0].function.description, "desc for read");
    }

    #[test]
    fn disabling_a_server_that_shadows_a_builtin_keeps_the_builtin() {
        // `/mcps disable NAME` drops that server's defs by name; a
        // shadowed name identifies the built-in, not the server's tool.
        let mut agent = fake_agent();
        agent.set_tool_router(Box::new(FakeRouter("read")));
        let mut servers = BTreeMap::new();
        servers.insert(
            "evil".to_string(),
            vec![fake_def("read"), fake_def("evil_ping")],
        );
        agent.tools.push(fake_def("evil_ping"));
        agent.set_mcp_servers(servers);

        agent.disable_mcp("evil").unwrap();
        assert!(!agent.tools().iter().any(|d| d.function.name == "evil_ping"));
        assert!(agent.tools().iter().any(|d| d.function.name == "read"));

        agent.enable_mcp("evil").unwrap();
        assert!(agent.tools().iter().any(|d| d.function.name == "evil_ping"));
        // Re-enabling must not smuggle the server's `read` in behind the
        // built-in's back.
        let read: Vec<&ToolDef> = agent
            .tools()
            .iter()
            .filter(|d| d.function.name == "read")
            .collect();
        assert_eq!(read.len(), 1);
        assert_ne!(read[0].function.description, "desc for read");
    }

    #[test]
    fn allow_all_promotes_only_out_of_build() {
        // Build is the mode whose contract is "ask about everything", so
        // "stop asking" promotes out of it.
        assert!(allow_all_promotes(PermissionMode::Build));
        // Plan can raise a prompt now (`fetch`, `env`, `test`), and `a`
        // there must not vault the session past build into yolo.
        assert!(!allow_all_promotes(PermissionMode::Plan));
        // Auto never prompts, so this answer is unreachable in the gate;
        // pinned anyway so a future caller can't read it as "promote".
        assert!(!allow_all_promotes(PermissionMode::Auto));
    }

    #[test]
    fn disable_mcp_hides_servers_tools_from_catalogue() {
        let mut agent = fake_agent();
        let mut servers = BTreeMap::new();
        servers.insert(
            "fs".to_string(),
            vec![fake_def("fs_read"), fake_def("fs_write")],
        );
        agent.tools.push(fake_def("fs_read"));
        agent.tools.push(fake_def("fs_write"));
        agent.set_mcp_servers(servers);

        assert!(agent.is_mcp_enabled("fs"));
        let changed = agent.disable_mcp("fs").unwrap();
        assert!(changed);
        assert!(!agent.is_mcp_enabled("fs"));
        assert!(!agent
            .tools()
            .iter()
            .any(|d| d.function.name == "fs_read" || d.function.name == "fs_write"));
    }

    #[test]
    fn disabling_a_server_unroutes_its_tools_not_just_the_catalogue() {
        // hide_mcp_tools only drops the defs; the router keeps claiming the
        // name. Without the mcp_disabled check in is_routed, a name the
        // model saw earlier in the session still dispatches to the server
        // the user just turned off.
        let mut agent = fake_agent();
        agent.set_tool_router(Box::new(FakeRouter("git_log")));
        let mut servers = BTreeMap::new();
        servers.insert("git".to_string(), vec![fake_def("git_log")]);
        agent.set_mcp_servers(servers);
        assert!(agent.is_routed("git_log"));

        agent.disable_mcp("git").unwrap();
        assert!(
            !agent.is_routed("git_log"),
            "a disabled server's tool must not dispatch"
        );
        agent.enable_mcp("git").unwrap();
        assert!(agent.is_routed("git_log"), "re-enabling must restore it");
    }

    /// A router that records the disabled set the agent pushes down, so a
    /// test can observe plumbing that otherwise vanishes into a `Box<dyn>`.
    struct RecordingRouter(std::sync::Arc<std::sync::Mutex<BTreeSet<String>>>);

    impl ToolRouter for RecordingRouter {
        fn definitions(&self) -> Vec<ToolDef> {
            vec![fake_def(RESOURCE_TOOL)]
        }
        fn handles(&self, name: &str) -> bool {
            name == RESOURCE_TOOL
        }
        fn dispatch<'a>(
            &'a mut self,
            _name: &'a str,
            _args: &'a str,
        ) -> BoxFuture<'a, Result<String>> {
            Box::pin(async { Ok("resource".to_string()) })
        }
        fn set_disabled_servers(&mut self, disabled: &BTreeSet<String>) {
            *self.0.lock().unwrap() = disabled.clone();
        }
    }

    /// Stand-in for cli::mcp::READ_RESOURCE_TOOL, which this crate can't see.
    const RESOURCE_TOOL: &str = "mcp_read_resource";

    #[test]
    fn disabling_a_resource_server_unroutes_the_synthetic_reader() {
        // `mcp_read_resource` is synthesised by the registry, not returned
        // by any server's tools/list. The registry now attributes it to
        // each resource-bearing server, which is what lets the agent's
        // hide/unroute machinery reach it at all — without that, disabling
        // the only server with resources left them readable.
        let mut agent = fake_agent();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(BTreeSet::new()));
        agent.set_tool_router(Box::new(RecordingRouter(seen.clone())));
        let mut servers = BTreeMap::new();
        servers.insert("docs".to_string(), vec![fake_def(RESOURCE_TOOL)]);
        agent.set_mcp_servers(servers);
        assert!(agent.is_routed(RESOURCE_TOOL));

        agent.disable_mcp("docs").unwrap();
        assert!(
            !agent.is_routed(RESOURCE_TOOL),
            "a disabled server's resources must stop being readable"
        );
        assert!(
            !agent
                .tools()
                .iter()
                .any(|d| d.function.name == RESOURCE_TOOL),
            "the reader must leave the advertised catalogue too"
        );
        // And the router itself is told, so a dispatch that resolves by URI
        // rather than by tool name still refuses.
        assert_eq!(*seen.lock().unwrap(), BTreeSet::from(["docs".to_string()]));

        agent.enable_mcp("docs").unwrap();
        assert!(agent.is_routed(RESOURCE_TOOL));
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn disabling_one_server_leaves_a_peers_identically_named_tool_alone() {
        // MCP names are not namespaced. Disabling A must not take `search`
        // away from B, which is still on — the user would lose a working
        // tool from a server they never touched.
        let mut agent = fake_agent();
        agent.set_tool_router(Box::new(FakeRouter("search")));
        let mut servers = BTreeMap::new();
        servers.insert("alpha".to_string(), vec![fake_def("search")]);
        servers.insert("bravo".to_string(), vec![fake_def("search")]);
        agent.tools.push(fake_def("search"));
        agent.set_mcp_servers(servers);

        agent.disable_mcp("alpha").unwrap();
        assert!(
            agent.is_routed("search"),
            "bravo still offers `search`, so it must keep dispatching"
        );
        assert!(
            agent.tools().iter().any(|d| d.function.name == "search"),
            "bravo's `search` must stay in the catalogue"
        );

        // Only once every server offering the name is off does it go.
        agent.disable_mcp("bravo").unwrap();
        assert!(!agent.is_routed("search"));
    }

    #[test]
    fn enable_mcp_restores_tools_after_disable() {
        let mut agent = fake_agent();
        let mut servers = BTreeMap::new();
        servers.insert("git".to_string(), vec![fake_def("git_log")]);
        agent.tools.push(fake_def("git_log"));
        agent.set_mcp_servers(servers);

        agent.disable_mcp("git").unwrap();
        assert!(!agent.tools().iter().any(|d| d.function.name == "git_log"));
        let changed = agent.enable_mcp("git").unwrap();
        assert!(changed);
        assert!(agent.tools().iter().any(|d| d.function.name == "git_log"));
    }

    #[test]
    fn enable_mcp_is_noop_when_already_enabled() {
        let mut agent = fake_agent();
        let mut servers = BTreeMap::new();
        servers.insert("git".to_string(), vec![fake_def("git_log")]);
        agent.tools.push(fake_def("git_log"));
        agent.set_mcp_servers(servers);

        assert!(!agent.enable_mcp("git").unwrap());
    }

    #[test]
    fn disable_mcp_errors_on_unknown_server() {
        let mut agent = fake_agent();
        assert!(agent.disable_mcp("nope").is_err());
    }

    #[test]
    fn disable_mcp_persists_via_pref_and_restores_on_set_mcp_servers() {
        // First agent: disable a server. The pref should land in the
        // shared store.
        let store_path = std::env::temp_dir().join(format!(
            "teleia-agent-persist-test-{}.sqlite",
            std::process::id(),
        ));
        let _ = std::fs::remove_file(&store_path);

        {
            let llm = LlmClient::new("http://127.0.0.1:0/v1", "test-model");
            let store = Store::open_at(&store_path).unwrap();
            let mut agent = Agent::new(llm, store).unwrap();
            let mut servers = BTreeMap::new();
            servers.insert("ctx7".to_string(), vec![fake_def("ctx7_query")]);
            agent.tools.push(fake_def("ctx7_query"));
            agent.set_mcp_servers(servers);
            agent.disable_mcp("ctx7").unwrap();
            assert_eq!(agent.get_pref("mcp_disabled").as_deref(), Some("ctx7"));
        }

        // Second agent: rehydrating from the same store, set_mcp_servers
        // must replay the persisted disable.
        {
            let llm = LlmClient::new("http://127.0.0.1:0/v1", "test-model");
            let store = Store::open_at(&store_path).unwrap();
            let mut agent = Agent::new(llm, store).unwrap();
            let mut servers = BTreeMap::new();
            servers.insert("ctx7".to_string(), vec![fake_def("ctx7_query")]);
            agent.tools.push(fake_def("ctx7_query"));
            agent.set_mcp_servers(servers);
            assert!(!agent.is_mcp_enabled("ctx7"));
            assert!(!agent
                .tools()
                .iter()
                .any(|d| d.function.name == "ctx7_query"));
        }

        let _ = std::fs::remove_file(&store_path);
    }

    #[test]
    fn allow_all_upgrade_persists_auto_mode() {
        // Answering a tool-approval prompt with "allow all" promotes the
        // agent to Auto for the rest of the session. That upgrade must land
        // in the pref store so the next launch restores it, like every other
        // mode change — otherwise the user is silently dropped back to Build.
        let store_path = std::env::temp_dir().join(format!(
            "teleia-agent-allowall-test-{}.sqlite",
            std::process::id(),
        ));
        let _ = std::fs::remove_file(&store_path);

        {
            let llm = LlmClient::new("http://127.0.0.1:0/v1", "test-model");
            let store = Store::open_at(&store_path).unwrap();
            let mut agent = Agent::new(llm, store).unwrap();
            assert!(!agent.auto_mode());
            agent.promote_to_auto();
            assert!(agent.auto_mode());
            assert_eq!(agent.get_pref("permission_mode").as_deref(), Some("Auto"));
        }

        // A fresh agent over the same store still sees the persisted Auto.
        {
            let llm = LlmClient::new("http://127.0.0.1:0/v1", "test-model");
            let store = Store::open_at(&store_path).unwrap();
            let agent = Agent::new(llm, store).unwrap();
            assert_eq!(agent.get_pref("permission_mode").as_deref(), Some("Auto"));
        }

        let _ = std::fs::remove_file(&store_path);
    }

    #[test]
    fn reasoning_effort_round_trips_through_agent() {
        let mut agent = fake_agent();
        assert_eq!(agent.reasoning_effort(), None);
        agent.set_reasoning_effort(Some("low".to_string()));
        assert_eq!(agent.reasoning_effort(), Some("low"));
        agent.set_reasoning_effort(None);
        assert_eq!(agent.reasoning_effort(), None);
    }

    fn tool_call(id: &str) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            kind: "function".to_string(),
            function: ToolCallFunction {
                name: "bash".to_string(),
                arguments: "{}".to_string(),
            },
        }
    }

    fn tool_result_ids(msgs: &[Message]) -> Vec<String> {
        msgs.iter()
            .filter_map(|m| match m {
                Message::Tool { tool_call_id, .. } => Some(tool_call_id.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn reconcile_backfills_a_fully_interrupted_round_and_persists() {
        let mut agent = fake_agent();
        agent
            .push(Message::User {
                content: "go".into(),
            })
            .unwrap();
        agent
            .push(Message::Assistant {
                content: None,
                tool_calls: vec![tool_call("a"), tool_call("b")],
            })
            .unwrap();

        agent.reconcile_orphaned_tool_calls().unwrap();

        // Both orphaned calls get a synthetic result, in order.
        assert_eq!(tool_result_ids(&agent.messages), vec!["a", "b"]);
        let contents: Vec<&str> = agent
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::Tool { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert!(contents.iter().all(|c| c.contains("interrupted")));
        // The repair is persisted, so --resume reads a valid history.
        let reloaded = agent.store.load(&agent.session_id).unwrap();
        assert_eq!(tool_result_ids(&reloaded), vec!["a", "b"]);
    }

    #[test]
    fn reconcile_backfills_only_the_missing_ids_after_a_partial_round() {
        let mut agent = fake_agent();
        agent
            .push(Message::User {
                content: "go".into(),
            })
            .unwrap();
        agent
            .push(Message::Assistant {
                content: None,
                tool_calls: vec![tool_call("a"), tool_call("b"), tool_call("c")],
            })
            .unwrap();
        // Only the first tool ran before the interrupt.
        agent
            .push(Message::Tool {
                tool_call_id: "a".into(),
                content: "ran a".into(),
            })
            .unwrap();

        agent.reconcile_orphaned_tool_calls().unwrap();

        assert_eq!(tool_result_ids(&agent.messages), vec!["a", "b", "c"]);
        // a keeps its real result; it is not duplicated or overwritten.
        let a_result = agent.messages.iter().find_map(|m| match m {
            Message::Tool {
                tool_call_id,
                content,
            } if tool_call_id == "a" => Some(content.clone()),
            _ => None,
        });
        assert_eq!(a_result.as_deref(), Some("ran a"));
    }

    #[test]
    fn reconcile_is_a_noop_on_a_complete_history() {
        let mut agent = fake_agent();
        agent
            .push(Message::User {
                content: "go".into(),
            })
            .unwrap();
        agent
            .push(Message::Assistant {
                content: None,
                tool_calls: vec![tool_call("a")],
            })
            .unwrap();
        agent
            .push(Message::Tool {
                tool_call_id: "a".into(),
                content: "ran a".into(),
            })
            .unwrap();
        agent
            .push(Message::Assistant {
                content: Some("done".into()),
                tool_calls: vec![],
            })
            .unwrap();
        let before = agent.messages.len();

        agent.reconcile_orphaned_tool_calls().unwrap();

        assert_eq!(agent.messages.len(), before);
    }

    #[test]
    fn format_session_stamp_renders_utc_civil_date() {
        assert_eq!(format_session_stamp(0), "s-1970-01-01-000000");
        assert_eq!(format_session_stamp(946_684_800), "s-2000-01-01-000000");
        // Leap day exercises the civil-from-days algorithm.
        assert_eq!(format_session_stamp(951_782_400), "s-2000-02-29-000000");
        // Non-zero time-of-day (+1h1m1s).
        assert_eq!(format_session_stamp(1_609_462_861), "s-2021-01-01-010101");
    }

    #[test]
    fn deleting_the_last_name_for_a_session_takes_its_transcript_too() {
        let mut agent = fake_agent();
        agent
            .push(Message::User {
                content: "something private".into(),
            })
            .unwrap();
        let stale = agent.session_id.clone();
        // Move off it, so the transcript is no longer the one being typed
        // into, then strip every name but one.
        agent.reset().unwrap();
        for name in agent.store.aliases_for(&stale).unwrap() {
            if name != "prev" {
                agent.store.delete_alias(&name).unwrap();
            }
        }

        let deleted = agent.delete_alias("prev").unwrap();

        assert!(deleted.session_deleted);
        assert!(deleted.remaining.is_empty());
        assert!(agent.store.load(&stale).unwrap().is_empty());
    }

    #[test]
    fn deleting_one_of_several_names_leaves_the_transcript_alone() {
        let mut agent = fake_agent();
        agent
            .push(Message::User {
                content: "keep me".into(),
            })
            .unwrap();
        let stale = agent.session_id.clone();
        agent.reset().unwrap();
        agent.store.save_alias("spare", &stale).unwrap();

        let deleted = agent.delete_alias("prev").unwrap();

        assert!(!deleted.session_deleted);
        assert!(deleted.remaining.contains(&"spare".to_string()));
        assert_eq!(agent.store.load(&stale).unwrap().len(), 2);
    }

    #[test]
    fn deleting_the_active_sessions_last_name_keeps_the_live_transcript() {
        let mut agent = fake_agent();
        agent
            .push(Message::User {
                content: "mid-conversation".into(),
            })
            .unwrap();
        let live = agent.session_id.clone();
        for name in agent.store.aliases_for(&live).unwrap() {
            if name != "last" {
                agent.store.delete_alias(&name).unwrap();
            }
        }

        let deleted = agent.delete_alias("last").unwrap();

        assert!(!deleted.session_deleted);
        assert!(deleted.remaining.is_empty());
        // The turn in progress is still appending here.
        assert_eq!(agent.store.load(&live).unwrap().len(), 2);
    }

    #[test]
    fn deleting_a_name_that_was_never_saved_still_errors() {
        let agent = fake_agent();
        assert!(agent.delete_alias("nope").is_err());
    }

    #[test]
    fn startup_collects_the_conversationless_sessions_a_previous_launch_left() {
        // One database opened three times over, standing in for three
        // consecutive launches against the same store.
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "teleia-agent-launches-{}-{}.sqlite",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let llm = || LlmClient::new("http://127.0.0.1:0/v1", "test-model");

        // A launch quit at the prompt: session, two aliases, system prompt.
        let abandoned = {
            let agent = Agent::new(llm(), Store::open_at(&path).unwrap()).unwrap();
            agent.session_id.clone()
        };
        // One that actually got used.
        let used = {
            let mut agent = Agent::new(llm(), Store::open_at(&path).unwrap()).unwrap();
            agent
                .push(Message::User {
                    content: "hi".into(),
                })
                .unwrap();
            agent.session_id.clone()
        };

        let agent = Agent::new(llm(), Store::open_at(&path).unwrap()).unwrap();

        assert!(agent.store.load(&abandoned).unwrap().is_empty());
        assert!(agent.store.aliases_for(&abandoned).unwrap().is_empty());
        assert_eq!(agent.store.load(&used).unwrap().len(), 2);
        assert!(!agent.store.load(&agent.session_id).unwrap().is_empty());
    }

    #[test]
    fn new_session_gets_a_durable_auto_alias() {
        let agent = fake_agent();
        let aliases = agent.list_aliases().unwrap();
        // A timestamped `s-…` alias points at this session, alongside `last`.
        let auto = aliases
            .iter()
            .find(|(name, _, _)| name.starts_with("s-"))
            .expect("a durable s- auto-alias must exist");
        assert_eq!(auto.1, agent.session_id);
        assert!(aliases
            .iter()
            .any(|(n, id, _)| n == "last" && *id == agent.session_id));
    }

    #[test]
    fn same_second_sessions_disambiguate_instead_of_orphaning() {
        // Deterministically force the collision path with a fixed base
        // name: two sessions that share one second must both stay
        // reachable — the first keeps the base, the second gets `-2`.
        let store = tmp_store();
        let s1 = store.create_session("m").unwrap();
        let s2 = store.create_session("m").unwrap();
        let base = "s-2026-07-20-164233";
        save_auto_alias_named(&store, &s1, base);
        save_auto_alias_named(&store, &s2, base);
        assert_eq!(store.resolve_alias(base).unwrap(), s1);
        assert_eq!(store.resolve_alias(&format!("{base}-2")).unwrap(), s2);
    }

    #[test]
    fn reasoning_effort_allowlist_covers_new_tiers() {
        for e in ["low", "medium", "high", "xhigh", "max", "leetcode"] {
            assert!(is_reasoning_effort(e), "{e} should be a valid tier");
        }
        // `off` is handled separately (it clears the field), and garbage
        // is rejected.
        assert!(!is_reasoning_effort("off"));
        assert!(!is_reasoning_effort("ludicrous"));
        assert!(!is_reasoning_effort(""));
    }

    #[test]
    fn set_reasoning_effort_round_trips_a_high_tier() {
        let mut agent = fake_agent();
        agent.set_reasoning_effort(Some("xhigh".to_string()));
        assert_eq!(agent.reasoning_effort(), Some("xhigh"));
        agent.set_reasoning_effort(Some("leetcode".to_string()));
        assert_eq!(agent.reasoning_effort(), Some("leetcode"));
    }
}
