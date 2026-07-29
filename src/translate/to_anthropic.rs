use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::models::anthropic::{
    ContentBlockStartType, ContentDeltaType, SseEvent,
};
use crate::models::openai::OpenAIStreamChunk;

// ── Tool ID Sanitization ─────────────────────────────────────────────────────

/// Regex pattern for valid Claude tool_use.id characters: [a-zA-Z0-9_-]
fn sanitize_tool_id(id: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let sanitized: String = id.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect();

    if sanitized.is_empty() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("toolu_{}_{}", now, count)
    } else {
        sanitized
    }
}

/// Extract reasoning text from a delta, supporting multiple vendor field names.
/// Mirrors 9Router's extractReasoningText:
///   - reasoning_content (DeepSeek, GLM, Qwen, Kimi, Step, Hunyuan)
///   - reasoning (some compat layers)
fn extract_reasoning_text(delta: &crate::models::openai::OpenAIDelta) -> Option<String> {
    if let Some(ref text) = delta.reasoning_content {
        if !text.is_empty() {
            return Some(text.clone());
        }
    }
    if let Some(ref text) = delta.reasoning {
        if !text.is_empty() {
            return Some(text.clone());
        }
    }
    None
}

/// Build a tool name map from the original Anthropic request tools.
/// Mirrors CLIProxyAPI's util.ToolNameMapFromClaudeRequest.
pub fn build_tools_list(tools: &Option<Vec<crate::models::anthropic::AnthropicTool>>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(tools) = tools {
        for tool in tools {
            let canonical = tool.name.trim().to_lowercase();
            if !canonical.is_empty() && !map.contains_key(&canonical) {
                map.insert(canonical, tool.name.clone());
            }
        }
    }
    map
}

/// Map a tool name using the canonical name map.
/// Mirrors CLIProxyAPI's util.MapToolName.
fn map_tool_name(tools_list: &HashMap<String, String>, name: &str) -> String {
    if name.is_empty() || tools_list.is_empty() {
        return name.to_string();
    }
    let canonical = name.trim().to_lowercase();
    if let Some(mapped) = tools_list.get(&canonical) {
        if !mapped.is_empty() {
            return mapped.clone();
        }
    }
    name.to_string()
}

// ── Fix JSON (single-quoted JSON repair) ─────────────────────────────────────

/// Fix single-quoted JSON by converting single quotes to double quotes.
/// Mirrors CLIProxyAPI's util.FixJSON exactly.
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
                        continue;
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
fn robust_parse_args(raw: &str) -> serde_json::Value {
    if raw.is_empty() {
        return serde_json::Value::Object(serde_json::Map::new());
    }

    // Step 1: Fix single-quoted JSON
    let fixed = fix_json(raw);

    // Step 2: Try direct parse
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&fixed) {
        return v;
    }

    // Step 3: Attempt JSON repair for truncated output
    let trimmed = fixed.trim();
    if !trimmed.ends_with('}') && !trimmed.ends_with(']') {
        if let Some(last_brace) = trimmed.rfind('}') {
            let candidate = &trimmed[..=last_brace];
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(candidate) {
                return v;
            }
        }
        let repaired = format!("{}}}", trimmed);
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&repaired) {
            return v;
        }
    }

    // Step 4: Absolute fallback — return empty object instead of null
    // so the Claude Code CLI never receives "input": null for a tool call.
    // A null input causes "input JSON failed to parse" errors on the client.
    serde_json::Value::Object(serde_json::Map::new())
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

/// State machine that translates OpenAI streaming chunks into Anthropic SSE events.
/// Mirrors 9Router's streaming translation approach.
pub struct SseTranslator {
    message_id: String,
    model: String,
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
    cached_tokens: u32,
    data_received: bool,
    tools_list: HashMap<String, String>,
    message_started: bool,
    content_blocks_stopped: bool,
    message_delta_sent: bool,
    message_stop_sent: bool,
    /// Set to true when chunk.usage data has been parsed from upstream.
    /// Used to decide whether to emit message_delta + message_stop at
    /// finish_reason time vs deferring to the usage-only chunk handler.
    has_usage: bool,
}

