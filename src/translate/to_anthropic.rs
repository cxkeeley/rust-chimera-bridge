use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use uuid::Uuid;

use crate::models::anthropic::{
    ContentBlockStartType, ContentDeltaType, SseEvent,
};
use crate::models::openai::{OpenAIStreamChunk, OpenAIToolCallDelta};

// ── Tool Call Sanitization ───────────────────────────────────────────────────

/// Tools that are allowed to have a "status" field in their arguments.
/// DeepSeek models often hallucinate a `status` field — strip it for all others.
const STATUS_ALLOWED: [&str; 1] = ["TaskUpdate"];

/// Safe default arguments for tools that commonly receive empty args from the model.
fn empty_args_default(name: &str) -> Option<serde_json::Value> {
    match name {
        "ls" => Some(serde_json::json!({"path": "."})),
        "Bash" => Some(serde_json::json!({"command": "echo 'no-op'"})),
        "Read" => Some(serde_json::json!({"file_path": "."})),
        _ => None,
    }
}

/// Sanitize tool call arguments to fix bad params from non-Anthropic models.
/// Currently handles:
/// - `Read`: clamp `limit` to 2000, convert string numbers to actual numbers,
///   validate `pages` is only present for PDF files
fn sanitize_tool_args(name: &str, args: &mut serde_json::Value) {
    if let Some(obj) = args.as_object_mut() {
        match name {
            "Read" => sanitize_read_args(obj),
            _ => {}
        }
    }
}

fn sanitize_read_args(args: &mut serde_json::Map<String, serde_json::Value>) {
    // Convert string limit/offset to numbers
    if let Some(limit) = args.get("limit") {
        if let Some(s) = limit.as_str() {
            if let Ok(n) = s.parse::<u32>() {
                args.insert("limit".to_string(), serde_json::Value::Number(n.into()));
            }
        }
    }
    if let Some(offset) = args.get("offset") {
        if let Some(s) = offset.as_str() {
            if let Ok(n) = s.parse::<i64>() {
                args.insert("offset".to_string(), serde_json::Value::Number(n.into()));
            }
        }
    }

    // Clamp limit to 2000
    if let Some(limit) = args.get("limit").and_then(|v| v.as_u64()) {
        let clamped = limit.min(2000);
        if clamped != limit {
            args.insert("limit".to_string(), serde_json::Value::Number(clamped.into()));
        }
    }

    // Remove negative offset
    if let Some(offset) = args.get("offset").and_then(|v| v.as_i64()) {
        if offset < 0 {
            args.remove("offset");
        }
    }

    // Validate pages: only valid for PDF files
    if args.contains_key("pages") {
        let has_pdf = args.get("file_path")
            .and_then(|v| v.as_str())
            .map(|p| p.to_lowercase().ends_with(".pdf"))
            .unwrap_or(false);
        if !has_pdf {
            args.remove("pages");
        } else if let Some(pages) = args.get("pages").and_then(|v| v.as_str()) {
            // Validate pages format (e.g. "1-5", "3")
            let valid = pages.len() <= 20 && pages.chars().all(|c| c.is_ascii_digit() || c == '-')
                && !pages.starts_with('-') && !pages.ends_with('-');
            if !valid {
                args.remove("pages");
            }
        }
    }
}

/// Counter for generating unique tool IDs.
static TOOL_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Sanitize a tool call ID to match Claude's expected format `^[a-zA-Z0-9_-]+$`.
/// Non-conforming characters are replaced with '_'; empty results get a generated fallback.
fn sanitize_tool_id(id: &str) -> String {
    let sanitized: String = id
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if sanitized.is_empty() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let count = TOOL_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("toolu_{}_{}", nanos, count)
    } else {
        sanitized
    }
}

/// Canonicalize a tool name: trim, strip leading underscores, lowercase.
fn canonical_tool_name(name: &str) -> String {
    name.trim().trim_start_matches('_').to_lowercase()
}

/// Build a tool name map from the original Claude request's tools array.
/// Maps canonical name → original name for case-insensitive lookup.
pub fn build_tools_list(tools: &Option<Vec<crate::models::anthropic::AnthropicTool>>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(tools) = tools {
        for tool in tools {
            let key = canonical_tool_name(&tool.name);
            if !key.is_empty() && !map.contains_key(&key) {
                map.insert(key, tool.name.clone());
            }
        }
    }
    map
}

