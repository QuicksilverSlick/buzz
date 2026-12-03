//! ACP client module — manages communication with an AI agent subprocess over stdio
//! using JSON-RPC 2.0 (newline-delimited / NDJSON).
//!
//! # Lifecycle
//! 1. [`AcpClient::spawn`] — launch agent binary as subprocess
//! 2. [`AcpClient::initialize`] — protocol version negotiation
//! 3. [`AcpClient::session_new`] — create session with MCP server config
//! 4. [`AcpClient::session_prompt_with_idle_timeout`] — send prompt with idle/hard deadline, return stop reason
//! 5. [`AcpClient::session_cancel`] / [`AcpClient::cancel_with_cleanup`] — cancel in-flight turn

mod launch;

use futures_util::StreamExt;
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio_util::codec::{FramedRead, LinesCodec, LinesCodecError};

use crate::approval_gate::{
    admit, request_digest, resolve, tool_label, Admission, ApprovalAsk, ApprovalEvent,
    ApprovalLink, ApprovalSettled, ApprovalVerdict, Fire, ParkGate, ParkId, RefusalReason,
    Settlement, TurnClock, VerdictOutcome,
};
use crate::observer::{ObserverContext, ObserverHandle};
use crate::pending_permissions::ParkedAsk;
use crate::usage::{
    PromptResponseUsage, StandardAdapterKind, StandardUsageTracker, TurnUsage, UsageTracker,
};

#[path = "acp_frame_writer.rs"]
mod frame_writer;

/// Maximum allowed size of a single NDJSON line from the agent's stdout.
/// Lines exceeding this limit are rejected to prevent OOM from rogue agents.
const MAX_LINE_SIZE: usize = 10_000_000; // 10 MB

/// Package and binary name used by Buzz's Pi ACP fork.
pub(crate) const BUZZ_PI_ACP_NAME: &str = "buzz-pi-acp";

/// An MCP server configuration passed to `session/new`.
///
/// Corresponds to the `McpServerStdio` variant in the ACP schema.
/// All four fields are **required** by the schema (`args` and `env` may be empty arrays).
#[derive(Debug, Clone, serde::Serialize)]
pub struct McpServer {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<EnvVar>,
}

/// A single environment variable for an MCP server.
#[derive(Debug, Clone, serde::Serialize)]
pub struct EnvVar {
    pub name: String,
    pub value: String,
}

/// Stop reason returned by `session/prompt` when the agent finishes a turn.
///
/// Maps to the `stopReason` field in the `SessionPromptResponse`.
#[derive(Debug, Clone, PartialEq)]
pub enum StopReason {
    /// Agent completed the turn normally (`"end_turn"`).
    EndTurn,
    /// Turn was cancelled via `session/cancel` (`"cancelled"`).
    Cancelled,
    /// Agent hit its token limit (`"max_tokens"`).
    MaxTokens,
    /// Agent hit its per-turn request limit (`"max_turn_requests"`).
    MaxTurnRequests,
    /// Agent refused the prompt (`"refusal"`).
    /// Note: refused turns are dropped from history by the agent.
    Refusal,
}

impl StopReason {
    /// Parse a `stopReason` string from the ACP wire format.
    ///
    /// Matching is case-insensitive so agents that send `"END_TURN"` or
    /// `"Cancelled"` are handled correctly without a protocol error.
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "end_turn" => Some(Self::EndTurn),
            "cancelled" => Some(Self::Cancelled),
            "max_tokens" => Some(Self::MaxTokens),
            "max_turn_requests" => Some(Self::MaxTurnRequests),
            "refusal" => Some(Self::Refusal),
            _ => None,
        }
    }
}

/// Errors that can occur in the ACP client.
#[derive(Debug, thiserror::Error)]
pub enum AcpError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Agent process exited unexpectedly")]
    AgentExited,

    #[error("Idle timeout — no agent activity for {0:?}")]
    IdleTimeout(std::time::Duration),

    #[error("Hard turn timeout exceeded (silence {silence:?})")]
    HardTimeout { silence: std::time::Duration },

    #[error("Agent did not stop within {0:?} after cancellation")]
    CancelDrainTimeout(std::time::Duration),

    #[error("Request timeout — agent did not respond within {0:?}")]
    Timeout(std::time::Duration),

    #[error("Write timeout — agent stopped reading stdin (blocked for {0:?})")]
    WriteTimeout(std::time::Duration),

    #[error("Protocol error: {0}")]
    Protocol(String),

    #[error("Agent reported error (code {code}): {message}")]
    AgentError {
        code: i64,
        /// What is shown: the provider's words, with the adapter's `data`
        /// detail folded in. See [`agent_error_from_json`].
        message: String,
        /// claude-agent-acp's `data.errorKind`, exactly as it sent it.
        ///
        /// This field, not the message text, is what the failure classifier
        /// trusts (spec 3.1): provider prose that merely reads like a marker
        /// must never be promoted to a structured category.
        error_kind: Option<String>,
        /// codex-acp's `data.codexErrorInfo`: the string form verbatim, the
        /// object form as compact JSON. Trusted on the same terms as
        /// `error_kind`.
        codex_error_info: Option<String>,
    },
}

impl AcpError {
    /// An [`AcpError::AgentError`] with no adapter `data` categories — the
    /// shape every caller but [`agent_error_from_json`] produces.
    pub fn agent_error(code: i64, message: impl Into<String>) -> Self {
        Self::AgentError {
            code,
            message: message.into(),
            error_kind: None,
            codex_error_info: None,
        }
    }
}

/// The name of each adapter marker appended to a message for display, in the
/// order they are appended. The classifier strips them back off for a prefix
/// match, matching each against the structured field's own value so no
/// lookalike in provider prose can be taken for one.
pub(crate) const ERROR_KIND_MARKER: &str = "errorKind";
pub(crate) const CODEX_ERROR_INFO_MARKER: &str = "codexErrorInfo";

/// Build an [`AcpError::AgentError`] from a JSON-RPC error object,
/// preserving the numeric code. When the `message` field is missing or
/// non-string, fall back to the full JSON object so provider-specific
/// detail (e.g. a `data` field) is not lost.
///
/// The adapters put the real cause in `data`: codex-acp leaves the message as
/// a bare "Internal error" and carries the provider's words in `data.message`
/// and `data.codexErrorInfo`; claude-agent-acp adds `data.errorKind`. The
/// provider's words are folded into the message; the two categories are kept
/// as their own fields, because text that merely looks like a marker is not
/// evidence of one. They are still appended to the message for display, so
/// the activity feed and a recovered log tail read the same as before — but
/// nothing classifies from that copy.
pub(crate) fn agent_error_from_json(error: &serde_json::Value) -> AcpError {
    let code = error.get("code").and_then(|c| c.as_i64()).unwrap_or(-32000);
    let Some(mut message) = error
        .get("message")
        .and_then(|m| m.as_str())
        .map(str::to_string)
    else {
        return AcpError::agent_error(code, error.to_string());
    };
    let data = error.get("data");
    let field = |name: &str| match data.and_then(|d| d.get(name)) {
        Some(serde_json::Value::String(kind)) => Some(kind.clone()),
        // Structured codexErrorInfo, e.g. {"httpConnectionFailed":{"httpStatusCode":502}}.
        Some(v @ serde_json::Value::Object(_)) => Some(v.to_string()),
        _ => None,
    };
    if let Some(detail) = data
        .and_then(|d| d.get("message"))
        .and_then(|m| m.as_str())
        .filter(|detail| !detail.is_empty() && !message.contains(*detail))
    {
        message = format!("{message}: {detail}");
    }
    let error_kind = field(ERROR_KIND_MARKER);
    let codex_error_info = field(CODEX_ERROR_INFO_MARKER);
    for (name, value) in [
        (ERROR_KIND_MARKER, &error_kind),
        (CODEX_ERROR_INFO_MARKER, &codex_error_info),
    ] {
        if let Some(value) = value {
            message.push_str(&format!(" ({name}: {value})"));
        }
    }
    AcpError::AgentError {
        code,
        message,
        error_kind,
        codex_error_info,
    }
}

/// The adapter family a spawn command names, from its normalized identity.
fn standard_adapter_kind(command: &str) -> Option<StandardAdapterKind> {
    match crate::config::normalize_agent_command_identity(command).as_str() {
        "claude-agent-acp" | "claude-code-acp" | "claude-code" | "claudecode" => {
            Some(StandardAdapterKind::Claude)
        }
        "codex" | "codex-acp" => Some(StandardAdapterKind::Codex),
        _ => None,
    }
}

/// Claude adapters get ACP v1: claude-agent-acp 0.112+ routes a request for
/// v2 to its strict v2 core, which rejects these v1-shaped params (-32602),
/// and earlier releases answered v1 whatever was asked. Everyone else keeps
/// the v2 pin.
fn build_initialize_params(standard_adapter: Option<StandardAdapterKind>) -> serde_json::Value {
    let protocol_version = if standard_adapter == Some(StandardAdapterKind::Claude) {
        1
    } else {
        2
    };
    serde_json::json!({
        "protocolVersion": protocol_version,
        "clientCapabilities": build_client_capabilities(),
        "clientInfo": {
            "name": "buzz-acp",
            "version": env!("CARGO_PKG_VERSION")
        },
    })
}

/// Most of an agent's final text kept for posting: under the 64 KiB a
/// message may carry, and a bound on a runaway stream.
pub const TURN_REPLY_TEXT_CAP: usize = 60 * 1024;

/// ACP client that owns an agent subprocess and communicates over its stdio.
///
/// One `AcpClient` per agent process. Multiple sessions can be created on the
/// same client via repeated calls to [`session_new`](AcpClient::session_new).
pub struct AcpClient {
    /// The agent child process (kept alive to prevent zombie).
    child: Child,
    /// Sole stdin writer; None after an interrupted/failed frame closes it.
    stdin: Option<ChildStdin>,
    /// Framed reader over the agent's stdout pipe (line-oriented, bounded).
    /// Uses `LinesCodec::new_with_max_length` to enforce MAX_LINE_SIZE at the
    /// read level — prevents OOM from rogue agents writing infinite non-newline bytes.
    reader: FramedRead<ChildStdout, LinesCodec>,
    /// Monotonically increasing JSON-RPC request id counter.
    /// Harness-generated IDs are always numeric.
    next_id: u64,
    /// Ids of `session/request_permission` requests received and not yet
    /// answered. `serde_json::Value` because JSON-RPC 2.0 permits both numeric
    /// and string ids from the agent.
    ///
    /// A FIELD, deliberately, not a local in the read loop. `pool.rs` wraps the
    /// prompt future in a `select!` whose control arm (`!cancel`, `!rotate`, a
    /// model switch) DROPS that future mid-poll — see "The prompt future was
    /// dropped by `select!`" in `pool.rs`. No return path inside the loop runs
    /// on that exit, so anything held as a local dies unanswered.
    /// [`cancel_with_cleanup`](AcpClient::cancel_with_cleanup) executes after
    /// the drop and is the only thing left that can tell the agent `cancelled`.
    ///
    /// A `Vec`, not an `Option`: one assistant message can carry several tool
    /// calls, and their permission requests may be in flight together. With a
    /// single slot the second request overwrites the first, and the first is
    /// never answered — the agent blocks forever on a reply that can no longer
    /// be addressed.
    ///
    /// Membership IS the "not yet responded" flag. An entry is removed only
    /// after its response is on the wire, so a double response is impossible by
    /// construction rather than by a companion bool that could disagree.
    pending_permissions: crate::pending_permissions::PendingPermissions,
    /// Who triggered the turn currently in flight.
    ///
    /// Set on every prompt dispatch, because the permission handler needs it
    /// and nothing else in this layer carries it: the ACP transport otherwise
    /// has no idea whether a tool call traces back to the owner or to someone
    /// on the allowlist. Defaults to `Guest`, so a path that forgets to set it
    /// is treated as untrusted rather than trusted.
    ///
    /// Reset to `Guest` when the prompt returns, and by a cancel that takes
    /// over a turn whose prompt future was dropped before it could return.
    /// Only the prompt loop reads it today, but an owner turn's trust left
    /// lying on the connection is one careless read away from approving a
    /// later guest's request.
    current_turn_authority: TurnAuthority,
    /// Sessions a guest's words were written into (prompt or steer). An owner
    /// turn must not inherit them: dispatch starts a fresh session instead
    /// (`take_guest_mark`).
    // shortcut: never pruned for sessions no owner turn follows (a few ids per
    // process; ~632 sessions a month across all agents, 2 Nov count). Prune on
    // invalidate if one long-lived agent grows.
    guest_sessions: std::collections::HashSet<String>,
    /// Permission requests refused during the turn in flight.
    ///
    /// Buffered rather than sent through a channel because the pool is already
    /// awaiting this turn: it can drain them the moment the prompt returns,
    /// with no extra task, no ordering question, and no way for a refusal to
    /// arrive after the notice that was supposed to mention it.
    permission_refusals: Vec<PermissionRefusal>,
    /// The agent's text since its last tool call in the turn in flight: what
    /// it said last. An agent that answers here instead of posting has told
    /// nobody, so the pool posts it when the turn sent nothing (see
    /// `pool::post_reply_if_silent`).
    turn_reply_text: String,

    /// The JSON-RPC id of the most recently sent `session/prompt` request.
    /// Used by [`cancel_with_cleanup`] to drain the correct response.
    /// Set in [`session_prompt_with_idle_timeout`]; consumed in [`cancel_with_cleanup`].
    last_prompt_id: Option<u64>,
    /// The JSON-RPC error that answered the prompt, kept only while the pool
    /// may still need it.
    ///
    /// The prompt's result normally carries the error back to the pool. But
    /// the pool can drop the prompt future in its exit drain, after the error
    /// was read. It then finds no prompt in flight and takes its "completed
    /// before the control signal" branch, which would otherwise report the
    /// turn as a success: its batch recorded as delivered and never retried.
    /// That branch takes this instead. Cleared when the prompt call returns,
    /// and again when the next prompt starts.
    prompt_error_before_drain: Option<(i64, String)>,
    /// Hard deadline for the current turn, set by `session_prompt_with_idle_timeout`.
    /// Inherited by `cancel_with_cleanup` so the drain loop shares the same budget
    /// rather than starting a fresh timer (prevents double-jeopardy).
    current_hard_deadline: Option<tokio::time::Instant>,
    /// Optional local observer feed used by the desktop app.
    observer: Option<ObserverHandle>,
    /// Pool slot index for this agent process.
    observer_agent_index: Option<usize>,
    /// Best-effort context attached to raw ACP wire events.
    observer_context: ObserverContext,
    /// Most recently observed `_meta.goose.activeRunId` from a
    /// `session/update` notification of kind `session_info_update`.
    ///
    /// Both goose and buzz-agent emit `session_info_update` with this field;
    /// goose emits it whenever it starts or clears an active prompt run
    /// (`crates/goose/src/acp/server.rs:2277` `send_active_run_update`).
    /// Required as `expectedRunId` when calling the non-standard
    /// `_goose/unstable/session/steer` method to inject a message into an
    /// in-flight turn without cancelling it.
    ///
    /// `None` until the first `session_info_update` arrives, or after the
    /// run clears (goose/buzz-agent emit `activeRunId: null` at end of turn).
    /// Other agents may leave this unset — readers must treat `None` as
    /// "no active run to steer into" and fall back to cancel+merge.
    active_run_id: Option<String>,
    /// Whether the agent advertised `_meta.steering.supported: true` in its
    /// `initialize` response, meaning it implements the cross-adapter
    /// [`ACP_STEER_METHOD`] extension.
    ///
    /// Set once by [`initialize`](Self::initialize); `false` for agents that
    /// omit the key. This is the **only** gate on writing an
    /// [`ACP_STEER_METHOD`] request. It must never be replaced by error-code
    /// probing: codex-acp answers unrecognized extension methods with `{}` —
    /// a JSON-RPC *success*, not `-32601` — which the main loop would read as
    /// a delivered steer and drop the user's message from the queue.
    steering_supported: bool,
    /// Per-turn channel for receiving goose-native non-cancelling steer
    /// requests from the main loop. Installed by
    /// [`install_steer_rx`](Self::install_steer_rx) at dispatch and
    /// consumed (via `take()`) by `session_prompt_with_idle_timeout` so it
    /// is dropped at scope exit alongside the turn it served. `None`
    /// outside of a goose-native turn — the read loop's steer arm is
    /// disabled in that case.
    steer_rx: Option<tokio::sync::mpsc::Receiver<crate::pool::SteerRequest>>,
    /// Usage tracker for goose/buzz-agent's cumulative notification format.
    goose_usage: UsageTracker,
    /// Per-turn prompt-response usage and Claude's optional cumulative cost.
    standard_usage: StandardUsageTracker,
    /// Known adapter identity for prompt-response usage mapping.
    standard_adapter: Option<StandardAdapterKind>,
    /// Ask Claude Code for summarized thinking on `session/new`. Opus omits
    /// readable thinking unless asked; set only when the CLI the adapter runs
    /// is new enough to accept `--thinking-display`.
    claude_thinking_summaries: bool,
}

/// Recursively merge `overlay` into `base`, with `overlay` winning on scalar/shape
/// collisions.  When both sides have an object for the same key, the merge recurses so
/// unrelated nested keys from `base` are preserved.
fn deep_merge(
    base: &mut serde_json::Map<String, serde_json::Value>,
    overlay: serde_json::Map<String, serde_json::Value>,
) {
    for (k, overlay_val) in overlay {
        match base.get_mut(&k) {
            Some(serde_json::Value::Object(base_obj))
                if matches!(overlay_val, serde_json::Value::Object(_)) =>
            {
                // Both sides are objects — recurse to preserve unrelated nested keys.
                if let serde_json::Value::Object(overlay_obj) = overlay_val {
                    deep_merge(base_obj, overlay_obj);
                }
            }
            _ => {
                // Scalar, array, type mismatch, or new key — overlay wins.
                base.insert(k, overlay_val);
            }
        }
    }
}

/// Build the merged `CODEX_CONFIG` environment-variable value for a Codex agent spawn.
///
/// Returns `Some(json_string)` when `has_generated_codex_config` is true (Buzz injected a
/// `CODEX_CONFIG` entry via `codex_network_env()`), `None` otherwise.
///
/// # Merge contract (when `has_generated_codex_config` is true)
///
/// 1. **Persona base** — the first `CODEX_CONFIG` value in `extra_env` is taken as
///    the base object (all keys preserved, recursively).  When there is no persona entry,
///    the generated entry serves as the base.
/// 2. **Generated overlay** — all subsequent `CODEX_CONFIG` entries are deep-merged into
///    the base so unrelated nested persona keys survive.
/// 3. **Parent-env precedence** — if `parent_codex_config` is `Some`, its keys are
///    deep-merged into the result (parent wins on colliding keys at every nesting level;
///    unrelated keys from either side survive).
/// 4. **Forced overlay** — `sandbox_workspace_write.network_access = true` is applied
///    last so relay access is guaranteed regardless of operator / persona config.
///
/// When `has_generated_codex_config` is false, the function returns `None` and the
/// caller handles any persona-supplied `CODEX_CONFIG` with ordinary operator-wins
/// semantics (no merging, no sandbox widening).
///
/// # Errors
///
/// Returns `Err(AcpError::Protocol)` when `has_generated_codex_config` is true and any
/// `CODEX_CONFIG` value is not valid JSON or is not a JSON object, or when
/// `sandbox_workspace_write` is present but not an object after all merges.
pub(crate) fn build_codex_config_env(
    extra_env: &[(String, String)],
    parent_codex_config: Option<&str>,
    has_generated_codex_config: bool,
) -> Result<Option<String>, AcpError> {
    // Without an explicit Buzz-generated overlay signal, skip the merge entirely.
    // Any persona CODEX_CONFIG is handled by the caller with operator-wins semantics.
    if !has_generated_codex_config {
        return Ok(None);
    }

    // Collect all CODEX_CONFIG entries from extra_env in order.
    let codex_entries: Vec<&str> = extra_env
        .iter()
        .filter(|(k, _)| k == "CODEX_CONFIG")
        .map(|(_, v)| v.as_str())
        .collect();

    if codex_entries.is_empty() {
        // has_generated_codex_config is true but no entry in extra_env — shouldn't
        // happen in practice, but treat as no-op rather than panic.
        return Ok(None);
    }

    // Parse all entries; first one is the persona base (or the generated entry if no
    // persona CODEX_CONFIG was set), rest are additional generated entries.
    let mut parsed_entries: Vec<serde_json::Map<String, serde_json::Value>> = Vec::new();
    for (i, raw) in codex_entries.iter().enumerate() {
        match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(serde_json::Value::Object(obj)) => parsed_entries.push(obj),
            Ok(_) => {
                let source = if i == 0 { "persona" } else { "generated" };
                return Err(AcpError::Protocol(format!(
                    "CODEX_CONFIG {source} value is valid JSON but not an object"
                )));
            }
            Err(e) => {
                let source = if i == 0 { "persona" } else { "generated" };
                return Err(AcpError::Protocol(format!(
                    "CODEX_CONFIG {source} value is not valid JSON: {e}"
                )));
            }
        }
    }

    // Start from first entry, deep-merge remaining entries.
    let mut base = parsed_entries.remove(0);
    for overlay in parsed_entries {
        deep_merge(&mut base, overlay);
    }

    // Deep-merge parent env (parent wins on colliding keys at every nesting level).
    if let Some(parent_raw) = parent_codex_config {
        match serde_json::from_str::<serde_json::Value>(parent_raw) {
            Ok(serde_json::Value::Object(parent_obj)) => {
                deep_merge(&mut base, parent_obj);
            }
            Ok(_) => {
                return Err(AcpError::Protocol(
                    "CODEX_CONFIG in parent environment is valid JSON but not an object".into(),
                ));
            }
            Err(e) => {
                return Err(AcpError::Protocol(format!(
                    "CODEX_CONFIG in parent environment is not valid JSON: {e}"
                )));
            }
        }
    }

    // Force sandbox_workspace_write.network_access = true (our invariant, always wins).
    let sws_entry = base
        .entry("sandbox_workspace_write")
        .or_insert_with(|| serde_json::json!({}));
    match sws_entry {
        serde_json::Value::Object(sws_obj) => {
            sws_obj.insert("network_access".to_string(), serde_json::Value::Bool(true));
        }
        other => {
            return Err(AcpError::Protocol(format!(
                "CODEX_CONFIG sandbox_workspace_write is not an object (got {}); \
                 cannot set network_access=true",
                other
            )));
        }
    }

    Ok(Some(serde_json::Value::Object(base).to_string()))
}

/// goose's non-standard mid-turn steer method. Requires `expectedRunId`, so it
/// is only usable once a `session_info_update` has supplied
/// `_meta.goose.activeRunId`. Emitted by goose and buzz-agent only.
const GOOSE_STEER_METHOD: &str = "_goose/unstable/session/steer";

/// The cross-adapter mid-turn steer method, shipped by claude-agent-acp
/// (`src/acp-agent.ts:200`) and codex-acp (`src/AcpExtensions.ts:11`).
/// Params are `{sessionId, prompt}` — no run id — and the result is
/// `{outcome}`. Gated on [`AcpClient::steering_supported`].
const ACP_STEER_METHOD: &str = "_session/steering";

/// `outcome` value meaning the steer was applied to the turn Buzz is waiting
/// on, which therefore keeps running.
const STEER_OUTCOME_INJECTED: &str = "injected";

/// `outcome` value meaning the turn Buzz was steering had already finished, so
/// the adapter began a fresh turn carrying the message. Still a delivery
/// success, but the awaited turn is over — see the steer-response arm for why
/// this must not renew the hard deadline.
const STEER_OUTCOME_STARTED_NEW_TURN: &str = "startedNewTurn";

/// Which wire method carried an in-flight steer request, recorded so the
/// response arm decodes the shape that method actually returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SteerTransport {
    /// [`GOOSE_STEER_METHOD`] — any success result is a delivered steer.
    Goose,
    /// [`ACP_STEER_METHOD`] — success carries an `outcome` that must be
    /// positively recognized before the steer counts as delivered.
    AcpExtension,
}

fn build_client_capabilities() -> serde_json::Value {
    serde_json::json!({
        // Signal to ACP adapters that Buzz can hand users to terminal-native
        // auth flows. Adapters decide which auth methods to expose; Buzz does
        // not hardcode vendor login commands from this capability.
        "auth": {
            "terminal": true
        },
        // Signal to goose that we handle `_goose/unstable/session/update`
        // notifications. Without this the custom notification is suppressed
        // on goose's side and usage data is never emitted.
        "_meta": {
            "goose": {
                "customNotifications": true
            },
            // Non-standard extension used by claude-agent-acp to advertise the
            // exact terminal login argv for subscription auth. Unknown `_meta`
            // keys are ignored by other adapters.
            "terminal-auth": true
        }
    })
}

/// Who triggered the turn a permission request belongs to.
///
/// The inbound author gate decides *whether* an event is admitted and then
/// discards its verdict, so this is the only thing downstream that separates
/// the owner's own instruction from an allowlisted collaborator's. It exists
/// because those two arrive byte-identical otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnAuthority {
    /// The owner, and only the owner.
    ///
    /// Not the owner's sibling agents: their events are signed with their own
    /// keys, so dispatch classifies them as `Guest` like any other author.
    Owner,
    /// Anyone else the agent is configured to answer.
    ///
    /// The default everywhere, so that forgetting to classify a turn fails
    /// toward asking rather than toward acting.
    Guest,
}

impl TurnAuthority {
    /// The less trusted of two authorities.
    ///
    /// A turn's authority is that of the least-trusted author who has
    /// influenced it. Every point where a new author's words join a turn -- the
    /// batch that starts it, and each event steered into it later -- folds in
    /// through this, so within a turn trust can only go down, never up.
    pub(crate) fn weaker(self, other: Self) -> Self {
        match (self, other) {
            (Self::Owner, Self::Owner) => Self::Owner,
            _ => Self::Guest,
        }
    }
}

/// Whether an author is the agent's owner.
///
/// The one owner comparison that both turn dispatch (`pool.rs`) and native
/// steering (`lib.rs`) use, so the two cannot drift apart. An unknown owner
/// verifies nobody: with nothing to compare against, every author is a guest.
pub(crate) fn authority_for_author(author_hex: &str, owner_hex: Option<&str>) -> TurnAuthority {
    match owner_hex {
        Some(owner) if owner.eq_ignore_ascii_case(author_hex) => TurnAuthority::Owner,
        _ => TurnAuthority::Guest,
    }
}

/// A permission request this harness refused, kept so the layer above can
/// tell the person who asked.
///
/// The ACP transport has no relay access — it cannot post to a channel — so a
/// refusal recorded here would otherwise exist only as a log line in a file
/// nobody reads. That is the same silent-drop shape the inbound author gate
/// notices were added to remove, one layer down: from the channel it looks
/// like the agent tried something, gave up, and said nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRefusal {
    /// Tool title or kind as the agent reported it, for the person reading the
    /// notice. `(untitled)` when the agent sent neither.
    pub tool: String,
    /// Why it was refused. A request refused before anyone was asked reads
    /// differently to the person who made it than one an approver declined,
    /// and this is the only thing that tells the two apart.
    pub reason: RefusalReason,
}