impl SseTranslator {
    pub fn new(tools_list: HashMap<String, String>, model: String) -> Self {
        Self {
            message_id: String::new(),
            model,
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
            cached_tokens: 0,
            data_received: false,
            tools_list,
            message_started: false,
            content_blocks_stopped: false,
            message_delta_sent: false,
            message_stop_sent: false,
            has_usage: false,
        }
    }

    /// Feed a single OpenAI streaming chunk and produce Anthropic SSE events.
    /// Mirrors CLIProxyAPI's convertOpenAIStreamingChunkToAnthropic.
    pub fn feed_chunk(&mut self, chunk: &OpenAIStreamChunk) -> Vec<SseEvent> {
        let mut events = Vec::new();

        // Handle usage information — read from every chunk before checking
        // choices, because the upstream may send usage in a final chunk that
        // has no choices array (just usage data). Mirrors dev branch behavior.
        if let Some(ref usage) = chunk.usage {
            let mut pt = 0u32;
            let mut ct = 0u32;
            let mut cached = 0u32;

            if let Some(prompt) = usage.prompt_tokens {
                pt = prompt;
            }
            if let Some(completion) = usage.completion_tokens {
                ct = completion;
            }
            if let Some(ref details) = usage.prompt_tokens_details {
                if let Some(c) = details.cached_tokens {
                    cached = c;
                }
                // Also subtract cache_creation_tokens from prompt_tokens
                // (mirrors 9Router's approach for accurate cache accounting)
                if let Some(cc) = details.cache_creation_tokens {
                    if cc > 0 {
                        if pt >= cc {
                            pt -= cc;
                        } else {
                            pt = 0;
                        }
                    }
                }
            }

            // Subtract cached tokens from input_tokens (mirrors CLIProxyAPI)
            if cached > 0 {
                if pt >= cached {
                    pt -= cached;
                } else {
                    pt = 0;
                }
            }

            self.input_tokens = pt;
            self.output_tokens = ct;
            self.cached_tokens = cached;
            self.has_usage = true;
        }

        if chunk.choices.is_empty() {
            // No choices in this chunk — may be a usage-only chunk.
            // Emit message_delta + message_stop if finish_reason already set
            // and we now have usage data.
            if self.upstream_finish_reason.is_some()
                && self.has_usage
                && !self.message_delta_sent
            {
                self.emit_message_delta(&mut events);
                if !self.message_stop_sent {
                    events.push(SseEvent::MessageStop);
                    self.message_stop_sent = true;
                }
            }
            return events;
        }

        let choice = &chunk.choices[0];
        let delta = &choice.delta;

        // Initialize message_id and model from the first chunk
        // (mirrors CLIProxyAPI's root.Get("id") and root.Get("model"))
        if !self.message_started {
            if let Some(ref id) = chunk.id {
                if !id.is_empty() {
                    self.message_id = id.clone();
                }
            }
            if self.message_id.is_empty() {
                self.message_id = format!("msg_{}", uuid::Uuid::new_v4().to_string().replace("-", ""));
            }
            if let Some(ref model) = chunk.model {
                if !model.is_empty() {
                    self.model = model.clone();
                }
            }
            self.data_received = true;
        }

        // Emit message_start on the very first chunk with data
        if !self.message_started && self.data_received {
            events.push(SseEvent::MessageStart {
                id: self.message_id.clone(),
                model: self.model.clone(),
            });
            self.message_started = true;
        }

        // Handle reasoning content delta (thinking blocks).
        // Supports multiple vendor shapes for broader upstream compatibility
        // (mirrors 9Router's extractReasoningText):
        //   - reasoning_content (DeepSeek, GLM, Qwen, Kimi)
        //   - reasoning (some compat layers)
        if let Some(reasoning_text) = extract_reasoning_text(delta) {
            if !reasoning_text.is_empty() {
                self.stop_text_block(&mut events);
                if !self.thinking_started {
                    if self.thinking_block_index == -1 {
                        self.thinking_block_index = self.block_index as i32;
                        self.block_index += 1;
                    }
                    events.push(SseEvent::ContentBlockStart {
                        index: self.thinking_block_index as u32,
                        block: ContentBlockStartType::Thinking {
                            signature: String::new(),
                        },
                    });
                    self.thinking_started = true;
                }
                events.push(SseEvent::ContentBlockDelta {
                    index: self.thinking_block_index as u32,
                    delta: ContentDeltaType::ThinkingDelta(reasoning_text),
                });
            }
        }

        // Handle content delta (text)
        if let Some(ref content) = delta.content {
            if !content.is_empty() {
                self.stop_thinking_block(&mut events);
                if !self.text_started {
                    if self.text_block_index == -1 {
                        self.text_block_index = self.block_index as i32;
                        self.block_index += 1;
                    }
                    events.push(SseEvent::ContentBlockStart {
                        index: self.text_block_index as u32,
                        block: ContentBlockStartType::Text,
                    });
                    self.text_started = true;
                }
                events.push(SseEvent::ContentBlockDelta {
                    index: self.text_block_index as u32,
                    delta: ContentDeltaType::TextDelta(content.clone()),
                });
            }
        }

        // Handle tool calls
        if let Some(ref tool_calls) = delta.tool_calls {
            // First, collect tool call data without borrowing self
            let mut tool_starts: Vec<(u32, String, String)> = Vec::new();

            for tc in tool_calls {
                let idx = tc.index as u32;
                let tool = self.active_tools.entry(idx).or_insert_with(|| ActiveTool {
                    tool_id: String::new(),
                    name: String::new(),
                    args: String::new(),
                    block_index: 0,
                    started: false,
                });

                // Handle tool call ID
                if let Some(ref id) = tc.id {
                    if !id.is_empty() {
                        tool.tool_id = id.clone();
                    }
                }

                // Handle function name and arguments
                if let Some(ref function) = tc.function {
                    if !tool.started {
                        if let Some(ref name) = function.name {
                            if !name.is_empty() {
                                tool.name = map_tool_name(&self.tools_list, name);
                            }
                        }
                    }
                    if let Some(ref args) = function.arguments {
                        if !args.is_empty() {
                            tool.args.push_str(args);
                        }
                    }
                }

                // Check if we should emit content_block_start
                if !tool.started && !tool.name.is_empty() && !tool.tool_id.is_empty() && !self.content_blocks_stopped {
                    tool_starts.push((idx, tool.tool_id.clone(), tool.name.clone()));
                }
            }

            // Emit starts outside the borrow of active_tools
            for (idx, tool_id, tool_name) in tool_starts {
                self.stop_thinking_block(&mut events);
                self.stop_text_block(&mut events);

                let block_idx = self.tool_content_block_index(idx);
                if let Some(tool) = self.active_tools.get_mut(&idx) {
                    tool.block_index = block_idx;
                    tool.started = true;
                }

                events.push(SseEvent::ContentBlockStart {
                    index: block_idx,
                    block: ContentBlockStartType::ToolUse {
                        id: sanitize_tool_id(&tool_id),
                        name: tool_name,
                    },
                });
                self.saw_tool_call = true;
            }
        }

        // Handle finish_reason — mirrors 9Router's openai-to-claude.js:224-257.
        // Three scenarios:
        //   1. Usage already available (has_usage=true): emit message_delta +
        //      message_stop immediately (in one shot, like 9Router).
        //   2. Usage arrives later (DeepSeek separate-chunk pattern): defer
        //      message_delta + message_stop to the empty-choices path above.
        //   3. No usage provider: finalize() safety net handles it.
        if let Some(ref finish_reason) = choice.finish_reason {
            if !finish_reason.is_empty() {
                let reason = if self.saw_tool_call {
                    "tool_calls".to_string()
                } else if finish_reason == "tool_calls" {
                    "stop".to_string()
                } else {
                    finish_reason.clone()
                };
                self.upstream_finish_reason = Some(reason);

                // Step 1: Close open content blocks
                self.close_open_blocks(&mut events);

                // Step 2: If usage is available, emit message_delta + message_stop now.
                // Otherwise defer to usage-only chunk or finalize() safety net.
                if !self.message_delta_sent && self.has_usage {
                    self.emit_message_delta(&mut events);
                    if !self.message_stop_sent {
                        events.push(SseEvent::MessageStop);
                        self.message_stop_sent = true;
                    }
                }
            }
        }

        events
    }