/// Map an upstream tool name back to its original Claude Code name using the tool name map.
fn map_tool_name(tools_list: &HashMap<String, String>, name: &str) -> String {
    if name.is_empty() {
        return name.to_string();
    }
    let key = canonical_tool_name(name);
    if let Some(mapped) = tools_list.get(&key) {
        if !mapped.is_empty() {
            return mapped.clone();
        }
    }
    name.to_string()
}

/// Fix non-standard JSON that uses single quotes for strings (common in model output).
/// Converts single-quoted strings to double-quoted strings with proper escaping.
/// Matches CLIProxyAPI's util.FixJSON exactly.
fn fix_json(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let len = chars.len();
    let mut i = 0;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;

    while i < len {
        let c = chars[i];

        if in_double {
            out.push(c);
            if escaped {
                escaped = false;
                i += 1;
                continue;
            }
            if c == '\\' {
                escaped = true;
                i += 1;
                continue;
            }
            if c == '"' {
                in_double = false;
            }
            i += 1;
            continue;
        }

        if in_single {
            if escaped {
                escaped = false;
                match c {
                    'n' | 'r' | 't' | 'b' | 'f' | '/' | '"' => {
                        out.push('\\');
                        out.push(c);
                    }
                    '\\' => {
                        out.push_str("\\\\");
                    }
                    '\'' => {
                        out.push('\'');
                    }
                    'u' => {
                        out.push_str("\\u");
                        i += 1;
                        for _ in 0..4 {
                            if i < len && chars[i].is_ascii_hexdigit() {
                                out.push(chars[i]);
                                i += 1;
                            } else {
                                break;
                            }
                        }
                        continue; // already advanced i
                    }
                    _ => {
                        out.push('\\');
                        out.push(c);
                    }
                }
                i += 1;
                continue;
            }
            if c == '\\' {
                escaped = true;
                i += 1;
                continue;
            }
            if c == '\'' {
                out.push('"');
                in_single = false;
                i += 1;
                continue;
            }
            // Escape double quotes inside single-quoted strings
            if c == '"' {
                out.push('\\');
            }
            out.push(c);
            i += 1;
            continue;
        }

        // Outside any string
        if c == '"' {
            in_double = true;
            out.push(c);
        } else if c == '\'' {
            in_single = true;
            out.push('"');
        } else {
            out.push(c);
        }
        i += 1;
    }

    // Close unclosed single-quoted string
    if in_single {
        out.push('"');
    }

    out
}

/// Robustly parse raw JSON arguments string into a Value.
/// Handles single-quoted JSON, truncated JSON, and other model output quirks.
fn robust_parse_args(raw: &str) -> serde_json::Value {
    if raw.is_empty() {
        return serde_json::Value::Null;
    }

    // Step 1: Fix single-quoted JSON (common in model output)
    let fixed = fix_json(raw);

    // Step 2: Try direct parse
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&fixed) {
        return v;
    }

    // Step 3: Attempt JSON repair for truncated output
    let trimmed = fixed.trim();
    if !trimmed.ends_with('}') && !trimmed.ends_with(']') {
        // Try to find the last complete key-value pair
        if let Some(last_brace) = trimmed.rfind('}') {
            let candidate = &trimmed[..=last_brace];
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(candidate) {
                return v;
            }
        }
        // Try appending closing brace
        let repaired = format!("{}}}", trimmed);
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&repaired) {
            return v;
        }
    }

    serde_json::Value::Null
}

// ── Tool Call State ─────────────────────────────────────────────────────────

/// Tracks the state of an active tool call during streaming.
#[derive(Debug, Clone)]
struct ActiveTool {
    tool_id: String,
    name: String,
    args: String,
    block_index: u32,
    started: bool,
}

// ── SSE Translator ──────────────────────────────────────────────────────────