impl AcpClient {
    /// Kill the agent subprocess and wait for it to exit (no zombies).
    ///
    /// `Drop` only calls `start_kill()` (sends SIGKILL but doesn't reap).
    /// Call this when you need guaranteed cleanup — e.g., in `run_models`
    /// before process exit.
    pub async fn shutdown(&mut self) {
        // Kill the entire process group when possible. The child was spawned
        // with process_group(0), so its PID == its PGID. Killing the group
        // ensures subprocesses (MCP servers, tool processes) are cleaned up
        // rather than orphaned to init.
        //
        // Falls back to start_kill() (direct child only) on non-Unix or if
        // the child has been polled to completion (id() returns None).
        match self.child.id() {
            Some(pid) if kill_process_group(pid) => {}
            _ => {
                let _ = self.child.start_kill();
            }
        }
        // Bounded wait: if the child doesn't exit within 5s after SIGKILL,
        // give up and let Drop/OS handle it. An unbounded wait here would
        // wedge the harness during respawn or shutdown if a child is stuck.
        match tokio::time::timeout(std::time::Duration::from_secs(5), self.child.wait()).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::debug!("child wait error after kill: {e}"),
            Err(_) => tracing::warn!("child did not exit within 5s after SIGKILL — abandoning"),
        }
    }

    /// Spawn the agent binary as a subprocess and connect to its stdio pipes.
    ///
    /// `has_generated_codex_config` must be true when `codex_network_env()` successfully
    /// injected a `CODEX_CONFIG` entry into `extra_env`.  The spawn path uses it to
    /// trigger the recursive merge + forced `network_access=true` in
    /// `build_codex_config_env`.  Pass `false` for test spawns and non-Codex agents.
    ///
    /// After spawning, call [`initialize`](Self::initialize) before any other method.
    pub async fn spawn(
        command: &str,
        args: &[String],
        extra_env: &[(String, String)],
        has_generated_codex_config: bool,
    ) -> Result<Self, AcpError> {
        let none = Ok(Vec::new());
        Self::spawn_with_env(command, args, extra_env, has_generated_codex_config, &none).await
    }

    /// Spawn with authoritative launch environment overrides. Unlike persona
    /// defaults, these values take precedence over the inherited environment.
    /// An `Err` is a pool with no login left to start on: nothing is spawned.
    pub(crate) async fn spawn_with_env(
        command: &str,
        args: &[String],
        extra_env: &[(String, String)],
        has_generated_codex_config: bool,
        launch_env: &Result<Vec<(String, String)>, String>,
    ) -> Result<Self, AcpError> {
        use std::process::Stdio;

        let launch_env = launch_env
            .as_ref()
            .map_err(|why| AcpError::Protocol(format!("no login to start on: {why}")))?;

        // A launch prefix may change the CLI or environment the adapter sees,
        // so the version check below could inspect the wrong binary.
        let launch_prefixed = std::env::var_os(launch::PREFIX_ENV).is_some();
        let mut cmd = launch::command(command, args)?;
        if crate::config::normalize_agent_command_identity(command) == BUZZ_PI_ACP_NAME {
            if !args.iter().any(|arg| arg == "--") {
                cmd.arg("--");
            }
            // Desktop launches buzz-acp in the Buzz nest; adapters inherit that
            // workspace. Keep managed skills tied to launch CWD across sessions.
            cmd.arg("--skill")
                .arg(std::env::current_dir()?.join(".agents/skills"));
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Inherit stderr so agent logs are visible in the harness terminal.
            .stderr(Stdio::inherit())
            // Ensure the child is killed when the AcpClient is dropped (best-effort).
            // Callers MUST still call shutdown().await for guaranteed cleanup.
            .kill_on_drop(true);

        // Per-persona env vars (e.g., GOOSE_PROVIDER, BUZZ_AGENT_PROVIDER).
        // For most keys, operator precedence wins: skip injection if already set
        // in the parent environment.
        //
        // CODEX_CONFIG is handled specially via build_codex_config_env:
        //   • has_generated_codex_config=true: merge all CODEX_CONFIG entries + parent
        //     recursively and force network_access=true.
        //   • has_generated_codex_config=false: return None; any persona-supplied
        //     CODEX_CONFIG falls through to the normal operator-wins loop below.
        let has_codex_config = extra_env.iter().any(|(k, _)| k == "CODEX_CONFIG");
        let parent_codex_config = if has_generated_codex_config && has_codex_config {
            std::env::var("CODEX_CONFIG").ok()
        } else {
            None
        };
        let codex_config_value = build_codex_config_env(
            extra_env,
            parent_codex_config.as_deref(),
            has_generated_codex_config,
        )?;
        // When the merge path was not taken (None returned), any persona CODEX_CONFIG
        // entry falls through to the standard operator-wins treatment below.
        let codex_merge_active = codex_config_value.is_some();

        // Per-runtime environment defaults (e.g. Hermes MCP-startup isolation).
        // Applied first so both persona `extra_env` (below, via `Command::env`
        // key replacement) and inherited parent env (via the parent-presence
        // check) override them.
        for &(key, value) in crate::config::default_agent_env(command) {
            if std::env::var_os(key).is_none() {
                cmd.env(key, value);
            }
        }

        for (key, value) in extra_env {
            if key == "CODEX_CONFIG" && codex_merge_active {
                // Handled by build_codex_config_env; skip here to avoid double-setting.
                continue;
            }
            if std::env::var_os(key).is_none() {
                cmd.env(key, value);
            }
        }
        if let Some(merged) = codex_config_value {
            cmd.env("CODEX_CONFIG", merged);
        }

        // The harness composes the entire Git config block once. It must replace
        // inherited counts/PATH rather than mixing two independently indexed blocks.
        for (name, value) in extra_env
            .iter()
            .filter(|(name, _)| crate::git::is_managed_env(name))
        {
            cmd.env(name, value);
        }
        // Git applies this older injection channel after GIT_CONFIG_COUNT.
        // Keeping it would let an ambient user.name or signing setting win
        // over the harness-owned agent identity in native shells.
        cmd.env_remove("GIT_CONFIG_PARAMETERS");
        cmd.env_remove("NOSTR_PRIVATE_KEY");
        // It says where the primary's token file is: not for the agent's shell.
        cmd.env_remove(crate::factory::ACCOUNT_POOL_ENV);
        if extra_env.iter().any(|(name, _)| name == "GIT_CONFIG_COUNT") {
            // Native shells inherit these overrides, while buzz-agent clears
            // them for MCP. Let both paths use the harness's agent identity.
            for name in [
                "GIT_AUTHOR_NAME",
                "GIT_AUTHOR_EMAIL",
                "GIT_COMMITTER_NAME",
                "GIT_COMMITTER_EMAIL",
            ] {
                cmd.env_remove(name);
            }
        }

        // Spawn the agent in its own process group so SIGKILL doesn't propagate
        // to the harness's own process group on Unix.
        // tokio::process::Command::process_group is a stable tokio API (no extra imports needed).
        #[cfg(unix)]
        cmd.process_group(0);

        // Suppress the console window that Windows otherwise allocates for every
        // console-subsystem child process spawned from a GUI/non-console parent.
        configure_no_window(&mut cmd);

        let standard_adapter = standard_adapter_kind(command);
        crate::factory::apply_launch_env(&mut cmd, launch_env);
        cmd.env_remove(launch::PREFIX_ENV);
        let claude_thinking_summaries = standard_adapter == Some(StandardAdapterKind::Claude)
            && !launch_prefixed
            && claude_cli_accepts_thinking_display(&cmd).await;
        let mut child = cmd.spawn().map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("failed to spawn {:?}: {error}", cmd.as_std().get_program()),
            )
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AcpError::Protocol("failed to open agent stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AcpError::Protocol("failed to open agent stdout".into()))?;

        Ok(Self {
            child,
            stdin: Some(stdin),
            reader: FramedRead::new(stdout, LinesCodec::new_with_max_length(MAX_LINE_SIZE)),
            next_id: 0,
            pending_permissions: Default::default(),
            current_turn_authority: TurnAuthority::Guest,
            guest_sessions: Default::default(),
            permission_refusals: Vec::new(),
            turn_reply_text: String::new(),
            last_prompt_id: None,
            prompt_error_before_drain: None,
            current_hard_deadline: None,
            observer: None,
            observer_agent_index: None,
            observer_context: ObserverContext::default(),
            active_run_id: None,
            steering_supported: false,
            steer_rx: None,
            goose_usage: UsageTracker::default(),
            standard_usage: StandardUsageTracker::default(),
            standard_adapter,
            claude_thinking_summaries,
        })
    }

    /// Attach a local observer feed to this ACP client.
    pub fn set_observer(&mut self, observer: Option<ObserverHandle>, agent_index: usize) {
        self.observer = observer;
        self.observer_agent_index = Some(agent_index);
    }

    /// Update metadata that will be attached to subsequent raw wire events.
    pub fn set_observer_context(&mut self, context: ObserverContext) {
        self.observer_context = context;
    }

    /// Return a clone of the observer handle, if attached.
    pub(crate) fn observer_handle(&self) -> Option<ObserverHandle> {
        self.observer.clone()
    }

    /// Return the pool slot index for this agent process.
    pub(crate) fn observer_agent_index(&self) -> Option<usize> {
        self.observer_agent_index
    }

    /// Emit a semantic event to the local observer feed, if enabled.
    pub fn observe(&self, kind: impl Into<String>, payload: serde_json::Value) {
        self.observe_with(kind, || payload);
    }

    fn observe_with(&self, kind: impl Into<String>, payload: impl FnOnce() -> serde_json::Value) {
        if let Some(observer) = &self.observer {
            observer.emit(
                kind,
                self.observer_agent_index,
                &self.observer_context,
                payload(),
            );
        }
    }

    /// Send the `initialize` request and return the agent's response result value.
    ///
    /// Must be called exactly once, before any other ACP method.
    /// The caller may inspect `agentCapabilities` in the returned value.
    ///
    /// Records `_meta.steering.supported` into
    /// [`steering_supported`](Self::steering_supported) so the read loop's steer
    /// arm can choose [`ACP_STEER_METHOD`] for adapters that implement it.
    /// Parsed here rather than at each call site so no caller can forget it.
    pub async fn initialize(&mut self) -> Result<serde_json::Value, AcpError> {
        // Requesting version 2 is an intentional temporary pin — we are squatting
        // on ACP v2 ahead of the upstream ACP RFD. Revisit when that RFD merges.
        // Claude adapters are the exception: see `build_initialize_params`.
        let params = build_initialize_params(self.standard_adapter);
        let result = self.send_request("initialize", params).await?;
        self.steering_supported = result
            .pointer("/_meta/steering/supported")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        tracing::debug!(target: "acp::init", "initialize response: {result}");
        Ok(result)
    }

    /// Send the ACP `authenticate` request for an adapter-advertised method.
    pub async fn authenticate(&mut self, method_id: &str) -> Result<serde_json::Value, AcpError> {
        let params = serde_json::json!({
            "methodId": method_id,
        });
        self.send_request("authenticate", params).await
    }

    /// Send `session/new` and return the full response alongside the session ID.
    ///
    /// `cwd` must be an absolute path. `mcp_servers` may be empty.
    ///
    /// `system_prompt` controls how the prompt text is delivered:
    ///
    /// - `None` — no system-prompt field in the request (legacy framing).
    /// - `Some(SystemPromptTransport::Field(text))` — bare `systemPrompt` field
    ///   (ACP protocol v2, buzz-agent; goose unused).
    /// - `Some(SystemPromptTransport::PiMeta(text))` — `_meta.systemPrompt`
    ///   as a replacement string for the Buzz pi-acp fork.
    /// - `Some(SystemPromptTransport::ClaudeMeta(text))` — `_meta.systemPrompt`
    ///   as `{"append": text}`, keeping claude-agent-acp's native preset intact.
    ///
    /// `session_title` rides in `_meta.sessionTitle` when `Some`, and a Claude
    /// CLI that supports it gets `_meta.claudeCode.options.extraArgs` asking
    /// for summarized thinking. These and the metadata prompt transports merge
    /// into a single object; with none of them, `_meta` is omitted entirely,
    /// since adapters may distinguish an absent member from a null one.
    ///
    /// Callers use [`extract_model_config_options`] and [`extract_model_state`]
    /// to pull model info from the raw result.
    pub async fn session_new_full(
        &mut self,
        cwd: &str,
        mcp_servers: Vec<McpServer>,
        system_prompt: Option<SystemPromptTransport<'_>>,
        session_title: Option<&str>,
    ) -> Result<SessionNewResponse, AcpError> {
        let mut params = serde_json::json!({
            "cwd": cwd,
            "mcpServers": mcp_servers,
        });
        match system_prompt {
            Some(SystemPromptTransport::Field(sp)) => {
                params["systemPrompt"] = serde_json::Value::String(sp.to_owned());
            }
            Some(SystemPromptTransport::PiMeta(sp)) => {
                params["_meta"]["systemPrompt"] = serde_json::Value::String(sp.to_owned());
            }
            Some(SystemPromptTransport::ClaudeMeta(sp)) => {
                // Merge into _meta so sessionTitle (set below) is not clobbered.
                params["_meta"]["systemPrompt"] = serde_json::json!({ "append": sp });
            }
            None => {}
        }
        if let Some(title) = session_title {
            // Merge — _meta may already carry a system prompt from an adapter extension.
            params["_meta"]["sessionTitle"] = serde_json::Value::String(title.to_owned());
        }
        if self.claude_thinking_summaries {
            // Merge — claude-agent-acp spreads these into the CLI's argv.
            params["_meta"]["claudeCode"]["options"]["extraArgs"]["thinking-display"] =
                serde_json::Value::String("summarized".to_owned());
        }
        let result = self.send_request("session/new", params).await?;
        let session_id = result["sessionId"]
            .as_str()
            .ok_or_else(|| AcpError::Protocol("session/new response missing sessionId".into()))?
            .to_owned();
        tracing::info!(target: "acp::session", "session created: {session_id}");
        Ok(SessionNewResponse {
            session_id,
            raw: result,
        })
    }

    /// Send `session/new` and return only the `sessionId` string.
    ///
    /// Convenience wrapper around [`session_new_full`].
    #[allow(dead_code)] // Public API — callers outside the harness may use this.
    pub async fn session_new(
        &mut self,
        cwd: &str,
        mcp_servers: Vec<McpServer>,
        system_prompt: Option<SystemPromptTransport<'_>>,
        session_title: Option<&str>,
    ) -> Result<String, AcpError> {
        Ok(self
            .session_new_full(cwd, mcp_servers, system_prompt, session_title)
            .await?
            .session_id)
    }

    /// Replace Goose's native system prompt after `session/new`.
    pub async fn session_set_goose_system_prompt(
        &mut self,
        session_id: &str,
        text: &str,
    ) -> Result<serde_json::Value, AcpError> {
        self.send_request(
            "_goose/unstable/session/system-prompt/set",
            serde_json::json!({
                "sessionId": session_id,
                "mode": "set",
                "key": "buzz",
                "text": text,
            }),
        )
        .await
    }

    /// Send `session/set_config_option` (stable ACP path).
    pub async fn session_set_config_option(
        &mut self,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<serde_json::Value, AcpError> {
        let params = serde_json::json!({
            "sessionId": session_id,
            "configId": config_id,
            "value": value,
        });
        self.send_request("session/set_config_option", params).await
    }

    /// Send `session/set_model` (unstable ACP path).
    pub async fn session_set_model(
        &mut self,
        session_id: &str,
        model_id: &str,
    ) -> Result<serde_json::Value, AcpError> {
        let params = serde_json::json!({
            "sessionId": session_id,
            "modelId": model_id,
        });
        self.send_request("session/set_model", params).await
    }

    /// Send `session/prompt` with idle-based timeout instead of wall-clock.
    ///
    /// The idle deadline resets on any stdout activity from the agent. The hard
    /// deadline is an absolute wall-clock cap (safety valve).
    pub async fn session_prompt_with_idle_timeout(
        &mut self,
        session_id: &str,
        prompt_text: &str,
        idle_timeout: std::time::Duration,
        max_duration: std::time::Duration,
        authority: TurnAuthority,
        approvals: Option<ApprovalLink>,
    ) -> Result<StopReason, AcpError> {
        self.session_prompt_blocks_with_idle_timeout(
            session_id,
            std::slice::from_ref(&prompt_text),
            idle_timeout,
            max_duration,
            authority,
            approvals,
        )
        .await
    }

    /// Like [`session_prompt_with_idle_timeout`](Self::session_prompt_with_idle_timeout),
    /// but sends each entry in `prompt_blocks` as a separate text content block.
    ///
    /// Used for slash-command pass-through: ACP connectors detect commands via
    /// the **first** block's text starting with `/`, so the harness sends
    /// `["/cmd args", "<buzz context>"]` instead of one wrapped block.
    pub async fn session_prompt_blocks_with_idle_timeout(
        &mut self,
        session_id: &str,
        prompt_blocks: &[&str],
        idle_timeout: std::time::Duration,
        max_duration: std::time::Duration,
        authority: TurnAuthority,
        approvals: Option<ApprovalLink>,
    ) -> Result<StopReason, AcpError> {
        // A required parameter rather than a setter: every dispatch has to
        // decide, and the compiler says so. A setter would let a new call site
        // inherit whatever the previous turn left behind, which for a shared
        // agent means one collaborator's turn running under the authority of
        // whoever prompted last.
        //
        // `approvals` is required for the same reason, and for one more: a
        // link installed on the connection would be taken by whichever read
        // loop ran first. A new session's `initial_message` runs its own
        // prompt before the turn's, so that turn could never park. `None`
        // means no request can wait on a person.
        self.current_turn_authority = authority;
        if authority == TurnAuthority::Guest {
            self.guest_sessions.insert(session_id.to_owned());
        }
        // Cleared per turn: a refusal from a previous turn reported against
        // this one would name the wrong request to the wrong person.
        self.permission_refusals.clear();
        self.turn_reply_text.clear();
        let params = build_prompt_params(session_id, prompt_blocks);
        let hard_deadline = tokio::time::Instant::now() + max_duration;
        self.current_hard_deadline = Some(hard_deadline);

        // Mark the usage tracker as in-flight for this turn BEFORE sending the
        // prompt so that any setup notifications recorded earlier are not
        // misattributed to this turn.
        self.goose_usage.begin_turn(session_id);
        self.standard_usage.begin_turn(session_id);

        // Before the first yield, like `last_prompt_id`: an error kept from an
        // earlier turn must never be reported as this one's.
        self.prompt_error_before_drain = None;
        self.last_prompt_id = Some(self.next_id);
        let id = self.next_id;
        self.next_id += 1;

        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": params,
        });

        // Answer whatever an earlier turn left owed, `cancelled`, before this
        // prompt goes out. A prompt future dropped in its exit drain, after
        // its response arrived, leaves no prompt in flight, so the pool runs no
        // cancel and the ids that drain had not reached stay owed. Left owed
        // into this turn, a new request that reuses one of those ids would be
        // ignored as a retransmit, and the agent would wait on it forever.
        //
        // After `last_prompt_id` is set, never before. These writes can yield,
        // and `pool.rs` relies on this call setting it before its first yield
        // point (see its Race 1 branch): a control signal that won the
        // `select!` here would otherwise find no prompt in flight and report
        // this turn completed when its prompt was never sent.
        let sent = match self.answer_owed_cancelled().await {
            Ok(()) => {
                tracing::debug!(target: "acp::wire", "→ {}", &serde_json::to_string(&msg).unwrap_or_default());
                self.write_ndjson(&msg).await
            }
            Err(e) => Err(e),
        };
        if let Err(e) = sent {
            self.last_prompt_id = None;
            self.current_hard_deadline = None;
            self.current_turn_authority = TurnAuthority::Guest;
            return Err(e);
        }

        let result = self
            .read_until_response_gated(
                session_id,
                id,
                idle_timeout,
                hard_deadline,
                max_duration,
                approvals,
            )
            .await;
        // The turn is over, however it ended: nothing on this connection may
        // be decided with its authority again. The next prompt sets its own,
        // and a cancel drain that follows a timeout decides as a guest.
        self.current_turn_authority = TurnAuthority::Guest;
        // The result carries any error back itself; the copy was only for a
        // pool that dropped this future before it could return.
        self.prompt_error_before_drain = None;

        // On timeout errors, leave current_hard_deadline set so cancel_with_cleanup
        // can inherit the remaining budget. Clear it on all other outcomes.
        match &result {
            Ok(_) => {
                self.last_prompt_id = None;
                self.current_hard_deadline = None;
            }
            Err(AcpError::IdleTimeout(_) | AcpError::HardTimeout { .. }) => {
                // Leave last_prompt_id and current_hard_deadline set —
                // caller will invoke cancel_with_cleanup.
            }
            Err(_) => {
                self.last_prompt_id = None;
                self.current_hard_deadline = None;
            }
        }
        self.parse_prompt_response(session_id, &result?)
    }

    /// Send a `session/cancel` **notification** (no `id` field, no response expected).
    ///
    /// After calling this, the agent will eventually respond to the in-flight
    /// `session/prompt` with `stopReason: "cancelled"`. Use
    /// [`cancel_with_cleanup`](Self::cancel_with_cleanup) if you need to drain
    /// that response.
    ///
    /// Note: async because writing to stdin requires async I/O.
    pub async fn session_cancel(&mut self, session_id: &str) -> Result<(), AcpError> {
        let params = serde_json::json!({
            "sessionId": session_id,
        });
        self.send_notification("session/cancel", params).await
    }

    /// Returns `true` if a `session/prompt` request is currently in flight.
    pub fn has_in_flight_prompt(&self) -> bool {
        self.last_prompt_id.is_some()
    }

    /// Take the JSON-RPC error that answered the prompt, if the pool dropped
    /// the prompt future after it was read. For the pool's "completed before
    /// the control signal" branch only; everywhere else the prompt's own
    /// result carries the error.
    pub(crate) fn take_prompt_error_before_drain(&mut self) -> Option<AcpError> {
        self.prompt_error_before_drain
            .take()
            .map(|(code, message)| AcpError::agent_error(code, message))
    }

    /// Most recently observed goose `_meta.goose.activeRunId` from a
    /// `session_info_update`, if any.
    ///
    /// Both goose and buzz-agent emit `session_info_update`; other agents
    /// leave this `None` for the lifetime of the client. Read directly by
    /// `read_until_response_with_idle_timeout`'s
    /// steer arm at write time (see [`crate::pool::SteerRequest`] for
    /// why the read loop owns this); production callers do not need this
    /// accessor. Kept as `pub` so tests can introspect the field.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn active_run_id(&self) -> Option<&str> {
        self.active_run_id.as_deref()
    }

    /// Whether the agent advertised the [`ACP_STEER_METHOD`] extension at
    /// `initialize` time (`_meta.steering.supported`).
    ///
    /// The read loop's steer arm reads the field directly; this accessor exists
    /// for the supervisor's post-initialize log line.
    pub fn steering_supported(&self) -> bool {
        self.steering_supported
    }

    /// Consume per-turn usage for NIP-AM publishing. Goose/buzz-agent is an
    /// exclusive cumulative path; standard ACP prompt usage is used only when
    /// goose emitted nothing for this turn.
    pub fn take_turn_usage(&mut self) -> Option<TurnUsage> {
        let goose_usage = self.goose_usage.take();
        let standard_usage = self.standard_usage.take();
        goose_usage.or(standard_usage)
    }

    /// Notify the usage tracker that buzz-acp just spawned a new session.
    ///
    /// Seeds a zero baseline so the first usage notification for `session_id`
    /// produces `delta_reliable: true` (turn delta == cumulative from zero).
    /// Must be called only when buzz-acp created the session via `session/new`;
    /// never when attaching to a pre-existing session.
    pub(crate) fn notify_session_spawned(&mut self, session_id: &str) {
        self.goose_usage.seed_zero_baseline(session_id);
        self.standard_usage.seed_zero_baseline(session_id);
    }

    /// Whether a guest's words were written into `session_id`, clearing the mark.
    pub(crate) fn take_guest_mark(&mut self, session_id: &str) -> bool {
        self.guest_sessions.remove(session_id)
    }

    /// Install a per-turn steer request channel for goose-native
    /// non-cancelling mid-turn delivery.
    ///
    /// Called by the dispatch path immediately before
    /// [`session_prompt_with_idle_timeout`] for all prompt tasks.
    /// The matching `Sender` is stored in `TaskMeta.steer_tx` for the
    /// main loop's mode-gate fork to drive.
    ///
    /// Panics if a receiver is already installed — there is exactly one
    /// turn per `AcpClient` at a time, and stacking receivers would
    /// silently misroute steer requests across turns. The previous
    /// turn's receiver must have been consumed by the read loop and
    /// dropped at scope exit before the next turn dispatches.
    pub fn install_steer_rx(&mut self, rx: tokio::sync::mpsc::Receiver<crate::pool::SteerRequest>) {
        assert!(
            self.steer_rx.is_none(),
            "install_steer_rx: previous turn's receiver was not consumed — \
             stacking receivers would misroute steer requests across turns"
        );
        self.steer_rx = Some(rx);
    }

    /// Clear any installed steer receiver without consuming it.
    ///
    /// Called by `send_prompt_result` on every exit path of `run_prompt_task`
    /// so that `install_steer_rx`'s `is_none()` invariant holds for the next
    /// dispatch even when the turn ended before the read loop ran `take()`.
    /// Idempotent — safe to call when `steer_rx` is already `None`.
    pub fn clear_steer_rx(&mut self) {
        self.steer_rx = None;
    }

    /// Returns `true` if no steer receiver is currently installed.
    ///
    /// Test-only: used by `pool` tests to assert the post-return invariant
    /// without exposing the private field directly.
    #[cfg(test)]
    pub fn steer_rx_is_none(&self) -> bool {
        self.steer_rx.is_none()
    }

    /// Cancel a turn cleanly, handling any pending permission request first.
    ///
    /// Steps:
    /// 1. Answer every `session/request_permission` still owed a response,
    ///    parked ones included, with `outcome: "cancelled"`.
    /// 2. Send `session/cancel` notification (no id).
    /// 3. Continue reading until the `session/prompt` response arrives with `stopReason: "cancelled"`.
    ///
    /// Returns the final [`StopReason`] (almost always [`StopReason::Cancelled`]).
    pub async fn cancel_with_cleanup(
        &mut self,
        session_id: &str,
        _idle_timeout: std::time::Duration,
    ) -> Result<StopReason, AcpError> {
        // Inherit the hard deadline from the timed-out turn so the drain loop
        // doesn't start a fresh timer (prevents double-jeopardy). If the original
        // deadline is already expired or near-expired, grant a 30s floor so the
        // cancel notification has time to propagate and the agent can respond.
        let stored_deadline = self.current_hard_deadline.take();
        let min_cleanup_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        let hard_deadline = match stored_deadline {
            Some(d) if d > min_cleanup_deadline => d,
            Some(_) => {
                tracing::debug!(
                    "original hard deadline expired or near-expired — using 30s cleanup grace"
                );
                min_cleanup_deadline
            }
            None => {
                tracing::warn!(
                    "cancel_with_cleanup called without current_hard_deadline — using 30s fallback"
                );
                min_cleanup_deadline
            }
        };

        self.cancel_with_cleanup_until(session_id, hard_deadline)
            .await
    }

    /// Cancel a user-interrupted turn with a bounded grace window.
    ///
    /// Some ACP servers currently keep streaming after `session/cancel`. For an
    /// explicit Stop button, waiting until the original turn deadline can make
    /// cancellation look broken. This variant gives the agent a short chance to
    /// acknowledge cancellation, then returns a timeout so the caller can respawn
    /// the agent process and actually stop the work.
    ///
    /// The `grace` window is a cleanup deadline, not the turn's real max-turn
    /// wall clock — a bounded drain that expires maps to
    /// [`AcpError::CancelDrainTimeout`], never [`AcpError::HardTimeout`], so
    /// callers can distinguish "agent didn't stop in time" from a genuine
    /// configured hard-cap breach.
    pub async fn cancel_with_cleanup_grace(
        &mut self,
        session_id: &str,
        grace: std::time::Duration,
    ) -> Result<StopReason, AcpError> {
        let _ = self.current_hard_deadline.take();
        let hard_deadline = tokio::time::Instant::now() + grace;
        match self
            .cancel_with_cleanup_until(session_id, hard_deadline)
            .await
        {
            Err(AcpError::HardTimeout { .. }) => Err(AcpError::CancelDrainTimeout(grace)),
            other => other,
        }
    }

    async fn cancel_with_cleanup_until(
        &mut self,
        session_id: &str,
        hard_deadline: tokio::time::Instant,
    ) -> Result<StopReason, AcpError> {
        // Validate precondition before any side effects — fail fast if there's
        // no in-flight prompt (prevents writing permission responses or cancel
        // notifications to the agent when no prompt is active).
        let prompt_id = self.last_prompt_id.take().ok_or_else(|| {
            AcpError::Protocol("cancel_with_cleanup called with no in-flight prompt".into())
        })?;
        // The turn this cancels is over from here. When `pool.rs` drops the
        // prompt future, the reset at the end of the prompt call never runs, so
        // without this the drain below would decide what the agent asks while
        // it winds down with the dead turn's authority: after an owner's turn,
        // it would approve it.
        self.current_turn_authority = TurnAuthority::Guest;

        // Step 1: respond to any pending permission request with "cancelled",
        // but only if we haven't already responded (guards against double-response race).
        // Answer EVERY outstanding request, not merely the most recent one.
        // Leaving a sibling unanswered blocks the agent on a reply that can no
        // longer be addressed once this connection moves on.
        //
        // An entry is removed only after its response is on the wire: if a
        // write fails here the pipe is almost certainly dead, but the remaining
        // ids stay recorded rather than being silently discarded by an early
        // return.
        //
        // Parked requests are answered here too: this is the only cleanup
        // that runs after `pool.rs` drops a prompt future mid-wait. Their
        // verdict receivers are retired before the first write, so the main
        // loop's `send` already fails even if a write below does too.
        self.answer_owed_cancelled().await?;

        // Step 2: send session/cancel notification (no id)
        self.session_cancel(session_id).await?;
        tracing::info!(target: "acp::cancel", "sent session/cancel for {session_id}");
        // Use a fixed 30s idle timeout during cleanup — the cancel notification
        // needs time to propagate and the agent may go silent while winding down.
        // The separate hard_deadline bounds agents that keep producing output
        // but ignore cancellation.
        let cleanup_idle = std::time::Duration::from_secs(30);
        let remaining = hard_deadline
            .checked_duration_since(tokio::time::Instant::now())
            .unwrap_or_default();
        // The ungated loop: a cancel drain is not a turn and has nobody to
        // ask, so a request raised while the agent winds down is answered at
        // once and can never page a person.
        let result = self
            .read_until_response_with_idle_timeout(
                session_id,
                prompt_id,
                cleanup_idle,
                hard_deadline,
                remaining,
            )
            .await?;
        self.parse_prompt_response(session_id, &result)
    }

    /// Serialize `value` as a single NDJSON line and flush to the agent's stdin.
    ///
    /// Bounded by a 30-second write timeout. If the agent stops reading stdin
    /// (e.g., it's stuck or dead), the write would otherwise block forever.
    async fn write_ndjson(&mut self, value: &serde_json::Value) -> Result<(), AcpError> {
        const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
        let line = serde_json::to_string(value)?;
        tokio::time::timeout(
            WRITE_TIMEOUT,
            frame_writer::write_frame(&mut self.stdin, line.as_bytes()),
        )
        .await
        .map_err(|_| AcpError::WriteTimeout(WRITE_TIMEOUT))?
        .map_err(AcpError::Io)?;
        self.observe_with("acp_write", || value.clone());
        Ok(())
    }

    /// Default timeout for non-prompt RPCs (initialize, session/new, etc.).
    const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

    /// Send a JSON-RPC request and wait for the matching response.
    ///
    /// Assigns the next available id, writes the NDJSON line to stdin,
    /// then calls [`read_until_response`](Self::read_until_response).
    ///
    /// The write phase is bounded by `WRITE_TIMEOUT` (30s) and the read phase
    /// by `REQUEST_TIMEOUT` (60s), so worst-case wall clock is ~90s. Non-prompt
    /// RPCs like `initialize` and `session/new` should complete in seconds;
    /// if they don't, the agent is likely stuck and we must not block forever.
    async fn send_request(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, AcpError> {
        let id = self.next_id;
        self.next_id += 1;

        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        tracing::debug!(target: "acp::wire", "→ {}", &serde_json::to_string(&msg).unwrap_or_default());

        // Wrap write + read in a single timeout so a hung agent can't block forever.
        // We cannot use an async block that borrows `self` mutably across two awaits
        // inside timeout(), so we sequence them with early-return on timeout.
        let timeout = Self::REQUEST_TIMEOUT;
        match tokio::time::timeout(timeout, self.write_ndjson(&msg)).await {
            Ok(result) => result?,
            Err(_) => return Err(AcpError::Timeout(timeout)),
        }

        match tokio::time::timeout(timeout, self.read_until_response(id)).await {
            Ok(result) => result,
            Err(_) => Err(AcpError::Timeout(timeout)),
        }
    }

    /// Drain any buffered lines from the agent's stdout without blocking.
    ///
    /// After a [`AcpError::Timeout`] from [`send_request`], the agent may
    /// eventually send the late response. That stale message will sit in the
    /// `BufReader` buffer and be silently skipped by the next `read_until_response`
    /// call (ID mismatch). However, if the caller wants a clean slate — e.g.
    /// before retrying the same method — they can call this to consume any
    /// buffered data with a short deadline.
    ///
    /// This is a best-effort drain: it reads until the buffer is empty or
    /// `drain_timeout` elapses, whichever comes first. Errors are ignored.
    #[allow(dead_code)] // Scaffolding for future model-switch timeout cleanup; not yet wired.
    pub async fn drain_stale_responses(&mut self, drain_timeout: std::time::Duration) {
        let deadline = tokio::time::Instant::now() + drain_timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let read_result = tokio::time::timeout(remaining, self.reader.next()).await;
            match read_result {
                // Timeout or stream ended — buffer is empty or agent exited.
                Err(_) | Ok(None) => break,
                Ok(Some(Ok(_))) => {
                    // Consumed one buffered line; loop to drain more.
                    tracing::debug!(target: "acp::wire", "drained stale buffered line");
                }
                Ok(Some(Err(_))) => break,
            }
        }
    }

    /// Send a JSON-RPC **notification** — no `id` field, no response expected.
    ///
    /// Used for `session/cancel`. The absence of `id` is the JSON-RPC 2.0
    /// distinguisher between requests and notifications.
    async fn send_notification(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<(), AcpError> {
        // Notifications deliberately have NO "id" field.
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });

        tracing::debug!(target: "acp::wire", "→ (notification) {}", &serde_json::to_string(&msg).unwrap_or_default());
        self.write_ndjson(&msg).await?;
        Ok(())
    }

    /// Core message loop: read NDJSON lines until we get a response matching `expected_id`.
    ///
    /// While waiting, handles:
    /// - `session/update` notifications → logged via tracing
    /// - `session/request_permission` requests → decided as a guest and never
    ///   parked: no turn is running, so there is nobody to ask
    /// - Any other messages → debug-logged and ignored; if they carry an `id`
    ///   (i.e. they are requests, not notifications), a JSON-RPC -32601 error is sent.
    ///
    /// Compares the incoming `id` field as a `serde_json::Value` against
    /// `json!(expected_id)` so that both numeric and string IDs work correctly.
    ///
    /// When the loop fails, every request it leaves owed is answered before
    /// returning. Its `?` exits (a request with no usable option or no options
    /// at all, a failed `-32601` write) would otherwise strand the id: nothing
    /// else answers it until the next prompt's loop exits or a cancel runs,
    /// and the agent may be blocked on it until then.
    async fn read_until_response(
        &mut self,
        expected_id: u64,
    ) -> Result<serde_json::Value, AcpError> {
        let result = self.read_setup_loop(expected_id).await;
        if result.is_err() {
            self.answer_owed_on_exit(None).await;
        }
        result
    }

    /// The body of [`read_until_response`](Self::read_until_response).
    async fn read_setup_loop(&mut self, expected_id: u64) -> Result<serde_json::Value, AcpError> {
        loop {
            // LinesCodec::new_with_max_length enforces MAX_LINE_SIZE at the
            // read level — the buffer never grows beyond the limit, preventing
            // OOM from rogue agents writing infinite non-newline bytes.
            let line = match self.reader.next().await {
                None => return Err(AcpError::AgentExited),
                Some(Err(LinesCodecError::MaxLineLengthExceeded)) => {
                    return Err(AcpError::Protocol(
                        "agent stdout line exceeded 10MB limit".into(),
                    ));
                }
                Some(Err(e)) => {
                    return Err(AcpError::Io(std::io::Error::other(e)));
                }
                Some(Ok(line)) => line,
            };

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            // Only log and reset idle after we have a valid non-empty line.
            tracing::debug!(target: "acp::wire", "← {trimmed}");

            let msg: serde_json::Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    self.observe(
                        "acp_parse_error",
                        serde_json::json!({
                            "line": trimmed,
                            "error": e.to_string(),
                        }),
                    );
                    tracing::warn!(
                        target: "acp::wire",
                        "failed to parse line as JSON: {e} — skipping"
                    );
                    continue;
                }
            };
            self.observe_with("acp_read", || msg.clone());

            // Check if this is a response to our expected request (has matching id
            // AND no `method` field — a `method` field means it's an agent-initiated
            // request, not a response, even if the id happens to match).
            if let Some(id) = msg.get("id") {
                if *id == serde_json::json!(expected_id) && msg.get("method").is_none() {
                    if let Some(error) = msg.get("error") {
                        return Err(agent_error_from_json(error));
                    }
                    return Ok(msg["result"].clone());
                }
            }

            // Dispatch by method name (notifications and agent-initiated requests).
            if let Some(method) = msg.get("method").and_then(|v| v.as_str()) {
                match method {
                    "session/update" => {
                        let _ = self.handle_session_update(&msg);
                    }
                    "_goose/unstable/session/update" => {
                        self.handle_goose_usage_update(&msg);
                    }
                    "session/request_permission" => {
                        // No turn is running here (session/new, set_config_option), so decide as
                        // a guest -- never with whatever authority the last turn left behind.
                        // And with no `ParkContext`: an RPC with no turn behind it has
                        // nobody to ask, so it must never wait on one.
                        self.handle_permission_request(&msg, TurnAuthority::Guest, None)
                            .await?;
                    }
                    other => {
                        // If the unknown message has an id, it's a request expecting a reply.
                        // Silence would cause the agent to hang waiting for a response.
                        // Send a JSON-RPC -32601 "Method not found" error.
                        if msg.get("id").is_some() {
                            let err_resp = serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": msg["id"],
                                "error": {"code": -32601, "message": format!("Method not found: {other}")}
                            });
                            // Surface write failures — a broken pipe means the
                            // agent process is dead and continuing would hang.
                            self.write_ndjson(&err_resp).await?;
                        }
                        tracing::debug!(target: "acp::wire", "ignoring unknown method: {other}");
                    }
                }
            }
        }
    }

    /// Idle-aware message loop: like [`read_until_response`] but resets an idle
    /// deadline on every stdout line. Fires [`AcpError::IdleTimeout`] on silence
    /// or [`AcpError::HardTimeout`] on absolute wall-clock cap.
    ///
    /// `hard_deadline` is an absolute `Instant` (pre-computed by the caller) so
    /// that `cancel_with_cleanup` can inherit the remaining budget from the
    /// original turn rather than starting a fresh timer.
    /// Read agent messages until the response with `expected_id` arrives, or
    /// either of two timeouts fires. Returns `Result<value, IdleTimeout |
    /// HardTimeout | other>`.
    ///
    /// - `idle_timeout`: silent-agent guard, **reset on every line of valid
    ///   JSON** (and explicitly on `session/update` notifications).
    /// - `hard_deadline`: absolute wall-clock cap on the whole call, passed
    ///   in so that `cancel_with_cleanup` can inherit the remaining budget
    ///   from the original turn rather than starting a fresh timer.
    ///
    /// While reading, the loop interleaves goose-native non-cancelling steer
    /// requests via `tokio::select!`. The select uses `biased`: a parked
    /// request's verdict first, so a busy agent cannot starve an approval,
    /// then the reader for throughput, with a pre-select deadline check at the top
    /// of every loop iteration so a continuously-ready reader arm cannot
    /// starve the hard deadline (Max's review gate). The steer arm is
    /// guarded by `pending_steer.is_none()` so at most one steer is in
    /// flight at a time; a successful steer response is routed to the
    /// caller's oneshot ack instead of being returned as the prompt result.
    ///
    /// `session_id` is threaded in lexically by callers so the goose-native
    /// steer arm can complete `sessionId` in the steer JSON-RPC params at
    /// write time without needing access to outer state. See
    /// [`crate::pool::SteerRequest`] for why params are built here and not
    /// in the main loop.
    ///
    /// Cannot park: it passes no approval link, so a request that needs an
    /// approver is refused at once. The cancel re-entry goes through here.
    async fn read_until_response_with_idle_timeout(
        &mut self,
        session_id: &str,
        expected_id: u64,
        idle_timeout: std::time::Duration,
        hard_deadline: tokio::time::Instant,
        max_duration: std::time::Duration,
    ) -> Result<serde_json::Value, AcpError> {
        self.read_until_response_gated(
            session_id,
            expected_id,
            idle_timeout,
            hard_deadline,
            max_duration,
            None,
        )
        .await
    }

    /// The prompt read loop, able to park requests when given a link, and
    /// one drain that covers every way out of it.
    ///
    /// The drain wraps the loop rather than sitting at each `return` because
    /// the loop has many exits, `?` among them, and a request left owed on any
    /// one of them blocks the agent. The only exit it cannot cover is the
    /// future being dropped mid-poll. Dropped before the prompt's response
    /// arrived, `cancel_with_cleanup` answers what it left from the
    /// connection's registry; dropped after, in this drain, the next prompt
    /// does.
    async fn read_until_response_gated(
        &mut self,
        session_id: &str,
        expected_id: u64,
        idle_timeout: std::time::Duration,
        hard_deadline: tokio::time::Instant,
        max_duration: std::time::Duration,
        approvals: Option<ApprovalLink>,
    ) -> Result<serde_json::Value, AcpError> {
        let mut gate = approvals.map(ParkGate::new);
        let result = self
            .read_loop(
                session_id,
                expected_id,
                idle_timeout,
                hard_deadline,
                max_duration,
                &mut gate,
            )
            .await;
        // The prompt response has been consumed, so the prompt is no longer in
        // flight, even though the drain below may still await writes. Say so
        // before draining: if the pool drops this future mid-drain, it must not
        // run a cancel that waits out its grace for a response that already
        // arrived, and then re-run a turn that completed.
        //
        // A JSON-RPC error answering the prompt consumes that response as
        // surely as a result does, and nothing else in the loop returns
        // `AgentError`. Every other error (a timeout, a broken or oversized
        // stream) leaves the response unread: the prompt stays in flight, and
        // the pool's cancel drains it.
        //
        // Cleared here, a drop mid-drain takes the pool's "turn completed
        // before the control signal" branch, which runs no cleanup. Whatever
        // the drain had not answered stays owed, and the next prompt answers
        // it before it is sent. An error is kept for that branch, so a turn
        // that failed is not reported as one that completed.
        if matches!(result, Ok(_) | Err(AcpError::AgentError { .. }))
            && self.last_prompt_id == Some(expected_id)
        {
            self.last_prompt_id = None;
            if let Err(AcpError::AgentError { code, message, .. }) = &result {
                self.prompt_error_before_drain = Some((*code, message.clone()));
            }
        }
        self.answer_owed_on_exit(gate.as_ref()).await;
        result
    }

    /// The body of the prompt read loop. `gate` is `Some` only for a turn
    /// that may park requests.
    async fn read_loop(
        &mut self,
        session_id: &str,
        expected_id: u64,
        idle_timeout: std::time::Duration,
        hard_deadline: tokio::time::Instant,
        max_duration: std::time::Duration,
        gate: &mut Option<ParkGate>,
    ) -> Result<serde_json::Value, AcpError> {
        use tokio::time::Instant;

        // Take the per-turn steer receiver into a local so it can be
        // borrowed independently of `self.reader` inside `select!`.
        // Dropped at scope exit (return paths drain `pending_steer` first
        // so the ack_tx oneshot is never leaked silently).
        let mut steer_rx = self.steer_rx.take();

        // Tracks the in-flight steer write: `(request_id, transport, ack_tx)`.
        // While `Some`, the steer arm is gated off so we don't stack writes,
        // and a response matching `id` is routed to the ack_tx instead
        // of being treated as the prompt result. `transport` records which
        // method was written so the response arm decodes the result shape
        // that method actually returns. Drained on every return path with
        // `PromptCompletedNeutral` so callers are never left hanging.
        let mut pending_steer: Option<(
            u64,
            SteerTransport,
            tokio::sync::oneshot::Sender<crate::pool::SteerAck>,
        )> = None;

        let credit_cap = gate
            .as_ref()
            .map_or(std::time::Duration::ZERO, |gate| gate.limits().credit_cap);
        let mut clock = TurnClock::new(Instant::now(), idle_timeout, hard_deadline, credit_cap);
        let entry_hard = hard_deadline;

        // Nothing should be parked on entry: every exit drains, and a dropped
        // future is cleaned up by cancel_with_cleanup. A cancel that failed
        // before answering could leave one behind, though, and a stale parked
        // state would suspend idle for a wait nobody is having. Retire it; the
        // id stays owed, and this loop's exit drain answers it.
        let stale = self.pending_permissions.retire_all_parked();
        if !stale.is_empty() {
            tracing::error!(
                target: "buzz_acp::permission",
                count = stale.len(),
                "parked permission requests outlived their turn; retired unanswered"
            );
        }

        loop {
            // Determine which deadline fires first BEFORE sleeping — this is
            // the classification we'll use on timeout, immune to scheduler jitter.
            let now = Instant::now();
            clock.sync(now, self.pending_permissions.parked_count() > 0);
            // Publish a credited or renewed hard deadline, so a cancel after an
            // idle timeout inherits it. Only when it has moved from the entry
            // value, so a loop whose deadline never moves (the cancel re-entry
            // above all) leaves the field exactly as it found it.
            let effective_hard = clock.effective_hard(now);
            if effective_hard != entry_hard {
                self.current_hard_deadline = Some(effective_hard);
            }
            let (next_deadline, fire) =
                clock.next_deadline(now, self.pending_permissions.earliest_expiry());

            // Pre-select deadline check — required by Max's review. Under
            // `biased`, a continuously-ready reader arm wins every poll and
            // `sleep_until(next_deadline)` is never reached, silently
            // defeating the hard-deadline guarantee for agents that keep
            // producing output (see `acp.rs:608` for why the hard deadline
            // exists). Check the classified deadline here so a steady-
            // stream agent is still bounded.
            if now >= next_deadline {
                match fire {
                    // An expired ask is refused and the turn carries on. Settled
                    // only here, so expiries have exactly one place to happen.
                    Fire::Approval => {
                        self.expire_due_approvals(now, gate).await?;
                        continue;
                    }
                    Fire::Idle | Fire::Hard => {
                        if let Some((_, _, ack_tx)) = pending_steer.take() {
                            // Prompt is timing out — release the withheld event via
                            // PromptCompletedNeutral (no fallback signal: there is
                            // no in-flight turn to signal once we return, and
                            // normal dispatch handles redelivery).
                            let _ = ack_tx.send(crate::pool::SteerAck::PromptCompletedNeutral);
                        }
                        if fire == Fire::Idle {
                            tracing::warn!("idle timeout ({idle_timeout:?}) — no agent activity");
                            return Err(AcpError::IdleTimeout(idle_timeout));
                        }
                        let silence = clock.silence(now);
                        tracing::warn!("hard turn timeout exceeded (silence {silence:?})");
                        return Err(AcpError::HardTimeout { silence });
                    }
                }
            }

            let parked_any = self.pending_permissions.parked_count() > 0;

            // LinesCodec::new_with_max_length enforces MAX_LINE_SIZE at the
            // read level — the buffer never grows beyond the limit.
            let read_result = tokio::select! {
                biased;
                // Ahead of the reader, so an agent that streams output without
                // pause cannot keep an approver's verdict from being applied.
                // Disabled while nothing is parked; `next_verdict` is lazy, so
                // building it for a disabled branch touches no receiver.
                (park_id, verdict) = self.pending_permissions.next_verdict(), if parked_any => {
                    self.settle_parked(park_id, SettleSource::Arm(verdict), gate).await?;
                    None
                }
                read_result = self.reader.next() => Some(read_result),
                // Steer arm: gated off whenever a steer write is already in
                // flight so we don't stack two writes against the same
                // process. The `async { steer_rx.as_mut()?.recv().await }`
                // wrapper produces `None` when no receiver is installed,
                // which mismatches the `Some(req)` pattern and disables the
                // branch for that iteration (no busy loop). Cancel-safe:
                // `mpsc::Receiver::recv` does not lose messages on drop.
                Some(req) = async {
                    match steer_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => None,
                    }
                }, if pending_steer.is_none() => {
                    // A steer writes another author's words into a turn that is already
                    // running. Lower the turn's authority to that author's BEFORE anything is
                    // written, so no permission request the agent raises in response can be
                    // decided with more trust than its instructions came from. This loop is
                    // single-threaded: nothing can be decided between these two steps.
                    if req.authority == TurnAuthority::Guest {
                        self.guest_sessions.insert(session_id.to_owned());
                    }
                    let lowered = self.current_turn_authority.weaker(req.authority);
                    if lowered != self.current_turn_authority {
                        tracing::info!(
                            target: "buzz_acp::authority",
                            "steered event from a non-owner: the rest of this turn runs as Guest"
                        );
                        self.current_turn_authority = lowered;
                    }
                    // Selected: choose the steer transport and build its
                    // params at write time using the lexical `session_id`
                    // and the freshest `active_run_id`.
                    //
                    // `active_run_id` is updated by `session/update`
                    // notifications inside this very loop; reading it here
                    // (rather than snapshotting at dispatch) guarantees the
                    // value matches what goose's run-id check will compare
                    // against.
                    //
                    // Transport precedence:
                    //   Some(run_id)              → GOOSE_STEER_METHOD. goose
                    //     wins whenever a run id exists: `expectedRunId` is
                    //     strictly more precise about *which* run is steered.
                    //   None + steering_supported → ACP_STEER_METHOD, the
                    //     cross-adapter extension (claude-agent-acp,
                    //     codex-acp), which takes no run id.
                    //   None + !steering_supported → write nothing and ack
                    //     `ExpectedRunIdMissing`; the main loop maps this to
                    //     the universal cancel+merge `Steer` fallback.
                    //
                    // The capability flag is the ONLY gate on writing
                    // ACP_STEER_METHOD. Probing an unknown method is unsafe:
                    // codex-acp answers unrecognized extension methods with
                    // `{}` — a JSON-RPC success — which would be read as a
                    // delivered steer and silently drop the user's message.
                    let prompt_block_refs: Vec<&str> =
                        req.prompt_blocks.iter().map(String::as_str).collect();
                    let selected = match (&self.active_run_id, self.steering_supported) {
                        (Some(run_id), _) => Some((
                            SteerTransport::Goose,
                            GOOSE_STEER_METHOD,
                            build_goose_steer_params(session_id, run_id, &prompt_block_refs),
                        )),
                        (None, true) => Some((
                            SteerTransport::AcpExtension,
                            ACP_STEER_METHOD,
                            build_acp_steer_params(session_id, &prompt_block_refs),
                        )),
                        (None, false) => None,
                    };
                    match selected {
                        None => {
                            tracing::warn!(
                                "steer: no active_run_id and agent did not advertise \
                                 {ACP_STEER_METHOD} — falling back to cancel+merge"
                            );
                            let _ = req.ack_tx.send(crate::pool::SteerAck::Err(
                                crate::pool::SteerError::ExpectedRunIdMissing,
                            ));
                        }
                        Some((transport, method, params)) => {
                            let id = self.next_id;
                            self.next_id += 1;
                            let msg = serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "method": method,
                                "params": params,
                            });
                            tracing::debug!(
                                target: "acp::wire",
                                "→ {}",
                                serde_json::to_string(&msg).unwrap_or_default()
                            );
                            match self.write_ndjson(&msg).await {
                                Ok(()) => {
                                    pending_steer = Some((id, transport, req.ack_tx));
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        "steer write failed ({method}): {e} — releasing withheld event"
                                    );
                                    let _ = req.ack_tx.send(crate::pool::SteerAck::Err(
                                        crate::pool::SteerError::Transport(e.to_string()),
                                    ));
                                }
                            }
                        }
                    }
                    // Loop back to the next iteration without consuming a
                    // reader line; we'll wait for either the prompt
                    // response or the steer response next.
                    None
                }
                _ = tokio::time::sleep_until(next_deadline) => {
                    // The pre-select check at the top of the next iteration
                    // would catch this anyway, but firing the deadline arm
                    // here makes the wakeup immediate (no extra reader poll
                    // round-trip when stdout is idle).
                    //
                    // An approval expiry is left to that check, so expiries
                    // are settled in one place only.
                    match fire {
                        Fire::Approval => None,
                        Fire::Idle | Fire::Hard => {
                            if let Some((_, _, ack_tx)) = pending_steer.take() {
                                let _ = ack_tx.send(crate::pool::SteerAck::PromptCompletedNeutral);
                            }
                            if fire == Fire::Idle {
                                tracing::warn!("idle timeout ({idle_timeout:?}) — no agent activity");
                                return Err(AcpError::IdleTimeout(idle_timeout));
                            }
                            let silence = clock.silence(Instant::now());
                            tracing::warn!("hard turn timeout exceeded (silence {silence:?})");
                            return Err(AcpError::HardTimeout { silence });
                        }
                    }
                }
            };

            // Steer arm fired (or the select selected nothing read-side this
            // iteration): no reader frame to process, loop to re-evaluate
            // deadlines and arm the next select.
            let read_result = match read_result {
                Some(r) => r,
                None => continue,
            };

            match read_result {
                None => {
                    if let Some((_, _, ack_tx)) = pending_steer.take() {
                        let _ = ack_tx.send(crate::pool::SteerAck::PromptCompletedNeutral);
                    }
                    return Err(AcpError::AgentExited);
                }
                Some(Err(LinesCodecError::MaxLineLengthExceeded)) => {
                    if let Some((_, _, ack_tx)) = pending_steer.take() {
                        let _ = ack_tx.send(crate::pool::SteerAck::PromptCompletedNeutral);
                    }
                    return Err(AcpError::Protocol(
                        "agent stdout line exceeded 10MB limit".into(),
                    ));
                }
                Some(Err(e)) => {
                    if let Some((_, _, ack_tx)) = pending_steer.take() {
                        let _ = ack_tx.send(crate::pool::SteerAck::PromptCompletedNeutral);
                    }
                    return Err(AcpError::Io(std::io::Error::other(e)));
                }
                Some(Ok(line)) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }

                    tracing::debug!(target: "acp::wire", "← {trimmed}");

                    let msg: serde_json::Value = match serde_json::from_str(trimmed) {
                        Ok(v) => v,
                        Err(e) => {
                            self.observe(
                                "acp_parse_error",
                                serde_json::json!({
                                    "line": trimmed,
                                    "error": e.to_string(),
                                }),
                            );
                            tracing::warn!(
                                target: "acp::wire",
                                "failed to parse line as JSON: {e} — skipping"
                            );
                            continue;
                        }
                    };
                    self.observe_with("acp_read", || msg.clone());

                    clock.on_activity(Instant::now());

                    // Steer response routing must come BEFORE the prompt
                    // response check: a steer response is a regular
                    // JSON-RPC response (id + result/error, no method),
                    // so the matcher must disambiguate by id. Both checks
                    // share the `no method` guard.
                    if let Some(id) = msg.get("id") {
                        if msg.get("method").is_none() {
                            if let Some((steer_id, _, _)) = pending_steer.as_ref() {
                                if *id == serde_json::json!(*steer_id) {
                                    // Take the ack_tx out and route the
                                    // response. We do not return — keep
                                    // reading until the prompt response
                                    // arrives.
                                    let (_, transport, ack_tx) =
                                        pending_steer.take().expect("just checked");
                                    let ack = if let Some(error) = msg.get("error") {
                                        let code = error
                                            .get("code")
                                            .and_then(|c| c.as_i64())
                                            .unwrap_or(-1);
                                        let message = error.to_string();
                                        crate::pool::SteerAck::Err(
                                            crate::pool::SteerError::AgentError { code, message },
                                        )
                                    } else {
                                        // Success result. Whether it counts as
                                        // a delivered steer — and whether the
                                        // turn Buzz awaits is still running —
                                        // depends on the transport.
                                        let outcome = match transport {
                                            // goose returns no outcome field;
                                            // a success response means the
                                            // steer landed in the live run.
                                            SteerTransport::Goose => Some(STEER_OUTCOME_INJECTED),
                                            // The outcome must be positively
                                            // recognized. An unknown or absent
                                            // value (codex-acp answers
                                            // unrecognized ext methods with a
                                            // bare `{}`) is a rejection, never
                                            // a delivery — treating it as
                                            // success would drop the event.
                                            SteerTransport::AcpExtension => msg
                                                .pointer("/result/outcome")
                                                .and_then(|v| v.as_str())
                                                .filter(|o| {
                                                    *o == STEER_OUTCOME_INJECTED
                                                        || *o == STEER_OUTCOME_STARTED_NEW_TURN
                                                }),
                                        };
                                        match outcome {
                                            Some(STEER_OUTCOME_STARTED_NEW_TURN) => {
                                                // Delivered, but into a NEW
                                                // turn: the one this read loop
                                                // is awaiting had already
                                                // finished. Renewing the hard
                                                // deadline here would extend
                                                // the clock on a settled turn,
                                                // so leave it alone and let the
                                                // prompt response land on its
                                                // original budget.
                                                tracing::info!(
                                                    "steer accepted as {STEER_OUTCOME_STARTED_NEW_TURN}: \
                                                     awaited turn had ended — hard deadline not renewed"
                                                );
                                                crate::pool::SteerAck::Success {
                                                    session_id: session_id.to_owned(),
                                                }
                                            }
                                            Some(_) => {
                                                let renew_now = Instant::now();
                                                if clock
                                                    .renew_hard(renew_now, renew_now + max_duration)
                                                {
                                                    self.current_hard_deadline =
                                                        Some(clock.effective_hard(renew_now));
                                                    tracing::info!(
                                                        "steer success: renewed hard deadline ({max_duration:?} from now)"
                                                    );
                                                }
                                                crate::pool::SteerAck::Success {
                                                    session_id: session_id.to_owned(),
                                                }
                                            }
                                            None => {
                                                // Report the raw string when
                                                // there is one, so logs read
                                                // `failed` not `"failed"`;
                                                // fall back to the JSON for a
                                                // non-string value.
                                                let reported = match msg.pointer("/result/outcome")
                                                {
                                                    None => "<absent>".to_string(),
                                                    Some(serde_json::Value::String(s)) => s.clone(),
                                                    Some(other) => other.to_string(),
                                                };
                                                tracing::warn!(
                                                    "steer rejected: {ACP_STEER_METHOD} returned \
                                                     unrecognized outcome {reported} — releasing \
                                                     withheld event for cancel+merge"
                                                );
                                                crate::pool::SteerAck::Err(
                                                    crate::pool::SteerError::OutcomeRejected {
                                                        outcome: reported,
                                                    },
                                                )
                                            }
                                        }
                                    };
                                    let _ = ack_tx.send(ack);
                                    continue;
                                }
                            }
                            if *id == serde_json::json!(expected_id) {
                                if let Some(error) = msg.get("error") {
                                    if let Some((_, _, ack_tx)) = pending_steer.take() {
                                        let _ = ack_tx
                                            .send(crate::pool::SteerAck::PromptCompletedNeutral);
                                    }
                                    return Err(agent_error_from_json(error));
                                }
                                if let Some((_, _, ack_tx)) = pending_steer.take() {
                                    let _ =
                                        ack_tx.send(crate::pool::SteerAck::PromptCompletedNeutral);
                                }
                                return Ok(msg["result"].clone());
                            }
                        }
                    }

                    // Dispatch notifications and agent-initiated requests.
                    if let Some(method) = msg.get("method").and_then(|v| v.as_str()) {
                        match method {
                            "session/update" => {
                                if self.handle_session_update(&msg) {
                                    clock.on_activity(Instant::now());
                                    tracing::debug!("idle clock reset: tool call started");
                                }
                            }
                            "_goose/unstable/session/update" => {
                                self.handle_goose_usage_update(&msg);
                            }
                            "session/request_permission" => {
                                let authority = self.current_turn_authority;
                                let park = gate.as_mut().map(|gate| ParkContext {
                                    gate,
                                    clock: &clock,
                                    session_id,
                                });
                                self.handle_permission_request(&msg, authority, park)
                                    .await?;
                            }
                            other => {
                                // If the unknown message has an id, it's a request expecting a reply.
                                // Silence would cause the agent to hang waiting for a response.
                                // Send a JSON-RPC -32601 "Method not found" error.
                                if msg.get("id").is_some() {
                                    let err_resp = serde_json::json!({
                                        "jsonrpc": "2.0",
                                        "id": msg["id"],
                                        "error": {"code": -32601, "message": format!("Method not found: {other}")}
                                    });
                                    // Surface write failures — a broken pipe means the
                                    // agent process is dead and continuing would hang.
                                    self.write_ndjson(&err_resp).await?;
                                }
                                tracing::debug!(target: "acp::wire", "ignoring unknown method: {other}");
                            }
                        }
                    }
                }
            }
        }
    }

    /// Log a `session/update` notification via tracing.
    ///
    /// The discriminator field is `sessionUpdate` (not `type`) per the ACP schema.
    /// Returns `true` if the update indicates a tool call started, signaling that
    /// the idle clock should be explicitly reset (the agent will be silent while
    /// the tool executes).
    ///
    /// Takes `&mut self` (not `&self`) because some updates carry agent state
    /// the client must observe — notably goose's `session_info_update` with
    /// `_meta.goose.activeRunId`, which seeds [`active_run_id`](Self::active_run_id)
    /// so the steer arm can target `_goose/unstable/session/steer` at the
    /// correct run. Agents that never emit it (claude-agent-acp, codex-acp)
    /// leave it `None` and are steered via `_session/steering` instead, which
    /// needs no run id.
    fn handle_session_update(&mut self, msg: &serde_json::Value) -> bool {
        let update = &msg["params"]["update"];
        let update_type = update
            .get("sessionUpdate")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");

        match update_type {
            "agent_message_chunk" => {
                if let Some(text) = update["content"]["text"].as_str() {
                    tracing::info!(target: "acp::stream", "{text}");
                    if self.turn_reply_text.len() < TURN_REPLY_TEXT_CAP {
                        self.turn_reply_text.push_str(text);
                    }
                }
                false
            }
            "tool_call" => {
                // Text before a tool call is narration ("let me look"), not
                // the answer; only what follows the last call is.
                self.turn_reply_text.clear();
                let title = update
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let kind = update
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                tracing::info!(target: "acp::tool", "tool_call: {title} ({kind})");
                true
            }
            "tool_call_update" => {
                let tool_id = update
                    .get("toolCallId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?");
                let status = update.get("status").and_then(|v| v.as_str()).unwrap_or("?");
                tracing::info!(target: "acp::tool", "tool_call_update: {tool_id} → {status}");
                false
            }
            "plan" => {
                tracing::info!(target: "acp::plan", "plan update received");
                false
            }
            "agent_thought_chunk" => {
                if let Some(text) = update["content"]["text"].as_str() {
                    tracing::debug!(target: "acp::thought", "{text}");
                }
                false
            }
            "available_commands_update" => {
                // Advertised slash commands (ACP slash-commands extension).
                // Logged for observability; UI surfacing is a follow-up.
                let names: Vec<&str> = update["availableCommands"]
                    .as_array()
                    .map(|cmds| cmds.iter().filter_map(|c| c["name"].as_str()).collect())
                    .unwrap_or_default();
                tracing::info!(
                    target: "acp::update",
                    "available_commands_update: {} commands [{}]",
                    names.len(),
                    names.join(", ")
                );
                false
            }
            "session_info_update" => {
                // Both goose and buzz-agent emit `session_info_update` with
                // `_meta.goose.activeRunId`: the id of the currently-active
                // prompt run, or `null` when the run has cleared. Other agents
                // don't emit this field; for them `active_run_id` stays `None`
                // and steer callers will fall back to cancel+merge.
                //
                // Per the ACP `SessionInfoUpdate` schema, `_meta` is a field
                // on the update object itself — nested inside `update`, not
                // alongside it at the params level. Goose and buzz-agent both
                // emit it at `params.update._meta.goose.activeRunId`.
                let meta = msg["params"]["update"]
                    .get("_meta")
                    .and_then(|m| m.get("goose"));
                if let Some(goose_meta) = meta {
                    match goose_meta.get("activeRunId") {
                        Some(serde_json::Value::String(run_id)) => {
                            tracing::debug!(
                                target: "acp::update",
                                "session_info_update: activeRunId={run_id}"
                            );
                            self.active_run_id = Some(run_id.clone());
                        }
                        Some(serde_json::Value::Null) => {
                            tracing::debug!(
                                target: "acp::update",
                                "session_info_update: activeRunId cleared"
                            );
                            self.active_run_id = None;
                        }
                        // Missing or non-string/null — leave state untouched.
                        _ => {}
                    }
                }
                false
            }
            "usage_update" => {
                self.handle_standard_usage_update(msg);
                false
            }
            "keepalive" => false,
            other => {
                tracing::debug!(target: "acp::update", "session/update: {other}");
                false
            }
        }
    }

    /// Record the standard ACP cumulative cost notification when emitted by
    /// Claude. Unlike Goose's payload, `used`/`size` are context occupancy and
    /// are intentionally not mapped to token accounting.
    fn handle_standard_usage_update(&mut self, msg: &serde_json::Value) {
        if self.standard_adapter != Some(StandardAdapterKind::Claude) {
            return;
        }
        let session_id = match msg
            .pointer("/params/sessionId")
            .and_then(serde_json::Value::as_str)
        {
            Some(session_id) => session_id,
            None => return,
        };
        let cost = match msg
            .pointer("/params/update/cost/amount")
            .and_then(serde_json::Value::as_f64)
        {
            Some(cost) => cost,
            None => return,
        };
        self.standard_usage.record_cost(session_id, cost);
    }

    /// Parse a `_goose/unstable/session/update` notification and record the
    /// usage snapshot in the per-session tracker.
    ///
    /// Silently ignores malformed or non-`usage_update` variants — the
    /// notification is best-effort observability data, not a protocol
    /// requirement. Failures are logged at debug level.
    fn handle_goose_usage_update(&mut self, msg: &serde_json::Value) {
        use crate::usage::{GooseSessionUpdateNotification, GooseSessionUpdateVariant};
        let params = match msg.get("params") {
            Some(p) => p,
            None => {
                tracing::debug!(
                    target: "acp::usage",
                    "_goose/unstable/session/update: missing params"
                );
                return;
            }
        };
        match serde_json::from_value::<GooseSessionUpdateNotification>(params.clone()) {
            Ok(notif) => {
                if let GooseSessionUpdateVariant::UsageUpdate(payload) = &notif.update {
                    tracing::debug!(
                        target: "acp::usage",
                        session_id = %notif.session_id,
                        input = ?payload.accumulated_input_tokens,
                        output = ?payload.accumulated_output_tokens,
                        // A subset of `input`, logged so downstream accounting can
                        // price it at the provider's cached rate. Always emitted,
                        // including as 0, so a parser can tell "no cache hits"
                        // apart from "this build predates the field".
                        cached = payload.accumulated_cached_input_tokens,
                        "goose usage update"
                    );
                    self.goose_usage.record(&notif.session_id, payload);
                }
            }
            Err(e) => {
                tracing::debug!(
                    target: "acp::usage",
                    "_goose/unstable/session/update: deserialization error: {e}"
                );
            }
        }
    }

    /// Take the refusals recorded during the turn that just finished.
    ///
    /// Draining rather than borrowing, so the caller cannot post the same
    /// refusal twice and a caller that forgets to post leaves nothing behind to
    /// be reported against a later turn.
    pub fn take_permission_refusals(&mut self) -> Vec<PermissionRefusal> {
        std::mem::take(&mut self.permission_refusals)
    }

    /// Take the text the agent ended the turn on, trimmed, and cut to
    /// [`TURN_REPLY_TEXT_CAP`] with a note saying so.
    pub fn take_turn_reply_text(&mut self) -> String {
        let mut text = std::mem::take(&mut self.turn_reply_text).trim().to_string();
        if text.len() >= TURN_REPLY_TEXT_CAP {
            let mut cut = TURN_REPLY_TEXT_CAP;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
            text.push_str(
                "

[…cut here: the rest was too long to post]",
            );
        }
        text
    }

    /// Answer, refuse, or park a `session/request_permission` from the agent.
    ///
    /// Decides first, then acts. [`decide_permission`] says what the turn's
    /// authority allows, and only a request that needs an approver can park.
    /// Option ids are always the agent's own, found by `kind`, and the request
    /// `id` stays a `serde_json::Value` because JSON-RPC 2.0 allows both
    /// numeric and string ids.
    ///
    /// `authority` is passed in, not read off `self`. The setup loop decides as
    /// `Guest` because no turn is running, and the prompt loop passes the turn's
    /// current authority. Reading the field here once let the setup loop decide
    /// with whatever authority the previous turn happened to leave behind.
    ///
    /// `park` is the turn's capability to wait on a person, and only the gated
    /// prompt loop builds one. Without it, a request that needs an approver is
    /// refused exactly as a guest's request always was.
    async fn handle_permission_request(
        &mut self,
        msg: &serde_json::Value,
        authority: TurnAuthority,
        park: Option<ParkContext<'_>>,
    ) -> Result<(), AcpError> {
        // Extract id as a Value — JSON-RPC 2.0 allows both numeric and string IDs.
        let id = msg
            .get("id")
            .cloned()
            .ok_or_else(|| AcpError::Protocol("permission request missing id".into()))?;

        // An id that is still owed is a retransmit. Answering it would send
        // two responses to one id, and parking it would ask twice about one
        // request; the answer already owed covers both copies.
        if self.pending_permissions.contains(&id) {
            tracing::warn!(
                target: "buzz_acp::permission",
                id = %id,
                "ignoring a repeated permission request that is still owed an answer"
            );
            return Ok(());
        }

        // Record the id so cancel_with_cleanup can answer it. Pushed rather
        // than assigned: a concurrent sibling request must not evict this one.
        self.pending_permissions.record(id.clone());

        let options = msg["params"]["options"]
            .as_array()
            .ok_or_else(|| AcpError::Protocol("permission request missing options".into()))?;

        tracing::debug!(
            target: "buzz_acp::permission",
            "session/request_permission id={id}, {} options",
            options.len()
        );

        let tool = tool_label(&msg["params"]["toolCall"]);

        match decide_permission(authority, options) {
            PermissionDecision::Approve(option_id) => {
                tracing::info!(
                    target: "buzz_acp::permission",
                    "auto-approving permission id={id} with allow_once optionId={option_id:?}"
                );
                self.answer_permission(&id, permission_response_selected(&id, &option_id))
                    .await
            }
            PermissionDecision::Refuse(option_id) => {
                self.refuse_permission(
                    &id,
                    &option_id,
                    tool,
                    RefusalReason::NoAllowOffered,
                    authority,
                )
                .await
            }
            PermissionDecision::NoUsableOption => Err(AcpError::Protocol(
                "no suitable permission option found (neither allow_once nor reject_once)".into(),
            )),
            PermissionDecision::NeedsApprover { allow, reject } => {
                let reason = match park {
                    // Parked: nothing is written now. The id stays owed until a
                    // verdict, an expiry, or the loop's exit answers it.
                    Some(ctx) => match self.park_permission(&id, msg, &tool, allow, &reject, ctx) {
                        Ok(()) => return Ok(()),
                        Err(reason) => reason,
                    },
                    None => RefusalReason::NoApprovalPath,
                };
                self.refuse_permission(&id, &reject, tool, reason, authority)
                    .await
            }
        }
    }

    /// Park a request that needs an approver, and hand it to the main loop.
    ///
    /// Synchronous on purpose: parking writes nothing to the agent and the
    /// hand-off is an unbounded send, so no await can fall between recording
    /// the parked state and the main loop hearing about it.
    ///
    /// `Err` is the reason to refuse instead; the caller writes the refusal.
    fn park_permission(
        &mut self,
        id: &serde_json::Value,
        msg: &serde_json::Value,
        tool: &str,
        allow: String,
        reject: &str,
        ctx: ParkContext<'_>,
    ) -> Result<(), RefusalReason> {
        let now = tokio::time::Instant::now();
        let limits = *ctx.gate.limits();
        // A request that names no session is taken to be for this one. One
        // that names another is refused, never parked against this turn.
        let session_matches = msg["params"]["sessionId"]
            .as_str()
            .is_none_or(|sid| sid == ctx.session_id);
        let expires_at = match admit(
            self.pending_permissions.parked_count(),
            ctx.gate.asks_charged(),
            session_matches,
            ctx.clock.ask_expiry(now, &limits),
            &limits,
        ) {
            Admission::Park { expires_at } => expires_at,
            Admission::Refuse(reason) => return Err(reason),
        };

        let tool_call = &msg["params"]["toolCall"];
        let digest = request_digest(ctx.session_id, tool_call);
        let (verdict_tx, verdict_rx) = tokio::sync::oneshot::channel();
        let park_id = ParkId::mint();
        // Parked before the ask goes out, so a verdict that comes straight
        // back always finds its receiver in place.
        let parked = self.pending_permissions.park(
            id,
            ParkedAsk {
                park_id,
                allow_option_id: allow,
                reject_option_id: reject.to_string(),
                digest,
                tool: tool.to_string(),
                parked_at: now,
                expires_at,
                verdict_rx,
            },
        );
        if let Err(rejected) = parked {
            // The id was recorded unparked just before this call, so this
            // cannot happen. Refused rather than trusted if it ever does.
            tracing::error!(
                target: "buzz_acp::permission",
                id = %id,
                ?rejected,
                "could not park a permission request"
            );
            return Err(RefusalReason::NoApprovalPath);
        }
        let sent = ctx.gate.send(ApprovalEvent::Ask(ApprovalAsk {
            park_id,
            turn_id: ctx.gate.turn_id().to_string(),
            session_id: ctx.session_id.to_string(),
            digest,
            tool_call: tool_call.clone(),
            parked_at: now,
            expires_at,
            verdict_tx,
        }));
        if !sent {
            // The main loop is gone, so nobody will ever see this ask. Refuse
            // now instead of holding the agent until the ask expires.
            let _ = self.pending_permissions.take_parked(park_id);
            tracing::warn!(
                target: "buzz_acp::permission",
                id = %id,
                tool = %tool,
                "no approval path: the main loop is not listening"
            );
            return Err(RefusalReason::NoApprovalPath);
        }
        ctx.gate.charge();

        let expires_in = expires_at.saturating_duration_since(now);
        tracing::info!(
            target: "buzz_acp::permission",
            id = %id,
            park_id = park_id.0,
            turn_id = %ctx.gate.turn_id(),
            tool = %tool,
            digest = %digest.to_hex(),
            "parked permission request for an approver (expires in {expires_in:?})"
        );
        self.observe(
            "approval_parked",
            serde_json::json!({
                "parkId": park_id.0,
                "turnId": ctx.gate.turn_id(),
                "digest": digest.to_hex(),
                "tool": tool,
                "kind": tool_call.get("kind"),
                "expiresInMs": u64::try_from(expires_in.as_millis()).unwrap_or(u64::MAX),
            }),
        );
        Ok(())
    }

    /// Refuse a request with the agent's own `reject_once`, recording why so
    /// the person who asked can be told.
    async fn refuse_permission(
        &mut self,
        id: &serde_json::Value,
        reject_option_id: &str,
        tool: String,
        reason: RefusalReason,
        authority: TurnAuthority,
    ) -> Result<(), AcpError> {
        // warn, not debug: a refusal changes what the agent did, and on
        // a guest turn it is the whole point of the gate. At debug this
        // is invisible in practice, and "the agent just didn't do it"
        // is indistinguishable from a bug.
        tracing::warn!(
            target: "buzz_acp::permission",
            id = %id,
            tool = %tool,
            authority = ?authority,
            reason = ?reason,
            "refusing permission request"
        );
        self.permission_refusals
            .push(PermissionRefusal { tool, reason });
        self.answer_permission(id, permission_response_selected(id, reject_option_id))
            .await
    }

    /// Write one answer to a permission request, then forget its id.
    ///
    /// Every answer goes through here, parked or not, so the order below holds
    /// on every path.
    async fn answer_permission(
        &mut self,
        id: &serde_json::Value,
        response: serde_json::Value,
    ) -> Result<(), AcpError> {
        // Write the response first, then forget the id.
        //
        // Order is load-bearing and was a deadlock once. Clearing before the
        // write means a failed `write_ndjson` (e.g. WriteTimeout) leaves the
        // record saying "answered" when nothing was sent; `cancel_with_cleanup`
        // then skips the cancelled outcome and the agent hangs on a reply that
        // never arrives. Forgetting only after a successful write bounds the
        // double-response window to a single memory store, where the deadlock
        // window was unbounded.
        //
        // Only THIS id is removed. A sibling request still in flight keeps its
        // own entry and its own claim on an answer.
        self.write_ndjson(&response).await?;
        self.pending_permissions.forget(id);
        Ok(())
    }

    /// Answer one parked request, from its verdict or from its expiry.
    async fn settle_parked(
        &mut self,
        park_id: ParkId,
        source: SettleSource,
        gate: &mut Option<ParkGate>,
    ) -> Result<(), AcpError> {
        use tokio::sync::oneshot::error::TryRecvError;

        // First, and before any await: the verdict arm has just seen this
        // receiver complete, and a tokio oneshot receiver panics if it is
        // polled again. Out of the registry is out of the arm.
        let Some((rpc_id, mut ask)) = self.pending_permissions.take_parked(park_id) else {
            return Ok(());
        };
        let outcome = match source {
            SettleSource::Arm(Ok(verdict)) => VerdictOutcome::Delivered(verdict),
            SettleSource::Arm(Err(_)) => VerdictOutcome::Closed,
            // A verdict that landed by the expiry instant still counts: the
            // approver answered in time, and the loop only just noticed.
            SettleSource::Expiry => match ask.verdict_rx.try_recv() {
                Ok(verdict) => VerdictOutcome::Delivered(verdict),
                Err(TryRecvError::Closed) => VerdictOutcome::Closed,
                Err(TryRecvError::Empty) => {
                    // Close, then look once more. A verdict sent in between
                    // is honoured, and any send after the close fails, so the
                    // main loop is never told a verdict landed on a request
                    // that is about to be refused as expired.
                    ask.verdict_rx.close();
                    match ask.verdict_rx.try_recv() {
                        Ok(verdict) => VerdictOutcome::Delivered(verdict),
                        Err(_) => VerdictOutcome::Expired,
                    }
                }
            },
        };
        // Gone before the write below can await. Alive during that await, with
        // no loop polling it, it would let the main loop's `send` succeed for a
        // request this is about to answer another way.
        drop(ask.verdict_rx);

        let resolution = resolve(&ask.digest, outcome);
        let option_id = if resolution.allow {
            &ask.allow_option_id
        } else {
            &ask.reject_option_id
        };
        self.answer_permission(&rpc_id, permission_response_selected(&rpc_id, option_id))
            .await?;
        if let Some(reason) = resolution.refusal {
            self.permission_refusals.push(PermissionRefusal {
                tool: ask.tool.clone(),
                reason,
            });
        }
        let waited = tokio::time::Instant::now().saturating_duration_since(ask.parked_at);
        if let Some(gate) = gate.as_mut() {
            if resolution.refund_ask {
                gate.refund();
            }
            // After the write, never before: `Allowed` must mean the agent was
            // told. If this send fails the main loop is gone, and there is
            // nobody left to tell.
            gate.send(ApprovalEvent::Settled(ApprovalSettled {
                park_id,
                turn_id: gate.turn_id().to_string(),
                settlement: resolution.settlement,
                waited,
            }));
        }
        self.report_settled(
            &rpc_id,
            park_id,
            gate.as_ref().map(ParkGate::turn_id),
            &ask.tool,
            resolution.settlement,
            waited,
        );
        Ok(())
    }

    /// Refuse every parked request whose expiry has passed. The turn carries on.
    async fn expire_due_approvals(
        &mut self,
        now: tokio::time::Instant,
        gate: &mut Option<ParkGate>,
    ) -> Result<(), AcpError> {
        while let Some(park_id) = self.pending_permissions.first_expired(now) {
            self.settle_parked(park_id, SettleSource::Expiry, gate)
                .await?;
        }
        Ok(())
    }

    /// Answer every request a read loop is leaving owed, whichever way it left.
    ///
    /// Parked requests get the agent's own `reject_once`, and the main loop a
    /// `Settled`. Anything else still owed (a failed write, a request with no
    /// usable option) gets `cancelled`. Stops at the first failed write: the
    /// pipe is almost certainly dead, and whatever is left stays owed for
    /// `cancel_with_cleanup`.
    async fn answer_owed_on_exit(&mut self, gate: Option<&ParkGate>) {
        // Retire every parked request before writing to any of them. Each write
        // can await for up to its timeout, and no receiver may outlive the loop
        // that was polling it while that happens.
        for ask in self.pending_permissions.retire_all_parked() {
            let resolution = resolve(&ask.digest, VerdictOutcome::TurnEnded);
            let response = permission_response_selected(&ask.rpc_id, &ask.reject_option_id);
            if let Err(e) = self.answer_permission(&ask.rpc_id, response).await {
                tracing::warn!(
                    target: "buzz_acp::permission",
                    "exit drain stopped at a failed write ({e}); the rest stay owed"
                );
                return;
            }
            if let Some(reason) = resolution.refusal {
                self.permission_refusals.push(PermissionRefusal {
                    tool: ask.tool.clone(),
                    reason,
                });
            }
            let waited = tokio::time::Instant::now().saturating_duration_since(ask.parked_at);
            if let Some(gate) = gate {
                gate.send(ApprovalEvent::Settled(ApprovalSettled {
                    park_id: ask.park_id,
                    turn_id: gate.turn_id().to_string(),
                    settlement: resolution.settlement,
                    waited,
                }));
            }
            self.report_settled(
                &ask.rpc_id,
                ask.park_id,
                gate.map(ParkGate::turn_id),
                &ask.tool,
                resolution.settlement,
                waited,
            );
        }
        if let Err(e) = self.answer_owed_cancelled().await {
            tracing::warn!(
                target: "buzz_acp::permission",
                "exit drain stopped at a failed write ({e}); the rest stay owed"
            );
        }
    }

    /// Answer `cancelled` to every request still owed, oldest first.
    ///
    /// Anything still parked is retired first, which drops its verdict
    /// receiver before the first write can await. Stops at, and returns, the
    /// first failed write; the ids it did not reach stay owed.
    async fn answer_owed_cancelled(&mut self) -> Result<(), AcpError> {
        for ask in self.pending_permissions.retire_all_parked() {
            tracing::info!(
                target: "buzz_acp::permission",
                id = %ask.rpc_id,
                park_id = ask.park_id.0,
                tool = %ask.tool,
                "answering a parked permission request cancelled"
            );
        }
        while let Some(id) = self.pending_permissions.next_owed().cloned() {
            self.answer_permission(&id, permission_response_cancelled(&id))
                .await?;
            tracing::debug!(
                target: "buzz_acp::permission",
                "responded cancelled to pending permission id={id}"
            );
        }
        Ok(())
    }

    /// Log and observe how a parked request ended.
    fn report_settled(
        &self,
        rpc_id: &serde_json::Value,
        park_id: ParkId,
        turn_id: Option<&str>,
        tool: &str,
        settlement: Settlement,
        waited: std::time::Duration,
    ) {
        let name = settlement.as_str();
        match settlement {
            Settlement::Allowed { .. } | Settlement::Denied(_) | Settlement::TurnEnded => {
                tracing::info!(
                    target: "buzz_acp::permission",
                    id = %rpc_id,
                    park_id = park_id.0,
                    tool = %tool,
                    ?waited,
                    "parked permission request settled: {name}"
                );
            }
            Settlement::Expired | Settlement::VerdictChannelClosed => {
                tracing::warn!(
                    target: "buzz_acp::permission",
                    id = %rpc_id,
                    park_id = park_id.0,
                    tool = %tool,
                    ?waited,
                    "parked permission request refused unanswered: {name}"
                );
            }
            // The main loop answered one request with another's verdict. It was
            // refused, so nothing ran, but the binding between asks and
            // verdicts is broken somewhere.
            Settlement::DigestMismatch => {
                tracing::error!(
                    target: "buzz_acp::permission",
                    id = %rpc_id,
                    park_id = park_id.0,
                    tool = %tool,
                    "verdict digest did not match the parked request; refused"
                );
            }
        }
        let mut payload = serde_json::json!({
            "parkId": park_id.0,
            "turnId": turn_id,
            "settlement": name,
            "waitedMs": u64::try_from(waited.as_millis()).unwrap_or(u64::MAX),
        });
        if let Settlement::Allowed { via } = settlement {
            payload["via"] = serde_json::json!(via.as_str());
        }
        self.observe("approval_settled", payload);
    }

    /// Parse a completed prompt response and retain its optional per-turn usage.
    fn parse_prompt_response(
        &mut self,
        session_id: &str,
        result: &serde_json::Value,
    ) -> Result<StopReason, AcpError> {
        let stop_reason = self.parse_stop_reason(result)?;
        if let Some(adapter) = self.standard_adapter {
            match serde_json::from_value::<PromptResponseUsage>(result["usage"].clone()) {
                Ok(usage) => self
                    .standard_usage
                    .record_prompt_usage(session_id, usage, adapter),
                Err(_) if result.get("usage").is_some() => tracing::debug!(
                    target: "acp::usage",
                    "session/prompt response contained malformed standard usage"
                ),
                Err(_) => {}
            }
        }
        Ok(stop_reason)
    }

    /// Parse `stopReason` from a `session/prompt` result value.
    fn parse_stop_reason(&self, result: &serde_json::Value) -> Result<StopReason, AcpError> {
        let raw = result["stopReason"].as_str().ok_or_else(|| {
            AcpError::Protocol("session/prompt response missing stopReason".into())
        })?;
        StopReason::from_str(raw)
            .ok_or_else(|| AcpError::Protocol(format!("unknown stopReason: {raw:?}")))
    }
}

