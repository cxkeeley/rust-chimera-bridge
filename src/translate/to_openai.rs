use serde_json::Value;

use crate::config::Config;
use crate::models::anthropic::{
    AnthropicMessage, AnthropicRequest, AnthropicTool, ContentBlock, ContentBlockItem, SystemBlock,
};
use crate::models::openai::{
    OpenAIFunctionCall, OpenAIMessage, OpenAIRequest, OpenAITool, OpenAIToolCall,
    OpenAIFunctionDef,
};

/// Convert a thinking budget to a reasoning_effort level.
/// Mirrors CLIProxyAPI's thinking.ConvertBudgetToLevel exactly.
fn convert_budget_to_level(budget: i64) -> Option<&'static str> {
    match budget {
        i64::MIN..=-2 => None,
        -1 => Some("auto"),
        0 => Some("none"),
        1..=512 => Some("minimal"),
        513..=1024 => Some("low"),
        1025..=8192 => Some("medium"),
        8193..=24576 => Some("high"),
        _ => Some("xhigh"),
    }
}

/// Check if a thinking signature is a valid GPT reasoning signature.
/// Mirrors CLIProxyAPI's IsValidGPTReasoningSignature — validates the
/// Fernet-like outer format (gAAAA prefix, base64url, proper structure).
fn is_valid_gpt_reasoning_signature(sig: &str) -> bool {
    let sig = sig.trim();
    if sig.is_empty() || sig.len() > 32 * 1024 * 1024 {
        return false;
    }
    // Must start with gAAAA (Fernet token prefix)
    if !sig.starts_with("gAAAA") {
        return false;
    }
    // Must be valid base64url
    if sig.contains('#') {
        return false;
    }
    for c in sig.chars() {
        match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '=' => continue,
            _ => return false,
        }
    }
    true
}
fn is_claude_code_attribution(text: &str) -> bool {
    text.trim_start().starts_with("x-anthropic-billing-header:")
}

/// Normalize object schema properties — ensure `properties` exists for `type: "object"`.
/// Mirrors CLIProxyAPI's normalizeObjectSchemaProperties.
fn normalize_schema_properties(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut new_map = map.clone();
            if new_map.get("type").and_then(|t| t.as_str()) == Some("object")
                && !new_map.contains_key("properties")
            {
                new_map.insert("properties".to_string(), Value::Object(serde_json::Map::new()));
            }
            for (key, val) in new_map.clone().iter() {
                new_map.insert(key.clone(), normalize_schema_properties(val));
            }
            Value::Object(new_map)
        }
        Value::Array(arr) => {
            Value::Array(arr.iter().map(normalize_schema_properties).collect())
        }
        _ => value.clone(),
    }
}