/// Converts OpenAI streaming chunks into Anthropic SSE events.
///
/// Mirrors CLIProxyAPI's ConvertOpenAIResponseToClaude logic:
/// - reasoning_content → thinking blocks
/// - finish_reason mapping (stop→end_turn, length→max_tokens, tool_calls→tool_use)
/// - Tool call start emitted during streaming when both name and ID are available
/// - Content blocks stopped on finish_reason, not just at finalize
/// - [DONE] marker triggers finalization
/// - Empty content fallback
pub struct SseTranslator {
    block_index: u32,
    thinking_started: bool,
    thinking_block_index: i32,
    text_started: bool,
    text_block_index: i32,
    active_tools: HashMap<u32, ActiveTool>,
    tool_call_block_indexes: HashMap<u32, u32>,
    saw_tool_call: bool,
    upstream_finish_reason: Option<String>,
    input_tokens: u32,
    output_tokens: u32,
    data_received: bool,
    tools_list: HashMap<String, String>,
    message_started: bool,
    content_blocks_stopped: bool,
    message_delta_sent: bool,
    message_stop_sent: bool,
    /// Whether the upstream request has thinking/reasoning enabled.
    /// When true, a minimal thinking placeholder is inserted before tool_use
    /// blocks if no thinking block is present (required by Anthropic API).
    thinking_enabled: bool,
}

impl SseTranslator {
    pub fn new(tools_list: HashMap<String, String>, thinking_enabled: bool) -> Self {
        Self {
            block_index: 0,
            thinking_started: false,
            thinking_block_index: -1,
            text_started: false,
            text_block_index: -1,
            active_tools: HashMap::new(),
            tool_call_block_indexes: HashMap::new(),
            saw_tool_call: false,
            upstream_finish_reason: None,
            input_tokens: 0,
            output_tokens: 0,
            data_received: false,
            tools_list,
            message_started: false,
            content_blocks_stopped: false,
            message_delta_sent: false,
            message_stop_sent: false,
            thinking_enabled,
        }
    }

    /// Process one OpenAI chunk and yield zero or more Anthropic SSE events.
    pub fn feed_chunk(&mut self, chunk: &OpenAIStreamChunk) -> Vec<SseEvent> {
        let mut events = Vec::new();
        self.data_received = true;

        if let Some(usage) = &chunk.usage {
            if let Some(pt) = usage.prompt_tokens {
                self.input_tokens = pt;
            }
            if let Some(ct) = usage.completion_tokens {
                self.output_tokens = ct;
            }
        }

        for choice in &chunk.choices {
            if let Some(reason) = &choice.finish_reason {
                self.upstream_finish_reason = Some(reason.clone());
            }

            let delta = &choice.delta;

            // ── Track message_start state (event emitted by handler) ─────────
            if !self.message_started {
                self.message_started = true;
            }

            // ── Reasoning / Thinking Content ──────────────────────────────
            if let Some(reasoning) = &delta.reasoning_content {
                self.emit_thinking(reasoning, &mut events);
            } else if let Some(reasoning) = &delta.reasoning {
                self.emit_thinking(reasoning, &mut events);
            }

            // ── Text Content ──────────────────────────────────────────────
            if let Some(content) = &delta.content {
                if !content.is_empty() {
                    self.emit_text(content, &mut events);
                }
            }

            // ── Tool Calls ────────────────────────────────────────────────
            if let Some(tool_calls) = &delta.tool_calls {
                for tc in tool_calls {
                    self.handle_tool_call(tc, &mut events);
                }
            }
        }

        // ── Handle finish_reason ──────────────────────────────────────────
        if let Some(reason) = &self.upstream_finish_reason {
            if !reason.is_empty() && !self.content_blocks_stopped {
                self.close_content_blocks_on_finish(&mut events);
            }
        }

        // ── Handle usage on finish_reason chunks ──────────────────────────
        if self.upstream_finish_reason.is_some() && !self.message_delta_sent {
            if let Some(usage) = &chunk.usage {
                if usage.prompt_tokens.is_some() || usage.completion_tokens.is_some() {
                    self.emit_message_delta(&mut events);
                }
            }
        }

        events
    }

    /// Handle the [DONE] marker — send final events.
    pub fn handle_done(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();

        // Close thinking block
        if self.thinking_started {
            events.push(SseEvent::ContentBlockStop {
                index: self.thinking_block_index as u32,
            });
            self.thinking_started = false;
            self.thinking_block_index = -1;
        }

        // Close text block
        self.stop_text_block(&mut events);

        // Close tool blocks if not already stopped
        if !self.content_blocks_stopped {
            self.close_tool_blocks(&mut events);
            self.content_blocks_stopped = true;
        }

        // Emit message_delta if not sent
        if !self.message_delta_sent {
            self.emit_message_delta_inner(&mut events);
        }

        // Emit message_stop
        self.emit_message_stop(&mut events);

        events
    }

