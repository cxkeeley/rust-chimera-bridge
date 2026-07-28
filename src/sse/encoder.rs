use crate::models::anthropic::{
    ContentBlockStartType, ContentDeltaType, SseEvent,
};

/// Format an Anthropic SSE event into its wire representation.
pub fn format_sse_event(event: &SseEvent) -> String {
    match event {
        SseEvent::MessageStart { id, model } => {
            format!(
                "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_{}\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"{}\",\"content\":[],\"stop_reason\":null,\"usage\":{{\"input_tokens\":0,\"output_tokens\":0}}}}}}\n\n",
                id, model
            )
        }
        SseEvent::ContentBlockStart { index, block } => {
            match block {
                ContentBlockStartType::Text => {
                    format!(
                        "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":{},\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n",
                        index
                    )
                }
                ContentBlockStartType::Thinking { signature } => {
                    format!(
                        "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":{},\"content_block\":{{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"sig_{}\"}}}}\n\n",
                        index, signature
                    )
                }
                ContentBlockStartType::ToolUse { id, name } => {
                    format!(
                        "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":{},\"content_block\":{{\"type\":\"tool_use\",\"id\":\"{}\",\"name\":\"{}\",\"input\":{{}}}}}}\n\n",
                        index, id, name
                    )
                }
            }
        }
        SseEvent::ContentBlockDelta { index, delta } => {
            match delta {
                ContentDeltaType::TextDelta(text) => {
                    let escaped = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string());
                    format!(
                        "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":{},\"delta\":{{\"type\":\"text_delta\",\"text\":{}}}}}\n\n",
                        index, escaped
                    )
                }
                ContentDeltaType::ThinkingDelta(text) => {
                    let escaped = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string());
                    format!(
                        "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":{},\"delta\":{{\"type\":\"thinking_delta\",\"thinking\":{}}}}}\n\n",
                        index, escaped
                    )
                }
                ContentDeltaType::InputJsonDelta(json) => {
                    // JSON-escape the partial_json value so embedded quotes,
                    // newlines, or other special characters from malformed
                    // upstream tool call arguments don't break the outer SSE
                    // JSON structure. (The upstream may return single-quoted,
                    // truncated, or otherwise broken JSON that fix_json()
                    // partially repairs but may still contain problematic chars.)
                    let escaped = serde_json::to_string(json).unwrap_or_else(|_| "\"\"".to_string());
                    format!(
                        "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":{},\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":{}}}}}\n\n",
                        index, escaped
                    )
                }
            }
        }
        SseEvent::ContentBlockStop { index } => {
            format!(
                "event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":{}}}\n\n",
                index
            )
        }
        SseEvent::MessageDelta { stop_reason, input_tokens, output_tokens, cached_tokens } => {
            if *cached_tokens > 0 {
                format!(
                    "event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"{}\",\"stop_sequence\":null}},\"usage\":{{\"input_tokens\":{},\"output_tokens\":{},\"cache_read_input_tokens\":{}}}}}\n\n",
                    stop_reason, input_tokens, output_tokens, cached_tokens
                )
            } else {
                format!(
                    "event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"{}\",\"stop_sequence\":null}},\"usage\":{{\"input_tokens\":{},\"output_tokens\":{}}}}}\n\n",
                    stop_reason, input_tokens, output_tokens
                )
            }
        }
        SseEvent::MessageStop => {
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string()
        }
        SseEvent::Error { message } => {
            let sanitized = message
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', " ")
                .replace('\r', "");
            format!(
                "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"Bridge Error: {}\"}}}}\n\n",
                sanitized
            )
        }
    }
}

