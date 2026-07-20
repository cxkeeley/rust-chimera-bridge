use serde_json::Value;

use crate::config::Config;
use crate::models::anthropic::{
    AnthropicMessage, AnthropicRequest, AnthropicTool, ContentBlock, ContentBlockItem, SystemBlock,
};
use crate::models::openai::{
    OpenAIFunctionCall, OpenAIMessage, OpenAIRequest, OpenAITool, OpenAIToolCall,
    OpenAIFunctionDef,
};

/// Translate an Anthropic request to an OpenAI-compatible request.
/// Follows vLLM's conversion pattern:
/// 1. Extract system prompt (top-level `system` field + inline `role: system` messages)
/// 2. Convert content blocks (text→text, image→image_url, tool_use→tool_calls, tool_result→tool)
/// 3. Map tool_choice (auto→auto, any→required, tool→named function)
/// 4. Convert tool schemas (input_schema → parameters, inline, no $ref/$defs)
pub fn translate_request(
    anthropic: AnthropicRequest,
    config: &Config,
    persona: &Option<String>,
) -> OpenAIRequest {
    // ── Step 1: Extract system prompt ────────────────────────────────────
    let sys_p = extract_system_prompt(&anthropic.system);
    tracing::debug!(sys_p_len = sys_p.len(), "[translate] System prompt extracted");

    // ── Step 2: Translate messages ──────────────────────────────────────
    let mut messages: Vec<OpenAIMessage> = Vec::new();
    let mut system_extra = String::new();
    tracing::debug!(msg_count = anthropic.messages.len(), "[translate] Translating messages");

    for (i, msg) in anthropic.messages.iter().enumerate() {
        if msg.role == "system" {
            // Merge inline system messages into the system prompt
            // (ornith model requires system message to be at the very beginning)
            if let Some(text) = extract_message_text(msg) {
                if !system_extra.is_empty() {
                    system_extra.push_str("\n\n");
                }
                system_extra.push_str(&text);
            }
            tracing::debug!(idx = i, "[translate] Inline system message merged into system prompt");
            continue;
        }
        let translated = translate_message(msg);
        tracing::debug!(
            idx = i, role = %translated.role,
            content_len = translated.content.as_ref().map(|c| c.len()).unwrap_or(0),
            has_tool_calls = translated.tool_calls.is_some(),
            "[translate] Message translated"
        );
        messages.push(translated);
    }

    // Build final system prompt: persona + top-level system + inline system messages
    let mut combined_sys = String::new();
    if let Some(persona_text) = persona {
        combined_sys.push_str(persona_text);
    }
    if !sys_p.is_empty() {
        if !combined_sys.is_empty() { combined_sys.push_str("\n\n"); }
        combined_sys.push_str(&sys_p);
    }
    if !system_extra.is_empty() {
        if !combined_sys.is_empty() { combined_sys.push_str("\n\n"); }
        combined_sys.push_str(&system_extra);
    }

    if !combined_sys.is_empty() {
        messages.insert(0, OpenAIMessage {
            role: "system".to_string(),
            content: Some(combined_sys),
            tool_calls: None,
            tool_call_id: None,
        });
    }

    // Merge consecutive same-role messages
    let pre_merge = messages.len();
    messages = merge_messages(messages);
    tracing::debug!(before = pre_merge, after = messages.len(), "[translate] Messages merged");

    // ── Step 3: Fix missing tool responses ────────────────────────────────
    // Some open-source models send tool_calls without corresponding tool_results.
    // Inject "[No response received]" placeholders to prevent Claude Code from
    // hanging waiting for a response.
    let injected = fix_missing_tool_responses(&mut messages);
    if injected > 0 {
        tracing::warn!("[translate] Injected {} missing tool response(s)", injected);
    }

    // ── Step 4: Convert tools ───────────────────────────────────────────
    let mut tools: Option<Vec<OpenAITool>> = None;
    let mut tool_choice: Option<Value> = None;

    if let Some(anthropic_tools) = &anthropic.tools {
        tracing::debug!(count = anthropic_tools.len(), "[translate] Converting tool schemas");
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
        tracing::debug!(choice_type = %tc.choice_type, "[translate] Mapping tool_choice");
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

    // ── Step 5: Build the final payload ─────────────────────────────────
    let mut req = OpenAIRequest {
        model: config.upstream.model.clone(),
        messages,
        stream: true,
        temperature: Some(anthropic.temperature.unwrap_or(config.model.temperature)),
        top_p: anthropic.top_p,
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
    if let Some(user_id) = &anthropic.user_id {
        if user_id.len() <= 256 {
            let sanitized: String = user_id.chars().filter(|&c| c.is_ascii_graphic() || c == ' ').collect();
            if !sanitized.is_empty() {
                tracing::debug!(user = %sanitized, "[translate] Mapped user_id → user");
                req.user = Some(sanitized);
            }
        }
    }

    if let Some(effort) = &anthropic.effort {
        if ["low", "medium", "high"].contains(&effort.as_str()) {
            tracing::debug!(effort = %effort, "[translate] Mapped effort → reasoning_effort");
            req.reasoning_effort = Some(effort.clone());
        }
    }

    // Map adaptive thinking config (Claude 4.6+) to reasoning_effort
    if let Some(thinking) = &anthropic.thinking {
        match thinking.thinking_type.as_str() {
            "enabled" => {
                if let Some(budget) = thinking.budget_tokens {
                    let effort = match budget {
                        0 => "none".to_string(),
                        1..=2048 => "low".to_string(),
                        2049..=8192 => "medium".to_string(),
                        _ => "high".to_string(),
                    };
                    tracing::debug!(budget = budget, effort = %effort, "[translate] Mapped thinking.budget_tokens → reasoning_effort");
                    req.reasoning_effort = Some(effort);
                }
            }
            "adaptive" | "auto" => {
                // Check output_config.effort first (Claude 4.6+)
                if let Some(oc) = &anthropic.output_config {
                    if let Some(effort) = &oc.effort {
                        let effort = effort.to_lowercase();
                        if ["low", "medium", "high", "none", "auto"].contains(&effort.as_str()) {
                            tracing::debug!(effort = %effort, "[translate] Mapped output_config.effort → reasoning_effort");
                            req.reasoning_effort = Some(effort);
                        }
                    }
                } else {
                    // Default to "high" for adaptive thinking without explicit effort
                    tracing::debug!("[translate] Adaptive thinking without effort — defaulting to high");
                    req.reasoning_effort = Some("high".to_string());
                }
            }
            "disabled" => {
                tracing::debug!("[translate] Thinking disabled — setting reasoning_effort=none");
                req.reasoning_effort = Some("none".to_string());
            }
            _ => {}
        }
    }

    if anthropic.disable_parallel_tool_use == Some(true) {
        tracing::debug!("[translate] Setting parallel_tool_calls=false");
        req.parallel_tool_calls = Some(false);
    }

    if config.model.stream_usage_enabled {
        tracing::debug!("[translate] Adding stream_options with include_usage");
        req.stream_options = Some(serde_json::json!({"include_usage": true}));
    }

    let roles: Vec<String> = req.messages.iter().map(|m| m.role.clone()).collect();
    tracing::debug!(
        roles = ?roles,
        "[translate] Message roles in order"
    );

    let payload_json = serde_json::to_string(&req).unwrap_or_default();
    tracing::debug!(
        payload_bytes = payload_json.len(),
        msg_count = req.messages.len(),
        tool_count = req.tools.as_ref().map(|t| t.len()).unwrap_or(0),
        model = %req.model,
        "[translate] Final OpenAI payload built"
    );

    req
}

/// Extract the system prompt from either a string or a list of blocks.
fn extract_system_prompt(system: &Option<SystemBlock>) -> String {
    match system {
        None => String::new(),
        Some(SystemBlock::String(s)) => s.clone(),
        Some(SystemBlock::Blocks(blocks)) => {
            // Log block summary for diagnostics
            let summary: Vec<String> = blocks
                .iter()
                .map(|b| format!("{}({}b,cc={})", b.block_type, b.text.len(), b.cache_control.is_some()))
                .collect();
            tracing::debug!(blocks = ?summary, "[translate] System prompt blocks");

            let text: String = blocks
                .iter()
                .filter(|b| b.block_type == "text")
                .map(|b| b.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");

            // Log full system prompt text for persona refinement (first 10000 chars)
            let log_text = if text.len() > 10000 { &text[..10000] } else { &text };
            tracing::debug!(
                sys_len = text.len(),
                sys_preview = %log_text,
                "[translate] System prompt full text"
            );

            text
        }
    }
}

/// Extract plain text content from an Anthropic message (handles both string and block content).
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
                content: if text.is_empty() { None } else { Some(text.clone()) },
                tool_calls: None,
                tool_call_id: None,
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
                    content: if text.is_empty() { None } else { Some(text) },
                    tool_calls: None,
                    tool_call_id: None,
                }
            }
        }
    }
}