    /// Finalize the stream — close open blocks and emit message_delta + message_stop.
    pub fn finalize(&mut self, upstream_fatal: bool) -> Vec<SseEvent> {
        let mut events = Vec::new();

        if upstream_fatal {
            self.close_open_blocks(&mut events);
            events.push(SseEvent::MessageDelta {
                stop_reason: "end_turn".to_string(),
                input_tokens: 0,
                output_tokens: 0,
            });
            events.push(SseEvent::MessageStop);
            return events;
        }

        // Close thinking block
        if self.thinking_started {
            events.push(SseEvent::ContentBlockStop {
                index: self.thinking_block_index as u32,
            });
            self.thinking_started = false;
            self.thinking_block_index = -1;

            // Anthropic API requires a text block after thinking
            if !self.text_started && self.active_tools.is_empty() {
                let idx = self.next_block_index();
                events.push(SseEvent::ContentBlockStart {
                    index: idx,
                    block: ContentBlockStartType::Text,
                });
                events.push(SseEvent::ContentBlockStop {
                    index: idx,
                });
            }
        }

        // Close text block
        self.stop_text_block(&mut events);

        // Empty upstream guard
        if self.block_index == 0 && self.active_tools.is_empty() {
            events.push(SseEvent::Error {
                message: "The upstream AI model closed the connection without generating any content. \
                          It may have crashed, timed out, or rejected the payload silently."
                    .to_string(),
            });
            events.push(SseEvent::ContentBlockStop { index: 0 });
        }

        // Close tool blocks if not already stopped
        if !self.content_blocks_stopped {
            self.close_tool_blocks(&mut events);
            self.content_blocks_stopped = true;
        }

        // Emit message_delta
        self.emit_message_delta_inner(&mut events);

        // Emit message_stop
        self.emit_message_stop(&mut events);

        events
    }

    pub fn data_received(&self) -> bool {
        self.data_received
    }

    // ── Private Helpers ──────────────────────────────────────────────────

    fn next_block_index(&mut self) -> u32 {
        let idx = self.block_index;
        self.block_index += 1;
        idx
    }

    fn tool_content_block_index(&mut self, openai_tool_index: u32) -> u32 {
        if let Some(&idx) = self.tool_call_block_indexes.get(&openai_tool_index) {
            return idx;
        }
        let idx = self.next_block_index();
        self.tool_call_block_indexes.insert(openai_tool_index, idx);
        idx
    }

    fn emit_thinking(&mut self, text: &str, events: &mut Vec<SseEvent>) {
        if text.is_empty() {
            return;
        }

        // Stop text block if active
        self.stop_text_block(events);

        if !self.thinking_started {
            if self.thinking_block_index == -1 {
                self.thinking_block_index = self.next_block_index() as i32;
            }
            events.push(SseEvent::ContentBlockStart {
                index: self.thinking_block_index as u32,
                block: ContentBlockStartType::Thinking {
                    signature: Uuid::new_v4().to_string()[..16].to_string(),
                },
            });
            self.thinking_started = true;
        }

        events.push(SseEvent::ContentBlockDelta {
            index: self.thinking_block_index as u32,
            delta: ContentDeltaType::ThinkingDelta(text.to_string()),
        });
    }

    fn emit_text(&mut self, text: &str, events: &mut Vec<SseEvent>) {
        if text.is_empty() {
            return;
        }

        // Stop thinking block if active
        if self.thinking_started {
            events.push(SseEvent::ContentBlockStop {
                index: self.thinking_block_index as u32,
            });
            self.thinking_started = false;
            self.thinking_block_index = -1;
        }

        if !self.text_started {
            if self.text_block_index == -1 {
                self.text_block_index = self.next_block_index() as i32;
            }
            events.push(SseEvent::ContentBlockStart {
                index: self.text_block_index as u32,
                block: ContentBlockStartType::Text,
            });
            self.text_started = true;
        }

        events.push(SseEvent::ContentBlockDelta {
            index: self.text_block_index as u32,
            delta: ContentDeltaType::TextDelta(text.to_string()),
        });
    }

    fn stop_text_block(&mut self, events: &mut Vec<SseEvent>) {
        if !self.text_started {
            return;
        }
        events.push(SseEvent::ContentBlockStop {
            index: self.text_block_index as u32,
        });
        self.text_started = false;
        self.text_block_index = -1;
    }

