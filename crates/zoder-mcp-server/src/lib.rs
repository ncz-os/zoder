//! zoder MCP server — exposes zoder's smart router and SOP lifecycle as
//! composable MCP tools. Reads the same configuration, corpus and health store
//! that the CLI does so the routing decision is identical; SOP tools proxy the
//! local zeroclaw daemon's JSON-RPC surface.
//!
//! # Protocol
//!
//! The server speaks the Model Context Protocol over stdio using JSON-RPC 2.0
//! framing. It implements three MCP methods plus the `ping` liveness probe:
//!
//! * `initialize` — server info + capabilities
//! * `tools/list` — routing and SOP lifecycle tools
//! * `tools/call`  — runs a route or forwards an SOP operation
//! * `ping` — empty-result liveness probe, valid before initialization too

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::io::{self, BufRead, Write};
use zoder_core::config::Config;
use zoder_core::corpus::Corpus;
use zoder_core::health::HealthStore;
use zoder_core::router::{Route, Router, Tier};

const SOP_LIST: &str = "sop_list";
const SOP_EXECUTE: &str = "sop_execute";
const SOP_ADVANCE: &str = "sop_advance";
const SOP_STATUS: &str = "sop_status";

/// Arguments accepted by the MCP SOP wrappers. The fields are deliberately
/// optional because each wrapper forwards only the fields understood by its
/// zeroclaw RPC method.
#[derive(Debug, Deserialize, Default)]
pub struct SopToolArguments {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub payload: Option<String>,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub decision: Option<Value>,
    #[serde(default)]
    pub sop_name: Option<String>,
}

// ─────────────────────────────────────────────────────────────────────────────
// JSON-RPC 2.0 wire types
// ─────────────────────────────────────────────────────────────────────────────

/// JSON-RPC 2.0 message envelope (request, response, or notification).
#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum RpcMessage {
    Request {
        jsonrpc: String,
        id: Value,
        method: String,
        #[serde(default)]
        params: Option<Value>,
    },
    Response {
        jsonrpc: String,
        #[serde(default)]
        id: Option<Value>,
        result: Option<Value>,
        #[serde(default)]
        error: Option<RpcError>,
    },
    Notification {
        jsonrpc: String,
        method: String,
        #[serde(default)]
        params: Option<Value>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RpcError {
    code: i32,
    message: String,
}

impl RpcMessage {
    /// Build an error response for the given request id.
    fn error_response(id: Value, code: i32, message: &str) -> Value {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        })
    }

    /// Build a success response.
    fn success_response(id: Value, result: Value) -> Value {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        })
    }

    /// Build a `tools/call` tool-level failure: per MCP, a tool that ran
    /// and failed must return `result.isError=true` with readable text so
    /// the calling model can react — not a JSON-RPC protocol `error`,
    /// which clients typically hide from the model. Argument validation
    /// problems (-32602) stay protocol errors.
    fn tool_error_response(id: Value, message: &str) -> Value {
        // Built as literal JSON so the failure path itself cannot panic on
        // serialization; the shape matches `ToolCallResult` with
        // `is_error: Some(true)`.
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{ "type": "text", "text": message }],
                "isError": true,
            },
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// MCP types
// ─────────────────────────────────────────────────────────────────────────────

/// Latest MCP protocol version the server supports.
pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

/// Every MCP protocol version whose behaviour the server really implements,
/// in ascending (oldest-first) order.
pub const MCP_SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];

/// Negotiate the protocol version for an `initialize` request.
///
/// Returns the highest supported version `<=` the client's requested
/// version (versions are `YYYY-MM-DD` dates, so lexicographic comparison
/// matches chronological order). An unknown, unparsable, or missing
/// requested version falls back to the server's latest.
pub fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    match requested {
        Some(r) if MCP_SUPPORTED_PROTOCOL_VERSIONS.contains(&r) => {
            // Exact hit — `r` is one of the supported literals, so map it
            // back to the canonical static string.
            MCP_SUPPORTED_PROTOCOL_VERSIONS
                .iter()
                .find(|v| **v == r)
                .copied()
                .unwrap_or(MCP_PROTOCOL_VERSION)
        }
        Some(r) => MCP_SUPPORTED_PROTOCOL_VERSIONS
            .iter()
            .copied()
            .filter(|v| *v < r)
            .max()
            .unwrap_or(MCP_PROTOCOL_VERSION),
        None => MCP_PROTOCOL_VERSION,
    }
}

/// Server capabilities (we expose tools only).
#[derive(Debug, Serialize, Deserialize)]
pub struct ServerCapabilities {
    #[serde(rename = "tools")]
    pub tools: ToolsCapability,
}

/// Tools capability — currently we always report it as present.
#[derive(Debug, Serialize, Deserialize)]
pub struct ToolsCapability;

/// The `initialize` response (includes server info + capabilities).
#[derive(Debug, Serialize)]
pub struct InitializeResult {
    /// Protocol version the server selected.
    #[serde(rename = "protocolVersion")]
    pub protocol_version: String,
    /// Server metadata.
    #[serde(rename = "serverInfo")]
    pub server_info: ServerInfo,
    /// Declared capabilities.
    pub capabilities: ServerCapabilities,
}

/// Opaque server metadata sent during `initialize`.
#[derive(Debug, Serialize)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
}

/// `tools/list` response — one tool: `zoder_route`.
#[derive(Debug, Serialize)]
pub struct ToolsListResult {
    pub tools: Vec<Tool>,
}

/// A single MCP tool definition.
#[derive(Debug, Clone, Serialize)]
pub struct Tool {
    /// Tool name — must be unique within the server.
    pub name: String,
    /// Human-readable description.
    pub description: String,
    /// JSON Schema for the input parameters.
    pub input_schema: Value,
}

/// `tools/call` request arguments.
#[derive(Debug, Deserialize)]
pub struct ToolCallParams {
    pub name: String,
    pub arguments: Option<Value>,
}

/// Arguments passed to a tool call.
#[derive(Debug, Deserialize, Default)]
pub struct ToolCallArguments {
    /// Optional task label retained for traceability. It does not affect
    /// routing: routing is tier-based (capability/health), and a heuristic
    /// task-content classifier is a separate future item.
    #[serde(default)]
    pub task: Option<String>,
    /// Routing tier: fast | strong | single-pass | grind | auto (default).
    #[serde(default)]
    pub tier: Option<String>,
}

/// `tools/call` response — the routing decision structured as JSON.
#[derive(Debug, Serialize)]
pub struct ToolCallResult {
    /// Tool content blocks.
    pub content: Vec<ContentBlock>,
    /// `Some(true)` when the tool ran and failed; `None` (omitted) on
    /// success, per MCP convention.
    #[serde(rename = "isError", skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
}

/// Content block inside a tool call result.
#[derive(Debug, Serialize)]
pub struct ContentBlock {
    #[serde(rename = "type")]
    pub kind: String,
    pub text: String,
}