/// Translate assistant message blocks (text + image + tool_use → content + tool_calls).
fn translate_assistant_blocks(blocks: &[ContentBlockItem]) -> OpenAIMessage {
    let mut text_parts: Vec<String> = Vec::new();
    let mut tool_calls: Vec<OpenAIToolCall> = Vec::new();

    for block in blocks {
        match block {
            ContentBlockItem::Text { text } => {
                if !text.is_empty() {
                    text_parts.push(text.clone());
                }
            }
            ContentBlockItem::Image { source } => {
                let image_url = if source.source_type == "base64" {
                    let media_type = source.media_type.as_deref().unwrap_or("application/octet-stream");
                    let data = source.data.as_deref().unwrap_or("");
                    format!("data:{};base64,{}", media_type, data)
                } else {
                    source.url.as_deref().unwrap_or("").to_string()
                };
                if !image_url.is_empty() {
                    text_parts.push(format!("[Image: {}]", image_url));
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
            ContentBlockItem::Thinking { .. } => {}
            _ => {}
        }
    }

    let has_tool_calls = !tool_calls.is_empty();
    let content = if text_parts.is_empty() {
        // BytePlus requires content field — send empty string if we have tool_calls
        if has_tool_calls { Some(String::new()) } else { None }
    } else {
        Some(text_parts.join(""))
    };

    OpenAIMessage {
        role: "assistant".to_string(),
        content,
        tool_calls: if has_tool_calls { Some(tool_calls) } else { None },
        tool_call_id: None,
    }
}

/// Translate user message blocks (text + image + document + tool_result → user + tool messages).
fn translate_user_blocks(blocks: &[ContentBlockItem]) -> OpenAIMessage {
    let mut text_parts: Vec<String> = Vec::new();
    let mut _has_media = false;

    for block in blocks {
        match block {
            ContentBlockItem::Text { text } => {
                if !text.is_empty() {
                    text_parts.push(text.clone());
                }
            }
            ContentBlockItem::Image { source } => {
                _has_media = true;
                // Convert Anthropic image to OpenAI image_url format
                let image_url = if source.source_type == "base64" {
                    let media_type = source.media_type.as_deref().unwrap_or("application/octet-stream");
                    let data = source.data.as_deref().unwrap_or("");
                    format!("data:{};base64,{}", media_type, data)
                } else {
                    source.url.as_deref().unwrap_or("").to_string()
                };
                if !image_url.is_empty() {
                    text_parts.push(format!("[Image: {}]", image_url));
                }
            }
            ContentBlockItem::Document { source } => {
                _has_media = true;
                // Convert Anthropic document to inline text representation
                let doc_url = if source.source_type == "base64" {
                    let media_type = source.media_type.as_deref().unwrap_or("application/octet-stream");
                    let data = source.data.as_deref().unwrap_or("");
                    format!("data:{};base64,{}", media_type, data)
                } else {
                    source.url.as_deref().unwrap_or("").to_string()
                };
                if !doc_url.is_empty() {
                    text_parts.push(format!("[Document: {}]", doc_url));
                }
            }
            ContentBlockItem::ToolResult { tool_use_id, content } => {
                let result_text = extract_tool_result_text(content);
                return OpenAIMessage {
                    role: "tool".to_string(),
                    content: Some(result_text),
                    tool_calls: None,
                    tool_call_id: Some(tool_use_id.clone()),
                };
            }
            _ => {}
        }
    }

    let content = if text_parts.is_empty() {
        None
    } else {
        Some(text_parts.join("\n"))
    };

    OpenAIMessage {
        role: "user".to_string(),
        content,
        tool_calls: None,
        tool_call_id: None,
    }
}

/// Extract text from a tool result content block.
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
                .join("\n")
        }
    }
}