    fn handle_tool_call(&mut self, tc: &OpenAIToolCallDelta, events: &mut Vec<SseEvent>) {
        let idx = tc.index as u32;

        // Initialize accumulator if needed
        if !self.active_tools.contains_key(&idx) {
            // Stop thinking block
            if self.thinking_started {
                events.push(SseEvent::ContentBlockStop {
                    index: self.thinking_block_index as u32,
                });
                self.thinking_started = false;
                self.thinking_block_index = -1;

                // Anthropic API requires a text block after thinking
                if !self.text_started {
                    let text_idx = self.next_block_index();
                    events.push(SseEvent::ContentBlockStart {
                        index: text_idx,
                        block: ContentBlockStartType::Text,
                    });
                    events.push(SseEvent::ContentBlockStop {
                        index: text_idx,
                    });
                }
            }

            // Stop text block
            self.stop_text_block(events);

            // Get tool ID from upstream or generate one
            let tool_id = if let Some(upstream_id) = &tc.id {
                sanitize_tool_id(upstream_id)
            } else {
                format!("toolu_{}", Uuid::new_v4().to_string().replace('-', "")[..24].to_string())
            };

            self.active_tools.insert(idx, ActiveTool {
                tool_id,
                name: String::new(),
                args: String::new(),
                block_index: 0, // will be set when started
                started: false,
            });
        }

        // Check if we need to emit tool_use start — compute block index before mutable borrow
        let needs_start = self.active_tools.get(&idx)
            .map(|info| !info.started && !info.name.is_empty() && !info.tool_id.is_empty() && !self.content_blocks_stopped)
            .unwrap_or(false);

        let start_block_index = if needs_start {
            Some(self.tool_content_block_index(idx))
        } else {
            None
        };

        // If thinking is enabled and we're about to start a tool_use, pre-compute
        // the thinking placeholder block index before the mutable borrow.
        let needs_thinking_placeholder = needs_start && self.thinking_enabled && !self.thinking_started;
        let think_idx = if needs_thinking_placeholder {
            Some(self.next_block_index())
        } else {
            None
        };

        if let Some(info) = self.active_tools.get_mut(&idx) {
            if let Some(func) = &tc.function {
                // Only record name until content_block_start has been emitted
                if !info.started {
                    if let Some(name) = &func.name {
                        if !name.is_empty() {
                            info.name = map_tool_name(&self.tools_list, name);
                        }
                    }
                }

                // Handle function arguments
                if let Some(args) = &func.arguments {
                    if !args.is_empty() {
                        info.args.push_str(args);
                    }
                }
            }

            // Emit tool_use start when both name and ID are available
            if let Some(block_index) = start_block_index {
                // If thinking is enabled, insert a minimal thinking placeholder
                // before tool_use. Anthropic API requires a thinking block before
                // tool_use when thinking mode is active.
                if let Some(think_block_index) = think_idx {
                    events.push(SseEvent::ContentBlockStart {
                        index: think_block_index,
                        block: ContentBlockStartType::Thinking {
                            signature: Uuid::new_v4().to_string()[..16].to_string(),
                        },
                    });
                    events.push(SseEvent::ContentBlockDelta {
                        index: think_block_index,
                        delta: ContentDeltaType::ThinkingDelta(".".to_string()),
                    });
                    events.push(SseEvent::ContentBlockStop {
                        index: think_block_index,
                    });
                }

                info.block_index = block_index;
                let tool_id = info.tool_id.clone();
                let name = info.name.clone();
                events.push(SseEvent::ContentBlockStart {
                    index: block_index,
                    block: ContentBlockStartType::ToolUse {
                        id: tool_id,
                        name,
                    },
                });
                info.started = true;
                self.saw_tool_call = true;
            }

            // Send input_json_delta for accumulated arguments
            if info.started {
                if let Some(func) = &tc.function {
                    if let Some(args) = &func.arguments {
                        if !args.is_empty() {
                            // Apply FixJSON to handle single-quoted JSON from model
                            let fixed_args = fix_json(args);
                            // Wrap as JSON string for partial_json field
                            let json_delta = serde_json::to_string(&fixed_args)
                                .unwrap_or_else(|_| "\"\"".to_string());
                            events.push(SseEvent::ContentBlockDelta {
                                index: info.block_index,
                                delta: ContentDeltaType::InputJsonDelta(json_delta),
                            });
                        }
                    }
                }
            }
        }
    }