/// Translate an Anthropic request to an OpenAI-compatible request.
/// Mirrors CLIProxyAPI's ConvertClaudeRequestToOpenAI exactly.
pub fn translate_request(
    anthropic: AnthropicRequest,
    config: &Config,
    persona: &Option<String>,
) -> OpenAIRequest {
    // ── Step 1: Extract system prompt ────────────────────────────────────
    let sys_p = extract_system_prompt(&anthropic.system);

    // ── Step 2: Translate messages ──────────────────────────────────────
    let mut messages: Vec<OpenAIMessage> = Vec::new();
    let mut system_extra = String::new();

    for msg in &anthropic.messages {
        if msg.role == "system" {
            // Convert inline system messages to <system-reminder> wrapped user messages
            // (mirrors CLIProxyAPI's ClaudeMessageSystemReminderText)
            if let Some(text) = extract_message_text(msg) {
                if !system_extra.is_empty() {
                    system_extra.push_str("\n\n");
                }
                system_extra.push_str(&text);
            }
            continue;
        }
        let translated = translate_message(msg);
        messages.push(translated);
    }

    // Build final system prompt: persona + top-level system
    let mut combined_sys = String::new();
    if let Some(persona_text) = persona {
        combined_sys.push_str(persona_text);
    }
    if !sys_p.is_empty() {
        if !combined_sys.is_empty() { combined_sys.push_str("\n\n"); }
        combined_sys.push_str(&sys_p);
    }

    // Add system message if we have content
    if !combined_sys.is_empty() {
        messages.insert(0, OpenAIMessage {
            role: "system".to_string(),
            content: Some(serde_json::Value::String(combined_sys)),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });
    }

    // Add inline system messages as <system-reminder> wrapped user messages
    // (CLIProxyAPI emits these AFTER the system message, before other messages)
    if !system_extra.is_empty() {
        let reminder = format!("<system-reminder>\n{}\n</system-reminder>", system_extra);
        messages.push(OpenAIMessage {
            role: "user".to_string(),
            content: Some(serde_json::Value::String(reminder)),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });
    }

    // ── Step 3: Convert tools ───────────────────────────────────────────
    let mut tools: Option<Vec<OpenAITool>> = None;
    let mut tool_choice: Option<Value> = None;

    if let Some(anthropic_tools) = &anthropic.tools {
        let converted: Vec<OpenAITool> = anthropic_tools
            .iter()
            .map(convert_tool_schema)
            .collect();
        if !converted.is_empty() {
            tools = Some(converted);
        }
    }

    // Map tool_choice
    if let Some(tc) = &anthropic.tool_choice {
        tool_choice = Some(match tc.choice_type.as_str() {
            "auto" => Value::String("auto".to_string()),
            "any" => Value::String("required".to_string()),
            "tool" => {
                serde_json::json!({
                    "type": "function",
                    "function": {"name": tc.name.as_deref().unwrap_or("")}
                })
            }
            _ => Value::String("auto".to_string()),
        });
    }

    // ── Step 4: Build the final payload ─────────────────────────────────
    let mut req = OpenAIRequest {
        model: config.upstream.model.clone(),
        messages,
        stream: true,
        temperature: anthropic.temperature,
        top_p: if anthropic.temperature.is_none() { anthropic.top_p } else { None },
        max_tokens: Some(anthropic.max_tokens.unwrap_or(config.model.max_tokens)),
        tools,
        tool_choice,
        stop: anthropic.stop_sequences.map(|seqs| {
            if seqs.len() == 1 {
                Value::String(seqs.into_iter().next().unwrap())
            } else {
                Value::Array(seqs.into_iter().map(Value::String).collect())
            }
        }),
        user: None,
        reasoning_effort: None,
        parallel_tool_calls: None,
        stream_options: None,
    };

    // Map Anthropic-specific fields

    // user_id → user (mirrors CLIProxyAPI)
    if let Some(user_id) = &anthropic.user_id {
        if user_id.len() <= 256 {
            let sanitized: String = user_id.chars().filter(|&c| c.is_ascii_graphic() || c == ' ').collect();
            if !sanitized.is_empty() {
                req.user = Some(sanitized);
            }
        }
    }

    // disable_parallel_tool_use → parallel_tool_calls (mirrors CLIProxyAPI)
    if let Some(disable) = anthropic.disable_parallel_tool_use {
        req.parallel_tool_calls = Some(!disable);
    }

    // metadata passthrough (mirrors CLIProxyAPI)
    if let Some(metadata) = &anthropic.metadata {
        req.user = req.user.or_else(|| {
            metadata.get("user_id").and_then(|v| v.as_str()).map(|s| s.to_string())
        });
    }

    // stream_options.include_usage = true (mirrors CLIProxyAPI)
    // Request usage data in the final streaming chunk so that token statistics
    // are captured even when the upstream is an OpenAI-compatible provider.
    req.stream_options = Some(serde_json::json!({"include_usage": true}));

    // Thinking: Convert Claude thinking.budget_tokens to OpenAI reasoning_effort
    // Mirrors CLIProxyAPI's ConvertClaudeRequestToOpenAI thinking handling exactly.
    if let Some(thinking) = &anthropic.thinking {
        match thinking.thinking_type.as_str() {
            "enabled" => {
                if let Some(budget) = thinking.budget_tokens {
                    if let Some(effort) = convert_budget_to_level(budget as i64) {
                        req.reasoning_effort = Some(effort.to_string());
                    }
                } else {
                    // No budget_tokens specified, default to "auto"
                    req.reasoning_effort = Some("auto".to_string());
                }
            }
            "adaptive" | "auto" => {
                // Check output_config.effort first (Claude 4.6+)
                // Mirrors CLIProxyAPI's extractClaudeConfig: only set
                // reasoning_effort when effort is explicitly present.
                let mut has_effort = false;
                if let Some(oc) = &anthropic.output_config {
                    if let Some(effort) = &oc.effort {
                        let effort = effort.to_lowercase();
                        if !effort.is_empty() {
                            has_effort = true;
                            match effort.as_str() {
                                "none" => req.reasoning_effort = Some("none".to_string()),
                                "auto" => req.reasoning_effort = Some("auto".to_string()),
                                _ => req.reasoning_effort = Some(effort),
                            }
                        }
                    }
                }
                // If no explicit effort, passthrough (don't set reasoning_effort)
                // Mirrors CLIProxyAPI's extractClaudeConfig returning empty config.
                if !has_effort {
                    // Leave reasoning_effort unset — let upstream decide default
                }
            }
            "disabled" => {
                if let Some(effort) = convert_budget_to_level(0) {
                    req.reasoning_effort = Some(effort.to_string());
                }
            }
            _ => {}
        }
    }

    req
}