/// Convert an Anthropic tool definition to OpenAI format.
/// Inline tool schema — no $ref/$defs resolution (vLLM pattern).
fn convert_tool_schema(tool: &AnthropicTool) -> OpenAITool {
    OpenAITool {
        tool_type: "function".to_string(),
        function: OpenAIFunctionDef {
            name: tool.name.clone(),
            description: tool.description.clone(),
            parameters: tool.input_schema.clone(),
        },
    }
}

/// Merge consecutive messages with the same role.
fn merge_messages(messages: Vec<OpenAIMessage>) -> Vec<OpenAIMessage> {
    if messages.is_empty() {
        return messages;
    }

    let mut merged: Vec<OpenAIMessage> = Vec::new();
    for msg in messages {
        if let Some(last) = merged.last_mut() {
            if last.role == msg.role && msg.role != "tool" {
                if let Some(new_content) = &msg.content {
                    match &mut last.content {
                        Some(existing) => {
                            existing.push_str("\n\n");
                            existing.push_str(new_content);
                        }
                        None => {
                            last.content = Some(new_content.clone());
                        }
                    }
                }
                if let Some(new_calls) = msg.tool_calls {
                    match &mut last.tool_calls {
                        Some(existing) => existing.extend(new_calls),
                        None => last.tool_calls = Some(new_calls),
                    }
                }
                continue;
            }
        }
        merged.push(msg);
    }
    merged
}