    /// Finalize the stream — safety net for upstreams that close without [DONE]
    /// or never sent usage data. Emits message_delta + message_stop if not yet
    /// sent, preventing client hangs.
    pub fn finalize(&mut self, upstream_fatal: bool) -> Vec<SseEvent> {
        let mut events = Vec::new();

        if !upstream_fatal && self.data_received {
            // Close any still-open blocks
            self.close_open_blocks(&mut events);

            // Emit message_delta if not sent (with whatever usage we have)
            if !self.message_delta_sent {
                self.emit_message_delta(&mut events);
            }

            // Emit message_stop if not sent — safety net so client never hangs
            if !self.message_stop_sent {
                events.push(SseEvent::MessageStop);
                self.message_stop_sent = true;
            }
        } else if upstream_fatal {
            events.push(SseEvent::Error {
                message: "Upstream connection failed".to_string(),
            });
        }

        events
    }

    #[allow(dead_code)]
    pub fn data_received(&self) -> bool {
        self.data_received
    }

    // ── Private helpers ──────────────────────────────────────────────────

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

    fn stop_thinking_block(&mut self, events: &mut Vec<SseEvent>) {
        if !self.thinking_started {
            return;
        }
        events.push(SseEvent::ContentBlockStop {
            index: self.thinking_block_index as u32,
        });
        self.thinking_started = false;
        self.thinking_block_index = -1;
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

    fn close_open_blocks(&mut self, events: &mut Vec<SseEvent>) {
        // Close thinking block
        if self.thinking_started {
            events.push(SseEvent::ContentBlockStop {
                index: self.thinking_block_index as u32,
            });
            self.thinking_started = false;
            self.thinking_block_index = -1;
        }

        // Close text block
        self.stop_text_block(events);

        // Close tool call blocks
        if !self.content_blocks_stopped {
            // Collect tool data first, then emit events
            let mut tool_data: Vec<(u32, String, u32, bool)> = Vec::new();
            let mut indices: Vec<u32> = self.active_tools.keys().copied().collect();
            indices.sort();

            for &idx in &indices {
                let (args, name, started) = if let Some(tool) = self.active_tools.get(&idx) {
                    (tool.args.clone(), tool.name.clone(), tool.started)
                } else {
                    continue;
                };

                if !started && name.is_empty() {
                    continue;
                }
                let block_idx = self.tool_content_block_index(idx);
                tool_data.push((idx, args, block_idx, started));
            }

            // Emit events outside the borrow
            for (_idx, args, block_idx, started) in &tool_data {
                if !started {
                    continue;
                }

                // Send final input_json_delta with all accumulated arguments
                if !args.is_empty() {
                    events.push(SseEvent::ContentBlockDelta {
                        index: *block_idx,
                        delta: ContentDeltaType::InputJsonDelta(fix_json(args)),
                    });
                }

                events.push(SseEvent::ContentBlockStop {
                    index: *block_idx,
                });
            }
            self.content_blocks_stopped = true;
        }
    }

    fn emit_message_delta(&mut self, events: &mut Vec<SseEvent>) {
        if self.message_delta_sent {
            return;
        }

        let stop_reason = self.map_stop_reason();
        events.push(SseEvent::MessageDelta {
            stop_reason,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cached_tokens: self.cached_tokens,
        });
        self.message_delta_sent = true;
    }

    fn map_stop_reason(&self) -> String {
        match self.upstream_finish_reason.as_deref() {
            Some("stop") => "end_turn".to_string(),
            Some("length") => "max_tokens".to_string(),
            Some("tool_calls") => "tool_use".to_string(),
            Some("content_filter") => "end_turn".to_string(),
            Some("function_call") => "tool_use".to_string(),
            Some(other) => other.to_string(),
            None => "end_turn".to_string(),
        }
    }
}

// ── Non-Streaming Response Builder ──────────────────────────────────────────

/// Build a non-streaming Anthropic response from accumulated SSE data.
/// Mirrors CLIProxyAPI's ConvertOpenAIResponseToClaudeNonStream.
pub fn build_nonstream_response(
    accumulated_sse: &str,
    tools_list: &HashMap<String, String>,
) -> serde_json::Value {
    // Parse the accumulated SSE data as JSON lines
    let mut message_id = String::new();
    let mut model = String::new();
    let mut content: Vec<serde_json::Value> = Vec::new();
    let mut stop_reason = String::new();
    let mut input_tokens: u64 = 0;
    let mut output_tokens: u64 = 0;
    let mut cached_tokens: u64 = 0;
    let mut has_tool_call = false;

    for line in accumulated_sse.lines() {
        if let Some(data) = line.strip_prefix("data: ") {
            if data == "[DONE]" {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(data) {
                if let Some(obj) = val.as_object() {
                    // Extract from the first complete response
                    if message_id.is_empty() {
                        if let Some(id) = obj.get("id").and_then(|v| v.as_str()) {
                            message_id = id.to_string();
                        }
                    }
                    if model.is_empty() {
                        if let Some(m) = obj.get("model").and_then(|v| v.as_str()) {
                            model = m.to_string();
                        }
                    }

                    // Extract choices
                    if let Some(choices) = obj.get("choices").and_then(|v| v.as_array()) {
                        if let Some(choice) = choices.first() {
                            if let Some(message) = choice.get("message") {
                                // Handle reasoning_content
                                if let Some(reasoning) = message.get("reasoning_content") {
                                    if let Some(text) = reasoning.as_str() {
                                        if !text.is_empty() {
                                            content.push(serde_json::json!({
                                                "type": "thinking",
                                                "thinking": text
                                            }));
                                        }
                                    }
                                }

                                // Handle text content
                                if let Some(text) = message.get("content").and_then(|v| v.as_str()) {
                                    if !text.is_empty() {
                                        content.push(serde_json::json!({
                                            "type": "text",
                                            "text": text
                                        }));
                                    }
                                }

                                // Handle tool calls
                                if let Some(tool_calls) = message.get("tool_calls").and_then(|v| v.as_array()) {
                                    for tc in tool_calls {
                                        has_tool_call = true;
                                        let tool_id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("");
                                        let func_name = tc.get("function.name").and_then(|v| v.as_str()).unwrap_or("");
                                        let args_str = tc.get("function.arguments").and_then(|v| v.as_str()).unwrap_or("{}");

                                        let mapped_name = map_tool_name(tools_list, func_name);
                                        let parsed_args = robust_parse_args(args_str);
                                        let final_args = if parsed_args.is_object() {
                                            parsed_args
                                        } else {
                                            serde_json::json!({})
                                        };

                                        content.push(serde_json::json!({
                                            "type": "tool_use",
                                            "id": sanitize_tool_id(tool_id),
                                            "name": mapped_name,
                                            "input": final_args
                                        }));
                                    }
                                }
                            }

                            // Handle finish_reason
                            if let Some(fr) = choice.get("finish_reason").and_then(|v| v.as_str()) {
                                stop_reason = match fr {
                                    "stop" => "end_turn",
                                    "length" => "max_tokens",
                                    "tool_calls" => "tool_use",
                                    "content_filter" => "end_turn",
                                    "function_call" => "tool_use",
                                    _ => "end_turn",
                                }.to_string();
                            }
                        }
                    }

                    // Extract usage
                    if let Some(usage) = obj.get("usage") {
                        if let Some(pt) = usage.get("prompt_tokens").and_then(|v| v.as_u64()) {
                            input_tokens = pt;
                        }
                        if let Some(ct) = usage.get("completion_tokens").and_then(|v| v.as_u64()) {
                            output_tokens = ct;
                        }
                        if let Some(cached) = usage.get("prompt_tokens_details.cached_tokens").and_then(|v| v.as_u64()) {
                            cached_tokens = cached;
                        }
                    }
                }
            }
        }
    }

    if stop_reason.is_empty() {
        stop_reason = if has_tool_call { "tool_use".to_string() } else { "end_turn".to_string() };
    }

    let mut usage = serde_json::json!({
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
    });
    if cached_tokens > 0 {
        usage.as_object_mut().unwrap().insert(
            "cache_read_input_tokens".to_string(),
            serde_json::json!(cached_tokens),
        );
    }

    serde_json::json!({
        "id": message_id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": usage,
    })
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_tool_id() {
        let id = sanitize_tool_id("valid_id-123");
        assert_eq!(id, "valid_id-123");

        let id2 = sanitize_tool_id("invalid chars!");
        assert_eq!(id2, "invalid_chars_");

        let id3 = sanitize_tool_id("");
        assert!(id3.starts_with("toolu_"));
    }

    #[test]
    fn test_canonical_tool_name() {
        let mut map = HashMap::new();
        map.insert("my_tool".to_string(), "My_Tool".to_string());

        assert_eq!(map_tool_name(&map, "My_Tool"), "My_Tool");
        assert_eq!(map_tool_name(&map, "my_tool"), "My_Tool");
        assert_eq!(map_tool_name(&map, "unknown"), "unknown");
        assert_eq!(map_tool_name(&HashMap::new(), "test"), "test");
    }

    #[test]
    fn test_fix_json_single_quotes() {
        let input = "{'key': 'value'}";
        let result = fix_json(input);
        assert_eq!(result, "{\"key\": \"value\"}");

        let input2 = "{'key': \"value\"}";
        let result2 = fix_json(input2);
        assert_eq!(result2, "{\"key\": \"value\"}");
    }

    #[test]
    fn test_finish_reason_mapping() {
        let mut translator = SseTranslator::new(HashMap::new(), String::new());
        translator.upstream_finish_reason = Some("stop".to_string());
        assert_eq!(translator.map_stop_reason(), "end_turn");

        translator.upstream_finish_reason = Some("length".to_string());
        assert_eq!(translator.map_stop_reason(), "max_tokens");

        translator.upstream_finish_reason = Some("tool_calls".to_string());
        assert_eq!(translator.map_stop_reason(), "tool_use");
    }

    #[test]
    fn test_text_content() {
        let mut translator = SseTranslator::new(HashMap::new(), String::new());
        let chunk = OpenAIStreamChunk {
            id: None,
            model: None,
            choices: vec![crate::models::openai::OpenAIChoice {
                delta: crate::models::openai::OpenAIDelta {
                    content: Some("Hello".to_string()),
                    reasoning_content: None,
                    reasoning: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        };

        let events = translator.feed_chunk(&chunk);
        assert!(!events.is_empty());
        assert!(translator.data_received());
    }

    #[test]
    fn test_reasoning_content() {
        let mut translator = SseTranslator::new(HashMap::new(), String::new());
        let chunk = OpenAIStreamChunk {
            id: None,
            model: None,
            choices: vec![crate::models::openai::OpenAIChoice {
                delta: crate::models::openai::OpenAIDelta {
                    content: None,
                    reasoning_content: Some("Let me think...".to_string()),
                    reasoning: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        };

        let events = translator.feed_chunk(&chunk);
        let has_thinking = events.iter().any(|e| matches!(e, SseEvent::ContentBlockStart { block: ContentBlockStartType::Thinking { .. }, .. }));
        assert!(has_thinking);
    }

    #[test]
    fn test_finish_reason_emits_message_stop() {
        // 9Router-aligned: finish_reason + usage in same chunk emits
        // message_delta + message_stop in one shot.
        let mut translator = SseTranslator::new(HashMap::new(), String::new());

        // First chunk: establish message_start
        let _first = translator.feed_chunk(&OpenAIStreamChunk {
            id: Some("test".to_string()),
            model: Some("test".to_string()),
            choices: vec![crate::models::openai::OpenAIChoice {
                delta: crate::models::openai::OpenAIDelta {
                    content: Some("hello".to_string()),
                    reasoning_content: None,
                    reasoning: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        });
        assert!(translator.message_started);

        // Second chunk: finish_reason WITH usage — should emit message_delta + message_stop
        let second = translator.feed_chunk(&OpenAIStreamChunk {
            id: None,
            model: None,
            choices: vec![crate::models::openai::OpenAIChoice {
                delta: crate::models::openai::OpenAIDelta {
                    content: Some("done".to_string()),
                    reasoning_content: None,
                    reasoning: None,
                    tool_calls: None,
                },
                finish_reason: Some("stop".to_string()),
            }],
            usage: Some(crate::models::openai::OpenAIUsage {
                prompt_tokens: Some(10),
                completion_tokens: Some(5),
                prompt_tokens_details: None,
            }),
        });

        let has_stop = second.iter().any(|e| matches!(e, SseEvent::MessageStop));
        let has_delta = second.iter().any(|e| matches!(e, SseEvent::MessageDelta { .. }));
        assert!(has_stop, "message_stop should be emitted when finish_reason + usage in same chunk");
        assert!(has_delta, "message_delta should be emitted when finish_reason + usage in same chunk");
        assert!(translator.message_stop_sent);
    }

    #[test]
    fn test_separate_usage_chunk() {
        // DeepSeek/Kunlun pattern: finish_reason in one chunk, usage in next
        // (choices empty). message_delta + message_stop should defer to the
        // usage-only chunk.
        let mut translator = SseTranslator::new(HashMap::new(), String::new());

        // First chunk: establish message_start
        let _first = translator.feed_chunk(&OpenAIStreamChunk {
            id: Some("test".to_string()),
            model: Some("test".to_string()),
            choices: vec![crate::models::openai::OpenAIChoice {
                delta: crate::models::openai::OpenAIDelta {
                    content: Some("hello".to_string()),
                    reasoning_content: None,
                    reasoning: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        });

        // Second chunk: finish_reason WITHOUT usage — should close blocks but
        // NOT emit message_delta or message_stop yet
        let second = translator.feed_chunk(&OpenAIStreamChunk {
            id: None,
            model: None,
            choices: vec![crate::models::openai::OpenAIChoice {
                delta: crate::models::openai::OpenAIDelta {
                    content: Some("done".to_string()),
                    reasoning_content: None,
                    reasoning: None,
                    tool_calls: None,
                },
                finish_reason: Some("stop".to_string()),
            }],
            usage: None,  // No usage in finish chunk
        });

        let has_stop = second.iter().any(|e| matches!(e, SseEvent::MessageStop));
        let has_delta = second.iter().any(|e| matches!(e, SseEvent::MessageDelta { .. }));
        assert!(!has_stop, "message_stop should NOT be emitted without usage");
        assert!(!has_delta, "message_delta should NOT be emitted without usage");
        assert!(translator.upstream_finish_reason.is_some());
        assert!(!translator.message_stop_sent);

        // Third chunk: empty choices WITH usage — should emit message_delta + message_stop
        let third = translator.feed_chunk(&OpenAIStreamChunk {
            id: None,
            model: None,
            choices: vec![],  // Empty choices = usage-only chunk
            usage: Some(crate::models::openai::OpenAIUsage {
                prompt_tokens: Some(10),
                completion_tokens: Some(5),
                prompt_tokens_details: None,
            }),
        });

        let has_stop3 = third.iter().any(|e| matches!(e, SseEvent::MessageStop));
        let has_delta3 = third.iter().any(|e| matches!(e, SseEvent::MessageDelta { .. }));
        assert!(has_stop3, "message_stop should be emitted on usage-only chunk");
        assert!(has_delta3, "message_delta should be emitted on usage-only chunk");
        assert!(translator.message_stop_sent);
    }

    #[test]
    fn test_finalize_safety_net() {
        // Provider without usage data: finish_reason without usage, no [DONE].
        // finalize() should emit message_delta + message_stop.
        let mut translator = SseTranslator::new(HashMap::new(), String::new());

        translator.data_received = true;
        translator.message_started = true;
        translator.upstream_finish_reason = Some("stop".to_string());
        // has_usage is false — no usage data ever arrived

        let events = translator.finalize(false);
        let has_stop = events.iter().any(|e| matches!(e, SseEvent::MessageStop));
        let has_delta = events.iter().any(|e| matches!(e, SseEvent::MessageDelta { .. }));
        assert!(has_stop, "finalize should emit message_stop as safety net");
        assert!(has_delta, "finalize should emit message_delta as safety net");
        assert!(translator.message_stop_sent);
    }

    #[test]
    fn test_finalize_empty() {
        let mut translator = SseTranslator::new(HashMap::new(), String::new());
        let events = translator.finalize(true);
        assert!(events.iter().any(|e| matches!(e, SseEvent::Error { .. })));
    }

    #[test]
    fn test_finalize_with_data() {
        let mut translator = SseTranslator::new(HashMap::new(), String::new());
        translator.data_received = true;
        translator.message_started = true;
        translator.upstream_finish_reason = Some("stop".to_string());

        let events = translator.finalize(false);
        assert!(!events.is_empty());
    }
}