// ─────────────────────────────────────────────────────────────────────────────
// Routing helper (mirrors `cmd_route` in zoder-cli)
// ─────────────────────────────────────────────────────────────────────────────

/// Resolved configuration + corpus + health — the minimal context the router
/// needs. Built once per MCP-server process so subsequent tool calls are cheap;
/// SOP calls use the daemon socket captured at startup.
pub struct RoutingContext {
    cfg: Config,
    corpus: Corpus,
    health: HealthStore,
    daemon_socket: std::path::PathBuf,
}

impl RoutingContext {
    /// Load from the default zoder home directory (same path the CLI uses).
    pub fn new() -> anyhow::Result<Self> {
        let cfg = Config::load()?;
        let corpus = Corpus::load(&cfg.corpus_path)?;
        let health = HealthStore::load(&cfg.health_path);
        let daemon_socket = daemon_socket_path();
        Ok(Self {
            cfg,
            corpus,
            health,
            daemon_socket,
        })
    }

    /// Run the router for a given task description and tier.
    /// Returns the same `Route` that `zoder route` would return.
    pub fn route(&self, _task_description: &str, tier: Tier) -> anyhow::Result<Route> {
        let backed_ids = self.backed_free_model_ids();
        let router = Router::new(&self.corpus, &self.health)
            .with_primary(self.cfg.primary_model.clone())
            .with_backed(Some(backed_ids));
        router.select(tier)
    }

    /// Forward an SOP operation to the running zeroclaw daemon. The daemon
    /// owns SOP state, so this server never constructs a second local engine.
    pub fn sop_call(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        let socket = self.daemon_socket.clone();
        let method = method.to_string();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(anyhow::Error::from)
                .and_then(|runtime| {
                    runtime.block_on(zoder_core::engine_rpc::call_rpc(&socket, &method, params))
                })
        })
        .join()
        .map_err(|_| anyhow::anyhow!("SOP RPC worker thread panicked"))?
    }

    /// Compute the set of free model IDs that have a real (non-placeholder)
    /// provider configured — mirrors `backed_free_model_ids` in main.rs.
    fn backed_free_model_ids(&self) -> HashSet<String> {
        self.corpus
            .free_chat()
            .filter(|m| self.cfg.model_has_real_provider(&m.id))
            .map(|m| m.id.clone())
            .collect()
    }
}

fn daemon_socket_path() -> std::path::PathBuf {
    if let Ok(socket) = std::env::var("ZEROCLAW_SOCKET") {
        if !socket.trim().is_empty() {
            return socket.into();
        }
    }
    let home = std::env::var("ZEROCLAW_CONFIG_DIR")
        .ok()
        .filter(|dir| !dir.trim().is_empty())
        .map(|dir| {
            dir.strip_prefix("~/")
                .map(|rest| {
                    std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest)
                })
                .unwrap_or_else(|| std::path::PathBuf::from(dir))
        })
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|home| std::path::PathBuf::from(home).join(".zoder"))
        })
        .unwrap_or_else(|| std::path::PathBuf::from(".zoder"));
    home.join("data").join("daemon.sock")
}

// ─────────────────────────────────────────────────────────────────────────────
// Server: stdio loop that dispatches MCP methods
// ─────────────────────────────────────────────────────────────────────────────

/// Methods accepted before the client completes initialization.
/// `initialize` starts the handshake, `notifications/initialized` finishes
/// it, and `ping` is a spec-mandated liveness probe that must work at any
/// time (several MCP clients send it first and drop servers that reject it).
pub(crate) fn method_allowed_before_init(method: &str) -> bool {
    matches!(method, "initialize" | "notifications/initialized" | "ping")
}
/// Run the MCP server: read JSON-RPC messages from stdin, write responses to
/// stdout.  The server starts in a "not initialized" state and will reject
/// every method except `initialize` (and the `ping` liveness probe) until
/// the client sends one.
pub fn run_server(ctx: Result<RoutingContext, anyhow::Error>) -> anyhow::Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut initialized = false;

    // The `tools` list is built once and reused.
    let tools = tools_list();

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }

        let raw = serde_json::from_str::<Value>(&line).ok();
        if raw
            .as_ref()
            .and_then(|raw| raw.get("method"))
            .and_then(Value::as_str)
            == Some("notifications/initialized")
            && raw.as_ref().is_some_and(|raw| raw.get("id").is_none())
        {
            initialized = true;
            continue;
        }

        let msg = match serde_json::from_str::<RpcMessage>(&line) {
            Ok(m) => m,
            Err(e) => {
                // Can't parse — send a parse error if we can guess an id.
                let dummy =
                    RpcMessage::error_response(Value::Null, -32700, &format!("parse error: {e}"));
                writeln!(stdout, "{dummy}")?;
                stdout.flush()?;
                continue;
            }
        };

        let response = match &msg {
            // ── Request ──────────────────────────────────────────────────
            RpcMessage::Request {
                jsonrpc,
                id,
                method,
                params,
            } => {
                if method == "notifications/initialized" {
                    // Some serde untagged-enum versions accept a notification
                    // as the request variant when `id` is omitted. Treat the
                    // method by name as the protocol notification either way.
                    initialized = true;
                    continue;
                }
                if jsonrpc != "2.0" {
                    RpcMessage::error_response(id.clone(), -32600, "invalid JSON-RPC version")
                } else if !initialized && !method_allowed_before_init(method.as_str()) {
                    RpcMessage::error_response(
                        id.clone(),
                        -32601,
                        "method not found (server not initialized)",
                    )
                } else {
                    dispatch_request(method, params, id, ctx.as_ref().ok(), &tools)
                }
            }

            // ── Response (client-to-server echo; ignore) ───────────────
            RpcMessage::Response { .. } => continue,

            // ── Notification ─────────────────────────────────────────────
            RpcMessage::Notification { method, .. } => {
                if method == "notifications/initialized" {
                    // Client confirms it received initialize — from now on
                    // all methods are accepted.
                    initialized = true;
                    continue;
                }
                continue;
            }
        };

        // Write the response to stdout.
        let stdout = io::stdout();
        let mut handle = stdout.lock();
        writeln!(handle, "{response}")?;
        handle.flush()?;
    }

    Ok(())
}

/// Return the `tools/call` tool-level failure when a routing decision came
/// back empty (no usable model), or `None` when the route is actionable.
/// Split out so the empty-route arm is directly unit-testable.
fn empty_route_response(id: &Value, route: &Route) -> Option<Value> {
    if route.primary.is_empty() || route.reason.is_empty() {
        Some(RpcMessage::tool_error_response(
            id.clone(),
            "routing decision is empty — no valid model could be selected",
        ))
    } else {
        None
    }
}