/// Build `session/prompt` params from one or more text content blocks.
fn build_prompt_params(session_id: &str, prompt_blocks: &[&str]) -> serde_json::Value {
    let blocks: Vec<serde_json::Value> = prompt_blocks
        .iter()
        .map(|text| serde_json::json!({ "type": "text", "text": text }))
        .collect();
    serde_json::json!({
        "sessionId": session_id,
        "prompt": blocks,
    })
}

/// Build `_goose/unstable/session/steer` params from one or more text
/// content blocks plus the freshest `expectedRunId`.
///
/// Wire shape:
/// ```json
/// { "sessionId": "...", "expectedRunId": "...", "prompt": [{"type":"text","text":"..."}, ...] }
/// ```
///
/// Called from the read-loop steer arm at write time so `expectedRunId`
/// matches goose's *current* run (it advances on each `session/update`).
/// See [`crate::pool::SteerRequest`] for why this is the read loop's job
/// and not the main loop's.
fn build_goose_steer_params(
    session_id: &str,
    expected_run_id: &str,
    prompt_blocks: &[&str],
) -> serde_json::Value {
    serde_json::json!({
        "sessionId": session_id,
        "expectedRunId": expected_run_id,
        "prompt": steer_prompt_blocks(prompt_blocks),
    })
}