/// Extract the system prompt from either a string or a list of blocks.
/// Strips billing header attribution text (mirrors CLIProxyAPI).
fn extract_system_prompt(system: &Option<SystemBlock>) -> String {
    match system {
        None => String::new(),
        Some(SystemBlock::String(s)) => {
            if is_claude_code_attribution(s) || s.trim().is_empty() {
                String::new()
            } else {
                s.clone()
            }
        }
        Some(SystemBlock::Blocks(blocks)) => {
            let text: String = blocks
                .iter()
                .filter(|b| {
                    b.block_type == "text"
                        && !b.text.trim().is_empty()
                        && !is_claude_code_attribution(&b.text)
                })
                .map(|b| b.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            text
        }
    }
}

/// Extract plain text content from an Anthropic message.
fn extract_message_text(msg: &AnthropicMessage) -> Option<String> {
    match &msg.content {
        ContentBlock::String(s) => {
            if s.is_empty() { None } else { Some(s.clone()) }
        }
        ContentBlock::Blocks(blocks) => {
            let text: String = blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlockItem::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            if text.is_empty() { None } else { Some(text) }
        }
    }
}

/// Translate a single Anthropic message to OpenAI format.
fn translate_message(msg: &AnthropicMessage) -> OpenAIMessage {
    match &msg.content {
        ContentBlock::String(text) => {
            OpenAIMessage {
                role: msg.role.clone(),
                content: if text.is_empty() { None } else { Some(serde_json::Value::String(text.clone())) },
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            }
        }
        ContentBlock::Blocks(blocks) => {
            if msg.role == "assistant" {
                translate_assistant_blocks(blocks)
            } else if msg.role == "user" {
                translate_user_blocks(blocks)
            } else {
                let text: String = blocks
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlockItem::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                OpenAIMessage {
                    role: msg.role.clone(),
                    content: if text.is_empty() { None } else { Some(serde_json::Value::String(text)) },
                    tool_calls: None,
                    tool_call_id: None,
                    reasoning_content: None,
                }
            }
        }
    }
}

/// Translate assistant message blocks (text + image + tool_use → content + tool_calls).
/// Mirrors CLIProxyAPI's handling: thinking blocks with valid signatures → reasoning_content,
/// tool_use → tool_calls, text/image → content array.
fn translate_assistant_blocks(blocks: &[ContentBlockItem]) -> OpenAIMessage {
    let mut has_multimodal = false;
    let mut content_parts: Vec<serde_json::Value> = Vec::new();
    let mut text_only_parts: Vec<String> = Vec::new();
    let mut tool_calls: Vec<OpenAIToolCall> = Vec::new();
    let mut reasoning_parts: Vec<String> = Vec::new();

    for block in blocks {
        match block {
            ContentBlockItem::Text { text } => {
                if !text.is_empty() {
                    text_only_parts.push(text.clone());
                    content_parts.push(serde_json::json!({"type": "text", "text": text}));
                }
            }
            ContentBlockItem::Image { source } => {
                has_multimodal = true;
                let image_url = if source.source_type == "base64" {
                    let media_type = source.media_type.as_deref().unwrap_or("application/octet-stream");
                    let data = source.data.as_deref().unwrap_or("");
                    format!("data:{};base64,{}", media_type, data)
                } else {
                    source.url.as_deref().unwrap_or("").to_string()
                };
                if !image_url.is_empty() {
                    content_parts.push(serde_json::json!({
                        "type": "image_url",
                        "image_url": {"url": image_url}
                    }));
                }
            }
            ContentBlockItem::ToolUse { id, name, input } => {
                tool_calls.push(OpenAIToolCall {
                    id: id.clone(),
                    call_type: "function".to_string(),
                    function: OpenAIFunctionCall {
                        name: name.clone(),
                        arguments: serde_json::to_string(input).unwrap_or_else(|_| "{}".to_string()),
                    },
                });
            }
            ContentBlockItem::Thinking { thinking, signature: Some(sig) }
                if is_valid_gpt_reasoning_signature(sig) && !thinking.trim().is_empty() =>
            {
                reasoning_parts.push(thinking.clone());
            }
            _ => {}
        }
    }

    let has_tool_calls = !tool_calls.is_empty();
    let has_reasoning = !reasoning_parts.is_empty();
    let reasoning_content = if has_reasoning {
        Some(reasoning_parts.join("\n\n"))
    } else {
        None
    };

    let content = if has_multimodal {
        if content_parts.is_empty() {
            if has_tool_calls { Some(serde_json::Value::String(String::new())) } else { None }
        } else {
            Some(serde_json::Value::Array(content_parts))
        }
    } else {
        if text_only_parts.is_empty() {
            if has_tool_calls { Some(serde_json::Value::String(String::new())) } else { None }
        } else {
            Some(serde_json::Value::String(text_only_parts.join("")))
        }
    };

    OpenAIMessage {
        role: "assistant".to_string(),
        content,
        tool_calls: if has_tool_calls { Some(tool_calls) } else { None },
        tool_call_id: None,
        reasoning_content,
    }
}

/// Translate user message blocks (text + image + document + tool_result → user + tool messages).
/// Mirrors 9Router's claude-to-openai.js handling: images become proper
/// OpenAI image_url parts, not text-wrapped `[Image: ...]` placeholders.
fn translate_user_blocks(blocks: &[ContentBlockItem]) -> OpenAIMessage {
    let mut has_multimodal = false;
    let mut content_parts: Vec<serde_json::Value> = Vec::new();
    let mut text_only_parts: Vec<String> = Vec::new();

    for block in blocks {
        match block {
            ContentBlockItem::Text { text } => {
                if !text.is_empty() {
                    text_only_parts.push(text.clone());
                    content_parts.push(serde_json::json!({"type": "text", "text": text}));
                }
            }
            ContentBlockItem::Image { source } => {
                has_multimodal = true;
                let image_url = if source.source_type == "base64" {
                    let media_type = source.media_type.as_deref().unwrap_or("application/octet-stream");
                    let data = source.data.as_deref().unwrap_or("");
                    format!("data:{};base64,{}", media_type, data)
                } else {
                    source.url.as_deref().unwrap_or("").to_string()
                };
                if !image_url.is_empty() {
                    content_parts.push(serde_json::json!({
                        "type": "image_url",
                        "image_url": {"url": image_url}
                    }));
                }
            }
            ContentBlockItem::Document { source } => {
                has_multimodal = true;
                let doc_url = if source.source_type == "base64" {
                    let media_type = source.media_type.as_deref().unwrap_or("application/octet-stream");
                    let data = source.data.as_deref().unwrap_or("");
                    format!("data:{};base64,{}", media_type, data)
                } else {
                    source.url.as_deref().unwrap_or("").to_string()
                };
                if !doc_url.is_empty() {
                    content_parts.push(serde_json::json!({
                        "type": "image_url",
                        "image_url": {"url": doc_url}
                    }));
                }
            }
            ContentBlockItem::ToolResult { tool_use_id, content } => {
                let result_text = extract_tool_result_text(content);
                return OpenAIMessage {
                    role: "tool".to_string(),
                    content: Some(serde_json::Value::String(result_text)),
                    tool_calls: None,
                    tool_call_id: Some(tool_use_id.clone()),
                    reasoning_content: None,
                };
            }
            _ => {}
        }
    }

    let content = if content_parts.is_empty() {
        None
    } else if has_multimodal {
        // Array of content parts (text + image_url) — mirrors 9Router
        Some(serde_json::Value::Array(content_parts))
    } else {
        // Plain string for text-only — matches existing behavior
        Some(serde_json::Value::String(text_only_parts.join("\n")))
    };

    OpenAIMessage {
        role: "user".to_string(),
        content,
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    }
}

/// Extract text from a tool result content block.
/// Mirrors CLIProxyAPI's convertClaudeToolResultContent — joins text parts with "\n\n".
fn extract_tool_result_text(content: &ContentBlock) -> String {
    match content {
        ContentBlock::String(s) => s.clone(),
        ContentBlock::Blocks(blocks) => {
            blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlockItem::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n")
        }
    }
}

/// Convert an Anthropic tool definition to OpenAI format.
/// Mirrors CLIProxyAPI's normalizeObjectSchemaProperties for input_schema.
fn convert_tool_schema(tool: &AnthropicTool) -> OpenAITool {
    let parameters = tool.input_schema.as_ref().map(|schema| {
        normalize_schema_properties(schema)
    });

    OpenAITool {
        tool_type: "function".to_string(),
        function: OpenAIFunctionDef {
            name: tool.name.clone(),
            description: tool.description.clone(),
            parameters,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_convert_budget_to_level() {
        assert_eq!(convert_budget_to_level(-1), Some("auto"));
        assert_eq!(convert_budget_to_level(0), Some("none"));
        assert_eq!(convert_budget_to_level(1), Some("minimal"));
        assert_eq!(convert_budget_to_level(512), Some("minimal"));
        assert_eq!(convert_budget_to_level(513), Some("low"));
        assert_eq!(convert_budget_to_level(1024), Some("low"));
        assert_eq!(convert_budget_to_level(1025), Some("medium"));
        assert_eq!(convert_budget_to_level(8192), Some("medium"));
        assert_eq!(convert_budget_to_level(8193), Some("high"));
        assert_eq!(convert_budget_to_level(24576), Some("high"));
        assert_eq!(convert_budget_to_level(24577), Some("xhigh"));
        assert_eq!(convert_budget_to_level(100000), Some("xhigh"));
        assert_eq!(convert_budget_to_level(-2), None);
    }

    #[test]
    fn test_is_claude_code_attribution() {
        assert!(is_claude_code_attribution("x-anthropic-billing-header: test"));
        assert!(!is_claude_code_attribution("normal text"));
        assert!(!is_claude_code_attribution(""));
    }

    #[test]
    fn test_normalize_schema_properties() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {"name": {"type": "string"}}
        });
        let result = normalize_schema_properties(&schema);
        assert!(result.get("properties").is_some());

        // Should add empty properties for type: object without properties
        let schema2 = serde_json::json!({"type": "object"});
        let result2 = normalize_schema_properties(&schema2);
        assert_eq!(result2.get("properties").and_then(|p| p.as_object()).map(|o| o.len()), Some(0));

        // Should not modify non-object types
        let schema3 = serde_json::json!({"type": "string"});
        let result3 = normalize_schema_properties(&schema3);
        assert!(result3.get("properties").is_none());
    }
}