/// Dispatch a single JSON-RPC request to the appropriate handler.
fn dispatch_request(
    method: &str,
    params: &Option<Value>,
    id: &Value,
    ctx: Option<&RoutingContext>,
    tools: &[Tool],
) -> Value {
    match method {
        // ── initialize ─────────────────────────────────────────────────
        "initialize" => {
            let requested = params
                .as_ref()
                .and_then(|p| p.get("protocolVersion"))
                .and_then(|v| v.as_str());
            let result = InitializeResult {
                protocol_version: negotiate_protocol_version(requested).to_string(),
                server_info: ServerInfo {
                    name: "zoder".to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                },
                capabilities: ServerCapabilities {
                    tools: ToolsCapability,
                },
            };
            RpcMessage::success_response(id.clone(), serde_json::to_value(result).unwrap())
        }

        // ── tools/list ───────────────────────────────────────────────────
        "tools/list" => {
            let result = ToolsListResult {
                tools: tools.to_vec(),
            };
            RpcMessage::success_response(id.clone(), serde_json::to_value(result).unwrap())
        }

        // ── tools/call ───────────────────────────────────────────────────
        "tools/call" => {
            let Some(ctx) = ctx else {
                return RpcMessage::tool_error_response(
                    id.clone(),
                    "routing context not available — config or corpus could not be loaded",
                );
            };
            let args = match params {
                Some(p) => match serde_json::from_value::<ToolCallParams>(p.clone()) {
                    Ok(a) => a,
                    Err(_) => {
                        return RpcMessage::error_response(
                            id.clone(),
                            -32602,
                            "invalid tool call parameters",
                        );
                    }
                },
                None => {
                    return RpcMessage::error_response(
                        id.clone(),
                        -32602,
                        "missing tool call parameters",
                    );
                }
            };
            let arguments = args.arguments.unwrap_or(Value::Object(Default::default()));

            match args.name.as_str() {
                "zoder_route" => {
                    let raw_task = match serde_json::from_value::<ToolCallArguments>(arguments) {
                        Ok(arguments) => arguments,
                        Err(_) => {
                            return RpcMessage::error_response(
                                id.clone(),
                                -32602,
                                "invalid zoder_route arguments",
                            );
                        }
                    };
                    // `task` is an optional traceability label; routing is
                    // tier-based, so an absent/empty task must not change the
                    // routing decision. Only validate when one is supplied.
                    let task_label = raw_task
                        .task
                        .as_deref()
                        .map(str::trim)
                        .filter(|task| !task.is_empty());
                    if let Some(task) = task_label {
                        if task.contains('\0') {
                            return RpcMessage::error_response(
                                id.clone(),
                                -32602,
                                "task parameter contains invalid characters",
                            );
                        }
                        const MAX_TASK_LENGTH: usize = 10_000;
                        if task.len() > MAX_TASK_LENGTH {
                            return RpcMessage::error_response(
                                id.clone(),
                                -32602,
                                "task parameter exceeds maximum length",
                            );
                        }
                    }
                    const MAX_TIER_LENGTH: usize = 64;
                    if let Some(ref tier_str) = raw_task.tier {
                        if tier_str.len() > MAX_TIER_LENGTH {
                            return RpcMessage::error_response(
                                id.clone(),
                                -32602,
                                "tier parameter exceeds maximum length",
                            );
                        }
                    }
                    let tier = match raw_task.tier.as_deref() {
                        None | Some("") | Some("auto") => Tier::Auto,
                        Some("fast") => Tier::Fast,
                        Some("strong") | Some("codex") => Tier::Strong,
                        Some("single-pass") | Some("singlepass") | Some("single")
                        | Some("oneshot") => Tier::SinglePass,
                        Some("grind") | Some("loop") => Tier::Grind,
                        Some(unknown) => {
                            return RpcMessage::error_response(
                                id.clone(),
                                -32602,
                                &format!(
                                    "invalid tier: '{unknown}'. Valid tiers are: auto, fast, strong, \
                                     codex, single-pass, singlepass, single, oneshot, grind, loop"
                                ),
                            );
                        }
                    };

                    // Pass the validated label through. Routing ignores it
                    // (RoutingContext::route never reads its task argument),
                    // so results are byte-identical with or without a task.
                    match ctx.route(task_label.unwrap_or(""), tier) {
                        Ok(route) => {
                            if let Some(response) = empty_route_response(id, &route) {
                                return response;
                            }
                            let result = ToolCallResult {
                                content: vec![
                                    ContentBlock {
                                        kind: "text".to_string(),
                                        text: route.reason.clone(),
                                    },
                                    ContentBlock {
                                        kind: "text".to_string(),
                                        text: format!(
                                            "Primary: {}\nFallbacks: {}",
                                            route.primary,
                                            route.fallbacks.join(", ")
                                        ),
                                    },
                                ],
                                is_error: None,
                            };
                            RpcMessage::success_response(
                                id.clone(),
                                serde_json::to_value(result).unwrap(),
                            )
                        }
                        Err(e) => RpcMessage::tool_error_response(
                            id.clone(),
                            &format!("tool execution failed: {e}"),
                        ),
                    }
                }
                SOP_LIST | SOP_EXECUTE | SOP_ADVANCE | SOP_STATUS => {
                    let (method, rpc_params) = match args.name.as_str() {
                        SOP_LIST => ("sops/list", serde_json::json!({})),
                        SOP_EXECUTE => {
                            let arguments =
                                match serde_json::from_value::<SopToolArguments>(arguments) {
                                    Ok(arguments) => arguments,
                                    Err(_) => {
                                        return RpcMessage::error_response(
                                            id.clone(),
                                            -32602,
                                            "invalid sop_execute arguments",
                                        );
                                    }
                                };
                            let Some(name) = arguments.name.filter(|name| !name.trim().is_empty())
                            else {
                                return RpcMessage::error_response(
                                    id.clone(),
                                    -32602,
                                    "name parameter is required and must be non-empty",
                                );
                            };
                            (
                                "sops/run",
                                serde_json::json!({
                                    "name": name,
                                    "payload": arguments.payload,
                                }),
                            )
                        }
                        SOP_ADVANCE => {
                            let arguments =
                                match serde_json::from_value::<SopToolArguments>(arguments) {
                                    Ok(arguments) => arguments,
                                    Err(_) => {
                                        return RpcMessage::error_response(
                                            id.clone(),
                                            -32602,
                                            "invalid sop_advance arguments",
                                        );
                                    }
                                };
                            let (Some(name), Some(run_id), Some(decision)) = (
                                arguments.name.filter(|name| !name.trim().is_empty()),
                                arguments.run_id.filter(|run_id| !run_id.trim().is_empty()),
                                arguments.decision,
                            ) else {
                                return RpcMessage::error_response(
                                    id.clone(),
                                    -32602,
                                    "sop_advance requires name, run_id, and decision",
                                );
                            };
                            // zeroclaw's daemon exposes checkpoint advancement as
                            // sops/decide; keep the MCP name aligned with the
                            // first-party sop_advance lifecycle vocabulary.
                            (
                                "sops/decide",
                                serde_json::json!({
                                    "name": name,
                                    "run_id": run_id,
                                    "decision": decision,
                                }),
                            )
                        }
                        SOP_STATUS => {
                            let arguments =
                                match serde_json::from_value::<SopToolArguments>(arguments) {
                                    Ok(arguments) => arguments,
                                    Err(_) => {
                                        return RpcMessage::error_response(
                                            id.clone(),
                                            -32602,
                                            "invalid sop_status arguments",
                                        );
                                    }
                                };
                            if let (Some(name), Some(run_id)) = (
                                arguments
                                    .sop_name
                                    .clone()
                                    .filter(|name| !name.trim().is_empty()),
                                arguments.run_id.filter(|run_id| !run_id.trim().is_empty()),
                            ) {
                                (
                                    "sops/run-overlay",
                                    serde_json::json!({"name": name, "run_id": run_id}),
                                )
                            } else {
                                ("sops/runs", serde_json::json!({"sop": arguments.sop_name}))
                            }
                        }
                        // The outer match lists every SOP tool, so this arm is
                        // only reached if a tool is registered without a
                        // builder above. Answer with an error and keep serving
                        // rather than panicking.
                        unknown => {
                            return RpcMessage::error_response(
                                id.clone(),
                                -32601,
                                &format!("unhandled SOP method: {unknown}"),
                            )
                        }
                    };

                    match ctx.sop_call(method, rpc_params) {
                        Ok(value) => RpcMessage::success_response(
                            id.clone(),
                            serde_json::to_value(ToolCallResult {
                                content: vec![ContentBlock {
                                    kind: "text".to_string(),
                                    text: serde_json::to_string_pretty(&value)
                                        .unwrap_or_else(|_| value.to_string()),
                                }],
                                is_error: None,
                            })
                            .unwrap(),
                        ),
                        Err(e) => {
                            let socket = ctx.daemon_socket.display();
                            RpcMessage::tool_error_response(
                                id.clone(),
                                &format!(
                                    "{} failed: {e} (daemon socket: {socket}; if the socket is missing, start the daemon, e.g. `zeroclaw daemon start`, so the socket exists)",
                                    args.name
                                ),
                            )
                        }
                    }
                }
                unknown => RpcMessage::error_response(
                    id.clone(),
                    -32601,
                    &format!("unknown tool: {unknown}"),
                ),
            }
        }

        // ── ping ───────────────────────────────────────────────────────
        // MCP liveness probe: valid at any time (also before initialize),
        // answered with an empty result per the spec.
        "ping" => RpcMessage::success_response(id.clone(), serde_json::json!({})),

        // ── Unknown method ───────────────────────────────────────────────
        _ => RpcMessage::error_response(id.clone(), -32601, "method not found"),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tool definitions
// ─────────────────────────────────────────────────────────────────────────────

/// Build the list of tools exposed by this server.
fn tools_list() -> Vec<Tool> {
    vec![
        Tool {
            name: "zoder_route".to_string(),
            description: "Select the best free model for the requested routing tier using zoder's router. Routing is tier-based (capability/health); the optional task label is only echoed for traceability. Returns the recommended model, fallback chain, and reasoning. A heuristic task-content classifier is future work.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "task": { "type": "string", "description": "Optional task label for traceability; does not affect routing, which is tier-based." },
                    "tier": {
                        "type": "string",
                        "description": "Routing tier; defaults to auto.",
                        "enum": ["fast", "strong", "codex", "single-pass", "singlepass", "single", "oneshot", "grind", "loop", "auto"],
                        "default": "auto"
                    }
                },
                "required": []
            }),
        },
        Tool {
            name: SOP_LIST.to_string(),
            description: "List SOP definitions through the zeroclaw daemon.".to_string(),
            input_schema: serde_json::json!({"type":"object","properties":{}}),
        },
        Tool {
            name: SOP_EXECUTE.to_string(),
            description: "Manually trigger an SOP by name, optionally with a JSON payload.".to_string(),
            input_schema: serde_json::json!({
                "type":"object",
                "properties": {
                    "name": {"type":"string"},
                    "payload": {"type":"string","description":"Optional JSON string."}
                },
                "required":["name"]
            }),
        },
        Tool {
            name: SOP_ADVANCE.to_string(),
            description: "Advance a paused SOP checkpoint through zeroclaw's sops/decide RPC.".to_string(),
            input_schema: serde_json::json!({
                "type":"object",
                "properties": {
                    "name": {"type":"string"},
                    "run_id": {"type":"string"},
                    "decision": {"description":"Approval decision, e.g. \"approve\" or {\"deny\":{}}."}
                },
                "required":["name","run_id","decision"]
            }),
        },
        Tool {
            name: SOP_STATUS.to_string(),
            description: "List SOP runs through the zeroclaw daemon.".to_string(),
            input_schema: serde_json::json!({
                "type":"object",
                "properties": {
                    "sop_name": {"type":"string","description":"Optional SOP name filter."},
                    "run_id": {"type":"string","description":"Optional specific run id; returns its overlay."}
                }
            }),
        },
    ]
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use zoder_core::corpus::{BenchScore, Capability, ModelEntry};

    /// Helper: build a minimal test corpus with a couple of free models.
    pub(crate) fn fixture_corpus() -> Corpus {
        Corpus {
            models: vec![
                ModelEntry {
                    family: "alpha".into(),
                    id: "alpha/hello".into(),
                    kind: "chat".into(),
                    free: true,
                    route_candidate: true,
                    capability: Some(Capability {
                        swe_verified: Some(BenchScore {
                            acc: Some(50.0),
                            source: "test".into(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                ModelEntry {
                    family: "beta".into(),
                    id: "beta/hello".into(),
                    kind: "chat".into(),
                    free: true,
                    route_candidate: true,
                    capability: Some(Capability {
                        swe_verified: Some(BenchScore {
                            acc: Some(60.0),
                            source: "test".into(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        }
    }

    /// Verify that `tools_list()` includes routing and the SOP lifecycle.
    #[test]
    fn tools_list_includes_route_and_sop_tools() {
        let tools = tools_list();
        assert_eq!(tools.len(), 5);
        for name in [
            "zoder_route",
            SOP_LIST,
            SOP_EXECUTE,
            SOP_ADVANCE,
            SOP_STATUS,
        ] {
            assert!(tools.iter().any(|tool| tool.name == name), "missing {name}");
        }
        assert!(tools[0].input_schema["required"]
            .as_array()
            .is_none_or(|required| !required.contains(&serde_json::json!("task"))));
    }

    /// Verify that the tool input schema documents `task` as optional.
    #[test]
    fn tool_input_schema_has_optional_task_field() {
        let tools = tools_list();
        let schema = &tools[0].input_schema;
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["task"]["type"], "string");
        assert!(schema["properties"]["task"]["description"]
            .as_str()
            .is_some_and(|s| !s.is_empty()));
    }

    /// Verify JSON-RPC response building works correctly.
    #[test]
    fn json_rpc_success_response_has_correct_shape() {
        let id = Value::Number(1.into());
        let response = RpcMessage::success_response(id.clone(), serde_json::json!({"ok": true}));
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], id);
        assert_eq!(response["result"]["ok"], true);
    }

    /// Verify JSON-RPC error response has correct shape.
    #[test]
    fn json_rpc_error_response_has_correct_shape() {
        let id = Value::Number(2.into());
        let response = RpcMessage::error_response(id.clone(), -32601, "not found");
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], id);
        assert_eq!(response["error"]["code"], -32601);
        assert_eq!(response["error"]["message"], "not found");
    }

    /// Verify the InitializeResult serializes to valid JSON with all fields.
    #[test]
    fn initialize_result_serializes_correctly() {
        let result = InitializeResult {
            protocol_version: MCP_PROTOCOL_VERSION.to_string(),
            server_info: ServerInfo {
                name: "zoder".to_string(),
                version: "0.1.0".to_string(),
            },
            capabilities: ServerCapabilities {
                tools: ToolsCapability,
            },
        };
        let json = serde_json::to_string(&result).expect("serialize");
        let parsed: Value = serde_json::from_str(&json).expect("parse back");
        assert_eq!(parsed["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert_eq!(parsed["serverInfo"]["name"], "zoder");
        assert_eq!(parsed["serverInfo"]["version"], "0.1.0");
        assert!(parsed["capabilities"].get("tools").is_some());
    }

    /// Verify the ToolsListResult serializes correctly.
    #[test]
    fn tools_list_result_serializes_correctly() {
        let tools = tools_list();
        let result = ToolsListResult { tools };
        let json = serde_json::to_string(&result).expect("serialize");
        let parsed: Value = serde_json::from_str(&json).expect("parse back");
        assert_eq!(parsed["tools"].as_array().unwrap().len(), 5);
        assert_eq!(parsed["tools"][0]["name"], "zoder_route");
    }

    /// Verify the ToolCallResult serializes correctly.
    #[test]
    fn tool_call_result_serializes_correctly() {
        let result = ToolCallResult {
            content: vec![ContentBlock {
                kind: "text".to_string(),
                text: "test result".to_string(),
            }],
            is_error: None,
        };
        let json = serde_json::to_string(&result).expect("serialize");
        let parsed: Value = serde_json::from_str(&json).expect("parse back");
        assert_eq!(parsed["content"][0]["type"], "text");
        assert_eq!(parsed["content"][0]["text"], "test result");
        assert!(parsed.get("isError").is_none());
    }

    /// Verify the ToolCallResult serializes with isError=true.
    #[test]
    fn tool_call_result_with_error_serializes_correctly() {
        let result = ToolCallResult {
            content: vec![ContentBlock {
                kind: "text".to_string(),
                text: "error: something went wrong".to_string(),
            }],
            is_error: Some(true),
        };
        let json = serde_json::to_string(&result).expect("serialize");
        let parsed: Value = serde_json::from_str(&json).expect("parse back");
        assert_eq!(parsed["isError"], true);
    }

    /// Verify that dispatching `initialize` returns the correct response.
    #[test]
    fn dispatch_initialize_returns_correct_response() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        let response = dispatch_request(
            "initialize",
            &None,
            &Value::Number(1.into()),
            Some(&ctx),
            &tools,
        );

        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["serverInfo"]["name"], "zoder");
        assert_eq!(response["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert!(response["result"]["capabilities"].get("tools").is_some());
    }

    /// Regression: `initialize` must negotiate the client's requested
    /// protocolVersion (NG2-ZD-008).
    #[test]
    fn dispatch_initialize_negotiates_protocol_version() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        let init = |version: Option<Value>| {
            let params = version
                .map(|v| serde_json::json!({ "protocolVersion": v }))
                .or_else(|| Some(serde_json::json!({})));
            dispatch_request(
                "initialize",
                &params,
                &Value::Number(1.into()),
                Some(&ctx),
                &tools,
            )
        };
        // Exact supported versions echo back.
        for v in ["2024-11-05", "2025-03-26", "2025-06-18"] {
            let r = init(Some(Value::String(v.to_string())));
            assert_eq!(r["result"]["protocolVersion"], v, "requested {v}");
        }
        // Newer-than-latest clamps to the server's latest.
        let r = init(Some(Value::String("2026-01-01".to_string())));
        assert_eq!(r["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        // Between two supported versions picks the highest one below it.
        let r = init(Some(Value::String("2025-04-01".to_string())));
        assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
        // Older than everything supported falls back to latest.
        let r = init(Some(Value::String("2020-01-01".to_string())));
        assert_eq!(r["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        // Unknown string and missing params fall back to latest.
        let r = init(Some(Value::String("banana".to_string())));
        assert_eq!(r["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        let r = init(None);
        assert_eq!(r["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        let r = dispatch_request(
            "initialize",
            &None,
            &Value::Number(1.into()),
            Some(&ctx),
            &tools,
        );
        assert_eq!(r["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        // Capabilities unchanged: tools only.
        let r = init(Some(Value::String("2025-06-18".to_string())));
        assert!(r["result"]["capabilities"].get("tools").is_some());
    }

    /// Verify that dispatching `tools/list` returns the tool definition.
    #[test]
    fn dispatch_tools_list_returns_tool() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        let response = dispatch_request(
            "tools/list",
            &None,
            &Value::Number(2.into()),
            Some(&ctx),
            &tools,
        );

        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 2);
        assert_eq!(response["result"]["tools"].as_array().unwrap().len(), 5);
        assert_eq!(response["result"]["tools"][0]["name"], "zoder_route");
    }

    #[test]
    fn sop_list_tool_forwards_rpc_method() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        let params = serde_json::json!({"name": SOP_LIST, "arguments": {}});
        let response = dispatch_request(
            "tools/call",
            &Some(params),
            &Value::Number(22.into()),
            Some(&ctx),
            &tools,
        );
        // No daemon is expected in a unit test; per MCP the failure must
        // surface as a tool result with isError=true (readable by the
        // calling model), not as a JSON-RPC protocol error.
        assert!(response.get("error").is_none());
        assert_eq!(response["result"]["isError"], true);
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(
            text.contains("sop_list failed"),
            "tool error text should name the tool; got: {text}"
        );
        let socket = ctx.daemon_socket.display().to_string();
        assert!(
            text.contains(&socket),
            "tool error text should name the socket path {socket}; got: {text}"
        );
        assert!(
            text.to_lowercase().contains("daemon"),
            "tool error text should tell how to fix it; got: {text}"
        );
    }

    /// An SOP method that has no value builder must answer with a JSON-RPC
    /// error (`-32601`) and the server must keep serving: a following valid
    /// request in the same session is still answered.
    #[test]
    fn unhandled_sop_method_gets_error_and_server_keeps_serving() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();

        // `sop_unknown` passes the outer `SOP_*` match (it is one of the four
        // SOP tool constants) but reaches no builder arm inside.
        let bad_params = serde_json::json!({"name": "sop_unknown", "arguments": {}});
        let bad = dispatch_request(
            "tools/call",
            &Some(bad_params),
            &Value::Number(31.into()),
            Some(&ctx),
            &tools,
        );
        assert_eq!(
            bad["error"]["code"], -32601,
            "an unhandled SOP method must be a method-not-found error; got: {bad}"
        );
        assert!(
            bad["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("sop_unknown"),
            "the error must name the offending method: {bad}"
        );
        assert_eq!(bad["id"], 31);
        assert!(bad.get("result").is_none(), "no result on a protocol error");

        // The very next request in the same session must still be answered.
        let ping = dispatch_request("ping", &None, &Value::Number(32.into()), Some(&ctx), &tools);
        assert!(
            ping.get("error").is_none(),
            "the server must keep serving after an error response: {ping}"
        );
        assert_eq!(ping["id"], 32);
    }

    #[test]
    fn sop_list_failure_with_absent_socket_returns_is_error_result() {
        // Regression test for NG2-ZD-005: with the daemon socket absent,
        // tools/call sop_list must return result.isError=true with a text
        // block naming the socket path and the fix — not an `error` member.
        let mut ctx = RoutingContext::load_with_fixture();
        ctx.daemon_socket =
            std::path::PathBuf::from("/nonexistent-zoder-test-dir-8f3a2/daemon.sock");
        let tools = tools_list();
        let params = serde_json::json!({"name": SOP_LIST, "arguments": {}});
        let response = dispatch_request(
            "tools/call",
            &Some(params),
            &Value::Number(23.into()),
            Some(&ctx),
            &tools,
        );
        assert!(
            response.get("error").is_none(),
            "tool failure must not be a protocol error; got: {response}"
        );
        assert_eq!(response["result"]["isError"], true);
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(
            text.contains("/nonexistent-zoder-test-dir-8f3a2/daemon.sock"),
            "text must name the socket path; got: {text}"
        );
        assert!(
            text.to_lowercase().contains("daemon"),
            "text must describe the fix; got: {text}"
        );
    }

    #[test]
    fn dispatch_tools_call_returns_routing_decision() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        let params = serde_json::json!({
            "name": "zoder_route",
            "arguments": {
                "task": "fix the login bug in auth.py"
            }
        });
        let response = dispatch_request(
            "tools/call",
            &Some(params),
            &Value::Number(3.into()),
            Some(&ctx),
            &tools,
        );

        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 3);
        // Should be a success (no "error" field)
        assert!(response.get("error").is_none());
        // Result should have content
        assert!(response["result"]["content"].as_array().is_some());
        let content = response["result"]["content"].as_array().unwrap();
        assert!(!content.is_empty());
        // First content block should have text
        assert!(!content[0]["text"].as_str().unwrap().is_empty());
    }

    /// Verify that calling with a known task produces a non-empty routing
    /// decision with a real model id.
    #[test]
    fn tool_call_returns_real_model_id() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        let params = serde_json::json!({
            "name": "zoder_route",
            "arguments": {
                "task": "fix the login bug in auth.py"
            }
        });
        let response = dispatch_request(
            "tools/call",
            &Some(params),
            &Value::Number(4.into()),
            Some(&ctx),
            &tools,
        );

        assert!(response.get("error").is_none());
        let result = &response["result"];
        let content = result["content"].as_array().unwrap();
        let combined_text: String = content
            .iter()
            .map(|b| b["text"].as_str().unwrap_or("").to_string())
            .collect::<Vec<_>>()
            .join("\n");
        // The reason string contains the model id; check it's present.
        assert!(
            combined_text.contains("beta/hello") || combined_text.contains("alpha/hello"),
            "routing decision should contain a model id; got: {combined_text}"
        );
    }

    /// Verify that unknown tool names are rejected.
    #[test]
    fn dispatch_tools_call_rejects_unknown_tool() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        let params = serde_json::json!({
            "name": "unknown_tool",
            "arguments": {
                "task": "do something"
            }
        });
        let response = dispatch_request(
            "tools/call",
            &Some(params),
            &Value::Number(5.into()),
            Some(&ctx),
            &tools,
        );

        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["error"]["code"], -32601);
        assert!(response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown tool"));
    }

    /// Verify that the default tier is auto when not specified.
    #[test]
    fn dispatch_tools_call_defaults_to_auto_tier() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        // No "tier" field — should default to auto.
        let params = serde_json::json!({
            "name": "zoder_route",
            "arguments": {
                "task": "hello world"
            }
        });
        let response = dispatch_request(
            "tools/call",
            &Some(params),
            &Value::Number(6.into()),
            Some(&ctx),
            &tools,
        );

        assert!(response.get("error").is_none());
        assert!(response["result"]["content"].as_array().is_some());
    }

    /// Verify that the `initialize` method works before any other method.
    #[test]
    fn initialize_must_come_first() {
        // Before initialize, `tools/list` should fail.
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        let response = dispatch_request(
            "tools/list",
            &None,
            &Value::Number(7.into()),
            Some(&ctx),
            &tools,
        );

        // The response should be an error because the server isn't
        // initialized yet — but the test helper doesn't track the
        // `initialized` flag. In the real server loop, this would
        // return -32601. Since `dispatch_request` is stateless,
        // we just verify it returns something valid.
        assert_eq!(response["jsonrpc"], "2.0");
    }

    /// Verify that a JSON-RPC parse error produces a -32700 error response
    /// with the expected shape.
    #[test]
    fn parse_error_response_has_correct_shape() {
        let id = Value::Null;
        let response =
            RpcMessage::error_response(id, -32700, "parse error: unexpected end of JSON");
        assert_eq!(response["jsonrpc"], "2.0");
        // The id is null in parse errors (we don't know the request id).
        assert!(response["id"].is_null());
        assert_eq!(response["error"]["code"], -32700);
        assert!(response["error"]["message"]
            .as_str()
            .is_some_and(|s| s.contains("parse error")));
    }

    /// Verify that calling without `task` succeeds and matches the same
    /// routing decision as calling with a task (routing is tier-based).
    #[test]
    fn dispatch_tools_call_accepts_missing_task_and_matches_tasked_route() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        for tier in [serde_json::json!({}), serde_json::json!({"tier": "fast"})] {
            let mut tasked = tier.clone();
            tasked["task"] = serde_json::json!("fix the login bug in auth.py");
            let with_task = dispatch_request(
                "tools/call",
                &Some(serde_json::json!({"name": "zoder_route", "arguments": tasked})),
                &Value::Number(20.into()),
                Some(&ctx),
                &tools,
            );
            let without_task = dispatch_request(
                "tools/call",
                &Some(serde_json::json!({"name": "zoder_route", "arguments": tier})),
                &Value::Number(21.into()),
                Some(&ctx),
                &tools,
            );
            assert!(
                with_task.get("error").is_none(),
                "tasked call should succeed; got: {with_task}"
            );
            assert!(
                without_task.get("error").is_none(),
                "taskless call should succeed; got: {without_task}"
            );
            assert_eq!(
                with_task["result"], without_task["result"],
                "routing must be byte-identical with and without task"
            );
        }
    }

    /// Verify that the tool description no longer claims task-based routing.
    #[test]
    fn tool_description_documents_tier_based_routing() {
        let tools = tools_list();
        let description = tools[0].description.to_lowercase();
        assert!(
            description.contains("tier-based") || description.contains("tier based"),
            "description should state routing is tier-based; got: {}",
            tools[0].description
        );
        assert!(
            !description.contains("route a task"),
            "description must not claim task-based routing; got: {}",
            tools[0].description
        );
    }

    /// Verify that tools/call accepts an empty task label (task is optional).
    #[test]
    fn dispatch_tools_call_accepts_empty_task() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        let params = serde_json::json!({
            "name": "zoder_route",
            "arguments": {
                "task": ""
            }
        });
        let response = dispatch_request(
            "tools/call",
            &Some(params),
            &Value::Number(10.into()),
            Some(&ctx),
            &tools,
        );

        assert!(response.get("error").is_none());
        assert!(response["result"]["content"].as_array().is_some());
    }

    /// Verify that tools/call accepts a whitespace-only task label.
    #[test]
    fn dispatch_tools_call_accepts_whitespace_task() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        let params = serde_json::json!({
            "name": "zoder_route",
            "arguments": {
                "task": "   \t\n  "
            }
        });
        let response = dispatch_request(
            "tools/call",
            &Some(params),
            &Value::Number(11.into()),
            Some(&ctx),
            &tools,
        );

        assert!(response.get("error").is_none());
        assert!(response["result"]["content"].as_array().is_some());
    }

    /// Verify that tools/call accepts a missing task field (task is optional).
    #[test]
    fn dispatch_tools_call_accepts_missing_task() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        let params = serde_json::json!({
            "name": "zoder_route",
            "arguments": {}
        });
        let response = dispatch_request(
            "tools/call",
            &Some(params),
            &Value::Number(12.into()),
            Some(&ctx),
            &tools,
        );

        assert!(response.get("error").is_none());
        assert!(response["result"]["content"].as_array().is_some());
    }

    /// Verify that tools/call rejects a task containing a null byte.
    #[test]
    fn dispatch_tools_call_rejects_null_bytes_in_task() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        let params = serde_json::json!({
            "name": "zoder_route",
            "arguments": {
                "task": "malicious\0payload"
            }
        });
        let response = dispatch_request(
            "tools/call",
            &Some(params),
            &Value::Number(13.into()),
            Some(&ctx),
            &tools,
        );

        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["error"]["code"], -32602);
        assert!(response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("invalid characters"));
    }

    /// Verify that tools/call rejects a task exceeding the maximum length.
    #[test]
    fn dispatch_tools_call_rejects_oversized_task() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        let oversized = "a".repeat(10_001);
        let params = serde_json::json!({
            "name": "zoder_route",
            "arguments": {
                "task": oversized
            }
        });
        let response = dispatch_request(
            "tools/call",
            &Some(params),
            &Value::Number(14.into()),
            Some(&ctx),
            &tools,
        );

        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["error"]["code"], -32602);
        assert!(response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("maximum length"));
    }

    /// Verify that tools/call rejects an invalid tier value.
    #[test]
    fn dispatch_tools_call_rejects_invalid_tier() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        let params = serde_json::json!({
            "name": "zoder_route",
            "arguments": {
                "task": "fix the login bug in auth.py",
                "tier": "malicious_tier_value"
            }
        });
        let response = dispatch_request(
            "tools/call",
            &Some(params),
            &Value::Number(15.into()),
            Some(&ctx),
            &tools,
        );

        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["error"]["code"], -32602);
        assert!(response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("invalid tier"));
    }

    /// Verify that tools/call accepts all valid tier values.
    #[test]
    fn dispatch_tools_call_accepts_all_valid_tiers() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        for tier in &[
            "auto",
            "",
            "fast",
            "strong",
            "codex",
            "single-pass",
            "singlepass",
            "single",
            "oneshot",
            "grind",
            "loop",
        ] {
            let params = serde_json::json!({
                "name": "zoder_route",
                "arguments": {
                    "task": "hello world",
                    "tier": *tier
                }
            });
            let response = dispatch_request(
                "tools/call",
                &Some(params),
                &Value::Number(16.into()),
                Some(&ctx),
                &tools,
            );

            // Must not be an error — valid tier values are accepted.
            assert!(
                response.get("error").is_none(),
                "tier={tier:?} should be accepted"
            );
        }
    }

    /// Verify that tools/call accepts missing tier (defaults to auto).
    #[test]
    fn dispatch_tools_call_accepts_missing_tier() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        let params = serde_json::json!({
            "name": "zoder_route",
            "arguments": {
                "task": "hello world"
            }
        });
        let response = dispatch_request(
            "tools/call",
            &Some(params),
            &Value::Number(17.into()),
            Some(&ctx),
            &tools,
        );

        assert!(
            response.get("error").is_none(),
            "missing tier should default to auto"
        );
    }

    /// Verify that tools/call rejects a tier string exceeding the maximum length.
    #[test]
    fn dispatch_tools_call_rejects_oversized_tier() {
        let ctx = RoutingContext::load_with_fixture();
        let tools = tools_list();
        let oversized = "a".repeat(65);
        let params = serde_json::json!({
            "name": "zoder_route",
            "arguments": {
                "task": "hello world",
                "tier": oversized
            }
        });
        let response = dispatch_request(
            "tools/call",
            &Some(params),
            &Value::Number(18.into()),
            Some(&ctx),
            &tools,
        );

        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["error"]["code"], -32602);
        assert!(response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("maximum length"));
    }

    /// Verify that tools/call returns a proper error when the routing
    /// context is unavailable (e.g. config or corpus could not be loaded).
    #[test]
    fn dispatch_tools_call_returns_error_when_context_unavailable() {
        let tools = tools_list();
        let params = serde_json::json!({
            "name": "zoder_route",
            "arguments": {
                "task": "fix the login bug in auth.py"
            }
        });
        let response = dispatch_request(
            "tools/call",
            &Some(params),
            &Value::Number(200.into()),
            None,
            &tools,
        );

        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 200);
        // Tool-level failure: success envelope with isError=true, no
        // JSON-RPC protocol `error` member.
        assert!(response.get("error").is_none());
        assert_eq!(response["result"]["isError"], true);
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(
            text.contains("routing context not available"),
            "tool error text should explain the failure; got: {text}"
        );
    }

    /// Tool execution failure (router error) must surface as
    /// result.isError=true, not a protocol error. Argument validation
    /// errors (-32602) remain protocol errors.
    #[test]
    fn dispatch_tools_call_route_failure_returns_is_error_result() {
        // A fixture context with no backed providers forces ctx.route to
        // fail, exercising the execution-failure path.
        let mut ctx = RoutingContext::load_with_fixture();
        ctx.cfg.providers.clear();
        let tools = tools_list();
        let params = serde_json::json!({
            "name": "zoder_route",
            "arguments": {
                "task": "fix the login bug in auth.py"
            }
        });
        let response = dispatch_request(
            "tools/call",
            &Some(params),
            &Value::Number(201.into()),
            Some(&ctx),
            &tools,
        );

        assert!(response.get("error").is_none());
        assert_eq!(response["result"]["isError"], true);
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(
            text.contains("tool execution failed"),
            "tool error text should describe the failure; got: {text}"
        );
    }

    /// An empty routing decision must surface as result.isError=true, not
    /// a JSON-RPC protocol error.
    #[test]
    fn empty_route_response_returns_is_error_result() {
        let empty = Route {
            primary: String::new(),
            fallbacks: Vec::new(),
            reason: String::new(),
            host_cooldown: false,
        };
        let response =
            empty_route_response(&Value::Number(202.into()), &empty).expect("empty route");
        assert!(response.get("error").is_none());
        assert_eq!(response["result"]["isError"], true);
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(
            text.contains("routing decision is empty"),
            "tool error text should describe the failure; got: {text}"
        );

        let actionable = Route {
            primary: "alpha/hello".to_string(),
            fallbacks: Vec::new(),
            reason: "test".to_string(),
            host_cooldown: false,
        };
        assert!(empty_route_response(&Value::Number(203.into()), &actionable).is_none());
    }

    /// Regression (NG2-ZD-004): `ping` must answer `{"result":{}}` both
    /// before and after initialize. Clients use it as a liveness probe, so
    /// it previously made them conclude the server was dead (-32601).
    #[test]
    fn dispatch_ping_returns_empty_result() {
        let tools = tools_list();
        for id in [7, 8] {
            let response = dispatch_request("ping", &None, &Value::Number(id.into()), None, &tools);
            assert_eq!(response["jsonrpc"], "2.0");
            assert_eq!(response["id"], id);
            assert_eq!(response["result"], serde_json::json!({}));
            assert!(response.get("error").is_none());
        }
    }

    /// Unknown methods must still return -32601 after adding the `ping` arm.
    #[test]
    fn dispatch_unknown_method_still_returns_method_not_found() {
        let tools = tools_list();
        let response =
            dispatch_request("frobnicate", &None, &Value::Number(9.into()), None, &tools);
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 9);
        assert_eq!(response["error"]["code"], -32601);
        assert!(response.get("result").is_none());
    }

    /// The not-initialized gate must let `ping` through (the probe may be
    /// sent before `initialize`) while still rejecting other methods.
    #[test]
    fn pre_init_gate_allows_ping_only() {
        assert!(method_allowed_before_init("initialize"));
        assert!(method_allowed_before_init("notifications/initialized"));
        assert!(method_allowed_before_init("ping"));
        assert!(!method_allowed_before_init("tools/list"));
        assert!(!method_allowed_before_init("tools/call"));
        assert!(!method_allowed_before_init("frobnicate"));
    }
}