/// Build the params for an [`ACP_STEER_METHOD`] request.
///
/// Wire shape:
/// ```json
/// { "sessionId": "...", "prompt": [{"type":"text","text":"..."}, ...] }
/// ```
///
/// Deliberately carries **no** `expectedRunId`: the cross-adapter method
/// steers whatever turn is currently running and neither claude-agent-acp nor
/// codex-acp emits a run id to target.
fn build_acp_steer_params(session_id: &str, prompt_blocks: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "sessionId": session_id,
        "prompt": steer_prompt_blocks(prompt_blocks),
    })
}

/// Render steer body strings as ACP `text` content blocks. Shared by both
/// steer transports so the prompt shape cannot drift between them.
fn steer_prompt_blocks(prompt_blocks: &[&str]) -> Vec<serde_json::Value> {
    prompt_blocks
        .iter()
        .map(|text| serde_json::json!({ "type": "text", "text": text }))
        .collect()
}

/// Build a JSON-RPC permission response with `outcome: "selected"`.
/// What to do with a `session/request_permission`, decided without any I/O.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PermissionDecision {
    /// Respond with this option id, approving the request.
    Approve(String),
    /// Respond with this option id, refusing it.
    Refuse(String),
    /// The agent offered nothing usable for the decision we reached.
    NoUsableOption,
    /// Only someone with authority can allow this. `allow` is written if they
    /// do; `reject` if they do not, or if nobody can be asked.
    NeedsApprover { allow: String, reject: String },
}

/// What a parked request is being settled from.
enum SettleSource {
    /// The verdict arm saw its channel complete: a verdict, or a dropped
    /// sender.
    Arm(Result<ApprovalVerdict, tokio::sync::oneshot::error::RecvError>),
    /// Its expiry passed.
    Expiry,
}

/// What the prompt loop lends the permission handler so a request can park.
///
/// Built per request from the loop's own locals and gone when the handler
/// returns, so the capability can never outlive the turn that holds it.
struct ParkContext<'a> {
    gate: &'a mut ParkGate,
    clock: &'a TurnClock,
    /// The read loop's own session id: what the digest binds, and what a
    /// request's `sessionId` must match.
    session_id: &'a str,
}

/// Decide a permission request from the turn's authority and the offered options.
///
/// Split out from the handler so the rule is testable without a live child
/// process — the handler otherwise needs a spawned agent, and a rule nobody can
/// test at the unit level is a rule that drifts.
///
/// Option ids are always looked up by `kind`, never hardcoded: the ids are the
/// agent's to choose and differ between harnesses.
pub(crate) fn decide_permission(
    authority: TurnAuthority,
    options: &[serde_json::Value],
) -> PermissionDecision {
    let by_kind = |wanted: &str| {
        options
            .iter()
            .find(|opt| opt.get("kind").and_then(|k| k.as_str()) == Some(wanted))
            .and_then(|opt| opt.get("optionId").and_then(|id| id.as_str()))
            .map(str::to_string)
    };

    match authority {
        // A turn answering someone other than the owner does not get silent
        // approval. The agent holds an unrestricted shell, so the tool name
        // says nothing useful about reach; who is asking is the axis that can
        // actually be enforced.
        TurnAuthority::Guest => match (by_kind("allow_once"), by_kind("reject_once")) {
            // Never approved here. Only someone with authority can allow a
            // guest's request, so it waits for one if the turn can reach one,
            // and is refused if it cannot.
            (Some(allow), Some(reject)) => PermissionDecision::NeedsApprover { allow, reject },
            // Nothing to approve, so nobody to ask.
            (None, Some(reject)) => PermissionDecision::Refuse(reject),
            // Falling back to approval here would invert the rule, so
            // report that nothing usable was offered and let the caller fail
            // the turn.
            (_, None) => PermissionDecision::NoUsableOption,
        },
        TurnAuthority::Owner => match by_kind("allow_once") {
            Some(id) => PermissionDecision::Approve(id),
            // No allow_once: refuse rather than guess. Historically this fell
            // back to reject_once, which is the same outcome.
            None => match by_kind("reject_once") {
                Some(id) => PermissionDecision::Refuse(id),
                None => PermissionDecision::NoUsableOption,
            },
        },
    }
}

fn permission_response_selected(id: &serde_json::Value, option_id: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "outcome": { "outcome": "selected", "optionId": option_id } }
    })
}

/// Build a JSON-RPC permission response with `outcome: "cancelled"`.
fn permission_response_cancelled(id: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "outcome": { "outcome": "cancelled" } }
    })
}

/// Full `session/new` response — session ID plus the raw JSON result.
///
/// Callers use the extractor helpers to pull model info from `raw`.
pub struct SessionNewResponse {
    pub session_id: String,
    /// The full `result` value from the JSON-RPC response.
    pub raw: serde_json::Value,
}