    fn close_content_blocks_on_finish(&mut self, events: &mut Vec<SseEvent>) {
        // Stop thinking block
        if self.thinking_started {
            events.push(SseEvent::ContentBlockStop {
                index: self.thinking_block_index as u32,
            });
            self.thinking_started = false;
            self.thinking_block_index = -1;
        }

        // Stop text block
        self.stop_text_block(events);

        // Close tool blocks
        if !self.content_blocks_stopped {
            self.close_tool_blocks(events);
            self.content_blocks_stopped = true;
        }
    }

    fn close_tool_blocks(&mut self, events: &mut Vec<SseEvent>) {
        let mut sorted_indexes: Vec<_> = self.active_tools.keys().copied().collect();
        sorted_indexes.sort();

        for openai_idx in sorted_indexes {
            // Take ownership of the tool info to avoid borrow conflicts
            let info = self.active_tools.remove(&openai_idx).unwrap();

            if info.started {
                // Tool was started during streaming — just send stop
                events.push(SseEvent::ContentBlockStop {
                    index: info.block_index,
                });
            } else {
                // Tool was never started — belated emit
                if info.name.is_empty() {
                    continue;
                }

                let block_index = self.tool_content_block_index(openai_idx);

                // Parse and sanitize arguments
                let mut args = robust_parse_args(&info.args);

                // Strip hallucinated "status" field
                if let Some(obj) = args.as_object_mut() {
                    if obj.contains_key("status") && !STATUS_ALLOWED.contains(&info.name.as_str()) {
                        obj.remove("status");
                        tracing::debug!("[finalize] Stripped hallucinated 'status' field from {} call", info.name);
                    }
                }

                // Sanitize tool-specific arguments (clamp limits, fix types, etc.)
                sanitize_tool_args(&info.name, &mut args);

                // Guard against empty-arg tool calls
                if args.is_null() || args.as_object().map_or(true, |o| o.is_empty()) {
                    if let Some(default) = empty_args_default(&info.name) {
                        tracing::warn!(
                            "[finalize] Empty args for '{}' — injecting safe default: {}",
                            info.name, default
                        );
                        args = default;
                    }
                }

                // Serialize args as JSON string for partial_json field
                let args_str = serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string());
                let args_json = serde_json::to_string(&args_str).unwrap_or_else(|_| "\"{}\"".to_string());

                events.push(SseEvent::ContentBlockStart {
                    index: block_index,
                    block: ContentBlockStartType::ToolUse {
                        id: info.tool_id.clone(),
                        name: info.name.clone(),
                    },
                });
                events.push(SseEvent::ContentBlockDelta {
                    index: block_index,
                    delta: ContentDeltaType::InputJsonDelta(args_json),
                });
                events.push(SseEvent::ContentBlockStop {
                    index: block_index,
                });

                self.saw_tool_call = true;
            }
        }
    }

    fn emit_message_delta(&mut self, events: &mut Vec<SseEvent>) {
        self.emit_message_delta_inner(events);
        self.emit_message_stop(events);
    }

    fn emit_message_delta_inner(&mut self, events: &mut Vec<SseEvent>) {
        if self.message_delta_sent {
            return;
        }

        let stop_reason = self.map_stop_reason();
        events.push(SseEvent::MessageDelta {
            stop_reason,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
        });
        self.message_delta_sent = true;
    }

    fn emit_message_stop(&mut self, events: &mut Vec<SseEvent>) {
        if self.message_stop_sent {
            return;
        }
        events.push(SseEvent::MessageStop);
        self.message_stop_sent = true;
    }

    fn map_stop_reason(&self) -> String {
        let effective = if self.saw_tool_call {
            "tool_calls"
        } else {
            self.upstream_finish_reason.as_deref().unwrap_or("stop")
        };

        match effective {
            "stop" => "end_turn",
            "length" => "max_tokens",
            "tool_calls" => "tool_use",
            "content_filter" => "end_turn",
            "function_call" => "tool_use",
            _ => "end_turn",
        }
        .to_string()
    }

    fn close_open_blocks(&self, events: &mut Vec<SseEvent>) {
        if self.thinking_started {
            events.push(SseEvent::ContentBlockStop {
                index: self.thinking_block_index as u32,
            });
        }
        if self.text_started {
            events.push(SseEvent::ContentBlockStop {
                index: self.text_block_index as u32,
            });
        }
        for (_, info) in &self.active_tools {
            if info.started {
                events.push(SseEvent::ContentBlockStop {
                    index: info.block_index,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::openai::{OpenAIChoice, OpenAIDelta, OpenAIStreamChunk};

    fn make_text_chunk(content: &str) -> OpenAIStreamChunk {
        OpenAIStreamChunk {
            choices: vec![OpenAIChoice {
                delta: OpenAIDelta {
                    content: Some(content.to_string()),
                    reasoning_content: None,
                    reasoning: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        }
    }

    fn make_reasoning_chunk(content: &str) -> OpenAIStreamChunk {
        OpenAIStreamChunk {
            choices: vec![OpenAIChoice {
                delta: OpenAIDelta {
                    content: None,
                    reasoning_content: Some(content.to_string()),
                    reasoning: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        }
    }

    #[test]
    fn test_text_content() {
        let mut translator = SseTranslator::new(HashMap::new(), false);
        let events = translator.feed_chunk(&make_text_chunk("Hello"));
        assert!(!events.is_empty());
        assert!(events.iter().any(|e| matches!(e, SseEvent::ContentBlockStart { .. })));
        assert!(events.iter().any(|e| matches!(e, SseEvent::ContentBlockDelta { .. })));
    }

    #[test]
    fn test_reasoning_content() {
        let mut translator = SseTranslator::new(HashMap::new(), false);
        let events = translator.feed_chunk(&make_reasoning_chunk("Let me think..."));
        assert!(!events.is_empty());
        assert!(events.iter().any(|e| matches!(e, SseEvent::ContentBlockStart { .. })));
    }

    #[test]
    fn test_finalize_empty() {
        let mut translator = SseTranslator::new(HashMap::new(), false);
        let events = translator.finalize(false);
        assert!(events.iter().any(|e| matches!(e, SseEvent::Error { .. })));
    }

    #[test]
    fn test_finalize_with_data() {
        let mut translator = SseTranslator::new(HashMap::new(), false);
        translator.feed_chunk(&make_text_chunk("Hello"));
        let events = translator.finalize(false);
        assert!(events.iter().any(|e| matches!(e, SseEvent::MessageDelta { .. })));
        assert!(events.iter().any(|e| matches!(e, SseEvent::MessageStop)));
    }

    #[test]
    fn test_finish_reason_mapping() {
        let mut translator = SseTranslator::new(HashMap::new(), false);
        translator.feed_chunk(&make_text_chunk("Hello"));
        let mut chunk = make_text_chunk("");
        chunk.choices[0].finish_reason = Some("stop".to_string());
        translator.feed_chunk(&chunk);
        let events = translator.finalize(false);
        let delta = events.iter().find(|e| matches!(e, SseEvent::MessageDelta { .. }));
        assert!(delta.is_some());
        if let Some(SseEvent::MessageDelta { stop_reason, .. }) = delta {
            assert_eq!(stop_reason, "end_turn");
        }
    }

    #[test]
    fn test_fix_json_single_quotes() {
        assert_eq!(fix_json("{'a': 1, 'b': '2'}"), "{\"a\": 1, \"b\": \"2\"}");
        assert_eq!(fix_json("{\"t\": 'He said \"hi\"'}"), "{\"t\": \"He said \\\"hi\\\"\"}");
        assert_eq!(fix_json("{'a': 'hello'}"), "{\"a\": \"hello\"}");
    }

    #[test]
    fn test_sanitize_tool_id() {
        assert_eq!(sanitize_tool_id("valid_id-123"), "valid_id-123");
        assert_eq!(sanitize_tool_id("id.with.dots"), "id_with_dots");
        assert_eq!(sanitize_tool_id("id:with:colons"), "id_with_colons");
    }

    #[test]
    fn test_canonical_tool_name() {
        assert_eq!(canonical_tool_name("Read"), "read");
        assert_eq!(canonical_tool_name("_Read"), "read");
        assert_eq!(canonical_tool_name("  Bash  "), "bash");
    }

    #[test]
    fn test_handle_done() {
        let mut translator = SseTranslator::new(HashMap::new(), false);
        translator.feed_chunk(&make_text_chunk("Hello"));
        let events = translator.handle_done();
        assert!(events.iter().any(|e| matches!(e, SseEvent::MessageDelta { .. })));
        assert!(events.iter().any(|e| matches!(e, SseEvent::MessageStop)));
    }
}