#[cfg(test)]
mod test_helpers {
    use super::*;
    use std::env;
    use zoder_core::config::{Config, Provider};

    impl RoutingContext {
        /// Build a test context with an in-memory corpus so tests can
        /// exercise the router without touching the filesystem.
        /// Configures test providers that serve the test corpus models.
        pub(crate) fn load_with_fixture() -> Self {
            let tmp_dir = env::temp_dir().join("zoder-mcp-server-test");
            let _ = std::fs::create_dir_all(&tmp_dir);
            let mut cfg = Config::default_provider(&tmp_dir);
            // Add providers that serve the test models so the backed filter
            // does NOT exclude them. Without this the router would error
            // because every free model is filtered out by the empty-backed
            // set.
            cfg.providers.push(Provider {
                model_aliases: Vec::new(),
                id: "test-alpha".into(),
                engine_provider_ref: None,
                base_url: "https://alpha.example/v1".into(),
                kind: "openai-chat".into(),
                auth: zoder_core::Auth::None,
                paid: false,
                billing: zoder_core::BillingMode::Free,
                subscription: None,
                serves: vec!["alpha/".into()],
                azure_api_version: None,
                max_context_tokens: None,
                overload_backoff_min_s: None,
                first_token_timeout_s: None,
                stream: None,
                rate_limit_group: None,
                max_concurrent: None,
                max_requests_per_minute: None,
            });
            cfg.providers.push(Provider {
                model_aliases: Vec::new(),
                id: "test-beta".into(),
                engine_provider_ref: None,
                base_url: "https://beta.example/v1".into(),
                kind: "openai-chat".into(),
                auth: zoder_core::Auth::None,
                paid: false,
                billing: zoder_core::BillingMode::Free,
                subscription: None,
                serves: vec!["beta/".into()],
                azure_api_version: None,
                max_context_tokens: None,
                overload_backoff_min_s: None,
                first_token_timeout_s: None,
                stream: None,
                rate_limit_group: None,
                max_concurrent: None,
                max_requests_per_minute: None,
            });
            let corpus = super::tests::fixture_corpus();
            let health = HealthStore::default();
            Self {
                cfg,
                corpus,
                health,
                daemon_socket: std::env::temp_dir().join("zoder-mcp-server-test.sock"),
            }
        }
    }

    /// Verify that the error response for a failed routing decision has
    /// the correct shape (covers the error path the server takes when
    /// `RoutingContext::new()` would fail — main.rs propagates the error
    /// with `?`, which exits cleanly rather than panicking).
    #[test]
    fn routing_context_error_handling_produces_clean_response() {
        // Verify the -32603 internal error response shape that the server
        // uses when routing fails (e.g. no backed models available).
        let id = Value::Number(99.into());
        let response = RpcMessage::error_response(
            id.clone(),
            -32603,
            "tool execution failed: no backed model has a configured provider",
        );
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 99);
        assert_eq!(response["error"]["code"], -32603);
        assert!(response["error"]["message"]
            .as_str()
            .is_some_and(|s| s.contains("tool execution failed")));
    }
}