/// Scan for assistant messages with tool_calls that have no corresponding
/// tool response in the following messages. Inject "[No response received]"
/// placeholders to prevent Claude Code from hanging.
///
/// Returns the number of missing responses injected.
fn fix_missing_tool_responses(messages: &mut Vec<OpenAIMessage>) -> usize {
    let mut injected = 0;
    let mut i = 0;
    while i < messages.len() {
        if messages[i].role == "assistant" {
            if let Some(tool_calls) = messages[i].tool_calls.as_ref() {
                if tool_calls.is_empty() {
                    i += 1;
                    continue;
                }

                // Collect tool_call IDs from this assistant message
                let call_ids: Vec<&str> = tool_calls.iter().filter_map(|tc| Some(tc.id.as_str())).collect();

                // Collect tool response IDs that immediately follow
                let mut responded_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
                let mut insert_pos = i + 1;
                for j in i + 1..messages.len() {
                    if messages[j].role == "tool" {
                        if let Some(ref id) = messages[j].tool_call_id {
                            responded_ids.insert(id.as_str());
                        }
                        insert_pos = j + 1;
                    } else {
                        break;
                    }
                }

                // Find missing IDs and inject placeholders
                let missing: Vec<String> = call_ids.into_iter().filter(|id| !responded_ids.contains(id)).map(|s| s.to_string()).collect();
                if !missing.is_empty() {
                    let pos = insert_pos.min(messages.len());
                    for (offset, id) in missing.iter().enumerate() {
                        messages.insert(pos + offset, OpenAIMessage {
                            role: "tool".to_string(),
                            content: Some("[No response received]".to_string()),
                            tool_calls: None,
                            tool_call_id: Some(id.clone()),
                        });
                    }
                    injected += missing.len();
                    i = insert_pos + missing.len();
                    continue;
                }
            }
        }
        i += 1;
    }
    injected
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_merge_messages_same_role() {
        let msgs = vec![
            OpenAIMessage {
                role: "user".to_string(),
                content: Some("hello".to_string()),
                tool_calls: None,
                tool_call_id: None,
            },
            OpenAIMessage {
                role: "user".to_string(),
                content: Some("world".to_string()),
                tool_calls: None,
                tool_call_id: None,
            },
        ];
        let merged = merge_messages(msgs);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].content.as_deref(), Some("hello\n\nworld"));
    }

    #[test]
    fn test_merge_messages_different_role() {
        let msgs = vec![
            OpenAIMessage {
                role: "user".to_string(),
                content: Some("hello".to_string()),
                tool_calls: None,
                tool_call_id: None,
            },
            OpenAIMessage {
                role: "assistant".to_string(),
                content: Some("hi".to_string()),
                tool_calls: None,
                tool_call_id: None,
            },
        ];
        let merged = merge_messages(msgs);
        assert_eq!(merged.len(), 2);
    }
}
