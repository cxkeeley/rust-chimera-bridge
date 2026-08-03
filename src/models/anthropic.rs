use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The top-level Anthropic request body received from Claude Code.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicRequest {
    pub messages: Vec<AnthropicMessage>,
    #[serde(default)]
    pub system: Option<SystemBlock>,
    pub tools: Option<Vec<AnthropicTool>>,
    pub tool_choice: Option<ToolChoice>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    #[serde(default)]
    pub top_p: Option<f64>,
    #[serde(default)]
    pub stop_sequences: Option<Vec<String>>,
    pub stream: Option<bool>,
    pub metadata: Option<Value>,
    pub thinking: Option<ThinkingConfig>,
    #[serde(default)]
    pub output_config: Option<OutputConfig>,

    // DeepSeek Anthropic API compatibility fields
    pub user_id: Option<String>,
    pub effort: Option<String>,
    pub disable_parallel_tool_use: Option<bool>,
}

/// Thinking configuration (Claude 4.6+ adaptive thinking).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThinkingConfig {
    #[serde(rename = "type")]
    pub thinking_type: String,
    #[serde(default)]
    pub budget_tokens: Option<u32>,
}

/// Output configuration for adaptive thinking (Claude 4.6+).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputConfig {
    #[serde(default)]
    pub effort: Option<String>,
}

/// A single message in the conversation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicMessage {
    pub role: String,
    #[serde(default)]
    pub content: ContentBlock,
}

/// Content can be a plain string or an array of typed content blocks.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ContentBlock {
    String(String),
    Blocks(Vec<ContentBlockItem>),
}

impl Default for ContentBlock {
    fn default() -> Self {
        ContentBlock::String(String::new())
    }
}

/// Individual content block items within a message.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ContentBlockItem {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image")]
    Image { source: ImageSource },
    #[serde(rename = "document")]
    Document { source: DocumentSource },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: ContentBlock,
    },
    #[serde(rename = "thinking")]
    Thinking {
        thinking: String,
        signature: Option<String>,
    },
}

/// Source of an image content block.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageSource {
    #[serde(rename = "type")]
    pub source_type: String,
    #[serde(default)]
    pub media_type: Option<String>,
    #[serde(default)]
    pub data: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
}

/// Source of a document content block.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentSource {
    #[serde(rename = "type")]
    pub source_type: String,
    #[serde(default)]
    pub media_type: Option<String>,
    #[serde(default)]
    pub data: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
}

/// The system prompt — can be a plain string or an array of blocks with cache_control.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SystemBlock {
    String(String),
    Blocks(Vec<SystemBlockItem>),
}

/// A single system prompt block.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemBlockItem {
    #[serde(rename = "type")]
    pub block_type: String,
    pub text: String,
    pub cache_control: Option<CacheControl>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheControl {
    #[serde(rename = "type")]
    pub cache_type: String,
}

/// A tool definition in Anthropic format.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicTool {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Option<Value>,
}

/// Tool choice configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolChoice {
    #[serde(rename = "type")]
    pub choice_type: String,
    pub name: Option<String>,
}

// ── SSE Event Types (what the bridge emits to Claude Code) ──────────────────

/// An SSE event in Anthropic format.
#[derive(Debug, Clone)]
pub enum SseEvent {
    MessageStart {
        id: String,
        model: String,
    },
    ContentBlockStart {
        index: u32,
        block: ContentBlockStartType,
    },
    ContentBlockDelta {
        index: u32,
        delta: ContentDeltaType,
    },
    ContentBlockStop {
        index: u32,
    },
    MessageDelta {
        stop_reason: String,
        input_tokens: u32,
        output_tokens: u32,
    },
    MessageStop,
    Error {
        message: String,
    },
}

/// The type of content block being started.
#[derive(Debug, Clone)]
pub enum ContentBlockStartType {
    Text,
    Thinking { signature: String },
    ToolUse { id: String, name: String },
}

/// The type of delta within a content block.
#[derive(Debug, Clone)]
pub enum ContentDeltaType {
    TextDelta(String),
    ThinkingDelta(String),
    InputJsonDelta(String),
}