/// How to deliver a system prompt on `session/new`.
///
/// - **`Field`** — bare `systemPrompt` field (ACP protocol v2, buzz-agent).
/// - **`PiMeta`** — `_meta.systemPrompt: text`, used by the Buzz pi-acp fork
///   to replace Pi's native system prompt.
/// - **`ClaudeMeta`** — `_meta.systemPrompt: {"append": text}`, used by
///   `claude-agent-acp` to append to the adapter's own native system prompt
///   while keeping its tool-use preset intact.
#[derive(Debug, Clone, PartialEq)]
pub enum SystemPromptTransport<'a> {
    /// Deliver as a bare top-level `systemPrompt` field.
    Field(&'a str),
    /// Deliver as `_meta.systemPrompt: text`.
    PiMeta(&'a str),
    /// Deliver as `_meta.systemPrompt: {"append": text}`.
    ClaudeMeta(&'a str),
}

/// How to switch to a particular model on a session.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(tag = "type")]
pub enum ModelSwitchMethod {
    /// Stable: use `session/set_config_option` with these exact values.
    ConfigOption {
        config_id: String,
        option_value: String,
    },
    /// Unstable: use `session/set_model` with this model_id.
    SetModel { model_id: String },
}

/// Extract `configOptions` entries with `category == "model"` from a `session/new` result.
///
/// Returns the raw JSON array entries. Each entry has `configId` (spelled `id`
/// by some adapters, e.g. claude-agent-acp), `name`,
/// `options: [{ value, name }]`, etc.
pub fn extract_model_config_options(result: &serde_json::Value) -> Vec<serde_json::Value> {
    result["configOptions"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|opt| opt.get("category").and_then(|c| c.as_str()) == Some("model"))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Extract `SessionModelState` (unstable path) from a `session/new` result.
///
/// Returns the `models` object if present: `{ currentModelId, availableModels: [...] }`.
pub fn extract_model_state(result: &serde_json::Value) -> Option<serde_json::Value> {
    result.get("models").cloned()
}

/// Extract the `configId` for the `thought_level` category option from a
/// `session/new` result, if the adapter advertised one.
///
/// Claude Code's adapter uses `category: "thought_level"` in its `configOptions`.
/// The configId is adapter-defined (e.g. `"effort"` on claude-agent-acp) and must
/// not be hardcoded in the harness — this function discovers it at session time so
/// the spawn-scoped effort application forwards the adapter's real id. Accepts both
/// `configId` (ACP spec) and `id` (claude-agent-acp), matching the model-switch path.
pub fn extract_thought_level_config_id(result: &serde_json::Value) -> Option<String> {
    let arr = result["configOptions"].as_array()?;
    for opt in arr {
        if opt.get("category").and_then(|c| c.as_str()) == Some("thought_level") {
            let config_id = opt
                .get("configId")
                .or_else(|| opt.get("id"))
                .and_then(|v| v.as_str())?;
            return Some(config_id.to_string());
        }
    }
    None
}

/// Match a desired model ID against a fresh `session/new` response.
///
/// Returns the correct ACP method to call, or `None` if no match.
///
/// **Precedence**: stable `configOptions` first (spec-blessed), then unstable
/// `availableModels`. The fresh `session/new` response is always authoritative.
pub fn resolve_model_switch_method(
    session_new_result: &serde_json::Value,
    desired_model: &str,
) -> Option<ModelSwitchMethod> {
    // 1. Search stable configOptions for a "model"-category entry whose
    //    options contain a value matching desired_model.
    for config_opt in extract_model_config_options(session_new_result) {
        // Adapters disagree on the key: the ACP spec says `configId`, but
        // claude-agent-acp emits `id`. Accept both; the set request always
        // uses `configId` on the wire.
        let config_id = match config_opt
            .get("configId")
            .or_else(|| config_opt.get("id"))
            .and_then(|v| v.as_str())
        {
            Some(id) => id,
            None => continue,
        };
        if let Some(options) = config_opt.get("options").and_then(|v| v.as_array()) {
            for opt in options {
                if opt.get("value").and_then(|v| v.as_str()) == Some(desired_model) {
                    return Some(ModelSwitchMethod::ConfigOption {
                        config_id: config_id.to_string(),
                        option_value: desired_model.to_string(),
                    });
                }
            }
        }
    }

    // 2. Search unstable availableModels for a matching modelId.
    if let Some(models) = extract_model_state(session_new_result) {
        if let Some(available) = models.get("availableModels").and_then(|v| v.as_array()) {
            for model in available {
                if model.get("modelId").and_then(|v| v.as_str()) == Some(desired_model) {
                    return Some(ModelSwitchMethod::SetModel {
                        model_id: desired_model.to_string(),
                    });
                }
            }
        }
    }

    // 3. No match.
    None
}

/// Whether `desired_model` appears in pre-extracted catalog halves.
///
/// Mirrors [`resolve_model_switch_method`]'s match, but operates on the
/// already-extracted `configOptions` (model category) and `models` state that
/// [`AgentModelCapabilities`](crate::pool::AgentModelCapabilities) caches — the
/// idle-path pre-cancel guard has those halves, not the full `session/new` JSON.
pub fn model_in_catalog(
    config_options: &[serde_json::Value],
    available_models: Option<&serde_json::Value>,
    desired_model: &str,
) -> bool {
    let in_config_options = config_options.iter().any(|config_opt| {
        config_opt
            .get("options")
            .and_then(|v| v.as_array())
            .is_some_and(|options| {
                options
                    .iter()
                    .any(|opt| opt.get("value").and_then(|v| v.as_str()) == Some(desired_model))
            })
    });
    if in_config_options {
        return true;
    }

    available_models
        .and_then(|models| models.get("availableModels"))
        .and_then(|v| v.as_array())
        .is_some_and(|available| {
            available
                .iter()
                .any(|model| model.get("modelId").and_then(|v| v.as_str()) == Some(desired_model))
        })
}

// ─── Drop: kill child process ─────────────────────────────────────────────────

impl Drop for AcpClient {
    fn drop(&mut self) {
        // Best-effort SIGKILL + reap. We cannot `await` in Drop (sync context).
        // Kill the process group when possible so subprocesses don't leak.
        // Callers SHOULD still call `shutdown().await` for guaranteed reaping.
        match self.child.id() {
            Some(pid) if kill_process_group(pid) => {}
            _ => {
                let _ = self.child.start_kill();
            }
        }
        // Non-blocking reap attempt — prevents zombie accumulation in the
        // common case where SIGKILL takes effect before Drop returns.
        let _ = self.child.try_wait();
    }
}

/// Send SIGKILL to an entire process group. Returns `true` if the signal was sent.
///
/// The child is spawned with `process_group(0)`, so its PID equals its PGID.
/// Killing the group ensures subprocesses (MCP servers, tool processes) are
/// cleaned up rather than orphaned to init on repeated crash-recovery cycles.
///
/// Uses `nix::sys::signal::killpg` — a safe wrapper around the POSIX `killpg`
/// syscall — so the crate's `#![deny(unsafe_code)]` policy is preserved.
#[cfg(unix)]
fn kill_process_group(pid: u32) -> bool {
    use nix::sys::signal::{killpg, Signal};
    use nix::unistd::Pid;

    // pid == pgid because the child was spawned with process_group(0).
    killpg(Pid::from_raw(pid as i32), Signal::SIGKILL).is_ok()
}

/// Fallback for non-Unix: process-group kill not available.
/// Returns `false` so the caller falls back to `child.start_kill()`.
#[cfg(not(unix))]
fn kill_process_group(_pid: u32) -> bool {
    false
}

/// First Claude Code release with `--thinking-display`. Older CLIs exit on
/// unknown flags, so sending it to them would fail every `session/new`.
const CLAUDE_THINKING_DISPLAY_MIN_VERSION: (u64, u64, u64) = (2, 1, 94);

/// Parse `claude --version` output such as `2.1.284 (Claude Code)`. The
/// first word must be exactly three dot-separated digit runs.
fn parse_claude_version(output: &str) -> Option<(u64, u64, u64)> {
    let mut parts = output.split_whitespace().next()?.split('.');
    let mut next = || {
        let part = parts.next()?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    let version = (next()?, next()?, next()?);
    parts.next().is_none().then_some(version)
}

/// The variable naming the Claude CLI that claude-agent-acp will run. Unset,
/// the adapter runs its own bundled CLI, which cannot be inspected from here.
const CLAUDE_EXECUTABLE_ENV: &str = "CLAUDE_CODE_EXECUTABLE";

/// The Claude CLI a probe should run: the one the adapter itself would run
/// when the launch environment or this process names it, and otherwise
/// `claude` resolved on `PATH` the way the OS resolves it (see
/// [`resolve_on_path`]) — a bare name Windows cannot start is no use to a
/// probe.
///
/// Either way the credential it reads is the one `launch_env` chose: a
/// sign-in lives in `CLAUDE_CONFIG_DIR` or in a token, never in the binary.
pub(crate) fn claude_cli(launch_env: &[(String, String)]) -> std::ffi::OsString {
    launch_env
        .iter()
        .find(|(key, _)| key == CLAUDE_EXECUTABLE_ENV)
        .map(|(_, value)| std::ffi::OsString::from(value))
        .or_else(|| std::env::var_os(CLAUDE_EXECUTABLE_ENV))
        .filter(|path| !path.is_empty())
        .or_else(|| resolve_on_path("claude", launch_env))
        .unwrap_or_else(|| "claude".into())
}

/// The extensions Windows will actually start a program from, in the order
/// `PATHEXT` lists them for a CLI installed by npm. `.cmd` and `.bat` are
/// batch shims — the desktop's `is_batch_shim`
/// (`desktop/src-tauri/src/managed_agents/runtime/path.rs`) names the same
/// two, and skips them for `CLAUDE_CODE_EXECUTABLE` because the *node*
/// adapter cannot start one. Rust's own `Command` can: it runs a `.cmd`
/// through `cmd.exe`, verified against this machine's `claude.cmd`. The two
/// crates share no dependency, so the idea is mirrored here rather than the
/// code.
#[cfg(windows)]
const PROGRAM_EXTS: [&str; 3] = [".exe", ".cmd", ".bat"];

/// Resolve `program` on `PATH` the way the OS would, because
/// `Command::new("claude")` does not.
///
/// On Windows `CreateProcess` appends `.exe` to an extensionless program and
/// nothing else — it never consults `PATHEXT`. The npm install of the Claude
/// CLI ships `claude` (a `sh` script Windows cannot run) and `claude.cmd`,
/// and no `claude.exe` at all, so the bare name could not spawn and every
/// probe on the owner's own machine came back Unknown. So each directory of
/// `PATH` is tried against each candidate extension, in the order Windows
/// itself would, and the resolved path is what gets spawned.
///
/// `None` when nothing resolves, which leaves the bare name to fail the way
/// it always did: a probe that cannot run concludes nothing.
///
/// On Unix the bare name is already resolved by `execvp`, so this is a
/// no-op — and `PATH` there may legitimately name a program with no
/// extension at all.
#[cfg(windows)]
fn resolve_on_path(program: &str, launch_env: &[(String, String)]) -> Option<std::ffi::OsString> {
    // The launch environment's own `PATH` when it sets one, because that is
    // the `PATH` the spawned child would search.
    let path = launch_env
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
        .map(|(_, value)| std::ffi::OsString::from(value))
        .or_else(|| std::env::var_os("PATH"))?;
    for dir in std::env::split_paths(&path) {
        for ext in PROGRAM_EXTS {
            let candidate = dir.join(format!("{program}{ext}"));
            if candidate.is_file() {
                return Some(candidate.into_os_string());
            }
        }
    }
    None
}

#[cfg(not(windows))]
fn resolve_on_path(_program: &str, _launch_env: &[(String, String)]) -> Option<std::ffi::OsString> {
    None
}

/// Run `cmd` and read at most `max_bytes` of its stdout within `limit`,
/// whatever it exits with. `None` when the spawn fails or the time runs out:
/// a probe that did not answer says nothing, rather than saying something
/// wrong.
///
/// The exit status is deliberately not a verdict here. `claude auth status
/// --json` prints `{"loggedIn": false, …}` and exits **1** when the login is
/// signed out — the one answer the sign-in check exists to read — so
/// requiring a clean exit threw it away and left every signed-out login
/// looking like a probe that could not tell. The version check, whose
/// caller has no use for a version line from a CLI that did not run
/// cleanly, keeps the strict form through [`read_probe`].
pub(crate) async fn probe_stdout(
    cmd: &mut tokio::process::Command,
    max_bytes: u64,
    limit: std::time::Duration,
) -> Option<String> {
    configure_version_probe(cmd);
    let child = cmd.spawn().ok()?;
    let stdout = read_probe(child, max_bytes, limit, false).await?;
    Some(String::from_utf8_lossy(&stdout).into_owned())
}

/// Whether the CLI claude-agent-acp will run accepts `--thinking-display`.
///
/// The adapter runs `CLAUDE_CODE_EXECUTABLE` when set and its bundled CLI
/// otherwise; the bundled one cannot be inspected from here, so an unset
/// variable, a hung or failing binary, or unparseable output all answer
/// `false` and leave the session exactly as before.
async fn claude_cli_accepts_thinking_display(cmd: &tokio::process::Command) -> bool {
    let executable = cmd
        .as_std()
        .get_envs()
        .find(|(key, _)| *key == CLAUDE_EXECUTABLE_ENV)
        .map(|(_, value)| value.map(std::ffi::OsStr::to_os_string))
        .unwrap_or_else(|| std::env::var_os(CLAUDE_EXECUTABLE_ENV))
        .filter(|path| !path.is_empty());
    let Some(executable) = executable else {
        tracing::debug!(
            target: "acp::spawn",
            "{CLAUDE_EXECUTABLE_ENV} unset; not requesting thinking summaries"
        );
        return false;
    };
    let mut version_cmd = tokio::process::Command::new(&executable);
    version_cmd.arg("--version");
    configure_version_probe(&mut version_cmd);
    let version = match version_cmd.spawn() {
        Ok(child) => claude_version_within(child, std::time::Duration::from_secs(5)).await,
        Err(_) => None,
    };
    let accepts = version.is_some_and(|v| v >= CLAUDE_THINKING_DISPLAY_MIN_VERSION);
    tracing::debug!(
        target: "acp::spawn",
        "{executable:?} --version = {version:?}; thinking summaries requested: {accepts}"
    );
    accepts
}

/// Pipe stdout only, and put the probe in its own process group (like the
/// adapter) so a timeout also kills a launcher's children.
fn configure_version_probe(cmd: &mut tokio::process::Command) {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    configure_no_window(cmd);
}

/// Read at most a version line from `child` and require a clean exit within
/// `limit`.
async fn claude_version_within(
    child: tokio::process::Child,
    limit: std::time::Duration,
) -> Option<(u64, u64, u64)> {
    const MAX_VERSION_BYTES: u64 = 256;
    let stdout = read_probe(child, MAX_VERSION_BYTES, limit, true).await?;
    parse_claude_version(&String::from_utf8_lossy(&stdout))
}

/// Read at most `max_bytes` of `child`'s stdout within `limit`, requiring a
/// clean exit when `require_success`. On timeout the whole process group is
/// killed, so a launcher's children do not outlive the probe.
async fn read_probe(
    mut child: tokio::process::Child,
    max_bytes: u64,
    limit: std::time::Duration,
    require_success: bool,
) -> Option<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let pid = child.id();
    let probe = async {
        let mut stdout = Vec::new();
        let pipe = child.stdout.take()?;
        pipe.take(max_bytes).read_to_end(&mut stdout).await.ok()?;
        let status = child.wait().await.ok()?;
        // The exit status still has to be reached — a process that never
        // ends is a timeout, not an answer — but it is only a verdict on
        // the output when the caller says so.
        (!require_success || status.success()).then_some(stdout)
    };
    match tokio::time::timeout(limit, probe).await {
        Ok(stdout) => stdout,
        Err(_) => {
            kill_probe_tree(&mut child, pid).await;
            None
        }
    }
}

/// A killed probe is reaped within this, or left to `kill_on_drop`.
const REAP_AFTER_KILL: std::time::Duration = std::time::Duration::from_secs(5);

/// Kill a timed-out probe and everything it started, then reap it.
///
/// On Unix the probe is its own process group, so one signal takes a
/// launcher's children with it. On Windows there is no group to signal —
/// `kill_process_group` is a stub there, and `configure_version_probe` sets
/// `process_group` under `#[cfg(unix)]` only — and the CLI is reached
/// through a `.cmd` shim and node, so `start_kill` kills the shim and
/// leaves the grandchildren running. `taskkill /T /F` walks the tree the
/// way the OS records it.
///
/// This used to run once per agent spawn, behind the version check. The
/// sign-in check puts it on a 15-minute loop for every login of the pool,
/// so a `claude auth status` that hangs would orphan a node process roughly
/// 96 times a day per login — on the platform the harness ships on.
///
/// Either way the child is awaited after the kill, so its handle is reaped
/// here instead of being left to `Drop`'s non-blocking `try_wait` to miss.
async fn kill_probe_tree(child: &mut tokio::process::Child, pid: Option<u32>) {
    let killed = match pid {
        Some(pid) => kill_process_tree(pid).await,
        None => false,
    };
    if !killed {
        let _ = child.start_kill();
    }
    let _ = tokio::time::timeout(REAP_AFTER_KILL, child.wait()).await;
}

#[cfg(unix)]
async fn kill_process_tree(pid: u32) -> bool {
    kill_process_group(pid)
}

/// `taskkill /T /F` on the probe's own pid: the tree below it goes too, so a
/// shim's node child cannot outlive the probe that started it.
#[cfg(windows)]
async fn kill_process_tree(pid: u32) -> bool {
    let mut cmd = tokio::process::Command::new("taskkill");
    cmd.arg("/T")
        .arg("/F")
        .arg("/PID")
        .arg(pid.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    configure_no_window(&mut cmd);
    matches!(
        tokio::time::timeout(REAP_AFTER_KILL, cmd.status()).await,
        Ok(Ok(status)) if status.success()
    )
}

#[cfg(not(any(unix, windows)))]
async fn kill_process_tree(_pid: u32) -> bool {
    false
}

/// Write a stub CLI that prints `stdout` and exits with `code`, the way
/// `alert.rs` writes its fake sender: a `.cmd` on Windows, a `sh` script
/// elsewhere. Returns the path to hand to `CLAUDE_CODE_EXECUTABLE`.
#[cfg(test)]
pub(crate) fn write_stub_cli(
    dir: &std::path::Path,
    name: &str,
    stdout: &str,
    code: i32,
) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let path = dir.join(format!("{name}.cmd"));
        std::fs::write(
            &path,
            format!("@echo off\r\necho {stdout}\r\nexit /b {code}\r\n"),
        )
        .unwrap();
        path
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(format!("{name}.sh"));
        std::fs::write(&path, format!("#!/bin/sh\necho '{stdout}'\nexit {code}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

/// Suppress the console window that Windows otherwise allocates for every
/// console-subsystem child process spawned from a GUI (non-console) parent.
/// No-op on non-Windows platforms.
pub(crate) fn configure_no_window(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

#[cfg(test)]
mod tests {
    use super::{decide_permission, PermissionDecision, TurnAuthority};

    fn opt(kind: &str, id: &str) -> serde_json::Value {
        serde_json::json!({ "kind": kind, "optionId": id })
    }

    // ── Probes: which binary, and whose answer the exit status is ───────────

    /// `CLAUDE_CODE_EXECUTABLE` still wins, from the launch environment
    /// first and this process second, and an empty value is no value.
    #[test]
    fn a_named_claude_executable_wins_over_the_path() {
        let named = vec![(
            super::CLAUDE_EXECUTABLE_ENV.to_string(),
            "C:\\tools\\claude.cmd".to_string(),
        )];
        assert_eq!(super::claude_cli(&named), "C:\\tools\\claude.cmd");
        let empty = vec![(super::CLAUDE_EXECUTABLE_ENV.to_string(), String::new())];
        assert_ne!(super::claude_cli(&empty), "");
    }

    /// Windows starts an extensionless program by appending `.exe` and
    /// nothing else — never `PATHEXT` — and the npm install of the Claude
    /// CLI ships `claude` (a `sh` script) and `claude.cmd`, with no
    /// `claude.exe` anywhere. So the bare name never spawned on the owner's
    /// own machine and every sign-in check came back Unknown. Resolution
    /// walks `PATH` directory by directory, trying each extension Windows
    /// would, and the `.cmd` it lands on really does run.
    #[cfg(windows)]
    #[tokio::test]
    async fn claude_is_resolved_on_path_the_way_windows_resolves_it() {
        use std::time::Duration;
        let root = tempfile::tempdir().unwrap();
        let sh_only = root.path().join("npm-global");
        let with_cmd = root.path().join("bin");
        std::fs::create_dir_all(&sh_only).unwrap();
        std::fs::create_dir_all(&with_cmd).unwrap();
        // The npm layout: an extensionless `sh` script Windows cannot start,
        // in a directory that comes first on PATH.
        std::fs::write(sh_only.join("claude"), "#!/bin/sh\necho nope\n").unwrap();
        let cmd = super::write_stub_cli(&with_cmd, "claude", "9.9.9 (Claude Code)", 0);

        let path = vec![(
            "PATH".to_string(),
            format!("{};{}", sh_only.display(), with_cmd.display()),
        )];
        let resolved = super::claude_cli(&path);
        assert_eq!(resolved, cmd.as_os_str(), "the .cmd, not the sh script");

        // And the resolved path actually spawns, which the bare name did not.
        let out = super::probe_stdout(
            &mut tokio::process::Command::new(&resolved),
            256,
            Duration::from_secs(20),
        )
        .await;
        assert!(
            out.as_deref().is_some_and(|o| o.contains("9.9.9")),
            "the resolved shim ran: {out:?}"
        );

        // Nothing on PATH leaves the bare name, which fails as it always
        // did: a probe that cannot run concludes nothing.
        let empty_dir = root.path().join("empty");
        std::fs::create_dir_all(&empty_dir).unwrap();
        let nowhere = vec![("PATH".to_string(), empty_dir.display().to_string())];
        assert_eq!(
            super::resolve_on_path("claude", &nowhere),
            None,
            "an empty PATH resolves nothing"
        );
    }

    // ── Probes: whose answer the exit status is ──────────────────────────────

    /// A CLI whose exit status is part of what it is saying. `claude auth
    /// status --json` prints `{"loggedIn": false, …}` and exits **1** when
    /// the login is signed out, so the sign-in check's probe reads the
    /// output whatever the status. The version check keeps the strict read —
    /// a version line from a CLI that did not run cleanly is worth nothing —
    /// which is what threw the sign-in verdict away.
    #[tokio::test]
    async fn only_the_strict_read_treats_a_nonzero_exit_as_no_answer() {
        use std::time::Duration;
        const MAX: u64 = 8 * 1024;
        const LIMIT: Duration = Duration::from_secs(20);
        let dir = tempfile::tempdir().unwrap();

        // The strict read, as the version check uses it.
        let strict = |path: std::path::PathBuf| async move {
            let mut cmd = tokio::process::Command::new(&path);
            super::configure_version_probe(&mut cmd);
            let child = cmd.spawn().expect("spawn the stub");
            super::read_probe(child, MAX, LIMIT, true)
                .await
                .map(|out| String::from_utf8_lossy(&out).into_owned())
        };

        let says_no = super::write_stub_cli(dir.path(), "says-no", r#"{"loggedIn": false}"#, 1);
        assert_eq!(strict(says_no.clone()).await, None, "exit 1, so no answer");
        let out = super::probe_stdout(&mut tokio::process::Command::new(&says_no), MAX, LIMIT)
            .await
            .expect("the output of a CLI that exited 1");
        assert!(out.contains(r#""loggedIn": false"#), "{out:?}");

        // A clean exit is read either way, and a CLI that is not there is
        // still no answer at all.
        let says_yes = super::write_stub_cli(dir.path(), "says-yes", r#"{"loggedIn": true}"#, 0);
        for read in [
            strict(says_yes.clone()).await,
            super::probe_stdout(&mut tokio::process::Command::new(&says_yes), MAX, LIMIT).await,
        ] {
            assert!(
                read.is_some_and(|out| out.contains(r#""loggedIn": true"#)),
                "a clean exit is read"
            );
        }
        let missing = dir.path().join("buzz-no-such-probe-binary");
        assert_eq!(
            super::probe_stdout(&mut tokio::process::Command::new(&missing), MAX, LIMIT).await,
            None,
            "a spawn that fails is still no answer"
        );
    }

    // ── Turn authority: how much a turn is trusted ───────────────────────────

    #[test]
    fn a_turn_is_only_as_trusted_as_its_least_trusted_author() {
        use TurnAuthority::{Guest, Owner};
        assert_eq!(Owner.weaker(Owner), Owner);
        assert_eq!(Owner.weaker(Guest), Guest);
        assert_eq!(
            Guest.weaker(Owner),
            Guest,
            "an owner message joining a guest turn must not raise its trust"
        );
        assert_eq!(Guest.weaker(Guest), Guest);
    }

    #[test]
    fn only_the_owners_own_key_counts_as_the_owner() {
        let owner = "ab".repeat(32);
        assert_eq!(
            super::authority_for_author(&owner, Some(&owner)),
            TurnAuthority::Owner
        );
        assert_eq!(
            super::authority_for_author(&owner.to_uppercase(), Some(&owner)),
            TurnAuthority::Owner,
            "hex case must not decide trust"
        );
        assert_eq!(
            super::authority_for_author(&"cd".repeat(32), Some(&owner)),
            TurnAuthority::Guest
        );
        assert_eq!(
            super::authority_for_author(&owner, None),
            TurnAuthority::Guest,
            "with no owner to compare against, nobody is the owner"
        );
    }

    /// One permission request a fake agent raises. It offers both answers, so
    /// the harness's choice shows which authority it decided with.
    const PROBE_PERMISSION_REQUEST: &str = r#"{"jsonrpc":"2.0","id":7,"method":"session/request_permission","params":{"sessionId":"sess-test","toolCall":{"toolCallId":"t1","title":"Bash","kind":"execute"},"options":[{"kind":"allow_once","optionId":"allow-1","name":"Allow"},{"kind":"reject_once","optionId":"reject-1","name":"Reject"}]}}"#;

    fn probe_capture_path(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "buzz-acp-authority-{name}-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        path
    }

    /// Forward slashes, quoted where it is used. These wire tests are for Linux
    /// CI: on Windows, Rust finds WSL's `bash` before PATH, and WSL cannot see a
    /// `C:/...` path -- the same reason the crate's other bash-script tests fail
    /// there.
    fn bash_path(path: &std::path::Path) -> String {
        path.display().to_string().replace('\\', "/")
    }

    /// The option id the harness answered the probe with.
    fn captured_answer(path: &std::path::Path) -> String {
        let raw = std::fs::read_to_string(path)
            .expect("the fake agent must have captured the harness's answer");
        let reply: serde_json::Value =
            serde_json::from_str(&raw).expect("the harness's answer must be JSON");
        reply["result"]["outcome"]["optionId"]
            .as_str()
            .expect("the answer must select an option")
            .to_string()
    }

    /// Steer `authority`'s words into a running Owner turn, then have the agent
    /// ask for permission. Returns the harness's answer, the turn's authority
    /// afterwards, and whether the session was marked as holding a guest's words.
    async fn steer_then_ask(name: &str, authority: TurnAuthority) -> (String, TurnAuthority, bool) {
        let capture = probe_capture_path(name);
        // The agent blocks until the steer arrives before it asks, so the order
        // is fixed: steer written, then permission request, then answer.
        let script = format!(
            "read -r _steer; printf '%s\\n' '{req}'; read -r reply; \
             printf '%s' \"$reply\" > '{capture}'; sleep 10",
            req = PROBE_PERMISSION_REQUEST,
            capture = bash_path(&capture),
        );
        let mut client = spawn_script(&script).await;
        client.current_turn_authority = TurnAuthority::Owner;
        client.steering_supported = true;

        let (steer_tx, steer_rx) = tokio::sync::mpsc::channel::<crate::pool::SteerRequest>(1);
        client.install_steer_rx(steer_rx);
        let (ack_tx, _ack_rx) = tokio::sync::oneshot::channel::<crate::pool::SteerAck>();
        steer_tx
            .send(crate::pool::SteerRequest {
                authority,
                prompt_blocks: vec!["a message from someone mid-turn".into()],
                ack_tx,
            })
            .await
            .expect("steer_tx send should succeed");

        // Generous idle window: under load, bash can take a while to wake, and
        // an idle timeout before the ask would fail the test for the wrong reason.
        let idle = std::time::Duration::from_secs(4);
        let max_dur = std::time::Duration::from_secs(12);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let _ = client
            .read_until_response_with_idle_timeout("sess-test", 999, idle, hard_deadline, max_dur)
            .await;

        let answer = captured_answer(&capture);
        let _ = std::fs::remove_file(&capture);
        (
            answer,
            client.current_turn_authority,
            client.take_guest_mark("sess-test"),
        )
    }

    /// The hole this closes. A guest who posted while the owner's turn was
    /// running had their words steered in under the owner's authority, so the
    /// agent's next tool request was approved as though the owner had asked.
    #[tokio::test]
    async fn a_guest_steer_lowers_the_turn_before_the_agent_can_ask() {
        let (answer, after, marked) = steer_then_ask("guest-steer", TurnAuthority::Guest).await;
        assert_eq!(
            answer, "reject-1",
            "a request raised after a guest's steer must be decided as a guest"
        );
        assert_eq!(after, TurnAuthority::Guest);
        assert!(
            marked,
            "a guest's steer must mark the session for the next owner turn"
        );
    }

    /// The control: steering is not what lowers trust. The owner's own steer
    /// leaves the owner's turn exactly as trusted as it was.
    #[tokio::test]
    async fn an_owner_steer_leaves_an_owner_turn_trusted() {
        let (answer, after, marked) = steer_then_ask("owner-steer", TurnAuthority::Owner).await;
        assert_eq!(answer, "allow-1");
        assert_eq!(after, TurnAuthority::Owner);
        assert!(!marked, "the owner's own steer leaves the session unmarked");
    }

    /// The second hole. The setup loop (session/new, set_config_option) decided
    /// with whatever authority the previous turn left on the connection.
    #[tokio::test]
    async fn setup_decides_permissions_as_a_guest_even_after_an_owner_turn() {
        let capture = probe_capture_path("setup");
        let script = format!(
            "printf '%s\\n' '{req}'; read -r reply; printf '%s' \"$reply\" > '{capture}'; \
             printf '%s\\n' '{done}'; sleep 5",
            req = PROBE_PERMISSION_REQUEST,
            capture = bash_path(&capture),
            done = r#"{"jsonrpc":"2.0","id":5,"result":{"ok":true}}"#,
        );
        let mut client = spawn_script(&script).await;
        // Left over from an owner turn that has already finished.
        client.current_turn_authority = TurnAuthority::Owner;

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            client.read_until_response(5),
        )
        .await
        .expect("the setup loop must finish");
        assert!(result.is_ok(), "setup should complete, got {result:?}");
        assert_eq!(
            captured_answer(&capture),
            "reject-1",
            "no turn is running during setup, so no one's authority applies"
        );
        let _ = std::fs::remove_file(&capture);
    }

    #[test]
    fn an_owner_turn_is_approved_with_the_agents_own_allow_once_id() {
        let options = vec![
            opt("reject_once", "reject-7"),
            opt("allow_once", "allow-42"),
        ];
        assert_eq!(
            decide_permission(TurnAuthority::Owner, &options),
            // The id is the agent's to choose; looking it up by kind rather
            // than hardcoding is the whole reason this is a lookup.
            PermissionDecision::Approve("allow-42".to_string())
        );
    }

    #[test]
    fn a_guest_turn_needs_an_approver_when_both_options_are_offered() {
        // The regression this exists to prevent: before the gate, every
        // request was auto-approved in every mode, so anyone on the allowlist
        // could drive tool calls on the owner's machine with nobody asked. An
        // offered allow_once means someone may be asked, never that the
        // guest's turn may take it. Both ids are the agent's own, by kind.
        let options = vec![
            opt("allow_once", "allow-42"),
            opt("reject_once", "reject-7"),
        ];
        assert_eq!(
            decide_permission(TurnAuthority::Guest, &options),
            PermissionDecision::NeedsApprover {
                allow: "allow-42".to_string(),
                reject: "reject-7".to_string(),
            },
            "an available allow_once must not tempt a guest turn into approval"
        );
    }

    #[test]
    fn a_guest_turn_offering_only_reject_is_refused_without_asking() {
        // With no allow_once there is nothing an approver could say yes to,
        // so paging one would only waste their time.
        let options = vec![opt("reject_once", "reject-7")];
        assert_eq!(
            decide_permission(TurnAuthority::Guest, &options),
            PermissionDecision::Refuse("reject-7".to_string())
        );
    }

    #[test]
    fn a_guest_turn_with_no_reject_option_reports_no_usable_option() {
        // Falling back to the offered allow_once would invert the rule
        // precisely when the agent left us no way to say no.
        let options = vec![opt("allow_once", "allow-42")];
        assert_eq!(
            decide_permission(TurnAuthority::Guest, &options),
            PermissionDecision::NoUsableOption
        );
    }

    #[test]
    fn an_owner_turn_without_allow_once_falls_back_to_refusing() {
        let options = vec![opt("reject_once", "reject-7")];
        assert_eq!(
            decide_permission(TurnAuthority::Owner, &options),
            PermissionDecision::Refuse("reject-7".to_string())
        );
    }

    #[test]
    fn an_empty_option_list_is_unusable_for_either_authority() {
        for authority in [TurnAuthority::Owner, TurnAuthority::Guest] {
            assert_eq!(
                decide_permission(authority, &[]),
                PermissionDecision::NoUsableOption,
                "{authority:?} with no options must not invent one"
            );
        }
    }

    // ── Parking a guest's request ────────────────────────────────────────────
    //
    // `cat` stands in for the agent in these: every line the harness writes
    // comes straight back on the reader, so a test can see exactly what was
    // answered without a bash script, and they run on every platform.

    use crate::approval_gate::{AllowVia, ApprovalDecision, GateLimits, RequestDigest};

    const PARK_SESSION: &str = "sess-test";

    fn approval_link(
        limits: GateLimits,
    ) -> (
        ApprovalLink,
        tokio::sync::mpsc::UnboundedReceiver<ApprovalEvent>,
    ) {
        let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel();
        let link = ApprovalLink {
            events_tx,
            turn_id: "turn-1".into(),
            limits,
        };
        (link, events_rx)
    }

    fn probe_request_with_id(id: u64) -> serde_json::Value {
        let mut request: serde_json::Value =
            serde_json::from_str(PROBE_PERMISSION_REQUEST).expect("probe is JSON");
        request["id"] = serde_json::json!(id);
        request
    }

    fn probe_tool_call() -> serde_json::Value {
        probe_request_with_id(7)["params"]["toolCall"].clone()
    }

    /// A clock with plenty of turn left, so a fresh ask gets its full window.
    fn roomy_clock(limits: &GateLimits) -> TurnClock {
        let now = tokio::time::Instant::now();
        TurnClock::new(
            now,
            std::time::Duration::from_secs(60),
            now + std::time::Duration::from_secs(3600),
            limits.credit_cap,
        )
    }

    /// The next line the harness wrote, as `cat` echoed it back.
    async fn next_written(client: &mut AcpClient) -> serde_json::Value {
        let line = tokio::time::timeout(std::time::Duration::from_secs(5), client.reader.next())
            .await
            .expect("the harness should have written an answer")
            .expect("cat closed its stdout")
            .expect("cat's line was readable");
        serde_json::from_str(&line).expect("the harness writes JSON")
    }

    /// Whether the harness wrote nothing within a short window.
    async fn nothing_written(client: &mut AcpClient) -> bool {
        tokio::time::timeout(std::time::Duration::from_millis(300), client.reader.next())
            .await
            .is_err()
    }

    /// Park the probe request as the handler would, and hand back what the
    /// main loop would hold.
    fn park_directly(
        client: &mut AcpClient,
        id: u64,
        expires_in: std::time::Duration,
    ) -> (tokio::sync::oneshot::Sender<ApprovalVerdict>, RequestDigest) {
        let rpc_id = serde_json::json!(id);
        client.pending_permissions.record(rpc_id.clone());
        let (verdict_tx, verdict_rx) = tokio::sync::oneshot::channel();
        let now = tokio::time::Instant::now();
        let digest = request_digest(PARK_SESSION, &probe_tool_call());
        client
            .pending_permissions
            .park(
                &rpc_id,
                ParkedAsk {
                    park_id: ParkId::mint(),
                    allow_option_id: "allow-1".into(),
                    reject_option_id: "reject-1".into(),
                    digest,
                    tool: "Bash".into(),
                    parked_at: now,
                    expires_at: now + expires_in,
                    verdict_rx,
                },
            )
            .expect("recorded just above");
        (verdict_tx, digest)
    }

    fn refusal(reason: RefusalReason) -> PermissionRefusal {
        PermissionRefusal {
            tool: "Bash".into(),
            reason,
        }
    }

    #[tokio::test]
    async fn a_guest_request_parks_without_answering_and_asks_once() {
        let mut client = spawn_inert_client().await;
        let limits = GateLimits::default();
        let (link, mut events) = approval_link(limits);
        let mut gate = ParkGate::new(link);
        let clock = roomy_clock(&limits);
        let request = probe_request_with_id(7);

        client
            .handle_permission_request(
                &request,
                TurnAuthority::Guest,
                Some(ParkContext {
                    gate: &mut gate,
                    clock: &clock,
                    session_id: PARK_SESSION,
                }),
            )
            .await
            .expect("parking writes nothing, so it cannot fail");

        assert!(
            nothing_written(&mut client).await,
            "a parked request is not answered yet"
        );
        assert_eq!(
            client.pending_permissions.next_owed(),
            Some(&serde_json::json!(7)),
            "a parked request is still owed, so a cancel would answer it"
        );
        assert_eq!(gate.asks_charged(), 1);
        let ask = match events.try_recv() {
            Ok(ApprovalEvent::Ask(ask)) => ask,
            other => panic!("expected one ask, got {other:?}"),
        };
        assert_eq!(
            ask.digest,
            request_digest(PARK_SESSION, &probe_tool_call()),
            "the ask is bound to exactly what the agent asked"
        );
        assert_eq!(ask.turn_id, "turn-1");
        assert_eq!(ask.session_id, PARK_SESSION);
        assert_eq!(
            ask.tool_call,
            probe_tool_call(),
            "the renderer gets the tool call verbatim"
        );
        assert_eq!(ask.expires_at - ask.parked_at, limits.approval_timeout);
        assert_eq!(
            client.pending_permissions.first_expired(ask.expires_at),
            Some(ask.park_id),
            "the ask names the request that is parked"
        );
        assert!(!ask.verdict_tx.is_closed());

        // A retransmit of an id still owed is neither answered nor asked twice.
        client
            .handle_permission_request(
                &request,
                TurnAuthority::Guest,
                Some(ParkContext {
                    gate: &mut gate,
                    clock: &clock,
                    session_id: PARK_SESSION,
                }),
            )
            .await
            .expect("a retransmit is ignored");
        assert!(nothing_written(&mut client).await);
        assert!(events.try_recv().is_err(), "one request, one ask");
        assert_eq!(gate.asks_charged(), 1);
        assert!(client.take_permission_refusals().is_empty());
    }

    #[tokio::test]
    async fn a_guest_request_is_refused_at_once_when_nobody_is_listening() {
        let mut client = spawn_inert_client().await;
        let limits = GateLimits::default();
        let (link, events) = approval_link(limits);
        drop(events);
        let mut gate = ParkGate::new(link);
        let clock = roomy_clock(&limits);

        client
            .handle_permission_request(
                &probe_request_with_id(7),
                TurnAuthority::Guest,
                Some(ParkContext {
                    gate: &mut gate,
                    clock: &clock,
                    session_id: PARK_SESSION,
                }),
            )
            .await
            .expect("the refusal is written");

        let answer = next_written(&mut client).await;
        assert_eq!(
            answer["result"]["outcome"]["optionId"], "reject-1",
            "an ask nobody can see must not hold the agent until it expires"
        );
        assert_eq!(client.pending_permissions.parked_count(), 0);
        assert!(client.pending_permissions.next_owed().is_none());
        assert_eq!(
            gate.asks_charged(),
            0,
            "an ask that never went out costs nothing"
        );
        assert_eq!(
            client.take_permission_refusals(),
            vec![refusal(RefusalReason::NoApprovalPath)]
        );
    }

    #[tokio::test]
    async fn a_request_for_another_session_is_refused_not_parked() {
        let mut client = spawn_inert_client().await;
        let limits = GateLimits::default();
        let (link, mut events) = approval_link(limits);
        let mut gate = ParkGate::new(link);
        let clock = roomy_clock(&limits);
        let mut request = probe_request_with_id(7);
        request["params"]["sessionId"] = serde_json::json!("another-session");

        client
            .handle_permission_request(
                &request,
                TurnAuthority::Guest,
                Some(ParkContext {
                    gate: &mut gate,
                    clock: &clock,
                    session_id: PARK_SESSION,
                }),
            )
            .await
            .expect("the refusal is written");

        let answer = next_written(&mut client).await;
        assert_eq!(answer["result"]["outcome"]["optionId"], "reject-1");
        assert!(events.try_recv().is_err(), "nobody is asked about it");
        assert_eq!(
            client.take_permission_refusals(),
            vec![refusal(RefusalReason::SessionMismatch)]
        );
    }

    /// The approver answered in time; the loop was merely late to look.
    #[tokio::test]
    async fn a_verdict_delivered_by_the_expiry_instant_is_honoured() {
        let mut client = spawn_inert_client().await;
        let (link, mut events) = approval_link(GateLimits::default());
        let mut gate = Some(ParkGate::new(link));
        let window = std::time::Duration::from_secs(600);
        let (verdict_tx, digest) = park_directly(&mut client, 7, window);
        verdict_tx
            .send(ApprovalVerdict {
                digest,
                decision: ApprovalDecision::Allow {
                    via: AllowVia::Approver,
                },
            })
            .expect("the request is parked");

        client
            .expire_due_approvals(tokio::time::Instant::now() + window, &mut gate)
            .await
            .expect("the answer is written");

        let answer = next_written(&mut client).await;
        assert_eq!(answer["result"]["outcome"]["optionId"], "allow-1");
        match events.try_recv() {
            Ok(ApprovalEvent::Settled(settled)) => assert_eq!(
                settled.settlement,
                Settlement::Allowed {
                    via: AllowVia::Approver
                }
            ),
            other => panic!("expected settled, got {other:?}"),
        }
        assert!(client.take_permission_refusals().is_empty());
        assert!(client.pending_permissions.next_owed().is_none());
    }

    #[tokio::test]
    async fn an_unanswered_ask_expires_to_reject_and_closes_its_channel() {
        let mut client = spawn_inert_client().await;
        let (link, mut events) = approval_link(GateLimits::default());
        let mut gate = Some(ParkGate::new(link));
        let window = std::time::Duration::from_secs(600);
        let (verdict_tx, _) = park_directly(&mut client, 7, window);

        client
            .expire_due_approvals(tokio::time::Instant::now() + window, &mut gate)
            .await
            .expect("the refusal is written");

        let answer = next_written(&mut client).await;
        assert_eq!(answer["result"]["outcome"]["optionId"], "reject-1");
        match events.try_recv() {
            Ok(ApprovalEvent::Settled(settled)) => {
                assert_eq!(settled.settlement, Settlement::Expired)
            }
            other => panic!("expected settled, got {other:?}"),
        }
        assert!(
            verdict_tx.is_closed(),
            "a yes that arrives now must be told it is too late"
        );
        assert_eq!(
            client.take_permission_refusals(),
            vec![refusal(RefusalReason::Expired)]
        );
    }

    #[tokio::test]
    async fn a_failed_drain_write_stops_and_leaves_ids_owed_for_cancel() {
        let mut client = spawn_inert_client().await;
        // The agent is gone, so every write fails.
        client.shutdown().await;
        let mut senders = Vec::new();
        for id in 1..=3 {
            let (verdict_tx, _) =
                park_directly(&mut client, id, std::time::Duration::from_secs(600));
            senders.push(verdict_tx);
        }

        client.answer_owed_on_exit(None).await;

        assert_eq!(
            client.pending_permissions.parked_count(),
            0,
            "every request is retired even though no write got through"
        );
        assert!(senders.iter().all(|tx| tx.is_closed()));
        assert_eq!(
            client.pending_permissions.next_owed(),
            Some(&serde_json::json!(1)),
            "the ids stay owed for cancel_with_cleanup"
        );
    }

    /// Cancel is the one cleanup after `pool.rs` drops a prompt future
    /// mid-wait. It retires parked requests before its first write, so even
    /// when that write fails the main loop learns the ask is dead instead of
    /// being told, until the ask expires, that its verdicts are delivered.
    #[tokio::test]
    async fn cancel_retires_parked_receivers_before_a_write_can_fail() {
        let mut client = spawn_inert_client().await;
        client.shutdown().await;
        let (verdict_tx, _) = park_directly(&mut client, 7, std::time::Duration::from_secs(600));
        client.last_prompt_id = Some(1);

        let result = client
            .cancel_with_cleanup_grace(PARK_SESSION, std::time::Duration::from_secs(1))
            .await;

        assert!(
            result.is_err(),
            "the pipe is dead, so the cancel cannot finish"
        );
        assert!(verdict_tx.is_closed());
        assert_eq!(client.pending_permissions.parked_count(), 0);
        assert_eq!(
            client.pending_permissions.next_owed(),
            Some(&serde_json::json!(7)),
            "nothing reached the agent, so the id is still owed"
        );
    }

    /// `cat` echoes the prompt back as a request the harness does not know,
    /// the harness answers `-32601`, and `cat` echoes that back as the
    /// prompt's error response: a prompt that ends at once, with no script.
    #[tokio::test]
    async fn a_finished_prompt_leaves_the_connection_untrusted() {
        let mut client = spawn_inert_client().await;
        let result = client
            .session_prompt_with_idle_timeout(
                PARK_SESSION,
                "hello",
                std::time::Duration::from_secs(5),
                std::time::Duration::from_secs(10),
                TurnAuthority::Owner,
                None,
            )
            .await;
        assert!(
            matches!(result, Err(AcpError::AgentError { code: -32601, .. })),
            "expected the echoed -32601, got {result:?}"
        );
        assert_eq!(
            client.current_turn_authority,
            TurnAuthority::Guest,
            "an owner turn's trust must not outlive the turn"
        );
    }

    /// A guest's prompt marks its session, so the next owner turn there starts
    /// fresh; an owner's prompt leaves it unmarked. The echoed `-32601` ends each
    /// prompt at once, as above.
    #[tokio::test]
    async fn a_guest_prompt_marks_its_session_and_an_owner_prompt_does_not() {
        for (authority, marked) in [(TurnAuthority::Guest, true), (TurnAuthority::Owner, false)] {
            let mut client = spawn_inert_client().await;
            let _ = client
                .session_prompt_with_idle_timeout(
                    PARK_SESSION,
                    "hello",
                    std::time::Duration::from_secs(5),
                    std::time::Duration::from_secs(10),
                    authority,
                    None,
                )
                .await;
            assert_eq!(
                client.take_guest_mark(PARK_SESSION),
                marked,
                "{authority:?}"
            );
            assert!(
                !client.take_guest_mark(PARK_SESSION),
                "taking the mark clears it"
            );
        }
    }

    // ── Around a write that has not finished (cat and sleep, every platform) ──
    //
    // Some orderings only show while an answer is still on its way to the
    // agent: what the harness has already let go of by then, and what it still
    // holds. The wire cannot show that, so these tests hold a write open on
    // purpose, and look at the harness, or drop it, while it waits.

    /// The prompt's id in tests that answer the prompt by hand.
    const PROMPT_ID: u64 = 41;

    fn prompt_response(stop_reason: &str) -> serde_json::Value {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": PROMPT_ID,
            "result": {"stopReason": stop_reason},
        })
    }

    /// A child whose stdin will not take another byte.
    ///
    /// `sleep` never reads stdin, so the pipe is filled here until a write
    /// stalls, and every write after that waits for as long as the child lives.
    /// Swap its `stdin` into a client under test to hold that client's next
    /// write open.
    ///
    /// End the test with `shutdown` on it. On Windows a stuck write occupies a
    /// blocking thread until the pipe breaks, and the runtime waits for that
    /// thread before the test can finish.
    async fn stalled_stdin() -> AcpClient {
        use tokio::io::AsyncWriteExt;
        let mut stalled = AcpClient::spawn("sleep", &["3600".to_string()], &[], false)
            .await
            .expect("spawn sleep as an agent that never reads");
        let chunk = vec![b'x'; 64 * 1024];
        // `write`, not `write_all`, so a stalled attempt leaves nothing
        // half-written. A whole second without progress means the pipe is
        // full, and nothing will ever empty it.
        loop {
            let attempt = stalled
                .stdin
                .as_mut()
                .expect("a freshly spawned agent has its stdin")
                .write(&chunk);
            match tokio::time::timeout(std::time::Duration::from_secs(1), attempt).await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => panic!("filling the stalled pipe failed: {e}"),
                Err(_) => return stalled,
            }
        }
    }

    /// Expiry closes the ask before its refusal is written, not after. The
    /// write can take up to its timeout, and a receiver alive that long, with
    /// no loop polling it, would let the main loop's `send` succeed for a
    /// request that is being refused.
    #[tokio::test]
    async fn an_expired_ask_is_closed_while_its_refusal_is_still_being_written() {
        let mut client = spawn_inert_client().await;
        let (link, _events) = approval_link(GateLimits::default());
        let mut gate = Some(ParkGate::new(link));
        let window = std::time::Duration::from_secs(600);
        let (verdict_tx, digest) = park_directly(&mut client, 7, window);
        let mut stalled = stalled_stdin().await;
        std::mem::swap(&mut client.stdin, &mut stalled.stdin);

        let mut expiry =
            Box::pin(client.expire_due_approvals(tokio::time::Instant::now() + window, &mut gate));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(500), &mut expiry)
                .await
                .is_err(),
            "the refusal should be stuck in its write"
        );
        assert!(
            verdict_tx.is_closed(),
            "the ask must be closed before its refusal is written"
        );
        let late = ApprovalVerdict {
            digest,
            decision: ApprovalDecision::Allow {
                via: AllowVia::Approver,
            },
        };
        assert!(
            verdict_tx.send(late).is_err(),
            "a yes sent now must be told it is too late, not taken"
        );
        drop(expiry);
        stalled.shutdown().await;
    }

    /// Run the gated read loop to the prompt's `response` with a guest's
    /// request parked, and drop it where `pool.rs`'s `select!` can: in the exit
    /// drain, with that request's refusal stuck in its write.
    ///
    /// `cat` plays the agent, echoing the request and then the response
    /// written to it here; the stalled stdin swapped in afterwards holds the
    /// drain's first write. Returns the client, and the stalled child for the
    /// test to shut down.
    async fn drop_in_the_exit_drain(response: serde_json::Value) -> (AcpClient, AcpClient) {
        let mut client = spawn_inert_client().await;
        for line in [probe_request_with_id(7), response] {
            client
                .write_ndjson(&line)
                .await
                .expect("cat takes the line");
        }
        let mut stalled = stalled_stdin().await;
        std::mem::swap(&mut client.stdin, &mut stalled.stdin);
        client.last_prompt_id = Some(PROMPT_ID);

        let (link, mut events) = approval_link(GateLimits::default());
        let max = std::time::Duration::from_secs(3600);
        let mut turn = Box::pin(client.read_until_response_gated(
            PARK_SESSION,
            PROMPT_ID,
            std::time::Duration::from_secs(30),
            tokio::time::Instant::now() + max,
            max,
            Some(link),
        ));
        // The drain retires the parked request, closing its ask, before its
        // first write. A closed ask on a turn still pending therefore means the
        // turn is in that write. Polled in steps, so a slow `cat` only makes
        // this wait longer.
        let mut ask = None;
        let give_up = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Ok(result) =
                tokio::time::timeout(std::time::Duration::from_millis(50), &mut turn).await
            {
                panic!("the turn should be stuck in its exit drain, but it ended: {result:?}");
            }
            if ask.is_none() {
                ask = match events.try_recv() {
                    Ok(ApprovalEvent::Ask(ask)) => Some(ask),
                    Ok(other) => panic!("expected the request's ask, got {other:?}"),
                    Err(_) => None,
                };
            }
            if ask.as_ref().is_some_and(|ask| ask.verdict_tx.is_closed()) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < give_up,
                "the turn never reached its exit drain"
            );
        }
        drop(turn);
        (client, stalled)
    }

    /// `has_in_flight_prompt` is all the pool asks after dropping a turn. Were
    /// it still true once the response had been read, the pool would cancel,
    /// wait out its grace for a response that is not coming, and re-run a turn
    /// that completed.
    #[tokio::test]
    async fn a_prompt_whose_result_was_read_is_not_in_flight_during_the_drain() {
        let (client, mut stalled) = drop_in_the_exit_drain(prompt_response("end_turn")).await;
        assert!(
            !client.has_in_flight_prompt(),
            "the response was read, so the prompt is no longer in flight"
        );
        stalled.shutdown().await;
    }

    /// A JSON-RPC error answering the prompt is its response too: read, and
    /// not coming again.
    #[tokio::test]
    async fn a_prompt_whose_error_was_read_is_not_in_flight_during_the_drain() {
        let error = serde_json::json!({
            "jsonrpc": "2.0",
            "id": PROMPT_ID,
            "error": {"code": -32000, "message": "the agent failed the turn"},
        });
        let (client, mut stalled) = drop_in_the_exit_drain(error).await;
        assert!(
            !client.has_in_flight_prompt(),
            "the error was the response, so the prompt is no longer in flight"
        );
        stalled.shutdown().await;
    }

    /// The pool drops the prompt future before it can return its error, so the
    /// error has to wait on the client for the pool to take. Were it lost, the
    /// pool would report a failed turn as completed: its batch recorded as
    /// delivered and never retried.
    #[tokio::test]
    async fn a_prompt_error_read_before_a_drop_is_kept_for_the_pool() {
        let error = serde_json::json!({
            "jsonrpc": "2.0",
            "id": PROMPT_ID,
            "error": {"code": -32000, "message": "the agent failed the turn"},
        });
        let (mut client, mut stalled) = drop_in_the_exit_drain(error).await;
        match client.take_prompt_error_before_drain() {
            Some(AcpError::AgentError { code, message, .. }) => {
                assert_eq!(code, -32000);
                assert_eq!(message, "the agent failed the turn");
            }
            other => panic!("the pool must get the error the turn ended with, got {other:?}"),
        }
        assert!(
            client.take_prompt_error_before_drain().is_none(),
            "the error is reported once"
        );
        stalled.shutdown().await;
    }

    /// When the prompt call returns, its result already carries the error. A
    /// copy left behind could be reported against a later turn.
    #[tokio::test]
    async fn an_error_the_prompt_returned_is_not_kept_for_the_pool() {
        // Two cats, as in the owed-ids test below: the queued error answers the
        // prompt as soon as it is sent. A fresh client's first request is id 0.
        let mut client = spawn_inert_client().await;
        let mut wire = spawn_inert_client().await;
        let error = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 0,
            "error": {"code": -32000, "message": "the agent failed the turn"},
        });
        client
            .write_ndjson(&error)
            .await
            .expect("cat takes the response");
        std::mem::swap(&mut client.stdin, &mut wire.stdin);

        let result = client
            .session_prompt_with_idle_timeout(
                PARK_SESSION,
                "hello",
                std::time::Duration::from_secs(5),
                std::time::Duration::from_secs(10),
                TurnAuthority::Guest,
                None,
            )
            .await;
        assert!(
            matches!(result, Err(AcpError::AgentError { .. })),
            "got {result:?}"
        );
        assert!(
            client.take_prompt_error_before_drain().is_none(),
            "the returned result carried the error, so nothing is kept"
        );
    }

    /// The other side of the two above: a prompt that timed out still has its
    /// response coming, so it stays in flight for the pool's cancel to drain.
    #[tokio::test]
    async fn a_prompt_that_timed_out_stays_in_flight_for_the_cancel() {
        let mut client = spawn_inert_client().await;
        client.last_prompt_id = Some(PROMPT_ID);
        let max = std::time::Duration::from_secs(3600);
        let result = client
            .read_until_response_gated(
                PARK_SESSION,
                PROMPT_ID,
                std::time::Duration::from_millis(200),
                tokio::time::Instant::now() + max,
                max,
                None,
            )
            .await;
        assert!(
            matches!(result, Err(AcpError::IdleTimeout(_))),
            "expected an idle timeout, got {result:?}"
        );
        assert_eq!(
            client.last_prompt_id,
            Some(PROMPT_ID),
            "the response is still coming, and the cancel must drain it"
        );
    }

    /// A turn dropped in its exit drain leaves the ids that drain had not
    /// reached still owed, and no prompt in flight for a cancel to find. The
    /// next prompt answers them before it is written.
    #[tokio::test]
    async fn a_new_prompt_first_answers_what_an_earlier_turn_left_owed() {
        // Two cats: `client` reads the first and writes to the second, so the
        // test reads, in order, exactly what the harness wrote.
        let mut client = spawn_inert_client().await;
        let mut wire = spawn_inert_client().await;
        // Queued before the swap, so the prompt ends as soon as it is sent. A
        // fresh client's first request, the prompt, is id 0.
        let end_turn = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 0,
            "result": {"stopReason": "end_turn"},
        });
        client
            .write_ndjson(&end_turn)
            .await
            .expect("cat takes the response");
        std::mem::swap(&mut client.stdin, &mut wire.stdin);
        client.pending_permissions.record(serde_json::json!(7));

        let result = client
            .session_prompt_with_idle_timeout(
                PARK_SESSION,
                "hello",
                std::time::Duration::from_secs(5),
                std::time::Duration::from_secs(10),
                TurnAuthority::Guest,
                None,
            )
            .await;
        assert!(matches!(result, Ok(StopReason::EndTurn)), "got {result:?}");

        let first = next_written(&mut wire).await;
        assert_eq!(
            first["id"], 7,
            "the stale id must be answered before the prompt, got {first}"
        );
        assert_eq!(first["result"]["outcome"]["outcome"], "cancelled");
        let second = next_written(&mut wire).await;
        assert_eq!(second["method"], "session/prompt", "got {second}");
        assert!(client.pending_permissions.is_empty());
    }

    /// `pool.rs` drops the prompt future before it cancels, so the reset at the
    /// end of the prompt call never runs. The cancel drain must still decide
    /// what the agent asks while it winds down as nobody's turn, not as the
    /// dead one's.
    #[tokio::test]
    async fn a_cancel_after_a_dropped_owner_turn_decides_as_a_guest() {
        let mut client = spawn_inert_client().await;
        // What the agent says while it winds down, queued for `cat` to echo: a
        // request, then the cancelled prompt's response.
        for line in [probe_request_with_id(7), prompt_response("cancelled")] {
            client
                .write_ndjson(&line)
                .await
                .expect("cat takes the line");
        }
        // As a dropped owner turn leaves them.
        client.current_turn_authority = TurnAuthority::Owner;
        client.last_prompt_id = Some(PROMPT_ID);

        let result = client
            .cancel_with_cleanup_grace(PARK_SESSION, std::time::Duration::from_secs(5))
            .await;
        assert!(
            matches!(result, Ok(StopReason::Cancelled)),
            "got {result:?}"
        );
        assert_eq!(client.current_turn_authority, TurnAuthority::Guest);

        // The drain's answer comes back through `cat`, behind `session/cancel`.
        let answer = loop {
            let line = next_written(&mut client).await;
            if line["id"] == 7 {
                break line;
            }
        };
        assert_eq!(
            answer["result"]["outcome"]["optionId"], "reject-1",
            "a request raised during a cancel is decided as a guest's"
        );
    }

    // ── Parking on the real read loop (bash fake agents, Linux CI) ───────────

    /// A fresh client's first request, the prompt, is always id 0.
    #[cfg(unix)]
    const END_FIRST_PROMPT: &str = r#"{"jsonrpc":"2.0","id":0,"result":{"stopReason":"end_turn"}}"#;

    /// The same request as the probe, with no `options`, which the handler
    /// can only fail with `?`.
    #[cfg(unix)]
    const OPTIONLESS_PERMISSION_REQUEST: &str = r#"{"jsonrpc":"2.0","id":8,"method":"session/request_permission","params":{"sessionId":"sess-test","toolCall":{"toolCallId":"t2","title":"Bash","kind":"execute"}}}"#;

    /// The replies a fake agent captured, waiting until it has written `n`.
    /// A loop that answers on its way out can return before the agent has
    /// read the answer.
    #[cfg(unix)]
    async fn awaited_replies(path: &std::path::Path, n: usize) -> Vec<serde_json::Value> {
        for _ in 0..100 {
            if let Ok(raw) = std::fs::read_to_string(path) {
                let lines: Vec<&str> = raw.lines().filter(|l| !l.is_empty()).collect();
                if lines.len() >= n {
                    return lines
                        .iter()
                        .map(|l| serde_json::from_str(l).expect("the harness writes JSON"))
                        .collect();
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the fake agent never captured {n} replies");
    }

    /// Prompt, get asked, capture the answer, then end the turn.
    #[cfg(unix)]
    fn ask_then_end_script(capture: &std::path::Path) -> String {
        format!(
            "read -r _prompt; printf '%s\\n' '{req}'; read -r reply; \
             printf '%s' \"$reply\" > '{capture}'; printf '%s\\n' '{done}'; sleep 5",
            req = PROBE_PERMISSION_REQUEST,
            capture = bash_path(capture),
            done = END_FIRST_PROMPT,
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn guest_permission_parks_and_an_allow_verdict_writes_allow_once() {
        let capture = probe_capture_path("park-allow");
        let mut client = spawn_script(&ask_then_end_script(&capture)).await;
        let (link, mut events) = approval_link(GateLimits::default());
        let approver = tokio::spawn(async move {
            let ask = match events.recv().await {
                Some(ApprovalEvent::Ask(ask)) => ask,
                other => panic!("expected an ask, got {other:?}"),
            };
            assert_eq!(
                ask.digest,
                request_digest(PARK_SESSION, &probe_tool_call()),
                "the ask carries the digest of what the agent asked"
            );
            ask.verdict_tx
                .send(ApprovalVerdict {
                    digest: ask.digest,
                    decision: ApprovalDecision::Allow {
                        via: AllowVia::Approver,
                    },
                })
                .expect("the read loop is waiting on this verdict");
            match events.recv().await {
                Some(ApprovalEvent::Settled(settled)) => settled,
                other => panic!("expected settled, got {other:?}"),
            }
        });

        let stop = client
            .session_prompt_with_idle_timeout(
                PARK_SESSION,
                "hello",
                std::time::Duration::from_secs(4),
                std::time::Duration::from_secs(12),
                TurnAuthority::Guest,
                Some(link),
            )
            .await
            .expect("the turn ends normally");

        assert_eq!(stop, StopReason::EndTurn);
        assert_eq!(captured_answer(&capture), "allow-1");
        let settled = approver.await.expect("approver task");
        assert_eq!(
            settled.settlement,
            Settlement::Allowed {
                via: AllowVia::Approver
            }
        );
        assert!(client.take_permission_refusals().is_empty());
        let _ = std::fs::remove_file(&capture);
    }

    /// With no link, a guest's request is refused exactly as it was before
    /// parking existed.
    #[cfg(unix)]
    #[tokio::test]
    async fn guest_permission_without_a_link_is_refused_inline() {
        let capture = probe_capture_path("park-nolink");
        let mut client = spawn_script(&ask_then_end_script(&capture)).await;

        let stop = client
            .session_prompt_with_idle_timeout(
                PARK_SESSION,
                "hello",
                std::time::Duration::from_secs(4),
                std::time::Duration::from_secs(12),
                TurnAuthority::Guest,
                None,
            )
            .await
            .expect("the turn ends normally");

        assert_eq!(stop, StopReason::EndTurn);
        assert_eq!(captured_answer(&capture), "reject-1");
        assert_eq!(
            client.take_permission_refusals(),
            vec![refusal(RefusalReason::NoApprovalPath)]
        );
        let _ = std::fs::remove_file(&capture);
    }

    /// An ask nobody answers is refused at its expiry and the turn carries on.
    /// The idle timeout is shorter than the window, so this also shows idle
    /// is suspended while a person is being asked.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unanswered_ask_expires_to_reject_and_the_turn_continues() {
        let capture = probe_capture_path("park-expire");
        let mut client = spawn_script(&ask_then_end_script(&capture)).await;
        let limits = GateLimits {
            approval_timeout: std::time::Duration::from_secs(1),
            min_ask_window: std::time::Duration::from_millis(100),
            hard_margin: std::time::Duration::from_millis(100),
            ..GateLimits::default()
        };
        let (link, mut events) = approval_link(limits);
        let started = tokio::time::Instant::now();

        let stop = client
            .session_prompt_with_idle_timeout(
                PARK_SESSION,
                "hello",
                std::time::Duration::from_millis(300),
                std::time::Duration::from_secs(12),
                TurnAuthority::Guest,
                Some(link),
            )
            .await
            .expect("an expiry refuses the request; it does not end the turn");

        assert_eq!(stop, StopReason::EndTurn);
        assert!(started.elapsed() >= limits.approval_timeout);
        assert_eq!(captured_answer(&capture), "reject-1");
        let _ask = match events.try_recv() {
            Ok(ApprovalEvent::Ask(ask)) => ask,
            other => panic!("expected an ask, got {other:?}"),
        };
        match events.try_recv() {
            Ok(ApprovalEvent::Settled(settled)) => {
                assert_eq!(settled.settlement, Settlement::Expired)
            }
            other => panic!("expected settled, got {other:?}"),
        }
        assert_eq!(
            client.take_permission_refusals(),
            vec![refusal(RefusalReason::Expired)]
        );
        let _ = std::fs::remove_file(&capture);
    }

    /// The prompt response arrives while a request is still parked. The exit
    /// drain refuses it before the call returns. The in-flight check below
    /// runs after the call has returned, where the prompt is cleared either
    /// way; that a drop mid-drain finds no prompt in flight is pinned by
    /// `a_prompt_whose_result_was_read_is_not_in_flight_during_the_drain`.
    #[cfg(unix)]
    #[tokio::test]
    async fn prompt_result_while_parked_answers_reject_before_returning() {
        let capture = probe_capture_path("park-exit");
        let script = format!(
            "read -r _prompt; printf '%s\\n' '{req}'; printf '%s\\n' '{done}'; \
             read -r reply; printf '%s\\n' \"$reply\" > '{capture}'; sleep 5",
            req = PROBE_PERMISSION_REQUEST,
            done = END_FIRST_PROMPT,
            capture = bash_path(&capture),
        );
        let mut client = spawn_script(&script).await;
        let (link, mut events) = approval_link(GateLimits::default());

        let stop = client
            .session_prompt_with_idle_timeout(
                PARK_SESSION,
                "hello",
                std::time::Duration::from_secs(4),
                std::time::Duration::from_secs(12),
                TurnAuthority::Guest,
                Some(link),
            )
            .await
            .expect("the turn ends normally");

        assert_eq!(stop, StopReason::EndTurn);
        assert!(!client.has_in_flight_prompt());
        let ask = match events.try_recv() {
            Ok(ApprovalEvent::Ask(ask)) => ask,
            other => panic!("expected an ask, got {other:?}"),
        };
        match events.try_recv() {
            Ok(ApprovalEvent::Settled(settled)) => {
                assert_eq!(settled.settlement, Settlement::TurnEnded);
                assert_eq!(settled.park_id, ask.park_id);
            }
            other => panic!("expected settled, got {other:?}"),
        }
        assert!(
            ask.verdict_tx.is_closed(),
            "a verdict sent now must be told it is too late"
        );
        let replies = awaited_replies(&capture, 1).await;
        assert_eq!(replies[0]["result"]["outcome"]["optionId"], "reject-1");
        assert_eq!(
            client.take_permission_refusals(),
            vec![refusal(RefusalReason::TurnEnded)]
        );
        let _ = std::fs::remove_file(&capture);
    }

    /// A request with no options fails the handler with `?`. The drain still
    /// refuses the parked request and answers the broken one `cancelled`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_question_mark_exit_answers_the_parked_request() {
        let capture = probe_capture_path("park-qmark");
        let script = format!(
            "read -r _prompt; printf '%s\\n' '{req}'; printf '%s\\n' '{broken}'; \
             read -r first; read -r second; \
             printf '%s\\n%s\\n' \"$first\" \"$second\" > '{capture}'; sleep 5",
            req = PROBE_PERMISSION_REQUEST,
            broken = OPTIONLESS_PERMISSION_REQUEST,
            capture = bash_path(&capture),
        );
        let mut client = spawn_script(&script).await;
        let (link, mut events) = approval_link(GateLimits::default());

        let result = client
            .session_prompt_with_idle_timeout(
                PARK_SESSION,
                "hello",
                std::time::Duration::from_secs(4),
                std::time::Duration::from_secs(12),
                TurnAuthority::Guest,
                Some(link),
            )
            .await;

        assert!(
            matches!(result, Err(AcpError::Protocol(_))),
            "got {result:?}"
        );
        let replies = awaited_replies(&capture, 2).await;
        assert_eq!(replies[0]["id"], 7);
        assert_eq!(replies[0]["result"]["outcome"]["optionId"], "reject-1");
        assert_eq!(replies[1]["id"], 8);
        assert_eq!(replies[1]["result"]["outcome"]["outcome"], "cancelled");
        let ask = match events.try_recv() {
            Ok(ApprovalEvent::Ask(ask)) => ask,
            other => panic!("expected an ask, got {other:?}"),
        };
        assert!(ask.verdict_tx.is_closed());
        let _ = std::fs::remove_file(&capture);
    }

    /// The `pool.rs` control arm drops the prompt future while a request is
    /// parked. Only `cancel_with_cleanup_grace` runs after that, and it must
    /// answer the parked request before it sends `session/cancel`.
    #[cfg(unix)]
    #[tokio::test]
    async fn dropped_prompt_future_is_answered_cancelled_by_cancel_with_cleanup_grace() {
        let capture = probe_capture_path("park-drop");
        let script = format!(
            "read -r _prompt; printf '%s\\n' '{req}'; read -r reply; \
             printf '%s\\n' \"$reply\" > '{capture}'; read -r _cancel; \
             printf '%s\\n' '{cancelled}'; sleep 5",
            req = PROBE_PERMISSION_REQUEST,
            capture = bash_path(&capture),
            cancelled = r#"{"jsonrpc":"2.0","id":0,"result":{"stopReason":"cancelled"}}"#,
        );
        let mut client = spawn_script(&script).await;
        let (link, mut events) = approval_link(GateLimits::default());

        let ask = {
            let prompt = client.session_prompt_with_idle_timeout(
                PARK_SESSION,
                "hello",
                std::time::Duration::from_secs(4),
                std::time::Duration::from_secs(12),
                TurnAuthority::Guest,
                Some(link),
            );
            tokio::select! {
                biased;
                event = events.recv() => match event {
                    Some(ApprovalEvent::Ask(ask)) => ask,
                    other => panic!("expected an ask, got {other:?}"),
                },
                result = prompt => panic!("the prompt must still be parked, got {result:?}"),
            }
        };

        let stop = client
            .cancel_with_cleanup_grace(PARK_SESSION, std::time::Duration::from_secs(5))
            .await
            .expect("the agent acknowledges the cancel");

        assert_eq!(stop, StopReason::Cancelled);
        let replies = awaited_replies(&capture, 1).await;
        assert_eq!(replies[0]["id"], 7);
        assert_eq!(replies[0]["result"]["outcome"]["outcome"], "cancelled");
        assert!(
            ask.verdict_tx.is_closed(),
            "the main loop must see that the ask is dead"
        );
        let _ = std::fs::remove_file(&capture);
    }

    /// The setup loop has no turn behind it and so nobody to ask: a guest's
    /// request there is refused inline and can never leave an untimed RPC
    /// waiting on a person.
    #[cfg(unix)]
    #[tokio::test]
    async fn setup_rpc_permission_request_never_parks() {
        let capture = probe_capture_path("park-setup");
        let script = format!(
            "printf '%s\\n' '{req}'; read -r reply; printf '%s' \"$reply\" > '{capture}'; \
             printf '%s\\n' '{done}'; sleep 5",
            req = PROBE_PERMISSION_REQUEST,
            capture = bash_path(&capture),
            done = r#"{"jsonrpc":"2.0","id":5,"result":{"ok":true}}"#,
        );
        let mut client = spawn_script(&script).await;

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            client.read_until_response(5),
        )
        .await
        .expect("the setup loop must finish");

        assert!(result.is_ok(), "setup should complete, got {result:?}");
        assert_eq!(captured_answer(&capture), "reject-1");
        assert_eq!(client.pending_permissions.parked_count(), 0);
        assert_eq!(
            client.take_permission_refusals(),
            vec![refusal(RefusalReason::NoApprovalPath)]
        );
        let _ = std::fs::remove_file(&capture);
    }

    /// A setup RPC whose loop fails on a broken request answers that request
    /// on the way out, rather than leaving the agent blocked on it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_setup_loop_error_answers_the_request_it_left_owed() {
        let capture = probe_capture_path("park-setup-err");
        let script = format!(
            "printf '%s\\n' '{broken}'; read -r reply; printf '%s\\n' \"$reply\" > '{capture}'; \
             sleep 5",
            broken = OPTIONLESS_PERMISSION_REQUEST,
            capture = bash_path(&capture),
        );
        let mut client = spawn_script(&script).await;

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            client.read_until_response(5),
        )
        .await
        .expect("the setup loop must finish");

        assert!(
            matches!(result, Err(AcpError::Protocol(_))),
            "got {result:?}"
        );
        let replies = awaited_replies(&capture, 1).await;
        assert_eq!(replies[0]["id"], 8);
        assert_eq!(replies[0]["result"]["outcome"]["outcome"], "cancelled");
        assert!(client.pending_permissions.next_owed().is_none());
        let _ = std::fs::remove_file(&capture);
    }

    use super::*;

    #[test]
    fn stop_reason_parses_all_known_values() {
        assert_eq!(StopReason::from_str("end_turn"), Some(StopReason::EndTurn));
        assert_eq!(
            StopReason::from_str("cancelled"),
            Some(StopReason::Cancelled)
        );
        assert_eq!(
            StopReason::from_str("max_tokens"),
            Some(StopReason::MaxTokens)
        );
        assert_eq!(
            StopReason::from_str("max_turn_requests"),
            Some(StopReason::MaxTurnRequests)
        );
        assert_eq!(StopReason::from_str("refusal"), Some(StopReason::Refusal));
    }

    #[test]
    fn stop_reason_returns_none_for_unknown() {
        assert_eq!(StopReason::from_str("unknown_value"), None);
        assert_eq!(StopReason::from_str(""), None);
        assert_eq!(StopReason::from_str("endturn"), None); // no camelCase — still unknown
    }

    #[test]
    fn stop_reason_is_case_insensitive() {
        // Agents may send uppercase or mixed-case variants — all should parse correctly.
        assert_eq!(StopReason::from_str("END_TURN"), Some(StopReason::EndTurn));
        assert_eq!(
            StopReason::from_str("CANCELLED"),
            Some(StopReason::Cancelled)
        );
        assert_eq!(
            StopReason::from_str("Max_Tokens"),
            Some(StopReason::MaxTokens)
        );
        assert_eq!(
            StopReason::from_str("MAX_TURN_REQUESTS"),
            Some(StopReason::MaxTurnRequests)
        );
        assert_eq!(StopReason::from_str("Refusal"), Some(StopReason::Refusal));
    }

    #[test]
    fn find_allow_once_by_kind_not_by_option_id() {
        // optionId values are intentionally non-obvious to prove we don't hardcode them.
        let options: Vec<serde_json::Value> = serde_json::from_str(
            r#"[
            {"optionId": "opt-reject-42",  "name": "Reject",       "kind": "reject_once"},
            {"optionId": "opt-allow-99",   "name": "Allow once",   "kind": "allow_once"},
            {"optionId": "opt-always-7",   "name": "Always allow", "kind": "allow_always"}
        ]"#,
        )
        .unwrap();

        let allow_once = options
            .iter()
            .find(|opt| opt.get("kind").and_then(|k| k.as_str()) == Some("allow_once"));

        assert!(allow_once.is_some(), "should find allow_once option");
        let opt = allow_once.unwrap();
        // Found by kind, not by hardcoded optionId
        assert_eq!(opt["kind"].as_str(), Some("allow_once"));
        assert_eq!(opt["optionId"].as_str(), Some("opt-allow-99"));
    }

    #[test]
    fn find_allow_once_returns_none_when_absent() {
        let options: Vec<serde_json::Value> = serde_json::from_str(
            r#"[
            {"optionId": "reject-1",      "name": "Reject",        "kind": "reject_once"},
            {"optionId": "reject-always", "name": "Always reject", "kind": "reject_always"}
        ]"#,
        )
        .unwrap();

        let allow_once = options
            .iter()
            .find(|opt| opt.get("kind").and_then(|k| k.as_str()) == Some("allow_once"));

        assert!(allow_once.is_none());
    }

    #[test]
    fn find_reject_once_fallback_when_no_allow_once() {
        let options: Vec<serde_json::Value> = serde_json::from_str(
            r#"[{"optionId": "rej-x", "name": "Reject", "kind": "reject_once"}]"#,
        )
        .unwrap();

        let allow_once = options
            .iter()
            .find(|opt| opt.get("kind").and_then(|k| k.as_str()) == Some("allow_once"));
        assert!(allow_once.is_none());

        let reject_once = options
            .iter()
            .find(|opt| opt.get("kind").and_then(|k| k.as_str()) == Some("reject_once"));
        assert!(reject_once.is_some());
        assert_eq!(reject_once.unwrap()["optionId"].as_str(), Some("rej-x"));
    }

    #[test]
    fn request_has_id_field() {
        let id: u64 = 42;
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {}
        });
        assert!(msg.get("id").is_some(), "request must have id field");
        assert_eq!(msg["id"].as_u64(), Some(42));
        assert_eq!(msg["jsonrpc"].as_str(), Some("2.0"));
        assert_eq!(msg["method"].as_str(), Some("initialize"));
    }

    #[test]
    fn notification_has_no_id_field() {
        // session/cancel is a notification — must NOT have an id field.
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {
                "sessionId": "sess_abc123"
            }
        });
        assert!(
            msg.get("id").is_none(),
            "notification must NOT have id field"
        );
        assert_eq!(msg["jsonrpc"].as_str(), Some("2.0"));
        assert_eq!(msg["method"].as_str(), Some("session/cancel"));
    }

    #[test]
    fn initialize_request_format() {
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 0u64,
            "method": "initialize",
            "params": {
                "protocolVersion": 2,
                "clientCapabilities": build_client_capabilities(),
                "clientInfo": {
                    "name": "buzz-acp",
                    "version": "0.1.0"
                }
            }
        });
        assert_eq!(msg["params"]["protocolVersion"].as_u64(), Some(2));
        assert_eq!(
            msg["params"]["clientInfo"]["name"].as_str(),
            Some("buzz-acp")
        );
        assert!(msg["params"]["clientCapabilities"].is_object());
        assert_eq!(
            msg["params"]["clientCapabilities"]["auth"]["terminal"].as_bool(),
            Some(true),
            "terminal auth capability must be advertised so adapters can expose terminal login methods"
        );
        assert_eq!(
            msg["params"]["clientCapabilities"]["_meta"]["goose"]["customNotifications"].as_bool(),
            Some(true),
            "goose customNotifications capability must be advertised"
        );
    }

    /// claude-agent-acp 0.112 rejects a v2 request with these params, so Claude
    /// adapters (including the Windows npm shim) get v1; everyone else keeps v2.
    #[test]
    fn initialize_speaks_v1_to_claude_adapters_only() {
        let version = |command: &str| {
            build_initialize_params(standard_adapter_kind(command))["protocolVersion"].as_u64()
        };
        assert_eq!(version("claude-agent-acp"), Some(1));
        assert_eq!(version(r"C:\npm\claude-agent-acp.cmd"), Some(1));
        assert_eq!(version("codex-acp"), Some(2));
        assert_eq!(version("goose"), Some(2));
        let claude = build_initialize_params(Some(StandardAdapterKind::Claude));
        assert_eq!(claude["clientCapabilities"], build_client_capabilities());
        assert_eq!(claude["clientInfo"]["name"].as_str(), Some("buzz-acp"));
    }

    #[test]
    fn session_new_mcp_server_has_required_fields() {
        // Schema requires name, command, args, env — all present, args/env may be empty.
        let server = McpServer {
            name: "test-mcp".into(),
            command: "/usr/local/bin/test-mcp-server".into(),
            args: vec![],
            env: vec![
                EnvVar {
                    name: "BUZZ_RELAY_URL".into(),
                    value: "ws://localhost:3000".into(),
                },
                EnvVar {
                    name: "BUZZ_PRIVATE_KEY".into(),
                    value: "nsec1abc".into(),
                },
            ],
        };
        let serialized = serde_json::to_value(&server).unwrap();
        assert_eq!(serialized["name"].as_str(), Some("test-mcp"));
        assert_eq!(
            serialized["command"].as_str(),
            Some("/usr/local/bin/test-mcp-server")
        );
        assert!(serialized["args"].is_array());
        assert_eq!(serialized["args"].as_array().unwrap().len(), 0);
        assert!(serialized["env"].is_array());
        assert_eq!(serialized["env"].as_array().unwrap().len(), 2);
        assert_eq!(
            serialized["env"][0]["name"].as_str(),
            Some("BUZZ_RELAY_URL")
        );
    }

    #[test]
    fn session_prompt_request_format() {
        let prompt_text = "[Buzz @mention]\nChannel: test\nFrom: npub1...\nMessage: hello";
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2u64,
            "method": "session/prompt",
            "params": {
                "sessionId": "sess_abc123",
                "prompt": [
                    { "type": "text", "text": prompt_text }
                ]
            }
        });
        assert_eq!(msg["method"].as_str(), Some("session/prompt"));
        let prompt = msg["params"]["prompt"].as_array().unwrap();
        assert_eq!(prompt.len(), 1);
        assert_eq!(prompt[0]["type"].as_str(), Some("text"));
        assert_eq!(prompt[0]["text"].as_str(), Some(prompt_text));
    }

    #[test]
    fn session_prompt_slash_command_two_block_format() {
        // Slash-command pass-through: bare command first, wrapped context second.
        let params = build_prompt_params(
            "sess_abc123",
            &[
                "/goal ship it",
                "[Buzz event: @mention]\nContent: @Eva /goal ship it",
            ],
        );
        let prompt = params["prompt"].as_array().unwrap();
        assert_eq!(prompt.len(), 2);
        assert_eq!(prompt[0]["type"].as_str(), Some("text"));
        assert_eq!(prompt[0]["text"].as_str(), Some("/goal ship it"));
        assert!(prompt[0]["text"].as_str().unwrap().starts_with('/'));
        assert_eq!(prompt[1]["type"].as_str(), Some("text"));
    }

    #[test]
    fn permission_response_selected_format() {
        let id: u64 = 5;
        let option_id = "opt-allow-99";
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "outcome": {
                    "outcome": "selected",
                    "optionId": option_id
                }
            }
        });
        assert_eq!(response["id"].as_u64(), Some(5));
        assert_eq!(
            response["result"]["outcome"]["outcome"].as_str(),
            Some("selected")
        );
        assert_eq!(
            response["result"]["outcome"]["optionId"].as_str(),
            Some("opt-allow-99")
        );
    }

    #[test]
    fn permission_response_cancelled_format() {
        let id: u64 = 5;
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "outcome": {
                    "outcome": "cancelled"
                }
            }
        });
        assert_eq!(
            response["result"]["outcome"]["outcome"].as_str(),
            Some("cancelled")
        );
        // cancelled outcome has no optionId
        assert!(response["result"]["outcome"].get("optionId").is_none());
    }

    #[test]
    fn session_cancel_notification_has_session_id_in_params() {
        let session_id = "sess_xyz789";
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {
                "sessionId": session_id
            }
        });
        // Must have no id (notification)
        assert!(msg.get("id").is_none());
        // Must have sessionId in params
        assert_eq!(msg["params"]["sessionId"].as_str(), Some("sess_xyz789"));
    }

    #[test]
    fn permission_request_with_string_id() {
        // Verify that permission response uses the same ID type as the request.
        // JSON-RPC 2.0 permits string IDs from the agent.
        let string_id = serde_json::json!("perm-req-001");
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": string_id,
            "result": {
                "outcome": { "outcome": "selected", "optionId": "allow-once" }
            }
        });
        assert_eq!(response["id"], "perm-req-001");
        assert!(response["id"].is_string());
    }

    #[test]
    fn id_comparison_works_for_numeric_and_string() {
        // Verify json!(expected_id) comparison logic used in read_until_response.
        let expected_id: u64 = 3;
        let numeric_response_id = serde_json::json!(3u64);
        let string_response_id = serde_json::json!("3");

        // Numeric matches
        assert_eq!(numeric_response_id, serde_json::json!(expected_id));
        // String does NOT match numeric (correct — different types)
        assert_ne!(string_response_id, serde_json::json!(expected_id));
    }

    #[test]
    fn permission_cancelled_response_preserves_id_type() {
        // String ID from agent should be echoed back as string in cancelled response.
        let string_id = serde_json::json!("req-abc");
        let cancelled = serde_json::json!({
            "jsonrpc": "2.0",
            "id": string_id.clone(),
            "result": { "outcome": { "outcome": "cancelled" } }
        });
        assert_eq!(cancelled["id"], string_id);
        assert!(cancelled["id"].is_string());

        // Numeric ID from agent should be echoed back as numeric.
        let numeric_id = serde_json::json!(42u64);
        let cancelled_numeric = serde_json::json!({
            "jsonrpc": "2.0",
            "id": numeric_id.clone(),
            "result": { "outcome": { "outcome": "cancelled" } }
        });
        assert_eq!(cancelled_numeric["id"], numeric_id);
        assert!(cancelled_numeric["id"].is_number());
    }

    #[test]
    fn extract_model_config_options_finds_model_category() {
        let result = serde_json::json!({
            "sessionId": "sess-1",
            "configOptions": [
                {
                    "configId": "model",
                    "category": "model",
                    "name": "Model",
                    "options": [
                        { "value": "claude-sonnet-4-20250514", "name": "Claude Sonnet 4" },
                        { "value": "claude-opus-4-20250514", "name": "Claude Opus 4" }
                    ]
                },
                {
                    "configId": "theme",
                    "category": "appearance",
                    "name": "Theme",
                    "options": [{ "value": "dark", "name": "Dark" }]
                }
            ]
        });
        let opts = super::extract_model_config_options(&result);
        assert_eq!(opts.len(), 1);
        assert_eq!(opts[0]["configId"].as_str(), Some("model"));
    }

    #[test]
    fn extract_model_config_options_empty_when_no_config_options() {
        let result = serde_json::json!({ "sessionId": "sess-1" });
        assert!(super::extract_model_config_options(&result).is_empty());
    }

    #[test]
    fn extract_model_config_options_empty_when_no_model_category() {
        let result = serde_json::json!({
            "configOptions": [
                { "configId": "theme", "category": "appearance" }
            ]
        });
        assert!(super::extract_model_config_options(&result).is_empty());
    }

    #[test]
    fn extract_model_state_returns_models_object() {
        let result = serde_json::json!({
            "sessionId": "sess-1",
            "models": {
                "currentModelId": "gpt-5",
                "availableModels": [
                    { "modelId": "gpt-5", "name": "GPT-5" },
                    { "modelId": "o3-pro", "name": "o3 Pro" }
                ]
            }
        });
        let ms = super::extract_model_state(&result).expect("should have models");
        assert_eq!(ms["currentModelId"].as_str(), Some("gpt-5"));
        assert_eq!(ms["availableModels"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn extract_model_state_none_when_absent() {
        let result = serde_json::json!({ "sessionId": "sess-1" });
        assert!(super::extract_model_state(&result).is_none());
    }

    #[test]
    fn extract_thought_level_config_id_finds_config_id() {
        let result = serde_json::json!({
            "sessionId": "sess-1",
            "configOptions": [
                { "configId": "model", "category": "model" },
                {
                    "configId": "effort",
                    "category": "thought_level",
                    "options": [{ "value": "high" }, { "value": "low" }]
                }
            ]
        });
        assert_eq!(
            super::extract_thought_level_config_id(&result).as_deref(),
            Some("effort")
        );
    }

    #[test]
    fn extract_thought_level_config_id_falls_back_to_id_key() {
        let result = serde_json::json!({
            "configOptions": [
                { "id": "effort", "category": "thought_level" }
            ]
        });
        assert_eq!(
            super::extract_thought_level_config_id(&result).as_deref(),
            Some("effort")
        );
    }

    #[test]
    fn extract_thought_level_config_id_none_without_category() {
        let result = serde_json::json!({
            "configOptions": [
                { "configId": "model", "category": "model" }
            ]
        });
        assert!(super::extract_thought_level_config_id(&result).is_none());
    }

    #[test]
    fn extract_thought_level_config_id_none_without_config_options() {
        let result = serde_json::json!({ "sessionId": "sess-1" });
        assert!(super::extract_thought_level_config_id(&result).is_none());
    }

    #[test]
    fn resolve_prefers_stable_over_unstable() {
        let result = serde_json::json!({
            "configOptions": [{
                "configId": "model",
                "category": "model",
                "options": [
                    { "value": "claude-sonnet-4-20250514", "name": "Sonnet 4" }
                ]
            }],
            "models": {
                "currentModelId": "claude-sonnet-4-20250514",
                "availableModels": [
                    { "modelId": "claude-sonnet-4-20250514", "name": "Sonnet 4" }
                ]
            }
        });
        let method = super::resolve_model_switch_method(&result, "claude-sonnet-4-20250514");
        assert_eq!(
            method,
            Some(super::ModelSwitchMethod::ConfigOption {
                config_id: "model".to_string(),
                option_value: "claude-sonnet-4-20250514".to_string(),
            })
        );
    }

    #[test]
    fn resolve_accepts_id_keyed_config_options() {
        // claude-agent-acp (observed on v0.61.0) keys config options with
        // `id` instead of the spec's `configId`. Payload mirrors its real
        // `session/new` response.
        let result = serde_json::json!({
            "configOptions": [{
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": "default",
                "options": [
                    { "value": "default", "name": "Default" },
                    { "value": "opus[1m]", "name": "Opus" },
                    { "value": "sonnet", "name": "Sonnet" }
                ]
            }],
            "models": null
        });
        let method = super::resolve_model_switch_method(&result, "opus[1m]");
        assert_eq!(
            method,
            Some(super::ModelSwitchMethod::ConfigOption {
                config_id: "model".to_string(),
                option_value: "opus[1m]".to_string(),
            })
        );
    }

    #[test]
    fn resolve_falls_back_to_unstable() {
        let result = serde_json::json!({
            "models": {
                "currentModelId": "gpt-5",
                "availableModels": [
                    { "modelId": "gpt-5", "name": "GPT-5" },
                    { "modelId": "o3-pro", "name": "o3 Pro" }
                ]
            }
        });
        let method = super::resolve_model_switch_method(&result, "o3-pro");
        assert_eq!(
            method,
            Some(super::ModelSwitchMethod::SetModel {
                model_id: "o3-pro".to_string(),
            })
        );
    }

    #[test]
    fn resolve_returns_none_when_no_match() {
        let result = serde_json::json!({
            "configOptions": [{
                "configId": "model",
                "category": "model",
                "options": [{ "value": "claude-sonnet-4-20250514" }]
            }],
            "models": {
                "availableModels": [{ "modelId": "gpt-5" }]
            }
        });
        assert!(super::resolve_model_switch_method(&result, "nonexistent-model").is_none());
    }

    #[test]
    fn resolve_returns_none_when_no_model_info() {
        let result = serde_json::json!({ "sessionId": "sess-1" });
        assert!(super::resolve_model_switch_method(&result, "anything").is_none());
    }

    #[test]
    fn resolve_handles_multiple_config_options() {
        // Agent could have multiple configOptions with category "model"
        // (unlikely but defensive).
        let result = serde_json::json!({
            "configOptions": [
                {
                    "configId": "primary-model",
                    "category": "model",
                    "options": [{ "value": "model-a" }]
                },
                {
                    "configId": "fallback-model",
                    "category": "model",
                    "options": [{ "value": "model-b" }]
                }
            ]
        });
        let method = super::resolve_model_switch_method(&result, "model-b");
        assert_eq!(
            method,
            Some(super::ModelSwitchMethod::ConfigOption {
                config_id: "fallback-model".to_string(),
                option_value: "model-b".to_string(),
            })
        );
    }

    // ── model_in_catalog tests ────────────────────────────────────────────

    #[test]
    fn model_in_catalog_true_when_in_config_options() {
        let config_options = vec![serde_json::json!({
            "configId": "model",
            "category": "model",
            "options": [
                { "value": "claude-sonnet-4-20250514" },
                { "value": "claude-opus-4-20250514" }
            ]
        })];
        assert!(super::model_in_catalog(
            &config_options,
            None,
            "claude-opus-4-20250514"
        ));
    }

    #[test]
    fn model_in_catalog_true_when_in_available_models() {
        let available = serde_json::json!({
            "currentModelId": "gpt-5",
            "availableModels": [
                { "modelId": "gpt-5" },
                { "modelId": "o3-pro" }
            ]
        });
        assert!(super::model_in_catalog(&[], Some(&available), "o3-pro"));
    }

    #[test]
    fn model_in_catalog_false_when_absent_from_both_halves() {
        let config_options = vec![serde_json::json!({
            "configId": "model",
            "options": [{ "value": "claude-sonnet-4-20250514" }]
        })];
        let available = serde_json::json!({
            "availableModels": [{ "modelId": "gpt-5" }]
        });
        assert!(!super::model_in_catalog(
            &config_options,
            Some(&available),
            "nonexistent-model"
        ));
    }

    #[test]
    fn model_in_catalog_false_when_both_halves_empty() {
        assert!(!super::model_in_catalog(&[], None, "anything"));
    }

    // ── Error variant display ─────────────────────────────────────────────

    #[test]
    fn idle_timeout_error_includes_duration() {
        let err = AcpError::IdleTimeout(std::time::Duration::from_secs(320));
        let msg = err.to_string();
        assert!(
            msg.contains("320"),
            "IdleTimeout display should include duration: {msg}"
        );
    }

    #[test]
    fn hard_timeout_error_display() {
        let err = AcpError::HardTimeout {
            silence: std::time::Duration::from_secs(120),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("Hard turn timeout"),
            "HardTimeout display: {msg}"
        );
    }

    /// Spawn `script` under bash and return once it is running.
    ///
    /// Process startup can take hundreds of milliseconds on a loaded host,
    /// which would otherwise eat into the idle and timing windows the tests
    /// measure. The script prints a ready line first, consumed here, so each
    /// test's clock starts only after the child is actually executing.
    async fn spawn_script(script: &str) -> AcpClient {
        const READY: &str = "buzz-acp-test-script-ready";
        let mut client = AcpClient::spawn(
            "bash",
            &["-c".into(), format!("echo {READY}; {script}")],
            &[],
            false,
        )
        .await
        .expect("failed to spawn test script");
        let ready = tokio::time::timeout(std::time::Duration::from_secs(10), client.reader.next())
            .await
            .expect("test script should start within 10s");
        assert!(
            matches!(&ready, Some(Ok(line)) if line == READY),
            "expected ready line, got {ready:?}"
        );
        client
    }

    #[cfg(unix)]
    async fn spawn_named_script(name: &str, script: &str) -> (AcpClient, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "buzz-acp-{name}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("create temp adapter dir");
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/usr/bin/env bash\n{script}\n"))
            .expect("write fake adapter");
        let mut permissions = std::fs::metadata(&path)
            .expect("adapter metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).expect("chmod fake adapter");
        let client = AcpClient::spawn(path.to_str().expect("utf8 path"), &[], &[], false)
            .await
            .expect("spawn named fake adapter");
        (client, dir)
    }

    /// Spawn a probe script whose file name carries a runtime identity (e.g.
    /// `hermes-acp`) and return the value of `var` as the child observed it.
    /// `<unset>` means the child did not receive the var.
    #[cfg(unix)]
    async fn spawn_named_and_read_child_env(
        file_name: &str,
        var: &str,
        extra_env: &[(String, String)],
    ) -> String {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("buzz-acp-env-probe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create env probe dir");
        let path = dir.join(file_name);
        std::fs::write(
            &path,
            format!("#!/bin/sh\nprintf '%s\\n' \"${{{var}:-<unset>}}\"\n"),
        )
        .expect("write env probe script");
        let mut permissions = std::fs::metadata(&path).expect("stat probe").permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&path, permissions).expect("chmod probe");

        let mut client = AcpClient::spawn(
            path.to_str().expect("probe path is UTF-8"),
            &[],
            extra_env,
            false,
        )
        .await
        .expect("spawn env probe script");
        let observed = client
            .reader
            .next()
            .await
            .unwrap_or_else(|| panic!("child produced no output for {var}"))
            .expect("child stdout was not readable");
        client.shutdown().await;
        std::fs::remove_dir_all(&dir).expect("remove env probe dir");
        observed
    }

    /// Buzz-owned Hermes processes get the configured-MCP isolation default,
    /// and an explicit persona entry still overrides it (defaults are applied
    /// before `extra_env`, so the later `Command::env` write wins).
    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_applies_runtime_env_defaults_with_extra_env_precedence() {
        const VAR: &str = "HERMES_ACP_SKIP_CONFIGURED_MCP";
        if std::env::var_os(VAR).is_some() {
            // Inherited parent values win over both layers; the default and
            // override behavior below is unobservable in such an environment.
            return;
        }

        assert_eq!(
            spawn_named_and_read_child_env("hermes-acp", VAR, &[]).await,
            "1",
            "Hermes spawns must default {VAR}=1"
        );
        assert_eq!(
            spawn_named_and_read_child_env("hermes-acp", VAR, &[(VAR.into(), "0".into())]).await,
            "0",
            "an explicit extra_env entry must override the runtime default"
        );
        assert_eq!(
            spawn_named_and_read_child_env("other-agent", VAR, &[]).await,
            "<unset>",
            "non-Hermes spawns must not receive Hermes defaults"
        );
    }

    /// The launch `login` gives a real child, as the child sees `var`. It says
    /// only set or unset, so a failure cannot print a value.
    async fn child_sees(
        var: &str,
        persona: &[(String, String)],
        login: Result<Vec<(String, String)>, String>,
    ) -> String {
        let (shell, flag, show) = if cfg!(windows) {
            let cmd = format!("if defined {var} (echo set) else (echo unset)");
            ("cmd", "/c", cmd)
        } else {
            let sh = format!("[ \"${{{var}+x}}\" ] && echo set || echo unset");
            ("sh", "-c", sh)
        };
        let args = [flag.to_string(), show];
        let mut client = AcpClient::spawn_with_env(shell, &args, persona, false, &login)
            .await
            .expect("spawn");
        let seen = client.reader.next().await.expect("a line").expect("read");
        client.shutdown().await;
        seen.trim().to_string()
    }

    /// A folder login's child has no token, even one the persona (or the PC)
    /// would hand it. The agent's own token and a `dpapi:` login keep theirs.
    #[tokio::test]
    async fn the_real_spawn_gives_each_kind_of_login_its_token() {
        const TOKEN: &str = "CLAUDE_CODE_OAUTH_TOKEN";
        let persona = [(TOKEN.to_string(), "from-persona".to_string())];
        let own = Ok(Vec::new());
        assert_eq!(child_sees(TOKEN, &persona, own).await, "set", "env entry");
        let file = Ok(vec![(TOKEN.to_string(), "from-file".to_string())]);
        assert_eq!(child_sees(TOKEN, &[], file).await, "set", "dpapi entry");
        let folder = Ok(vec![("CLAUDE_CONFIG_DIR".into(), "/logins/one".into())]);
        assert_eq!(child_sees(TOKEN, &persona, folder).await, "unset", "folder");
    }

    /// The pool string says where the primary's token file is, so the agent's
    /// tool shell is not handed it.
    #[tokio::test]
    async fn the_real_spawn_keeps_the_pool_string_from_the_agent() {
        let var = crate::factory::ACCOUNT_POOL_ENV;
        let persona = [(var.to_string(), "primary=dpapi:C:/x".to_string())];
        assert_eq!(child_sees(var, &persona, Ok(Vec::new())).await, "unset");
    }

    /// With no login left nothing starts, not even on the agent's own
    /// environment, which is what a loose refusal would fall through to.
    #[tokio::test]
    async fn no_login_left_starts_nothing() {
        let (shell, flag, show) = if cfg!(windows) {
            ("cmd", "/c", "echo started")
        } else {
            ("sh", "-c", "echo started")
        };
        let args = [flag.to_string(), show.to_string()];
        let dead = Err("login primary: dead".to_string());
        let refused = AcpClient::spawn_with_env(shell, &args, &[], false, &dead).await;
        assert!(
            matches!(&refused, Err(AcpError::Protocol(why)) if why.contains("login primary: dead")),
            "nothing may start with no login left"
        );
    }

    #[tokio::test]
    async fn idle_timeout_fires_on_silent_process() {
        let mut client = spawn_script("sleep 10").await;
        let max_dur = std::time::Duration::from_secs(30);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let result = client
            .read_until_response_with_idle_timeout(
                "test",
                999,
                std::time::Duration::from_millis(100),
                hard_deadline,
                max_dur,
            )
            .await;
        assert!(
            matches!(result, Err(AcpError::IdleTimeout(_))),
            "expected IdleTimeout, got {result:?}"
        );
    }

    #[tokio::test]
    async fn hard_timeout_fires_when_deadline_is_immediate() {
        let mut client = spawn_script("while true; do echo 'noise'; sleep 0.01; done").await;
        let max_dur = std::time::Duration::from_millis(1);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let result = client
            .read_until_response_with_idle_timeout(
                "test",
                999,
                std::time::Duration::from_secs(60),
                hard_deadline,
                max_dur,
            )
            .await;
        assert!(
            matches!(result, Err(AcpError::HardTimeout { .. })),
            "expected HardTimeout, got {result:?}"
        );
    }

    /// `cancel_with_cleanup_grace`'s bounded drain deadline must map to
    /// [`AcpError::CancelDrainTimeout`], never [`AcpError::HardTimeout`] —
    /// the two share an underlying deadline mechanism but must not share
    /// classification, since callers dead-letter a real `HardTimeout` and
    /// must not dead-letter a drain that simply ran past its grace window.
    #[tokio::test]
    async fn cancel_with_cleanup_grace_maps_expiry_to_cancel_drain_timeout() {
        // Agent ignores `session/cancel` on stdin and keeps producing noise
        // forever — never drains within the grace window.
        let mut client = spawn_script("while true; do echo 'noise'; sleep 0.01; done").await;
        client.last_prompt_id = Some(999);
        let grace = std::time::Duration::from_millis(200);
        let result = client
            .cancel_with_cleanup_grace("test-session", grace)
            .await;
        assert!(
            matches!(result, Err(AcpError::CancelDrainTimeout(g)) if g == grace),
            "expected CancelDrainTimeout({grace:?}), got {result:?}"
        );
    }

    #[tokio::test]
    async fn idle_resets_on_stdout_activity() {
        assert_activity_resets_idle(serde_json::json!({
            "sessionUpdate": "agent_thought_chunk", "content": { "text": "thinking" }
        }))
        .await;
    }

    /// Exercise the real stdout reader with a paused clock. Advance only after
    /// each notification is observed, so OS scheduling cannot consume the idle
    /// window. Each update must extend the deadline; silence must still expire.
    async fn assert_activity_resets_idle(update: serde_json::Value) {
        use tokio::io::AsyncWriteExt;

        let mut client =
            spawn_script(r#"while IFS= read -r line; do printf '%s\n' "$line"; done"#).await;
        let mut stdin = client.stdin.take().expect("test stdin");
        // Raw wire payload copies must be lazy when observation is disabled.
        client.observe_with("acp_read", || panic!("disabled observer copied payload"));
        let observer = ObserverHandle::in_process();
        let mut events = observer.subscribe();
        client.set_observer(Some(observer), 0);
        // Prevent Tokio from auto-advancing while waiting for real pipe I/O.
        let clock_guard = tokio::spawn(async {
            loop {
                tokio::task::yield_now().await;
            }
        });
        tokio::time::pause();
        let idle = std::time::Duration::from_secs(1);
        let hard = std::time::Duration::from_secs(10);
        let hard_deadline = tokio::time::Instant::now() + hard;
        let mut frame = serde_json::json!({
            "jsonrpc": "2.0", "method": "session/update", "params": { "update": update }
        })
        .to_string();
        frame.push('\n');
        {
            let read = client.read_until_response_with_idle_timeout(
                "test",
                999,
                idle,
                hard_deadline,
                hard,
            );
            tokio::pin!(read);
            assert!(futures_util::poll!(&mut read).is_pending());
            for _ in 0..3 {
                tokio::time::advance(std::time::Duration::from_millis(750)).await;
                stdin
                    .write_all(frame.as_bytes())
                    .await
                    .expect("write activity");
                let watchdog = std::time::Instant::now() + std::time::Duration::from_secs(10);
                loop {
                    assert!(
                        futures_util::poll!(&mut read).is_pending(),
                        "activity must extend the idle deadline"
                    );
                    if let Ok(event) = events.try_recv() {
                        assert_eq!(event.kind, "acp_read");
                        assert_eq!(
                            event.payload,
                            serde_json::from_str::<serde_json::Value>(&frame).unwrap()
                        );
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < watchdog,
                        "activity was not read from the pipe"
                    );
                    tokio::task::yield_now().await;
                }
            }
            tokio::time::advance(idle - std::time::Duration::from_millis(1)).await;
            assert!(
                futures_util::poll!(&mut read).is_pending(),
                "the last activity must reset the full idle window"
            );
            tokio::time::advance(std::time::Duration::from_millis(1)).await;
            // Pipe I/O is done. Let Tokio drive the timer wheel, whose wakeup
            // can round the deadline up to the next millisecond.
            clock_guard.abort();
            assert!(matches!(read.await, Err(AcpError::IdleTimeout(duration)) if duration == idle));
        }
        tokio::time::resume();
        client.shutdown().await;
    }

    #[tokio::test]
    async fn response_returned_when_matching_id_arrives() {
        let mut client =
            spawn_script(r#"echo '{"jsonrpc":"2.0","id":42,"result":{"stopReason":"end_turn"}}'"#)
                .await;
        let max_dur = std::time::Duration::from_secs(5);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let result = client
            .read_until_response_with_idle_timeout(
                "test",
                42,
                std::time::Duration::from_secs(2),
                hard_deadline,
                max_dur,
            )
            .await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap()["stopReason"].as_str(), Some("end_turn"));
    }

    #[tokio::test]
    async fn agent_exit_detected_as_eof() {
        let mut client = spawn_script("exit 0").await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let max_dur = std::time::Duration::from_secs(5);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let result = client
            .read_until_response_with_idle_timeout(
                "test",
                999,
                std::time::Duration::from_secs(2),
                hard_deadline,
                max_dur,
            )
            .await;
        assert!(matches!(result, Err(AcpError::AgentExited)));
    }

    /// A message with both `id` and `method` is an agent-initiated request,
    /// not a response. The response matcher must not consume it even if the
    /// id happens to match the expected value.
    #[tokio::test]
    async fn agent_request_with_matching_id_not_consumed_as_response() {
        // The script sends an agent-initiated request (has both id and method)
        // whose id matches what we're waiting for (0), then sends the real
        // response. The request should be dispatched (triggering -32601 since
        // "test/method" is unknown), and the real response should be returned.
        let script = r#"
            echo '{"jsonrpc":"2.0","id":0,"method":"test/method","params":{}}'
            read -t 2 _reply
            echo '{"jsonrpc":"2.0","id":0,"result":{"ok":true}}'
            sleep 1
        "#;
        let mut client = spawn_script(script).await;
        let max_dur = std::time::Duration::from_secs(5);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let result = client
            .read_until_response_with_idle_timeout(
                "test",
                0,
                std::time::Duration::from_secs(3),
                hard_deadline,
                max_dur,
            )
            .await;
        assert!(result.is_ok(), "expected Ok response, got {result:?}");
        assert_eq!(result.unwrap()["ok"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn idle_fires_before_hard_when_idle_is_shorter() {
        let mut client = spawn_script("sleep 10").await;
        let idle = std::time::Duration::from_millis(100);
        let max_dur = std::time::Duration::from_secs(10);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let result = client
            .read_until_response_with_idle_timeout("test", 999, idle, hard_deadline, max_dur)
            .await;
        assert!(
            matches!(result, Err(AcpError::IdleTimeout(_))),
            "idle should fire before hard when idle << hard, got {result:?}"
        );
    }

    /// Hard-deadline starvation regression (Max's review gate, Eva's required test).
    ///
    /// When the read-loop became a `tokio::select!` with `biased; reader →
    /// steer → sleep_until`, a continuously-ready reader arm could win every
    /// poll and starve the timer arm — silently defeating the hard-deadline
    /// guarantee. The fix is a pre-select deadline check at the top of every
    /// loop iteration; this test pins that behavior.
    ///
    /// Setup: agent emits a **gapless** stream of valid JSON `session/update`
    /// notifications (no `sleep` between lines) so the reader arm is
    /// continuously ready. Each line is valid JSON, so it resets the idle
    /// clock — and we set idle ≫ hard so idle cannot fire first. With
    /// `biased; reader → steer → sleep_until`, the reader arm would win
    /// every poll and `sleep_until` would never be reached. Only the
    /// pre-select deadline check at the top of the loop can stop us.
    ///
    /// Without the pre-select check, this test hangs against the infinite
    /// bash subprocess until the test harness's own outer timeout, and the
    /// returned error would never be `HardTimeout`.
    #[tokio::test]
    async fn hard_deadline_fires_under_continuous_valid_json_stream() {
        // Truly infinite, gapless stream of valid JSON. No `sleep` between
        // echoes — the reader arm is continuously ready, which is the
        // exact starvation scenario the pre-select check guards against.
        // `while :; do echo ...; done` (not a fixed-count `for`) so the
        // subprocess never naturally exits before the hard deadline,
        // regardless of how fast the host drains bash output. Without
        // this, fast hardware drains a bounded loop in < hard_deadline
        // and the reader hits EOF (`AgentExited`) before the timer fires,
        // masking whether the pre-select check actually works.
        let mut client = spawn_script(
            r#"while :; do echo '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"x"}}}}'; done"#,
        )
        .await;
        let hard = std::time::Duration::from_millis(300);
        let hard_deadline = tokio::time::Instant::now() + hard;
        let idle = std::time::Duration::from_secs(60); // idle ≫ hard
        let start = std::time::Instant::now();
        let result = client
            .read_until_response_with_idle_timeout("test", 999, idle, hard_deadline, hard)
            .await;
        let elapsed = start.elapsed();
        assert!(
            matches!(result, Err(AcpError::HardTimeout { .. })),
            "expected HardTimeout under gapless valid-JSON stream, got {result:?} (elapsed {elapsed:?})"
        );
        // Must fire close to the hard deadline, not late. Without the
        // pre-select check the reader arm starves sleep_until and elapsed
        // tracks the bash subprocess lifetime instead.
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "HardTimeout fired late ({elapsed:?}); reader arm may be starving sleep_until"
        );
    }

    /// Same as `agent_request_with_matching_id_not_consumed_as_response` but
    /// exercises the non-idle `read_until_response` path (via `send_request`).
    #[tokio::test]
    async fn agent_request_not_consumed_via_send_request() {
        // Script: wait for the initialize request, reply, then send an
        // agent-initiated request with id=1 (matching the next send_request id),
        // wait for the -32601 error reply, then send the real response.
        let script = r#"
            read -t 2 _init
            echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
            read -t 2 _req
            echo '{"jsonrpc":"2.0","id":1,"method":"test/unknown","params":{}}'
            read -t 2 _err_reply
            echo '{"jsonrpc":"2.0","id":1,"result":{"worked":true}}'
            sleep 1
        "#;
        let mut client = spawn_script(script).await;
        // initialize consumes id=0
        let _init = client
            .initialize()
            .await
            .expect("initialize should succeed");
        // send_request uses id=1 — the agent's request with id=1 and method
        // must not be consumed as the response.
        let result = client
            .send_request("test/echo", serde_json::json!({}))
            .await;
        assert!(result.is_ok(), "expected Ok, got {result:?}");
        assert_eq!(result.unwrap()["worked"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn keepalive_resets_idle_past_deadline() {
        assert_activity_resets_idle(serde_json::json!({ "sessionUpdate": "keepalive" })).await;
    }

    #[tokio::test]
    async fn tool_call_resets_idle_then_silence_times_out() {
        // A tool_call session/update resets the idle timer (belt-and-suspenders path),
        // then silence causes idle timeout. This proves the reset works for tool_call
        // specifically — not just via the general valid-JSON reset at line 839.
        //
        // The script emits a tool_call, waits 80ms (under the 200ms idle), then goes
        // silent. If the tool_call reset didn't fire, idle would fire at 200ms from
        // start. With the reset, idle fires at 80ms + 200ms = ~280ms from start.
        let mut client = spawn_script(
            r#"echo '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","title":"long_running","kind":"shell"}}}'; sleep 0.08; sleep 10"#,
        )
        .await;
        let max_dur = std::time::Duration::from_secs(10);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let start = std::time::Instant::now();
        let result = client
            .read_until_response_with_idle_timeout(
                "test",
                999,
                std::time::Duration::from_millis(200),
                hard_deadline,
                max_dur,
            )
            .await;
        let elapsed = start.elapsed();
        // The tool_call arrives near-instantly and resets idle.
        // Then 80ms of silence, then idle fires at ~280ms from start.
        // Must be > 200ms (proves the reset happened after the tool_call).
        assert!(
            elapsed >= std::time::Duration::from_millis(200),
            "tool_call should reset idle; elapsed only {elapsed:?}"
        );
        assert!(elapsed < std::time::Duration::from_secs(2));
        assert!(
            matches!(result, Err(AcpError::IdleTimeout(_))),
            "expected IdleTimeout after silence, got {result:?}"
        );
    }

    #[tokio::test]
    async fn session_new_full_includes_system_prompt_when_some() {
        // Script: respond to initialize, then echo back the session/new request.
        let script = r#"
            read -t 2 _init
            echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
            read -t 2 REQ
            echo '{"jsonrpc":"2.0","id":1,"result":{"sessionId":"ses_test","_receivedRequest":'"$REQ"'}}'
            sleep 1
        "#;
        let mut client = spawn_script(script).await;
        client
            .initialize()
            .await
            .expect("initialize should succeed");

        let resp = client
            .session_new_full(
                "/tmp",
                vec![],
                Some(SystemPromptTransport::Field("Custom system prompt")),
                None,
            )
            .await
            .expect("session_new_full should succeed");

        assert_eq!(resp.session_id, "ses_test");
        let received = &resp.raw["_receivedRequest"];
        assert_eq!(
            received["params"]["systemPrompt"].as_str(),
            Some("Custom system prompt"),
            "systemPrompt should be included in params when Some"
        );
    }

    #[tokio::test]
    async fn goose_system_prompt_request_uses_set_contract() {
        let script = r#"
            read -t 2 REQ
            echo '{"jsonrpc":"2.0","id":0,"result":{"_receivedRequest":'"$REQ"'}}'
            sleep 1
        "#;
        let mut client = spawn_script(script).await;
        let result = client
            .session_set_goose_system_prompt("ses_goose", "Be terse")
            .await
            .expect("custom request succeeds");
        let received = &result["_receivedRequest"];
        assert_eq!(
            received["method"],
            "_goose/unstable/session/system-prompt/set"
        );
        assert_eq!(received["params"]["sessionId"], "ses_goose");
        assert_eq!(received["params"]["mode"], "set");
        assert_eq!(received["params"]["key"], "buzz");
        assert_eq!(received["params"]["text"], "Be terse");
    }

    #[tokio::test]
    async fn goose_system_prompt_preserves_method_not_found_for_fallback() {
        let script = r#"
            read -t 2 _REQ
            echo '{"jsonrpc":"2.0","id":0,"error":{"code":-32601,"message":"Method not found"}}'
            sleep 1
        "#;
        let mut client = spawn_script(script).await;
        assert!(matches!(
            client
                .session_set_goose_system_prompt("ses_goose", "Be terse")
                .await,
            Err(AcpError::AgentError { code: -32601, .. })
        ));
    }

    #[tokio::test]
    async fn goose_system_prompt_preserves_invalid_params_as_error() {
        let script = r#"
            read -t 2 _REQ
            echo '{"jsonrpc":"2.0","id":0,"error":{"code":-32602,"message":"Invalid params"}}'
            sleep 1
        "#;
        let mut client = spawn_script(script).await;
        assert!(matches!(
            client
                .session_set_goose_system_prompt("ses_goose", "Be terse")
                .await,
            Err(AcpError::AgentError { code: -32602, .. })
        ));
    }

    #[tokio::test]
    async fn session_new_full_omits_system_prompt_when_none() {
        // When system_prompt is None, the field should not appear in params.
        let script = r#"
            read -t 2 _init
            echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
            read -t 2 REQ
            echo '{"jsonrpc":"2.0","id":1,"result":{"sessionId":"ses_test","_receivedRequest":'"$REQ"'}}'
            sleep 1
        "#;
        let mut client = spawn_script(script).await;
        client
            .initialize()
            .await
            .expect("initialize should succeed");

        let resp = client
            .session_new_full("/tmp", vec![], None, None)
            .await
            .expect("session_new_full should succeed");

        assert_eq!(resp.session_id, "ses_test");
        let received = &resp.raw["_receivedRequest"];
        assert!(
            received["params"]["systemPrompt"].is_null(),
            "systemPrompt should NOT be in params when value is None"
        );
    }

    #[tokio::test]
    async fn session_new_full_sends_session_title_in_meta_when_some() {
        let script = r#"
            read -t 2 _init
            echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
            read -t 2 REQ
            echo '{"jsonrpc":"2.0","id":1,"result":{"sessionId":"ses_test","_receivedRequest":'"$REQ"'}}'
            sleep 1
        "#;
        let mut client = spawn_script(script).await;
        client
            .initialize()
            .await
            .expect("initialize should succeed");

        let resp = client
            .session_new_full("/tmp", vec![], None, Some("Fizz · #buzz-dev"))
            .await
            .expect("session_new_full should succeed");

        let received = &resp.raw["_receivedRequest"];
        assert_eq!(
            received["params"]["_meta"]["sessionTitle"].as_str(),
            Some("Fizz · #buzz-dev"),
            "title should ride in _meta.sessionTitle, out of band from the prompt"
        );
    }

    #[tokio::test]
    async fn session_new_full_omits_meta_when_session_title_none() {
        let script = r#"
            read -t 2 _init
            echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
            read -t 2 REQ
            echo '{"jsonrpc":"2.0","id":1,"result":{"sessionId":"ses_test","_receivedRequest":'"$REQ"'}}'
            sleep 1
        "#;
        let mut client = spawn_script(script).await;
        client
            .initialize()
            .await
            .expect("initialize should succeed");

        let resp = client
            .session_new_full("/tmp", vec![], None, None)
            .await
            .expect("session_new_full should succeed");

        let received = &resp.raw["_receivedRequest"];
        assert!(
            received["params"].get("_meta").is_none(),
            "_meta should be absent entirely, not an empty object or null"
        );
    }

    #[test]
    fn claude_version_gate_admits_only_cli_with_thinking_display() {
        let accepts = |out: &str| {
            parse_claude_version(out).is_some_and(|v| v >= CLAUDE_THINKING_DISPLAY_MIN_VERSION)
        };
        assert!(!accepts("2.1.92 (Claude Code)"), "below the minimum");
        assert!(!accepts("1.0.100 (Claude Code)"), "older major");
        assert!(accepts("2.1.94 (Claude Code)"), "exactly the minimum");
        assert!(accepts("2.1.284 (Claude Code)"), "newer");
        assert!(accepts("3.0.0"), "newer major");
        assert!(!accepts(""), "empty output");
        assert!(!accepts("error: unknown"), "unparseable output");
        assert!(!accepts("2.1.284.garbage"), "trailing junk");
        assert!(!accepts("2.1.+284"), "sign in a component");
    }

    #[tokio::test]
    async fn claude_thinking_display_check_fails_closed_without_readable_cli() {
        let mut cmd = tokio::process::Command::new("true");
        cmd.env("CLAUDE_CODE_EXECUTABLE", "/nonexistent/claude");
        assert!(!claude_cli_accepts_thinking_display(&cmd).await);
        cmd.env("CLAUDE_CODE_EXECUTABLE", "");
        assert!(!claude_cli_accepts_thinking_display(&cmd).await);
    }

    /// The Windows half of the same promise. There is no process group to
    /// signal here, and the CLI is reached through a `.cmd` shim, so
    /// `start_kill` would kill the shim and leave its children running —
    /// once per hang, forever, now that the sign-in check runs this every
    /// 15 minutes for every login.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_probe_timeout_kills_the_whole_tree_on_windows() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let started = dir.path().join("started.txt");
        let alive = dir.path().join("alive.txt");

        // A grandchild that says it started, waits ~5s, then says it is
        // still alive — which it must never get to do.
        let grandchild = dir.path().join("grandchild.cmd");
        std::fs::write(
            &grandchild,
            format!(
                "@echo off
echo started > \"{}\"
ping -n 6 127.0.0.1 > nul
echo                  alive > \"{}\"
",
                started.display(),
                alive.display()
            ),
        )
        .unwrap();
        // A launcher that starts it and then hangs, like a shim whose node
        // child is the thing actually doing the work.
        let launcher = dir.path().join("hangs.cmd");
        std::fs::write(
            &launcher,
            format!(
                "@echo off
start \"\" /b \"{}\"
ping -n 120 127.0.0.1 > nul
",
                grandchild.display()
            ),
        )
        .unwrap();

        let mut cmd = tokio::process::Command::new(&launcher);
        let out = super::probe_stdout(&mut cmd, 256, Duration::from_millis(1500)).await;
        assert_eq!(out, None, "a probe that hangs answers nothing");
        assert!(started.exists(), "the grandchild really ran");

        // Past when it would have written, with the kill long since done.
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(
            !alive.exists(),
            "the launcher's child must not outlive the probe"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_version_timeout_kills_launcher_children() {
        let dir = std::env::temp_dir().join(format!("buzz-acp-hang-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create dir");
        let pidfile = dir.join("child.pid");
        // A launcher that starts a child holding stdout open, then hangs.
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg(format!("sleep 300 & echo $! > {}; wait", pidfile.display()));
        configure_version_probe(&mut cmd);
        let child = cmd.spawn().expect("spawn launcher");
        let version = claude_version_within(child, std::time::Duration::from_millis(500)).await;
        assert_eq!(version, None);
        let grandchild = std::fs::read_to_string(&pidfile).expect("pidfile");
        let grandchild = nix::unistd::Pid::from_raw(grandchild.trim().parse().expect("pid"));
        let mut alive = true;
        for _ in 0..50 {
            alive = nix::sys::signal::kill(grandchild, None).is_ok();
            if !alive {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        std::fs::remove_dir_all(&dir).expect("remove dir");
        assert!(!alive, "the launcher's child must not outlive the timeout");
    }

    /// Spawn a fake `claude-agent-acp` whose `CLAUDE_CODE_EXECUTABLE` is a
    /// fake CLI running `cli_body`, then return the `_meta` its `session/new`
    /// actually received.
    #[cfg(unix)]
    async fn claude_session_meta_with_cli(cli_body: &str) -> serde_json::Value {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("buzz-acp-claude-cli-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create fake dir");
        let write = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fake");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake");
            path
        };
        let cli = write("claude", cli_body);
        let adapter = write(
            "claude-agent-acp",
            r#"read -r _init
echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
read -r REQ
echo '{"jsonrpc":"2.0","id":1,"result":{"sessionId":"ses_test","_receivedRequest":'"$REQ"'}}'
sleep 1"#,
        );
        let mut client = AcpClient::spawn_with_env(
            adapter.to_str().expect("utf8 path"),
            &[],
            &[],
            false,
            &Ok(vec![(
                "CLAUDE_CODE_EXECUTABLE".into(),
                cli.to_str().expect("utf8 path").into(),
            )]),
        )
        .await
        .expect("spawn fake claude adapter");
        client.initialize().await.expect("initialize");
        let resp = client
            .session_new_full(
                "/tmp",
                vec![],
                Some(SystemPromptTransport::ClaudeMeta("be brief")),
                Some("Fizz"),
            )
            .await
            .expect("session_new_full");
        client.shutdown().await;
        std::fs::remove_dir_all(&dir).expect("remove fake dir");
        resp.raw["_receivedRequest"]["params"]["_meta"].clone()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_spawn_requests_thinking_summaries_only_from_supporting_cli() {
        let meta = claude_session_meta_with_cli("echo '2.1.284 (Claude Code)'").await;
        assert_eq!(
            meta["claudeCode"]["options"]["extraArgs"],
            serde_json::json!({ "thinking-display": "summarized" })
        );
        assert_eq!(
            meta["systemPrompt"],
            serde_json::json!({ "append": "be brief" })
        );
        assert_eq!(meta["sessionTitle"], "Fizz");

        for (case, cli) in [
            ("old CLI", "echo '2.1.93 (Claude Code)'"),
            ("failing CLI", "echo '2.1.284 (Claude Code)'; exit 1"),
            ("unclean version", "echo '2.1.284.garbage'"),
        ] {
            let meta = claude_session_meta_with_cli(cli).await;
            assert!(meta.get("claudeCode").is_none(), "{case}: {meta}");
            assert_eq!(meta["sessionTitle"], "Fizz", "{case}");
        }
    }

    // ── claude-agent-acp _meta.systemPrompt transport ─────────────────────

    include!("acp/system_prompt_tests.rs");

    #[tokio::test]
    async fn turn_reply_text_is_what_follows_the_last_tool_call() {
        let mut client = spawn_inert_client().await;
        let update = |update: serde_json::Value| serde_json::json!({"method": "session/update", "params": {"update": update}});
        let chunk = |text: &str| {
            update(serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": text},
            }))
        };
        let _ = client.handle_session_update(&chunk("Let me look that up."));
        let _ = client.handle_session_update(&update(serde_json::json!({
            "sessionUpdate": "tool_call", "title": "gh pr view", "kind": "execute",
        })));
        let _ = client.handle_session_update(&chunk("PR #923 fixed "));
        let _ = client.handle_session_update(&chunk(
            "the upline name.
",
        ));
        assert_eq!(
            client.take_turn_reply_text(),
            "PR #923 fixed the upline name."
        );
        assert_eq!(client.take_turn_reply_text(), "", "taking it drains it");

        // A runaway answer is cut below a message's 64 KiB, and says so.
        for _ in 0..100 {
            let _ = client.handle_session_update(&chunk(&"é".repeat(1_000)));
        }
        let long = client.take_turn_reply_text();
        assert!(long.len() < 64 * 1024, "{}", long.len());
        assert!(long.ends_with("[…cut here: the rest was too long to post]"));
    }

    #[tokio::test]
    async fn active_run_id_sets_on_string() {
        let mut client = spawn_inert_client().await;
        assert!(client.active_run_id().is_none(), "starts as None");

        let msg = session_info_update_msg(Some(serde_json::json!("run-abc-123")));
        let _ = client.handle_session_update(&msg);

        assert_eq!(client.active_run_id(), Some("run-abc-123"));
    }

    #[tokio::test]
    async fn active_run_id_clears_on_null() {
        let mut client = spawn_inert_client().await;
        // Set it first
        let set_msg = session_info_update_msg(Some(serde_json::json!("run-xyz")));
        let _ = client.handle_session_update(&set_msg);
        assert_eq!(client.active_run_id(), Some("run-xyz"));

        // Then clear with explicit null
        let clear_msg = session_info_update_msg(Some(serde_json::Value::Null));
        let _ = client.handle_session_update(&clear_msg);
        assert!(
            client.active_run_id().is_none(),
            "explicit null must clear active_run_id"
        );
    }

    #[tokio::test]
    async fn active_run_id_untouched_when_missing() {
        // Field absent entirely — must NOT clear existing state (only an
        // explicit null clears; missing means "no new info this update").
        let mut client = spawn_inert_client().await;
        let set_msg = session_info_update_msg(Some(serde_json::json!("run-stable")));
        let _ = client.handle_session_update(&set_msg);
        assert_eq!(client.active_run_id(), Some("run-stable"));

        // session_info_update with no activeRunId field — leave state alone.
        let missing_msg = session_info_update_msg(None);
        let _ = client.handle_session_update(&missing_msg);
        assert_eq!(
            client.active_run_id(),
            Some("run-stable"),
            "missing activeRunId must leave state untouched"
        );
    }

    #[tokio::test]
    async fn active_run_id_untouched_on_wrong_type() {
        // A number or object in activeRunId is malformed — neither set nor clear.
        let mut client = spawn_inert_client().await;
        let set_msg = session_info_update_msg(Some(serde_json::json!("run-stable")));
        let _ = client.handle_session_update(&set_msg);
        assert_eq!(client.active_run_id(), Some("run-stable"));

        let wrong_type_msg = session_info_update_msg(Some(serde_json::json!(42)));
        let _ = client.handle_session_update(&wrong_type_msg);
        assert_eq!(
            client.active_run_id(),
            Some("run-stable"),
            "non-string/non-null activeRunId must leave state untouched"
        );
    }

    // ── Goose-native steer arm tests ──────────────────────────────────────
    //
    // These exercise the seam between `install_steer_rx` and the read
    // loop's steer arm, isolated from `AgentPool` / `EventQueue` /
    // dispatch. They prove the locked Option-X contract at the read-loop
    // boundary:
    //   1. With `active_run_id == None`, the steer arm acks
    //      `Err(ExpectedRunIdMissing)` and writes nothing — the main
    //      loop's "Err-before-pending" fallback path is reachable.
    //   2. With `active_run_id` set, the steer arm writes the JSON-RPC
    //      request with the matching `expectedRunId` and routes the
    //      response to the ack oneshot as `Success`.
    //
    // We don't test the full mode-gate fork here — that lives in lib.rs
    // and is covered by goose e2e (Eva's lane).

    /// Steer with no `active_run_id` set acks `ExpectedRunIdMissing`
    /// without writing anything. The read loop continues normally and
    /// eventually hits the idle timeout (which is fine — we just need to
    /// observe the ack).
    #[tokio::test]
    async fn native_steer_with_no_active_run_id_acks_expected_run_id_missing() {
        // Quiet process: never emits anything, so the read loop has only
        // the steer arm and the idle timeout to consider.
        let mut client = spawn_script("sleep 10").await;
        assert!(
            client.active_run_id().is_none(),
            "precondition: active_run_id starts as None"
        );

        let (steer_tx, steer_rx) = tokio::sync::mpsc::channel::<crate::pool::SteerRequest>(1);
        client.install_steer_rx(steer_rx);

        // Fire-and-forget: send a SteerRequest from a separate task so
        // the read loop picks it up via the select! arm.
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<crate::pool::SteerAck>();
        let send_task = tokio::spawn(async move {
            steer_tx
                .send(crate::pool::SteerRequest {
                    authority: crate::acp::TurnAuthority::Owner,
                    prompt_blocks: vec!["test steer body".into()],
                    ack_tx,
                })
                .await
                .expect("steer_tx send should succeed");
        });

        // Drive the read loop with short idle timeout so the test
        // doesn't hang. The expected_id is intentionally never going to
        // be matched (the script writes nothing); the read loop will
        // exit via IdleTimeout shortly after the steer arm fires.
        let idle = std::time::Duration::from_millis(500);
        let max_dur = std::time::Duration::from_secs(5);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let read_result = client
            .read_until_response_with_idle_timeout("sess-test", 999, idle, hard_deadline, max_dur)
            .await;
        send_task.await.expect("send_task should complete");

        // Read loop exit shape: IdleTimeout (no agent activity).
        assert!(
            matches!(read_result, Err(AcpError::IdleTimeout(_))),
            "expected IdleTimeout once steer was acked + script stayed silent, got {read_result:?}"
        );

        // Ack must be ExpectedRunIdMissing — the steer arm bailed out
        // without writing because active_run_id was None at write time.
        let ack = ack_rx
            .await
            .expect("ack oneshot must have received a SteerAck");
        match ack {
            crate::pool::SteerAck::Err(crate::pool::SteerError::ExpectedRunIdMissing) => {}
            other => panic!("expected SteerAck::Err(ExpectedRunIdMissing), got {other:?}"),
        }
    }

    /// Steer with `active_run_id` set writes the JSON-RPC request and
    /// routes the matching response to the ack oneshot as `Success`.
    /// Verifies the wire shape (`sessionId` + `expectedRunId` + `prompt`)
    /// indirectly: the bash script emits a response keyed by the steer
    /// id (0), and `Success` only fires if the read loop matched that
    /// id to its `pending_steer` entry.
    #[tokio::test]
    async fn native_steer_with_active_run_id_routes_response_to_ack() {
        // Script: pause briefly so the test task can install the steer
        // and we can be sure the response doesn't race ahead of the
        // write — then emit the steer response (id=0 because next_id
        // starts at 0 and the steer is the first request the read loop
        // writes), then idle. This is a JSON-RPC success response with
        // a `stopReason` payload (matching the shape goose uses for
        // steer responses in fake_llm.rs).
        let script = "sleep 0.5; \
                      echo '{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"stopReason\":\"end_turn\"}}'; \
                      sleep 10";
        let mut client = spawn_script(script).await;

        // Set active_run_id via a synthesized session_info_update so the
        // steer arm has a non-None value to read at write time.
        let update = session_info_update_msg(Some(serde_json::json!("run-42")));
        let _ = client.handle_session_update(&update);
        assert_eq!(client.active_run_id(), Some("run-42"));

        let (steer_tx, steer_rx) = tokio::sync::mpsc::channel::<crate::pool::SteerRequest>(1);
        client.install_steer_rx(steer_rx);

        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<crate::pool::SteerAck>();
        let send_task = tokio::spawn(async move {
            steer_tx
                .send(crate::pool::SteerRequest {
                    authority: crate::acp::TurnAuthority::Owner,
                    prompt_blocks: vec!["test steer body".into()],
                    ack_tx,
                })
                .await
                .expect("steer_tx send should succeed");
        });

        // Drive the read loop. Expected_id 999 will never be emitted by
        // the script so the read loop exits via idle timeout after the
        // steer response is routed to ack.
        let idle = std::time::Duration::from_secs(2);
        let max_dur = std::time::Duration::from_secs(10);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let read_result = client
            .read_until_response_with_idle_timeout("sess-test", 999, idle, hard_deadline, max_dur)
            .await;
        send_task.await.expect("send_task should complete");

        // Read loop exit: IdleTimeout (no further activity after the
        // routed steer response). AgentExited would also be a valid
        // exit if the bash script terminated early; either is fine —
        // what matters is the ack.
        assert!(
            matches!(
                read_result,
                Err(AcpError::IdleTimeout(_)) | Err(AcpError::AgentExited)
            ),
            "expected IdleTimeout or AgentExited after steer ack, got {read_result:?}"
        );

        // Ack must be Success: the steer response (id=0) was routed to
        // pending_steer.ack_tx.
        let ack = ack_rx
            .await
            .expect("ack oneshot must have received a SteerAck");
        match ack {
            crate::pool::SteerAck::Success { .. } => {}
            other => panic!("expected SteerAck::Success, got {other:?}"),
        }
    }

    /// Steer-success renewal keeps the turn alive past the original hard
    /// deadline. This is the red-on-old/green-on-new test for the core bug
    /// fix (acp.rs:1440-1444): without renewal, the read loop returns
    /// `HardTimeout` before the prompt response arrives.
    ///
    /// Timeline:
    ///   t≈0:    read loop starts, `hard_deadline = now + 1s`
    ///   t≈0.5s: script emits steer response (id=0) → Success renewal
    ///           moves `hard_deadline` to `now + 3s` (≈3.5s from start)
    ///   t≈1.5s: script emits prompt response (id=999) → `Ok`
    ///
    /// Old code: `HardTimeout` at t≈1s (before prompt response).
    /// New code: deadline renewed at t≈0.5s → prompt response at t≈1.5s → `Ok`.
    #[tokio::test]
    async fn steer_success_renews_hard_deadline_and_survives_past_original() {
        let script = "sleep 0.5; \
                      echo '{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"stopReason\":\"end_turn\"}}'; \
                      sleep 1; \
                      echo '{\"jsonrpc\":\"2.0\",\"id\":999,\"result\":{\"done\":true}}'";
        let mut client = spawn_script(script).await;

        let update = session_info_update_msg(Some(serde_json::json!("run-99")));
        let _ = client.handle_session_update(&update);

        let (steer_tx, steer_rx) = tokio::sync::mpsc::channel::<crate::pool::SteerRequest>(1);
        client.install_steer_rx(steer_rx);

        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<crate::pool::SteerAck>();
        let send_task = tokio::spawn(async move {
            steer_tx
                .send(crate::pool::SteerRequest {
                    authority: crate::acp::TurnAuthority::Owner,
                    prompt_blocks: vec!["steer body".into()],
                    ack_tx,
                })
                .await
                .expect("steer_tx send should succeed");
        });

        let idle = std::time::Duration::from_secs(10);
        let max_dur = std::time::Duration::from_secs(3);
        let hard_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        let result = client
            .read_until_response_with_idle_timeout("sess-test", 999, idle, hard_deadline, max_dur)
            .await;
        send_task.await.expect("send_task should complete");

        assert!(
            result.is_ok(),
            "expected Ok (prompt response after renewed deadline), got {result:?}"
        );
        assert_eq!(result.unwrap()["done"], serde_json::json!(true));

        let ack = ack_rx
            .await
            .expect("ack oneshot must have received a SteerAck");
        match ack {
            crate::pool::SteerAck::Success { .. } => {}
            other => panic!("expected SteerAck::Success, got {other:?}"),
        }
    }

    // ── Cross-harness steer transport tests ───────────────────────────────
    //
    // These cover the `_session/steering` transport added alongside the
    // goose-native method: capability capture at `initialize`, write-time
    // transport selection, and outcome decoding. Wire-shape assertions read
    // the actual serialized request bytes via `capture_steer_request` rather
    // than inferring the shape from response-id routing.

    /// Spawn a client whose script captures the first line written to its
    /// stdin into `capture_path`, then emits `response` (already-serialized
    /// JSON-RPC) and idles.
    ///
    /// The steer request is the first thing this read loop writes, so the
    /// captured line IS the steer request bytes.
    async fn spawn_steer_capture_script(
        capture_path: &std::path::Path,
        response: &str,
    ) -> AcpClient {
        let script = format!(
            "read -r line; printf '%s' \"$line\" > {capture}; \
             printf '%s\\n' '{response}'; sleep 10",
            capture = capture_path.display(),
            response = response,
        );
        spawn_script(&script).await
    }

    /// Drive one steer through the read loop and return
    /// `(captured_request_bytes, ack)`.
    ///
    /// `capture_path` may be absent afterwards when the arm wrote nothing —
    /// callers assert on that. The read loop is expected to exit via a
    /// timeout or EOF; the ack is what these tests care about.
    async fn run_one_steer(
        client: &mut AcpClient,
        capture_path: &std::path::Path,
    ) -> (Option<String>, crate::pool::SteerAck) {
        let (steer_tx, steer_rx) = tokio::sync::mpsc::channel::<crate::pool::SteerRequest>(1);
        client.install_steer_rx(steer_rx);

        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<crate::pool::SteerAck>();
        let send_task = tokio::spawn(async move {
            steer_tx
                .send(crate::pool::SteerRequest {
                    authority: crate::acp::TurnAuthority::Owner,
                    prompt_blocks: vec!["steer body".into()],
                    ack_tx,
                })
                .await
                .expect("steer_tx send should succeed");
        });

        let idle = std::time::Duration::from_millis(800);
        let max_dur = std::time::Duration::from_secs(10);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let _ = client
            .read_until_response_with_idle_timeout("sess-test", 999, idle, hard_deadline, max_dur)
            .await;
        send_task.await.expect("send_task should complete");

        let ack = ack_rx
            .await
            .expect("ack oneshot must have received a SteerAck");
        (std::fs::read_to_string(capture_path).ok(), ack)
    }

    /// Unique temp path for one test's captured request bytes.
    fn capture_path(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("buzz-acp-steer-capture");
        std::fs::create_dir_all(&dir).expect("create capture dir");
        let path = dir.join(format!("{name}.json"));
        let _ = std::fs::remove_file(&path);
        path
    }

    /// Mark a client as having advertised `_meta.steering.supported` without
    /// running a real `initialize` handshake. The capability-parsing tests
    /// cover the handshake itself.
    fn set_steering_supported(client: &mut AcpClient) {
        client.steering_supported = true;
    }

    /// Run `initialize` against a script that replies with `init_result` as
    /// the JSON-RPC result, and return the resulting `steering_supported`.
    async fn steering_supported_after_initialize(init_result: &str) -> bool {
        let script = format!(
            "read -r _init; printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{result}}}'; \
             sleep 5",
            result = init_result,
        );
        let mut client = spawn_script(&script).await;
        client
            .initialize()
            .await
            .expect("initialize should succeed");
        client.steering_supported()
    }

    /// Test 1a: an adapter advertising `_meta.steering.supported: true`
    /// (claude-agent-acp `src/acp-agent.ts:1444`, codex-acp
    /// `src/CodexAcpServer.ts:247`) is recorded as steering-capable.
    #[tokio::test]
    async fn initialize_records_steering_supported_when_advertised() {
        let supported = steering_supported_after_initialize(
            r#"{"protocolVersion":2,"agentCapabilities":{},"_meta":{"steering":{"supported":true}}}"#,
        )
        .await;
        assert!(
            supported,
            "_meta.steering.supported: true must set steering_supported"
        );
    }

    /// Test 1b: no `_meta` at all (goose, buzz-agent, any older adapter) must
    /// leave the capability off — this is what keeps a steer off the wire for
    /// agents that never implemented it.
    #[tokio::test]
    async fn initialize_leaves_steering_unsupported_when_meta_absent() {
        let supported =
            steering_supported_after_initialize(r#"{"protocolVersion":2,"agentCapabilities":{}}"#)
                .await;
        assert!(
            !supported,
            "absent _meta must leave steering_supported false"
        );
    }

    /// Test 1c: an explicit `supported: false` is respected, not treated as
    /// "the key exists so it must work".
    #[tokio::test]
    async fn initialize_leaves_steering_unsupported_when_explicitly_false() {
        let supported = steering_supported_after_initialize(
            r#"{"protocolVersion":2,"_meta":{"steering":{"supported":false}}}"#,
        )
        .await;
        assert!(
            !supported,
            "_meta.steering.supported: false must leave steering_supported false"
        );
    }

    /// Test 2: no `active_run_id` + capability advertised → the bytes on the
    /// wire are an `_session/steering` request carrying `sessionId` and
    /// `prompt`, and carrying **no** `expectedRunId` (the adapters reject
    /// unknown required fields, and there is no run id to report anyway).
    #[tokio::test]
    async fn acp_steer_request_omits_expected_run_id_and_carries_session_and_prompt() {
        let capture = capture_path("acp_shape");
        let mut client = spawn_steer_capture_script(
            &capture,
            r#"{"jsonrpc":"2.0","id":0,"result":{"outcome":"injected"}}"#,
        )
        .await;
        set_steering_supported(&mut client);
        assert!(
            client.active_run_id().is_none(),
            "precondition: no active_run_id"
        );

        let (written, ack) = run_one_steer(&mut client, &capture).await;

        let written = written.expect("steer request must have been written");
        let msg: serde_json::Value =
            serde_json::from_str(&written).expect("written line must be valid JSON");
        assert_eq!(
            msg["method"].as_str(),
            Some(ACP_STEER_METHOD),
            "must use the cross-adapter steer method; wrote: {written}"
        );
        assert_eq!(msg["params"]["sessionId"].as_str(), Some("sess-test"));
        assert_eq!(
            msg["params"]["prompt"][0]["text"].as_str(),
            Some("steer body"),
            "prompt must carry the steer body as a text block"
        );
        assert!(
            msg["params"].get("expectedRunId").is_none(),
            "_session/steering must not carry expectedRunId; wrote: {written}"
        );
        assert!(
            matches!(ack, crate::pool::SteerAck::Success { .. }),
            "injected outcome must ack Success, got {ack:?}"
        );
    }

    /// Test 3: goose keeps priority. With both an `active_run_id` and the
    /// advertised capability, the goose method wins — `expectedRunId` is
    /// strictly more precise about which run is being steered.
    #[tokio::test]
    async fn goose_transport_wins_when_both_run_id_and_capability_present() {
        let capture = capture_path("goose_priority");
        let mut client =
            spawn_steer_capture_script(&capture, r#"{"jsonrpc":"2.0","id":0,"result":{}}"#).await;
        set_steering_supported(&mut client);
        let update = session_info_update_msg(Some(serde_json::json!("run-77")));
        let _ = client.handle_session_update(&update);

        let (written, ack) = run_one_steer(&mut client, &capture).await;

        let written = written.expect("steer request must have been written");
        let msg: serde_json::Value =
            serde_json::from_str(&written).expect("written line must be valid JSON");
        assert_eq!(
            msg["method"].as_str(),
            Some(GOOSE_STEER_METHOD),
            "goose method must win when a run id exists; wrote: {written}"
        );
        assert_eq!(msg["params"]["expectedRunId"].as_str(), Some("run-77"));
        // A bare `{}` result is a success on the goose transport (goose sends
        // no `outcome`) — the OutcomeRejected guard applies only to
        // `_session/steering`.
        assert!(
            matches!(ack, crate::pool::SteerAck::Success { .. }),
            "goose success result must ack Success, got {ack:?}"
        );
    }

    /// Test 7: codex-acp's third outcome, `failed`
    /// (`src/AcpExtensions.ts:92`), is a delivery rejection despite being a
    /// JSON-RPC success — release the event and fall back.
    #[tokio::test]
    async fn acp_steer_failed_outcome_acks_outcome_rejected() {
        let capture = capture_path("outcome_failed");
        let mut client = spawn_steer_capture_script(
            &capture,
            r#"{"jsonrpc":"2.0","id":0,"result":{"outcome":"failed"}}"#,
        )
        .await;
        set_steering_supported(&mut client);

        let (_written, ack) = run_one_steer(&mut client, &capture).await;

        match ack {
            crate::pool::SteerAck::Err(crate::pool::SteerError::OutcomeRejected { outcome }) => {
                assert_eq!(
                    outcome, "failed",
                    "rejected outcome must report what the agent said, unquoted"
                );
            }
            other => panic!("expected Err(OutcomeRejected), got {other:?}"),
        }
    }

    /// Test 8: **codex `extMethod` silent-loss regression guard.** codex-acp's
    /// ext dispatcher answers unrecognized methods with a bare `{}` — a
    /// JSON-RPC *success*, not `-32601` (`src/CodexAcpServer.ts:255-258`).
    /// Buzz maps `SteerAck::Success` to `queue.remove_event`, so decoding
    /// `{}` as success would delete the user's message with no error, no
    /// fallback, and no log. An absent `outcome` must therefore be a
    /// rejection, which releases the event and fires cancel+merge.
    #[tokio::test]
    async fn acp_steer_missing_outcome_acks_outcome_rejected_and_never_drops_event() {
        let capture = capture_path("outcome_absent");
        let mut client =
            spawn_steer_capture_script(&capture, r#"{"jsonrpc":"2.0","id":0,"result":{}}"#).await;
        set_steering_supported(&mut client);

        let (_written, ack) = run_one_steer(&mut client, &capture).await;

        match ack {
            crate::pool::SteerAck::Err(crate::pool::SteerError::OutcomeRejected { outcome }) => {
                assert_eq!(
                    outcome, "<absent>",
                    "a result with no outcome field must be reported as absent"
                );
            }
            other => panic!(
                "expected Err(OutcomeRejected) for a bare {{}} success — \
                 anything else risks dropping the event, got {other:?}"
            ),
        }
    }

    /// Test 5: `injected` renews the hard deadline, so the turn survives past
    /// its original one. Mirrors
    /// `steer_success_renews_hard_deadline_and_survives_past_original` for
    /// the `_session/steering` transport.
    ///
    /// Timeline: original hard deadline at t≈1s; steer response at t≈0.5s
    /// renews it to t≈3.5s; prompt response at t≈1.5s lands inside it.
    #[tokio::test]
    async fn acp_steer_injected_renews_hard_deadline_and_survives_past_original() {
        let script = "sleep 0.5; \
                      echo '{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"outcome\":\"injected\"}}'; \
                      sleep 1; \
                      echo '{\"jsonrpc\":\"2.0\",\"id\":999,\"result\":{\"done\":true}}'";
        let mut client = spawn_script(script).await;
        set_steering_supported(&mut client);

        let (steer_tx, steer_rx) = tokio::sync::mpsc::channel::<crate::pool::SteerRequest>(1);
        client.install_steer_rx(steer_rx);
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<crate::pool::SteerAck>();
        let send_task = tokio::spawn(async move {
            steer_tx
                .send(crate::pool::SteerRequest {
                    authority: crate::acp::TurnAuthority::Owner,
                    prompt_blocks: vec!["steer body".into()],
                    ack_tx,
                })
                .await
                .expect("steer_tx send should succeed");
        });

        let idle = std::time::Duration::from_secs(10);
        let max_dur = std::time::Duration::from_secs(3);
        let hard_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        let result = client
            .read_until_response_with_idle_timeout("sess-test", 999, idle, hard_deadline, max_dur)
            .await;
        send_task.await.expect("send_task should complete");

        assert!(
            result.is_ok(),
            "injected must renew the deadline so the prompt response still lands, got {result:?}"
        );
        assert_eq!(result.unwrap()["done"], serde_json::json!(true));
        let ack = ack_rx.await.expect("ack must be received");
        assert!(
            matches!(ack, crate::pool::SteerAck::Success { .. }),
            "injected must ack Success, got {ack:?}"
        );
    }

    /// Test 6: **red/green for the no-renewal rule.** `startedNewTurn` means
    /// the turn Buzz was steering had already ended and the adapter began a
    /// fresh, detached one. It acks `Success` (the message WAS delivered, so
    /// the event must not be redelivered) but must NOT renew the hard
    /// deadline — that clock belongs to a turn which is already settled.
    ///
    /// Same timeline as the `injected` test, so the only difference is the
    /// outcome string: original hard deadline at t≈1s, steer response at
    /// t≈0.5s, prompt response at t≈1.5s. With renewal the prompt response
    /// would land and this returns `Ok`; without renewal the original
    /// deadline fires first and we get `HardTimeout`.
    #[tokio::test]
    async fn acp_steer_started_new_turn_acks_success_without_renewing_hard_deadline() {
        let script = "sleep 0.5; \
             echo '{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"outcome\":\"startedNewTurn\"}}'; \
             sleep 1; \
             echo '{\"jsonrpc\":\"2.0\",\"id\":999,\"result\":{\"done\":true}}'";
        let mut client = spawn_script(script).await;
        set_steering_supported(&mut client);

        let (steer_tx, steer_rx) = tokio::sync::mpsc::channel::<crate::pool::SteerRequest>(1);
        client.install_steer_rx(steer_rx);
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<crate::pool::SteerAck>();
        let send_task = tokio::spawn(async move {
            steer_tx
                .send(crate::pool::SteerRequest {
                    authority: crate::acp::TurnAuthority::Owner,
                    prompt_blocks: vec!["steer body".into()],
                    ack_tx,
                })
                .await
                .expect("steer_tx send should succeed");
        });

        let idle = std::time::Duration::from_secs(10);
        let max_dur = std::time::Duration::from_secs(3);
        let hard_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        let result = client
            .read_until_response_with_idle_timeout("sess-test", 999, idle, hard_deadline, max_dur)
            .await;
        send_task.await.expect("send_task should complete");

        // The original deadline must still fire — renewal here would extend
        // the clock on a turn the adapter has already finished.
        assert!(
            matches!(result, Err(AcpError::HardTimeout { .. })),
            "startedNewTurn must NOT renew the hard deadline, so the original \
             one must still fire; got {result:?}"
        );
        // Delivery still succeeded, so the withheld event must be dropped
        // rather than released — hence Success, not an Err.
        let ack = ack_rx.await.expect("ack must be received");
        assert!(
            matches!(ack, crate::pool::SteerAck::Success { .. }),
            "startedNewTurn is a delivery success, got {ack:?}"
        );
    }

    /// Test 4 (companion to the existing
    /// `native_steer_with_no_active_run_id_acks_expected_run_id_missing`):
    /// no run id AND no advertised capability means nothing is written at
    /// all. This is the gate that keeps a steer off the wire for adapters
    /// that never implemented either method.
    #[tokio::test]
    async fn steer_writes_nothing_when_no_run_id_and_capability_absent() {
        let capture = capture_path("no_transport");
        let mut client =
            spawn_steer_capture_script(&capture, r#"{"jsonrpc":"2.0","id":0,"result":{}}"#).await;
        assert!(!client.steering_supported(), "precondition: not advertised");
        assert!(
            client.active_run_id().is_none(),
            "precondition: no active_run_id"
        );

        let (written, ack) = run_one_steer(&mut client, &capture).await;

        assert!(
            written.is_none(),
            "no transport available must write nothing; wrote: {written:?}"
        );
        match ack {
            crate::pool::SteerAck::Err(crate::pool::SteerError::ExpectedRunIdMissing) => {}
            other => panic!("expected Err(ExpectedRunIdMissing), got {other:?}"),
        }
    }

    // ── Standard ACP prompt-response usage ─────────────────────────────────

    fn prompt_response_usage(
        input: u64,
        output: u64,
        total: u64,
        cached_read: Option<u64>,
        cached_write: Option<u64>,
    ) -> serde_json::Value {
        let mut usage = serde_json::json!({
            "inputTokens": input,
            "outputTokens": output,
            "totalTokens": total,
        });
        if let Some(cached_read) = cached_read {
            usage["cachedReadTokens"] = serde_json::json!(cached_read);
        }
        if let Some(cached_write) = cached_write {
            usage["cachedWriteTokens"] = serde_json::json!(cached_write);
        }
        serde_json::json!({"stopReason": "end_turn", "usage": usage})
    }

    fn standard_cost_update(session_id: &str, cost: f64) -> serde_json::Value {
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "usage_update",
                    "cost": {"amount": cost, "currency": "USD"}
                }
            }
        })
    }

    #[tokio::test]
    async fn claude_prompt_response_usage_merges_with_cumulative_cost() {
        let mut client = spawn_inert_client().await;
        client.standard_adapter = Some(StandardAdapterKind::Claude);
        client.notify_session_spawned("claude-session");
        client.standard_usage.begin_turn("claude-session");
        client.handle_session_update(&standard_cost_update("claude-session", 0.042));
        assert_eq!(
            client
                .parse_prompt_response(
                    "claude-session",
                    &prompt_response_usage(100, 20, 175, Some(30), Some(25)),
                )
                .unwrap(),
            StopReason::EndTurn
        );

        let usage = client.take_turn_usage().expect("prompt usage");
        assert!(usage.delta_reliable, "response tokens need no baseline");
        assert_eq!(usage.turn_input_tokens, Some(155));
        assert_eq!(usage.turn_output_tokens, Some(20));
        assert_eq!(
            usage.turn_total_tokens, None,
            "Claude total is adapter-derived"
        );
        assert_eq!(usage.turn_cache_read_tokens, Some(30));
        assert_eq!(usage.turn_cache_write_tokens, Some(25));
        assert_eq!(usage.turn_cost_usd, Some(0.042));
        assert_eq!(usage.cumulative_cost_usd, Some(0.042));
        assert_eq!(usage.cumulative_input_tokens, None);
        assert_eq!(usage.cumulative_output_tokens, None);
    }

    #[tokio::test]
    async fn codex_prompt_response_usage_preserves_provider_total_without_cost() {
        let mut client = spawn_inert_client().await;
        client.standard_adapter = Some(StandardAdapterKind::Codex);
        client.standard_usage.begin_turn("codex-session");
        client.handle_session_update(&standard_cost_update("codex-session", 0.042));
        client
            .parse_prompt_response(
                "codex-session",
                &prompt_response_usage(90, 10, 140, Some(40), None),
            )
            .unwrap();

        let usage = client.take_turn_usage().expect("prompt usage");
        assert!(usage.delta_reliable);
        assert_eq!(usage.turn_input_tokens, Some(130));
        assert_eq!(usage.turn_output_tokens, Some(10));
        assert_eq!(usage.turn_total_tokens, Some(140));
        assert_eq!(usage.turn_cache_read_tokens, Some(40));
        assert_eq!(usage.turn_cache_write_tokens, None);
        assert_eq!(
            usage.cumulative_cost_usd, None,
            "Codex cost update is ignored"
        );
        assert_eq!(usage.cumulative_input_tokens, None);
        assert_eq!(usage.cumulative_output_tokens, None);
    }

    #[tokio::test]
    async fn standard_prompt_input_overflow_fails_closed() {
        let mut client = spawn_inert_client().await;
        client.standard_adapter = Some(StandardAdapterKind::Claude);
        client.standard_usage.begin_turn("overflow-session");
        client
            .parse_prompt_response(
                "overflow-session",
                &prompt_response_usage(u64::MAX, 10, u64::MAX, Some(1), None),
            )
            .unwrap();

        assert!(
            client.take_turn_usage().is_none(),
            "overflow without another valid signal must not emit all-null usage"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_named_adapter_wire_lifecycle_records_prompt_and_cost() {
        let script = r#"
            read -r REQ
            ID=$(printf '%s' "$REQ" | sed -E 's/.*"id":([0-9]+).*/\1/')
            echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"wire-session","update":{"sessionUpdate":"usage_update","cost":{"amount":0.5,"currency":"USD"}}}}'
            echo '{"jsonrpc":"2.0","id":'"$ID"',"result":{"stopReason":"end_turn","usage":{"inputTokens":7,"outputTokens":3,"totalTokens":10,"cachedReadTokens":2}}}'
            sleep 1
        "#;
        let (mut client, dir) = spawn_named_script("claude-code", script).await;
        assert_eq!(client.standard_adapter, Some(StandardAdapterKind::Claude));
        client.notify_session_spawned("wire-session");

        let stop = client
            .session_prompt_with_idle_timeout(
                "wire-session",
                "hello",
                std::time::Duration::from_secs(2),
                std::time::Duration::from_secs(5),
                // A harness-driven wire test, not a channel turn: no inbound author.
                TurnAuthority::Owner,
                None,
            )
            .await
            .expect("wire prompt");
        assert_eq!(stop, StopReason::EndTurn);

        let usage = client.take_turn_usage().expect("wire usage");
        assert_eq!(usage.turn_seq, 1);
        assert_eq!(usage.turn_input_tokens, Some(9));
        assert_eq!(usage.turn_output_tokens, Some(3));
        assert_eq!(usage.turn_cost_usd, Some(0.5));
        assert_eq!(usage.cumulative_cost_usd, Some(0.5));
        drop(client);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn claude_cost_only_record_survives_missing_prompt_usage() {
        let mut client = spawn_inert_client().await;
        client.standard_adapter = Some(StandardAdapterKind::Claude);
        client.notify_session_spawned("cost-only-session");
        client.standard_usage.begin_turn("cost-only-session");
        client.handle_session_update(&standard_cost_update("cost-only-session", 0.125));

        let usage = client.take_turn_usage().expect("cost-only usage");
        assert_eq!(usage.turn_seq, 1);
        assert!(usage.delta_reliable);
        assert_eq!(usage.turn_input_tokens, None);
        assert_eq!(usage.turn_cost_usd, Some(0.125));
        assert_eq!(usage.cumulative_cost_usd, Some(0.125));
    }

    #[tokio::test]
    async fn attached_claude_session_does_not_invent_first_cost_delta() {
        let mut client = spawn_inert_client().await;
        client.standard_adapter = Some(StandardAdapterKind::Claude);
        client.standard_usage.begin_turn("attached-session");
        client.handle_session_update(&standard_cost_update("attached-session", 1.25));
        client
            .parse_prompt_response(
                "attached-session",
                &prompt_response_usage(10, 2, 12, None, None),
            )
            .unwrap();

        let usage = client.take_turn_usage().expect("attached usage");
        assert_eq!(usage.turn_cost_usd, None);
        assert_eq!(usage.cumulative_cost_usd, Some(1.25));
    }

    #[tokio::test]
    async fn standard_usage_two_prompts_preserve_both_monotonic_sequences() {
        let mut client = spawn_inert_client().await;
        client.standard_adapter = Some(StandardAdapterKind::Claude);
        client.notify_session_spawned("two-prompt-session");

        client.standard_usage.begin_turn("two-prompt-session");
        client.handle_session_update(&standard_cost_update("two-prompt-session", 0.1));
        client
            .parse_prompt_response(
                "two-prompt-session",
                &prompt_response_usage(10, 2, 12, None, None),
            )
            .unwrap();
        let initial = client.take_turn_usage().expect("initial prompt usage");

        client.standard_usage.begin_turn("two-prompt-session");
        client.handle_session_update(&standard_cost_update("two-prompt-session", 0.25));
        client
            .parse_prompt_response(
                "two-prompt-session",
                &prompt_response_usage(20, 3, 23, None, None),
            )
            .unwrap();
        let user = client.take_turn_usage().expect("user prompt usage");

        assert_eq!((initial.turn_seq, user.turn_seq), (1, 2));
        assert_eq!(
            (initial.turn_input_tokens, user.turn_input_tokens),
            (Some(10), Some(20))
        );
        assert_eq!(
            (initial.turn_cost_usd, user.turn_cost_usd),
            (Some(0.1), Some(0.15))
        );
    }

    #[tokio::test]
    async fn goose_usage_stays_exclusive_and_drains_standard_usage() {
        let mut client = spawn_inert_client().await;
        client.standard_adapter = Some(StandardAdapterKind::Claude);
        client.goose_usage.begin_turn("goose-session");
        client.standard_usage.begin_turn("goose-session");
        client.handle_goose_usage_update(&goose_usage_update_msg("goose-session", 1000, 200, None));
        client
            .parse_prompt_response(
                "goose-session",
                &prompt_response_usage(100, 20, 120, None, None),
            )
            .unwrap();

        let usage = client.take_turn_usage().expect("goose usage");
        assert_eq!(usage.cumulative_input_tokens, Some(1000));
        assert_eq!(
            usage.turn_input_tokens, None,
            "goose first delta remains exclusive"
        );
        assert!(
            client.take_turn_usage().is_none(),
            "standard usage was drained"
        );
    }

    // ── Goose usage notification integration ──────────────────────────────

    /// Build a `_goose/unstable/session/update` JSON-RPC notification.
    fn goose_usage_update_msg(
        session_id: &str,
        input: u64,
        output: u64,
        cost: Option<f64>,
    ) -> serde_json::Value {
        let mut update = serde_json::json!({
            "sessionUpdate": "usage_update",
            "used": input + output,
            "contextLimit": 200000u64,
            "accumulatedInputTokens": input,
            "accumulatedOutputTokens": output,
        });
        if let Some(c) = cost {
            update["accumulatedCost"] = serde_json::json!(c);
        }
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "_goose/unstable/session/update",
            "params": {
                "sessionId": session_id,
                "update": update
            }
        })
    }

    #[tokio::test]
    async fn goose_usage_notification_recorded_and_take_returns_usage() {
        let mut client = spawn_inert_client().await;
        assert!(client.take_turn_usage().is_none(), "starts empty");

        // begin_turn before sending the prompt — mirrors the real call flow.
        client.goose_usage.begin_turn("s1");
        let msg = goose_usage_update_msg("s1", 1000, 200, Some(0.01));
        client.handle_goose_usage_update(&msg);

        let usage = client
            .take_turn_usage()
            .expect("usage should be present after notification");
        assert_eq!(usage.session_id, "s1");
        assert_eq!(usage.turn_seq, 1);
        assert!(!usage.delta_reliable, "first turn must be unreliable");
        assert_eq!(usage.cumulative_input_tokens, Some(1000));
        assert_eq!(usage.cumulative_output_tokens, Some(200));
        assert_eq!(usage.cumulative_cost_usd, Some(0.01));

        // Second take must be None.
        assert!(
            client.take_turn_usage().is_none(),
            "take after drain is None"
        );
    }

    #[tokio::test]
    async fn goose_usage_second_turn_delta_reliable() {
        let mut client = spawn_inert_client().await;
        // Turn 1.
        client.goose_usage.begin_turn("s2");
        client.handle_goose_usage_update(&goose_usage_update_msg("s2", 1000, 200, None));
        let _ = client.take_turn_usage();
        // Turn 2.
        client.goose_usage.begin_turn("s2");
        client.handle_goose_usage_update(&goose_usage_update_msg("s2", 1800, 450, None));
        let usage = client.take_turn_usage().expect("turn 2 usage");
        assert!(usage.delta_reliable);
        assert_eq!(usage.turn_input_tokens, Some(800));
        assert_eq!(usage.turn_output_tokens, Some(250));
    }

    #[tokio::test]
    async fn goose_usage_malformed_notification_does_not_panic() {
        let mut client = spawn_inert_client().await;
        // Missing params entirely.
        let bad = serde_json::json!({"jsonrpc":"2.0","method":"_goose/unstable/session/update"});
        client.handle_goose_usage_update(&bad);
        assert!(client.take_turn_usage().is_none());

        // params present but wrong shape.
        let bad2 = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "_goose/unstable/session/update",
            "params": { "oops": true }
        });
        client.handle_goose_usage_update(&bad2);
        assert!(client.take_turn_usage().is_none());
    }

    #[test]
    fn agent_error_from_json_falls_back_to_full_json_when_message_missing() {
        // Errors without a string `message` field (e.g. only a `data` field) must
        // not be silently truncated to "unknown error" — the full JSON is preserved.
        let error = serde_json::json!({"code": -32000, "data": "quota exceeded"});
        match super::agent_error_from_json(&error) {
            AcpError::AgentError { code, message, .. } => {
                assert_eq!(code, -32000);
                assert!(
                    message.contains("quota exceeded"),
                    "expected full JSON in message, got: {message}"
                );
            }
            other => panic!("expected AgentError, got {other:?}"),
        }
    }

    /// codex-acp sends a bare "Internal error" with the provider's words in
    /// `data.message` (index.js createTurnErrorData); claude-agent-acp sends
    /// the words in `message` and a category in `data.errorKind`. The words
    /// are folded into the message for display; each category is kept as its
    /// own field, which is the only thing the classifier reads.
    #[test]
    fn agent_error_from_json_folds_adapter_data_into_message() {
        let cases = [
            (
                serde_json::json!({"code": -32603, "message": "Internal error", "data": {
                    "message": "You've hit your usage limit. Try again at 9:12 AM.",
                    "codexErrorInfo": "usageLimitExceeded"}}),
                "Internal error: You've hit your usage limit. Try again at 9:12 AM. (codexErrorInfo: usageLimitExceeded)",
                None,
                Some("usageLimitExceeded"),
            ),
            (
                serde_json::json!({"code": -32603,
                    "message": "Internal error: You've hit your weekly limit · resets Oct 18, 7pm (America/Chicago)",
                    "data": {"errorKind": "rate_limit"}}),
                "Internal error: You've hit your weekly limit · resets Oct 18, 7pm (America/Chicago) (errorKind: rate_limit)",
                Some("rate_limit"),
                None,
            ),
            (
                serde_json::json!({"code": -32603, "message": "Internal error", "data": {
                    "message": "stream disconnected",
                    "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 502}}}}),
                "Internal error: stream disconnected (codexErrorInfo: {\"httpConnectionFailed\":{\"httpStatusCode\":502}})",
                None,
                Some("{\"httpConnectionFailed\":{\"httpStatusCode\":502}}"),
            ),
            // data.message repeating the message is not doubled.
            (
                serde_json::json!({"code": -32603, "message": "Internal error: boom", "data": {"message": "boom"}}),
                "Internal error: boom",
                None,
                None,
            ),
            (
                serde_json::json!({"code": -32603, "message": "Internal error"}),
                "Internal error",
                None,
                None,
            ),
            // `data.message` is the provider's or a tool's text. Words that
            // look like a marker are left in it and set no field.
            (
                serde_json::json!({"code": -32603, "message": "Internal error",
                    "data": {"message": "request rejected (errorKind: billing_error)"}}),
                "Internal error: request rejected (errorKind: billing_error)",
                None,
                None,
            ),
        ];
        for (error, want, want_kind, want_codex) in cases {
            match super::agent_error_from_json(&error) {
                AcpError::AgentError {
                    code,
                    message,
                    error_kind,
                    codex_error_info,
                } => {
                    assert_eq!(code, -32603);
                    assert_eq!(message, want);
                    assert_eq!(error_kind.as_deref(), want_kind, "{error}");
                    assert_eq!(codex_error_info.as_deref(), want_codex, "{error}");
                }
                other => panic!("expected AgentError, got {other:?}"),
            }
        }
    }

    #[test]
    fn agent_error_from_json_uses_message_field_when_present() {
        let error = serde_json::json!({"code": -32001, "message": "auth denied"});
        match super::agent_error_from_json(&error) {
            AcpError::AgentError { code, message, .. } => {
                assert_eq!(code, -32001);
                assert_eq!(message, "auth denied");
            }
            other => panic!("expected AgentError, got {other:?}"),
        }
    }

    // ── build_codex_config_env ────────────────────────────────────────────────

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    const GENERATED: &str = r#"{"sandbox_workspace_write":{"network_access":true}}"#;

    #[test]
    fn build_codex_config_env_returns_none_when_no_codex_config_in_extra_env() {
        // Non-Codex agents: extra_env has no CODEX_CONFIG → None regardless of signal.
        let extra = env(&[("GOOSE_PROVIDER", "openai")]);
        let result = build_codex_config_env(&extra, None, false).unwrap();
        assert_eq!(
            result, None,
            "no CODEX_CONFIG in extra_env must return None"
        );
    }

    #[test]
    fn build_codex_config_env_generated_only_single_entry_with_signal_true_merges_with_parent() {
        // No persona: Buzz injects one CODEX_CONFIG; signal=true.
        // Parent may have its own CODEX_CONFIG — deep_merge applies, network_access forced.
        let extra = env(&[("CODEX_CONFIG", GENERATED)]);
        let parent =
            r#"{"some_operator_key":"val","sandbox_workspace_write":{"operator_key":"keep"}}"#;
        let merged = build_codex_config_env(&extra, Some(parent), true)
            .unwrap()
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&merged).unwrap();
        // network_access forced true even though only one entry in extra_env.
        assert_eq!(
            v["sandbox_workspace_write"]["network_access"], true,
            "network_access must be forced true with signal=true"
        );
        // Operator key preserved via deep_merge.
        assert_eq!(
            v["sandbox_workspace_write"]["operator_key"], "keep",
            "operator nested key must survive"
        );
        assert_eq!(
            v["some_operator_key"], "val",
            "operator top-level key must survive"
        );
    }

    #[test]
    fn build_codex_config_env_persona_only_signal_false_returns_none() {
        // Persona set CODEX_CONFIG; Buzz did not inject a generated overlay (signal=false).
        // Must return None — no merging, no sandbox widening.
        let persona = r#"{"some_feature":"on"}"#;
        let extra = env(&[("CODEX_CONFIG", persona)]);
        let result = build_codex_config_env(&extra, None, false).unwrap();
        assert_eq!(
            result, None,
            "persona-only CODEX_CONFIG with signal=false must return None"
        );
    }

    #[test]
    fn build_codex_config_env_returns_none_for_persona_only_no_generated_overlay() {
        // Alias: same scenario as above, confirms the old count-based path no longer exists.
        let persona = r#"{"some_feature":"on"}"#;
        let extra = env(&[("CODEX_CONFIG", persona)]);
        let result = build_codex_config_env(&extra, None, false).unwrap();
        assert_eq!(
            result, None,
            "persona-only CODEX_CONFIG with signal=false must return None"
        );
    }

    #[test]
    fn build_codex_config_env_sets_network_access_from_scratch() {
        // Persona + generated overlay, signal=true: network_access is forced true.
        let persona = r#"{}"#;
        let extra = env(&[("CODEX_CONFIG", persona), ("CODEX_CONFIG", GENERATED)]);
        let merged = build_codex_config_env(&extra, None, true).unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(v["sandbox_workspace_write"]["network_access"], true);
    }

    #[test]
    fn build_codex_config_env_persona_keys_survive_merge() {
        // Persona has CODEX_CONFIG with unrelated keys; generated overlay must
        // force network_access=true without erasing persona keys.
        let persona_cfg = r#"{"some_feature":{"enabled":true}}"#;
        // Config::from_args appends generated AFTER persona env vars.
        let extra = env(&[("CODEX_CONFIG", persona_cfg), ("CODEX_CONFIG", GENERATED)]);
        let merged = build_codex_config_env(&extra, None, true).unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(
            v["some_feature"]["enabled"], true,
            "persona key must survive merge"
        );
        assert_eq!(
            v["sandbox_workspace_write"]["network_access"], true,
            "network_access must be forced true"
        );
    }

    #[test]
    fn build_codex_config_env_nested_persona_keys_survive_when_parent_has_same_top_level_key() {
        // Persona has sandbox_workspace_write.persona_only; parent has
        // sandbox_workspace_write.parent_only.  A flat top-level spread would drop
        // persona_only.  deep_merge must preserve both nested keys, and
        // network_access must be forced true last.
        let persona_cfg = r#"{"sandbox_workspace_write":{"persona_only":"keep_me"}}"#;
        let extra = env(&[("CODEX_CONFIG", persona_cfg), ("CODEX_CONFIG", GENERATED)]);
        let parent = r#"{"sandbox_workspace_write":{"parent_only":"also_here"}}"#;
        let merged = build_codex_config_env(&extra, Some(parent), true)
            .unwrap()
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&merged).unwrap();
        // Both nested keys survive — no flat-spread drop.
        assert_eq!(
            v["sandbox_workspace_write"]["persona_only"], "keep_me",
            "nested persona key must survive when parent has the same top-level key"
        );
        assert_eq!(
            v["sandbox_workspace_write"]["parent_only"], "also_here",
            "nested parent key must be present"
        );
        // Forced last.
        assert_eq!(
            v["sandbox_workspace_write"]["network_access"], true,
            "network_access must be forced true"
        );
    }

    #[test]
    fn build_codex_config_env_parent_env_wins_on_collisions_persona_keys_survive() {
        // Parent env has CODEX_CONFIG with some keys; persona has different keys.
        // Parent wins on collision; unrelated persona keys survive.
        // network_access is always forced true.
        let persona_cfg = r#"{"persona_key":"persona_val","shared_key":"persona_version"}"#;
        // Config::from_args appends generated AFTER persona env vars.
        let extra = env(&[("CODEX_CONFIG", persona_cfg), ("CODEX_CONFIG", GENERATED)]);
        let parent = r#"{"parent_key":"parent_val","shared_key":"parent_version"}"#;
        let merged = build_codex_config_env(&extra, Some(parent), true)
            .unwrap()
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&merged).unwrap();
        // Parent-only key present
        assert_eq!(
            v["parent_key"], "parent_val",
            "parent-only key must be present"
        );
        // Unrelated persona key survives (no collision with parent)
        assert_eq!(
            v["persona_key"], "persona_val",
            "unrelated persona key must survive"
        );
        // Collision: parent wins
        assert_eq!(
            v["shared_key"], "parent_version",
            "parent must win on colliding key"
        );
        // network_access always true (forced last)
        assert_eq!(v["sandbox_workspace_write"]["network_access"], true);
    }

    #[test]
    fn build_codex_config_env_parent_has_existing_sandbox_other_keys_survive() {
        // Parent env has sandbox_workspace_write with extra keys; after merge
        // those extra keys survive alongside network_access=true.
        let persona = r#"{}"#;
        let extra = env(&[("CODEX_CONFIG", persona), ("CODEX_CONFIG", GENERATED)]);
        let parent =
            r#"{"sandbox_workspace_write":{"network_access":false,"other_sandbox_key":"val"}}"#;
        let merged = build_codex_config_env(&extra, Some(parent), true)
            .unwrap()
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&merged).unwrap();
        // network_access forced true even though parent set false
        assert_eq!(v["sandbox_workspace_write"]["network_access"], true);
        // other_sandbox_key survives (parent's sws merged, then network_access forced)
        assert_eq!(v["sandbox_workspace_write"]["other_sandbox_key"], "val");
    }

    #[test]
    fn build_codex_config_env_errors_on_invalid_persona_json() {
        // Bad persona JSON + generated overlay, signal=true → parse error before merging.
        let extra = env(&[("CODEX_CONFIG", "not-json"), ("CODEX_CONFIG", GENERATED)]);
        let result = build_codex_config_env(&extra, None, true);
        assert!(result.is_err(), "invalid persona JSON must return Err");
        let msg = format!("{}", result.unwrap_err());
        assert!(
            msg.contains("CODEX_CONFIG"),
            "error must mention CODEX_CONFIG"
        );
    }

    #[test]
    fn build_codex_config_env_errors_on_non_object_persona_json() {
        // Non-object persona JSON + generated overlay, signal=true → parse error.
        let extra = env(&[("CODEX_CONFIG", "[1,2,3]"), ("CODEX_CONFIG", GENERATED)]);
        let result = build_codex_config_env(&extra, None, true);
        assert!(result.is_err(), "non-object persona JSON must return Err");
    }

    #[test]
    fn build_codex_config_env_errors_on_invalid_parent_json() {
        let persona = r#"{}"#;
        let extra = env(&[("CODEX_CONFIG", persona), ("CODEX_CONFIG", GENERATED)]);
        let result = build_codex_config_env(&extra, Some("bad-json"), true);
        assert!(result.is_err(), "invalid parent env JSON must return Err");
    }

    #[test]
    fn build_codex_config_env_errors_on_non_object_sandbox_workspace_write() {
        // sandbox_workspace_write must be an object for network_access forcing.
        // If the parent env sets it to a non-object scalar, deep_merge replaces
        // our object with the scalar, and the force step must fail clearly.
        let persona = r#"{}"#;
        let extra = env(&[("CODEX_CONFIG", persona), ("CODEX_CONFIG", GENERATED)]);
        // Parent replaces the object with a scalar — deep_merge: scalar overlay wins.
        let parent = r#"{"sandbox_workspace_write": 42}"#;
        let result = build_codex_config_env(&extra, Some(parent), true);
        assert!(
            result.is_err(),
            "non-object sandbox_workspace_write must return Err"
        );
        let msg = format!("{}", result.unwrap_err());
        assert!(
            msg.contains("sandbox_workspace_write"),
            "error must mention sandbox_workspace_write"
        );
    }
}
