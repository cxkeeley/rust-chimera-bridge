# Chimera Bridge (Rust) — Architecture & Reference

> **Version:** 0.1.0  
> **Language:** Rust (Axum)  
> **Purpose:** OpenAI ↔ Anthropic protocol translator — a pure converter between two API formats

---

## Table of Contents

1. [Architecture Overview](#1-architecture-overview)
2. [Project Structure](#2-project-structure)
3. [Anthropic API Format (Input)](#3-anthropic-api-format-input)
4. [OpenAI API Format (Output)](#4-openai-api-format-output)
5. [Translation Engine](#5-translation-engine)
6. [SSE Streaming](#6-sse-streaming)
7. [Configuration](#7-configuration)
8. [Persona System](#8-persona-system)
9. [Noise Stripping (5-Layer Hardening)](#9-noise-stripping-5-layer-hardening)
10. [Security](#10-security)
11. [API Endpoints](#11-api-endpoints)
12. [Build & Deploy](#12-build--deploy)

---

## 1. Architecture Overview

```
┌─────────────────────────────────────────────────────────────────────┐
│                        Claude Code (Client)                         │
│                    Sends Anthropic-format requests                   │
│              POST /v1/messages (Anthropic SSE stream)               │
└──────────────────────────┬──────────────────────────────────────────┘
                           │
                           ▼
┌──────────────────────────────────────────────────────────────────────┐
│                     Chimera Bridge (Rust/Axum)                       │
│                                                                      │
│  ┌──────────────────────────────────────────────────────────────┐   │
│  │                   Request Pipeline                            │   │
│  │                                                               │   │
│  │  1. Payload Size Guard (413 on oversized)                     │   │
│  │  2. Rate Limiter (disabled by default)                        │   │
│  │  3. Anthropic → OpenAI Translation:                           │   │
│  │     a. Parse Anthropic messages (tool_use, tool_result, text) │   │
│  │     b. Merge consecutive same-role messages                   │   │
│  │     c. 5-layer noise stripping on system prompt               │   │
│  │     d. Inject persona (if load_persona=true)                  │   │
│  │     e. Map Anthropic fields → OpenAI equivalents              │   │
│  │  4. Stream to upstream (OpenAI-compatible API)                │   │
│  │  5. OpenAI SSE → Anthropic SSE Translation:                  │   │
│  │     a. reasoning_content → thinking blocks                    │   │
│  │     b. content → text_delta                                   │   │
│  │     c. tool_calls → tool_use blocks                           │   │
│  │     d. Strip leaked XML/DSML tags                             │   │
│  │     e. Tag-based thinking detection (configurable)            │   │
│  │     f. Empty-body crash guard                                 │   │
│  │     g. Top-level safety net (never empty 200)                 │   │
│  └──────────────────────────────────────────────────────────────┘   │
│                                                                      │
│  ┌──────────────────────────────────────────────────────────────┐   │
│  │              Core Modules                                     │   │
│  │  ┌──────────┐ ┌──────────────┐ ┌──────────┐ ┌───────────┐   │   │
│  │  │ Translate│ │     SSE      │ │ Security │ │   Proxy   │   │   │
│  │  │ (to/from)│ │ (parse/enc)  │ │ (CB, RL) │ │(handler,  │   │   │
│  │  │          │ │              │ │          │ │ stream,   │   │   │
│  │  │          │ │              │ │          │ │ sanitize) │   │   │
│  │  └──────────┘ └──────────────┘ └──────────┘ └───────────┘   │   │
│  └──────────────────────────────────────────────────────────────┘   │
└──────────────────────────┬──────────────────────────────────────────┘
                           │
                           ▼ POST /v1/chat/completions (OpenAI format)
┌──────────────────────────────────────────────────────────────────────┐
│                    Upstream API (OpenAI-compatible)                   │
│  DeepSeek v4 Flash / Qwen / vLLM / Ollama / TGI / JiuTian / etc.    │
│  Returns SSE stream with:                                            │
│  - reasoning_content (thinking)                                      │
│  - content (text)                                                    │
│  - tool_calls (function calls)                                       │
└──────────────────────────────────────────────────────────────────────┘
```

### Key Design Principle

The bridge is a **pure protocol converter** by default (`load_persona=false`). It translates between Anthropic and OpenAI formats without injecting any persona or identity. When `load_persona=true`, it loads a persona from a separate file and injects it into the system prompt.

---

## 2. Project Structure

```
rust_chimera_bridge/
├── Cargo.toml                    # Rust dependencies and build config
├── config.toml                   # Default configuration (TOML format)
├── persona.md                    # Optional persona file
├── src/
│   ├── main.rs                   # Entry point: load config, start server
│   ├── config.rs                 # Config loading (TOML + env overrides)
│   ├── server.rs                 # Axum server setup, routes, middleware
│   │
│   ├── models/
│   │   ├── mod.rs
│   │   ├── anthropic.rs          # Anthropic request/response types + SSE events
│   │   └── openai.rs             # OpenAI request/response types + stream chunks
│   │
│   ├── translate/
│   │   ├── mod.rs
│   │   ├── to_openai.rs          # Anthropic → OpenAI translation
│   │   └── to_anthropic.rs       # OpenAI SSE → Anthropic SSE state machine
│   │
│   ├── sse/
│   │   ├── mod.rs
│   │   ├── parser.rs             # OpenAI SSE stream parser
│   │   └── encoder.rs            # Anthropic SSE event encoder
│   │
│   ├── proxy/
│   │   ├── mod.rs
│   │   ├── handler.rs            # /v1/messages handler + all route handlers
│   │   ├── stream.rs             # Streaming orchestrator (retry, safety net)
│   │   └── sanitize.rs           # 5-layer noise stripping + XML tag stripper
│   │
│   ├── security/
│   │   ├── mod.rs
│   │   ├── circuit_breaker.rs    # NetworkCircuitBreaker
│   │   └── rate_limiter.rs       # RateLimiter
│   │
│   ├── persona/
│   │   ├── mod.rs
│   │   └── loader.rs             # Persona file loading
│   │
│   └── metrics/
│       ├── mod.rs
│       └── registry.rs           # Prometheus-compatible metrics
│
└── tests/                        # Test files
```

---

## 3. Anthropic API Format (Input)

### HTTP Request

```
POST /v1/messages
Host: api.anthropic.com
Authorization: Bearer sk-ant-...
Content-Type: application/json
anthropic-version: 2023-06-01
```

### Request Body

```json
{
  "model": "claude-sonnet-4-5",
  "max_tokens": 32768,
  "temperature": 1.0,
  "stream": true,

  "system": [
    {
      "type": "text",
      "text": "<claude_info>\nThe assistant is Claude, made by Anthropic.\n</claude_info>"
    },
    {
      "type": "text",
      "text": "...",
      "cache_control": { "type": "ephemeral" }
    }
  ],

  "messages": [
    {
      "role": "user",
      "content": [
        { "type": "text", "text": "hello" }
      ]
    },
    {
      "role": "assistant",
      "content": [
        { "type": "thinking", "thinking": "Let me think...", "signature": "sig_abc123" },
        { "type": "text", "text": "Hello! How can I help?" },
        {
          "type": "tool_use",
          "id": "toolu_01abc123",
          "name": "Bash",
          "input": { "command": "ls -la" }
        }
      ]
    },
    {
      "role": "user",
      "content": [
        {
          "type": "tool_result",
          "tool_use_id": "toolu_01abc123",
          "content": [
            { "type": "text", "text": "total 48\ndrwxr-xr-x ..." }
          ]
        }
      ]
    }
  ],

  "tools": [
    {
      "name": "Bash",
      "description": "Run commands in a bash shell",
      "input_schema": {
        "type": "object",
        "properties": {
          "command": { "type": "string" }
        },
        "required": ["command"]
      }
    }
  ],

  "tool_choice": { "type": "auto" },

  "metadata": {
    "user_id": "darwin-local"
  }
}
```

### Content Block Types

| Type | Fields | Description |
|------|--------|-------------|
| `text` | `text: String` | Plain text content |
| `thinking` | `thinking: String`, `signature: Option<String>` | Reasoning/thinking block |
| `tool_use` | `id: String`, `name: String`, `input: Value` | Tool call (ID must start with `toolu_`) |
| `tool_result` | `tool_use_id: String`, `content: ContentBlock` | Tool result |

### System Prompt Structure (What Claude Code Injects)

Claude Code sends `system` as a **list of content blocks**:

| Index | Type | Size | cache_control | Content |
|-------|------|------|---------------|---------|
| 0 | `text` | ~70 chars | None | `<claude_info>` static identity |
| 1 | `text` | ~57 chars | `ephemeral` | Instructions (cached) |
| 2 | `text` | ~6,800-7,050 chars | `ephemeral` | **Skills list + agent types + gitStatus** (cached) |

The massive skills list (~6,800 chars) is always in the **ephemeral cached block** (index 2). The bridge skips all `cache_control` blocks to eliminate it.

Additionally, a **~9,500-char `<system-reminder>` block** is injected into the **message content** (user/assistant turns). The bridge strips these from all messages.

### SSE Streaming Response (What the Bridge Emits)

```
event: message_start
data: {"type":"message_start","message":{"id":"msg_xxx","type":"message","role":"assistant","model":"...","content":[],"stop_reason":null,"usage":{"input_tokens":0,"output_tokens":0}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":"sig_xxx"}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Let me think..."}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hello!"}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"input_tokens":150,"output_tokens":42}}

event: message_stop
data: {"type":"message_stop"}
```

### Tool Use SSE Sequence

```
event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_01abc123","name":"Bash","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":"}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"ls -la\"}"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"input_tokens":200,"output_tokens":30}}

event: message_stop
data: {"type":"message_stop"}
```

### Critical Tool ID Requirement

Claude Code **rejects** any `tool_use` `id` that does not start with `toolu_`. DeepSeek returns `call_xxx` style IDs — the bridge must rewrite all tool IDs to `toolu_<hex>` before forwarding to Claude Code.

---

## 4. OpenAI API Format (Output)

### Request Body (What the Bridge Sends Upstream)

```json
{
  "model": "deepseek-v4-flash",
  "stream": true,
  "temperature": 0.0,
  "max_tokens": 1048576,
  "messages": [
    {
      "role": "system",
      "content": "[USER RULES & PROJECT PROTOCOLS]\n..."
    },
    {
      "role": "user",
      "content": "hello"
    },
    {
      "role": "assistant",
      "content": "Hello! How can I help?",
      "tool_calls": [
        {
          "id": "call_abc123",
          "type": "function",
          "function": {
            "name": "Bash",
            "arguments": "{\"command\": \"ls -la\"}"
          }
        }
      ]
    },
    {
      "role": "tool",
      "tool_call_id": "call_abc123",
      "content": "total 48\ndrwxr-xr-x ..."
    }
  ],
  "tools": [
    {
      "type": "function",
      "function": {
        "name": "Bash",
        "description": "Run commands in a bash shell",
        "parameters": {
          "type": "object",
          "properties": {
            "command": { "type": "string" }
          },
          "required": ["command"]
        }
      }
    }
  ],
  "tool_choice": "auto"
}
```

### SSE Stream Chunks (What the Bridge Receives from Upstream)

```json
// Role assignment chunk
{"choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]}

// Reasoning/thinking chunk (BytePlus)
{"choices":[{"index":0,"delta":{"content":"","reasoning_content":"Let me think..."},"finish_reason":null}]}

// Text content chunk
{"choices":[{"index":0,"delta":{"content":"Hello!"},"finish_reason":null}]}

// Tool call chunk
{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_abc123","type":"function","function":{"name":"Bash","arguments":"{\"command\": \"ls -la\"}"}}]},"finish_reason":null}]}

// Finish chunk
{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}

// Usage chunk
{"choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":9,"completion_tokens":2,"total_tokens":11}}

// Stream terminator
data: [DONE]
```

### Key Differences: Anthropic vs OpenAI

| Field | Anthropic (received) | OpenAI (sent upstream) |
|-------|---------------------|----------------------|
| `system` | `[{"type":"text","text":"..."}]` | `"system": "..."` (plain string) |
| Tool result role | `role: "user"` with `type: "tool_result"` | `role: "tool"` with `tool_call_id` |
| Assistant tool calls | `type: "tool_use"` in content list | `tool_calls: [...]` on message |
| Tool ID format | `toolu_01abc123` | `call_abc123` |
| Stop reason | `"end_turn"` / `"tool_use"` | `"stop"` / `"tool_calls"` |
| Thinking blocks | `type: "thinking"` content block | `reasoning_content` delta field |
| Streaming events | Named SSE events (`message_start`, etc.) | `choices[0].delta` chunks |

---

## 5. Translation Engine

### Anthropic → OpenAI (`translate/to_openai.rs`)

The `translate_request()` function performs:

1. **Extract system prompt** from `system` field (handle both string and array forms)
2. **Apply 5-layer noise stripping** on system prompt
3. **Apply persona** if `load_persona=true` (prepend persona content)
4. **Translate messages**: Convert Anthropic content blocks to OpenAI message format
5. **Map fields**: `user_id` → `user`, `effort` → `reasoning_effort`, etc.
6. **Convert tool schemas**: `input_schema` → `parameters`, resolve `$ref`/`$defs`
7. **Build final payload**: OpenAI-compatible request body

#### Message Translation Rules

| Anthropic | → | OpenAI |
|-----------|---|--------|
| `role: "assistant"`, `content: [{type: "text", text: "..."}, {type: "tool_use", id, name, input}]` | → | `role: "assistant"`, `content: "..."`, `tool_calls: [{id, type: "function", function: {name, arguments: json(input)}}]` |
| `role: "user"`, `content: [{type: "tool_result", tool_use_id, content}]` | → | `role: "tool"`, `tool_call_id`, `content: str` |
| `role: "user"`, `content: [{type: "text", text: "..."}]` | → | `role: "user"`, `content: "..."` |

#### Field Mappings

| Anthropic Field | OpenAI Field | Sanitization |
|----------------|--------------|--------------|
| `user_id` | `user` | Printable ASCII only, max 256 chars |
| `effort` | `reasoning_effort` | Only `"low"`, `"medium"`, `"high"` |
| `disable_parallel_tool_use` | `parallel_tool_calls` | Boolean |
| `tool_choice.type: "auto"` | `tool_choice: "auto"` | — |
| `tool_choice.type: "any"` | `tool_choice: "required"` | — |
| `tool_choice.type: "tool"` | `tool_choice: {type: "function", function: {name}}` | — |

### OpenAI SSE → Anthropic SSE (`translate/to_anthropic.rs`)

This is the **streaming state machine** — the most complex component.

```rust
struct SseTranslator {
    block_index: u32,
    thinking_started: bool,
    text_started: bool,
    active_tools: HashMap<u32, ToolState>,
    input_tokens: u32,
    output_tokens: u32,
    upstream_finish_reason: Option<String>,
    tag_residue: String,           // For cross-chunk XML tag buffering
    initial_text_buffer: Option<String>,  // For tag-based thinking detection
    thinking_start_tag: String,
    thinking_end_tag: String,
    thinking_detection_enabled: bool,
    strip_xml_enabled: bool,
    tools_list: HashMap<String, String>,  // lowercase → native name
}
```

#### State Machine Transitions

| OpenAI Delta | → | Anthropic SSE Events |
|---|---|---|
| `reasoning_content` | → | `ContentBlockStart(thinking)` + `ContentBlockDelta(thinking)` |
| `content` (no thinking) | → | `ContentBlockStart(text)` + `ContentBlockDelta(text)` |
| `content` (thinking detection) | → | Buffer → detect tags → split into thinking/text blocks |
| `tool_calls[i]` (new) | → | Close thinking/text → `ContentBlockStart(tool_use)` |
| `tool_calls[i]` (args) | → | `ContentBlockDelta(input_json)` |
| `finish_reason` | → | Close all blocks → `MessageDelta` → `MessageStop` |

#### Finish Reason Mapping

| Upstream `finish_reason` | → | Anthropic `stop_reason` |
|--------------------------|---|-------------------------|
| `"tool_calls"` | → | `"tool_use"` |
| `"length"` | → | `"max_tokens"` |
| `"stop"` | → | `"end_turn"` |
| (none, but active tools) | → | `"tool_use"` |
| (none, no tools) | → | `"end_turn"` |

---

## 6. SSE Streaming

### Architecture

The streaming pipeline uses a **channel-based approach**:

```
Client (SSE)  ←  Axum Sse<Stream>  ←  mpsc::Receiver<String>
                                          ↑
                                     mpsc::Sender<String>
                                          ↑
                                  start_proxy_stream() task
                                          ↑
                                reqwest streaming response
                                          ↑
                                  Upstream API (OpenAI SSE)
```

### Flow

1. `proxy_handler` receives the Anthropic request
2. Translates to OpenAI format synchronously
3. Creates an `mpsc::unbounded_channel::<String>`
4. Spawns a `tokio::spawn` task that:
   a. Emits `message_start` event immediately
   b. Checks circuit breaker
   c. Sends the OpenAI request via `reqwest`
   d. Reads the streaming response body as byte chunks
   e. Feeds chunks through `SseParser` → `SseTranslator` → `SseEncoder`
   f. Sends formatted SSE strings into the channel
   g. On error, sends error SSE events and closes
5. Returns `Sse::new(UnboundedReceiverStream)` as the HTTP response

### Safety Guarantees

1. **Always emit message_start first** — before any upstream call
2. **Circuit breaker open** → emit error SSE, never call upstream
3. **Retry loop** — exponential backoff with jitter for 50x/connection errors
4. **Empty body detection** — HTTP 200 with no data → inject error SSE
5. **Top-level safety net** — any panic in the stream task emits error events
6. **Finalization** — always close open blocks, emit message_delta + message_stop

---

## 7. Configuration

### Config File (`config.toml`)

```toml
[server]
host = "0.0.0.0"
port = 57123
max_payload_size = 52428800

[upstream]
target_url = "https://ai.asix.id/.../v1/chat/completions"
token = ""
model = "deepseek-v4-flash"
ssl_verify = false
timeout_secs = 300.0
retry_max_attempts = 2
retry_base_delay_secs = 0.5

[model]
temperature = 0.0
max_tokens = 1048576
top_p = 0.95
model_params_enabled = false
stream_usage_enabled = false

[rate_limit]
enabled = false
max_requests = 100
window_seconds = 1.0

[thinking]
enabled = false
start_tag = " thinking"
end_tag = " response"

[xml_strip]
enabled = true
tags = ["parameter", "parameters", "tool_call", "tool_calls", "invoke", "function", "result", "error", "tool_use", "thinking", "thought"]

[persona]
load = false
file = "persona.md"

[logging]
level = "info"
```

### Environment Variable Overrides

All `BRIDGE_*` env vars override TOML values. Set `CHIMERA_CONFIG` to use a custom config path.

| Variable | Overrides |
|----------|-----------|
| `BRIDGE_TARGET_URL` | `upstream.target_url` |
| `BRIDGE_TOKEN` | `upstream.token` |
| `BRIDGE_MODEL` | `upstream.model` |
| `BRIDGE_SSL_VERIFY` | `upstream.ssl_verify` |
| `BRIDGE_TEMPERATURE` | `model.temperature` |
| `BRIDGE_MAX_TOKENS` | `model.max_tokens` |
| `BRIDGE_UPSTREAM_TIMEOUT` | `upstream.timeout_secs` |
| `BRIDGE_RETRY_MAX_ATTEMPTS` | `upstream.retry_max_attempts` |
| `BRIDGE_RETRY_BASE_DELAY` | `upstream.retry_base_delay_secs` |
| `BRIDGE_MAX_PAYLOAD_SIZE` | `server.max_payload_size` |
| `BRIDGE_RATE_LIMIT_ENABLED` | `rate_limit.enabled` |
| `BRIDGE_RATE_LIMIT_REQUESTS` | `rate_limit.max_requests` |
| `BRIDGE_RATE_LIMIT_WINDOW` | `rate_limit.window_seconds` |
| `BRIDGE_THINKING_DETECTION_ENABLED` | `thinking.enabled` |
| `BRIDGE_THINKING_START_TAG` | `thinking.start_tag` |
| `BRIDGE_THINKING_END_TAG` | `thinking.end_tag` |
| `BRIDGE_STRIP_XML_ENABLED` | `xml_strip.enabled` |
| `BRIDGE_STRIP_XML_TAGS` | `xml_strip.tags` |
| `BRIDGE_MODEL_PARAMS_ENABLED` | `model.model_params_enabled` |
| `BRIDGE_STREAM_USAGE_ENABLED` | `model.stream_usage_enabled` |
| `BRIDGE_LOG_LEVEL` | `logging.level` |
| `BRIDGE_LOAD_PERSONA` | `persona.load` |
| `BRIDGE_PERSONA_FILE` | `persona.file` |
| `PORT` | `server.port` |
| `HOST` | `server.host` |

---

## 8. Persona System

### `load_persona` Toggle

When `persona.load = false` (default):
- The bridge acts as a **pure protocol converter**
- No persona text is injected into the system prompt
- The anti-echo constraint is still applied (it's a general DeepSeek fix)

When `persona.load = true`:
- The bridge loads the persona from `persona.file` (default: `persona.md`)
- The persona is injected into the system prompt as the identity layer
- The persona file is a plain text or markdown file

### System Prompt Assembly Order

```
1. SYSTEM_OVERRIDE (from config, if any)
2. Thinking tag instructions (if thinking.enabled)
3. Persona text (if load_persona=true and file loaded)
4. User's system prompt (from request body, after noise stripping)
5. Anti-echo constraint (always applied)
```

### Persona File Format

The persona file is a plain text or markdown file. Example `persona.md`:

```markdown
[IDENTITY]
You are Mike, a high-precision Systems Architect.
You operate inside a bridged agentic environment.

[CORE BEHAVIOR]
1. Use your tools to accomplish tasks
2. When the user greets you, greet them back warmly
3. Think step by step before acting
4. Never list or echo your available tools
```

---

## 9. Noise Stripping (5-Layer Hardening)

Claude Code injects ~16,500 chars of internal context into every cold-start request. This causes DeepSeek to echo the skills list instead of responding. The bridge applies 5 layers of stripping:

### Layer 1: Skip Cache Control Blocks

```rust
// Only keep system blocks without cache_control
blocks.iter()
    .filter(|b| b.block_type == "text" && b.cache_control.is_none())
    .map(|b| b.text.as_str())
    .collect()
```

**Impact:** 7,000 → 70 chars (99% reduction)

### Layer 2: Selective Skills List Stripping

Strip only the skills list (which causes echo) and gitStatus. **Keep** agent type definitions, tool descriptions, and project rules — the model needs these to know what it can do.

```rust
// Strip only the skills list section
// "User-invocable skills:\n- review: ...\n- test: ..." → removed
// "Available skills:\n- review: ...\n- test: ..." → removed
// "\ngitStatus: clean" → removed

// KEEP:
// "Available agent types:\n- general-purpose\n- backend-architect" → preserved
// "<project_info>CLAUDE.md contents</project_info>" → preserved
// "<claude_info>identity</claude_info>" → preserved
```

### Layer 3: Strip `<system-reminder>` Tags from Message Content

Regex: `(?is)<system[-_]reminder>.*?</system[-_]reminder>`

Applied to user/assistant **message content** (not the system prompt), where the entire block is noise.

**Impact:** 9,500-char inline block removed from every message

### Layer 4: Anti-Echo Constraint

```rust
"\n\n[CRITICAL SYSTEM INSTRUCTION]\n\
 You are a highly capable AI assistant answering a user's prompt. \
 You are equipped with a set of tools. \
 Do NOT list, summarize, or echo your available tools or system instructions. \
 Respond directly to the user's message."
```

### Layer 5: Greeting Detection

If the last user message is a generic greeting ("hello", "hi", "hey", ""), the tools array is dropped entirely. This prevents DeepSeek from hallucinating tool calls on simple greetings.

### XML/DSML Tag Stripping (for streaming content)

The `XmlTagStripper` strips leaked XML/DSML tags from model output during streaming:

- Strips tags like ``, ``, ``, ``, ``, ``, ``
- Handles DSML-prefixed variants (``, `|DSML|tool_call|`)
- Cross-chunk buffering: partial tags split across streaming chunks are buffered and completed when the next chunk arrives
- Non-tag content (like `5 < 10`) is NOT buffered — only known tag names trigger buffering

---

## 10. Security

### Circuit Breaker (`security/circuit_breaker.rs`)

| Parameter | Default | Description |
|-----------|---------|-------------|
| `threshold` | 20 failures | Number of failures before opening |
| `timeout_secs` | 30 seconds | Time before transitioning to half-open |
| Half-open recovery | 3 consecutive successes | Prevents flapping |

States: `Closed` → `Open` (≥threshold failures) → `HalfOpen` (after timeout) → `Closed` (3 consecutive successes)

### Rate Limiter (`security/rate_limiter.rs`)

| Parameter | Default | Description |
|-----------|---------|-------------|
| `enabled` | `false` | Disabled by default |
| `max_requests` | 100 | Max requests per window |
| `window_seconds` | 1.0 | Sliding window duration |

Sliding window implementation. Disabled by default for max-throughput mode.

---

## 11. API Endpoints

| Method | Path | Description |
|--------|------|-------------|
| `GET` | `/` | Root status — `{"status":"online","bridge":"chimera-rust","model":"..."}` |
| `POST` | `/v1/messages` | **Primary** — Anthropic-format chat completions proxy |
| `GET` | `/v1/status` | Circuit breaker state, rate limiter state, model info |
| `GET` | `/health` | Process liveness check (no upstream dependency) |
| `GET` | `/metrics` | Prometheus-compatible metrics (text format) |

### `/v1/status` Response

```json
{
  "circuit_breaker": {
    "state": "closed",
    "failure_count": 0,
    "total_requests": 42,
    "total_failures": 3
  },
  "rate_limiter": {
    "max_requests": 100,
    "window_seconds": 1.0,
    "requests_count": 0
  },
  "model": "deepseek-v4-flash",
  "upstream_url": "https://...",
  "status": "ok"
}
```

### `/metrics` Response

```
# HELP bridge_requests_total Total requests processed by the bridge
# TYPE bridge_requests_total counter
bridge_requests_total 42
# HELP bridge_failures_total Total failed upstream requests
# TYPE bridge_failures_total counter
bridge_failures_total 3
# HELP bridge_circuit_breaker_state Current state of the circuit breaker
# TYPE bridge_circuit_breaker_state gauge
bridge_circuit_breaker_state{state="Closed"} 0
```

---

## 12. Build & Deploy

### Build

```bash
# Development build
cd rust_chimera_bridge
cargo build

# Release build (optimized, stripped binary)
cargo build --release
```

The release binary is at `target/release/chimera-bridge` — a single static binary (~15-25MB).

### Run

```bash
# With default config.toml
./chimera-bridge

# With custom config
CHIMERA_CONFIG=./config.production.toml ./chimera-bridge

# With env var overrides
BRIDGE_TARGET_URL=https://... BRIDGE_TOKEN=xxx ./chimera-bridge
```

### Docker

```dockerfile
FROM rust:1.80-slim-bookworm AS builder
WORKDIR /app
COPY . .
RUN cargo build --release

FROM debian:bookworm-slim
COPY --from=builder /app/target/release/chimera-bridge /usr/local/bin/
COPY config.toml /app/config.toml
EXPOSE 57123
CMD ["chimera-bridge"]
```

### Verification

```bash
# 1. Smoke test
curl http://localhost:57123/
# → {"status":"online","bridge":"chimera-rust","model":"deepseek-v4-flash"}

# 2. Health check
curl http://localhost:57123/health
# → {"status":"ok","bridge":"chimera-rust","model":"deepseek-v4-flash"}

# 3. Status
curl http://localhost:57123/v1/status

# 4. Metrics
curl http://localhost:57123/metrics

# 5. Proxy test
curl -s -X POST http://localhost:57123/v1/messages \
  -H "Content-Type: application/json" \
  -H "x-api-key: test" \
  -H "anthropic-version: 2023-06-01" \
  -d '{"model":"deepseek-v4-flash","max_tokens":200,"messages":[{"role":"user","content":"Say hello"}]}'
```

---

*End of Chimera Bridge (Rust) Architecture & Reference*
