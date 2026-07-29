# SSE Streaming Architecture — Rust Chimera Bridge

> **Three-way comparison:** Rust Bridge v2 vs 9Router vs CLIProxyAPI
> **Date:** 2026-07-29
> **Branch:** v2

---

## Table of Contents

1. [Architecture Overview](#1-architecture-overview)
2. [Event Flow: Normal Streaming](#2-event-flow-normal-streaming)
3. [Event Flow: Tool Calls](#3-event-flow-tool-calls)
4. [Event Flow: Edge Cases](#4-event-flow-edge-cases)
5. [Three-Way Comparison](#5-three-way-comparison)
6. [Duplicate Protection](#6-duplicate-protection)
7. [Known Issues & Fixes](#7-known-issues--fixes)
8. [Debugging Guide](#8-debugging-guide)

---

## 1. Architecture Overview

All three systems translate **OpenAI Chat Completions SSE** ↔ **Anthropic Messages SSE**.

```
┌──────────────┐     OpenAI SSE      ┌──────────────┐    Anthropic SSE    ┌─────────────┐
│   Upstream   │ ──────────────────▶  │    Bridge    │ ──────────────────▶ │   Claude    │
│  (DeepSeek)  │   data: {...}\n\n   │  (Translator) │   event: ...\n...  │  Code CLI   │
└──────────────┘                     └──────────────┘                    └─────────────┘
```

### Key Files

| System | Request Translator | Response Translator | Stream Handler |
|--------|-------------------|-------------------|----------------|
| **Rust Bridge** | `translate/to_openai.rs` | `translate/to_anthropic.rs` (`SseTranslator`) | `proxy/handler.rs` (`start_proxy_stream`) |
| **9Router** | `translator/request/claude-to-openai.js` | `translator/response/openai-to-claude.js` | `utils/stream.js` (`createSSEStream`) |
| **CLIProxyAPI** | `translator/claude/openai/chat-completions/claude_openai_request.go` | `translator/claude/openai/chat-completions/claude_openai_response.go` | `runtime/executor/openai_compat_executor.go` |

---

## 2. Event Flow: Normal Streaming

### Normal Case (finish_reason + usage in same chunk)

```
Upstream chunk 1:  {"choices":[{"delta":{"content":"Hello"}}]}
  └─ feed_chunk() → content_block_start(index=0, text)  +  content_block_delta(text="Hello")

Upstream chunk 2:  {"choices":[{"delta":{"content":" world"}}]}
  └─ feed_chunk() → content_block_delta(text=" world")

Upstream chunk 3:  {"choices":[{"delta":{}}],"finish_reason":"stop","usage":{...}}
  └─ feed_chunk():
     1. records usage (input_tokens=X, output_tokens=Y)
     2. close_open_blocks() → content_block_stop(index=0)
     3. upstream_finish_reason = Some("end_turn")
     4. input_tokens > 0 → emit_message_delta()
          → message_delta(stop_reason="end_turn", usage={...})
          ⚠️ Does NOT send message_stop (by design, after fix)

Upstream chunk 4:  data: [DONE]
  └─ handle_done():
     1. message_delta already sent → skip
     2. close_open_blocks() → content_blocks_stopped=true → no-op
     3. message_stop_sent=false → message_stop ✅
```

**Final SSE emitted to client:**
```
event: message_start
event: content_block_start  (index=0, text)
event: content_block_delta  (text="Hello")
event: content_block_delta  (text=" world")
event: content_block_stop   (index=0)
event: message_delta        (stop_reason="end_turn", usage)
event: message_stop
```

### Finish Reason Without Usage (separate chunks)

```
Upstream chunk N:  {"choices":[{"delta":{}}],"finish_reason":"stop"}
  └─ feed_chunk():
     1. close_open_blocks() → stops
     2. upstream_finish_reason = Some(...)
     3. input_tokens=0, output_tokens=0 → emit_message_delta NOT YET

Upstream chunk N+1:  {"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":50}}
  └─ feed_chunk():
     1. records usage (input_tokens>0)
     2. choices is empty → early return path
     3. upstream_finish_reason is Some ✓
        message_delta_sent is false ✓
        input_tokens > 0 ✓
     4. emit_message_delta() → message_delta ✅
        (still no message_stop)

Upstream chunk N+2:  [DONE]
  └─ handle_done() → message_stop ✅
```

---

## 3. Event Flow: Tool Calls

```
Upstream chunk:  {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_123","function":{"name":"read_file","arguments":""}}]}}]}
  └─ feed_chunk(): → content_block_start(index=1, tool_use, id="call_123", name="read_file")

Upstream chunk:  {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"file_path\":"}}]}}]}
  └─ feed_chunk(): → (buffer args, no event emitted)

Upstream chunk:  {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"test.txt\"}"}}]}}]}
  └─ feed_chunk(): → (buffer args, no event emitted)

Upstream chunk:  finish_reason="tool_calls" + usage
  └─ feed_chunk():
     1. saw_tool_call=true → maps finish_reason to "tool_use"
     2. close_open_blocks():
          - emits input_json_delta(index=1, partial_json={"file_path":"test.txt"})
          - emits content_block_stop(index=1)
     3. emit_message_delta():
          → message_delta(stop_reason="tool_use", usage)

Upstream chunk:  [DONE]
  └─ handle_done() → message_stop ✅
```

**Final SSE emitted:**
```
event: message_start
event: content_block_start  (index=0, text, "I'll read that file...")
event: content_block_stop   (index=0)
event: content_block_start  (index=1, tool_use, id="call_123", name="read_file")
event: content_block_delta  (index=1, input_json_delta, {"file_path":"test.txt"})
event: content_block_stop   (index=1)
event: message_delta        (stop_reason="tool_use", usage)
event: message_stop
```

---

## 4. Event Flow: Edge Cases

### 4.1 Stream Error Mid-Flight

```
Error reading chunk → finalize(false) → close_open_blocks → message_delta → message_stop
```
**OR** (if no data received yet):
```
Error reading chunk → finalize(true) → error event
```

### 4.2 Stream EOF Without [DONE]

```rust
// proxy/handler.rs line 495-500: stream.next() returns None
let done_events = translator.handle_done();
send_events(&tx, &done_events)?;
```
This is the safety net. `handle_done()` sends `message_stop` if not already sent.
Both CLIProxyAPI and 9Router have equivalent: CLIProxyAPI feeds synthetic `[DONE]`, 9Router calls flush.

### 4.3 Empty Response (No Data)

```rust
// translator.handle_done() with message_started=false
// data_received=false, message_started=false
// close_open_blocks → no-op (nothing to close)
// message_delta not sent (no finish_reason)
// message_stop not sent (message_stop_sent=false, but no message_delta was sent)
```

The client receives an empty SSE stream. Both 9Router and CLIProxyAPI behave similarly.

---

## 5. Three-Way Comparison

### Core Architecture

| Aspect | 9Router (Node.js) | CLIProxyAPI (Go) | Rust Bridge |
|--------|-------------------|-------------------|-------------|
| **Source → Target** | OpenAI → Claude | OpenAI → Claude | OpenAI → Claude |
| **Stream handler** | `TransformStream` transform + flush | `bufio.Scanner` loop + synthetic `[DONE]` at EOF | `while let Some(chunk)` loop + `handle_done()` at EOF |
| **Response translator** | `openaiToClaudeResponse(chunk, state)` | `ConvertClaudeResponseToOpenAI` | `SseTranslator::feed_chunk()` |
| **Termination signal** | `chunk.done` or flush | `[DONE]` marker or EOF | `[DONE]` marker or EOF |
| **Language** | JavaScript (ESM) | Go | Rust |

### Streaming Translation Flow

| Step | 9Router | CLIProxyAPI | Rust Bridge |
|------|---------|-------------|-------------|
| Parse line | `parseSSELine(trimmed)` → structured object | Strip `data:` prefix, pass raw JSON `[]byte` | `SseParser.feed()` → stripped JSON `String` |
| Check done | `parsed.done` → skip + set `streamDoneSent` | `[DONE]` → `TranslateStream` returns empty `[][]byte{}` | `"[DONE]"` → `handle_done()` → return `Ok` |
| Translate chunk | `translateResponse(target, source, parsed, state)` | `TranslateStream(ctx, from, to, ..., body, param)` | `translator.feed_chunk(&chunk_data)` |
| Output | `formatSSE(item, sourceFormat)` → enqueue | `out <- StreamChunk{Payload: chunks[i]}` | `format_sse_event(event)` → `tx.send()` |
| Finalize on stream end | `translateResponse(target, source, null, state)` in `flush()` | Feed synthetic `data: [DONE]` at EOF | `translator.handle_done()` after while loop |
| Duplicate guards | `streamDoneSent`, `finishReasonSent` | `param` pointer (transformer state) | `message_stop_sent`, `message_delta_sent`, `content_blocks_stopped` |

### Where `message_stop` Is Emitted

| System | Emitted by | Timing |
|--------|-----------|--------|
| **9Router** | `openaiToClaudeResponse()` line 256 — inside the `finish_reason` handler | **Immediately**, in same chunk as `message_delta` |
| **CLIProxyAPI** | `message_stop` Claude event → returns `[][]byte{}` (no output) | Depends on upstream — bridge passes through |
| **Rust Bridge (BEFORE fix)** | `emit_message_delta()` line 691 (removed) | Coupled with `message_delta`, potentially before `close_open_blocks` for tool calls |
| **Rust Bridge (AFTER fix)** | `handle_done()` line 549 — only here and in `finalize()` | Always after `message_delta` + `close_open_blocks` |

### Critical: Event Order for Tool Calls

```
9Router:       | tool_call_start | → ... → | input_json_delta | tool_stop | message_delta | message_stop |
CLIProxyAPI:   | tool_call_start | → ... → | input_json_delta | tool_stop | message_delta | message_stop |
Rust (after):  | tool_call_start | → ... → | input_json_delta | tool_stop | message_delta | message_stop |
```

**All three match.** ✅

---

## 6. Duplicate Protection

### Guard Flags

| Flag | Location | Prevents | Status |
|------|----------|----------|--------|
| `message_delta_sent` | `to_anthropic.rs:685` | Double `message_delta` | ✅ |
| `message_stop_sent` | `to_anthropic.rs:549` | Double `message_stop` | ✅ |
| `message_started` | `to_anthropic.rs:354` | Double `message_start` | ✅ |
| `content_blocks_stopped` | `to_anthropic.rs:642` | Double close of tool blocks | ✅ |
| `data_received` | `to_anthropic.rs:254` | Events before first data | ✅ |
| `text_started` | `to_anthropic.rs:617` | Double text stop | ✅ |
| `thinking_started` | `to_anthropic.rs:606` | Double thinking stop | ✅ |
| `saw_tool_call` | `to_anthropic.rs:499` | Correct finish_reason mapping | ✅ |
| `[DONE]` early return | `handler.rs:466` | No processing after done | ✅ |

### Idempotency

All guard flags are set to `true`/`Some`/`false` **before** the event is emitted, not after. This means even if `feed_chunk()` or `handle_done()` were called multiple times (which shouldn't happen), the second call would be a no-op.

---

## 7. Known Issues & Fixes

### 7.1 [FIXED] Repeating Responses — message_stop Coupling

**Root Cause:** `emit_message_delta()` sent `message_stop` immediately after `message_delta`, before `close_open_blocks()` could run for tool calls. Claude Code saw content_block events after `message_stop` and interpreted them as a new message, accumulating duplicate content.

**Fix (2026-07-29, commit `51b889a`):**
1. Removed `message_stop` from `emit_message_delta()` — only `handle_done()` and `finalize()` own it
2. Reordered `handle_done()`: `message_delta` → `close_open_blocks` → `message_stop`
3. Removed duplicate secondary parse path in `handler.rs:478-496`

**Reference:** 9Router handles this correctly in `openai-to-claude.js` line 256 — `message_stop` is emitted directly in the `finish_reason` handler, not in a utility method that could be called from multiple paths.

### 7.2 [FIXED] .env.v2 in Git History

**Root Cause:** `.env.v2` with live JWT token and upstream URL was committed to git history.

**Fix (2026-07-29, commit `c3f51de` + filter-repo):**
1. `git rm --cached .env.v2` — stop tracking, keep on disk
2. `git filter-repo --path .env.v2 --invert-paths` — permanently purge from history
3. Created `.env.v2.example` with placeholder values

### 7.3 [NEEDS FIX] Potential Concerns

| Concern | Impact | Status |
|---------|--------|--------|
| No streaming keepalive/ping | Long-thinking upstreams may timeout | 📝 Documented, not critical |
| No rate limit response headers | Clients see 429 without `X-RateLimit-*` | 📝 Nice-to-have |
| No API key validation | Anyone with network access can use bridge | ✅ WONTFIX — local-only |
| No HTTP/2 | Performance on high-latency links | 📝 Nice-to-have |

---

## 8. Debugging Guide

### How to Identify If Repeating Responses Returns

The repeating response symptom is: Claude Code emits the **same text content multiple times**, each time accumulating into a duplicate message.

**What to check:**

1. **Log the SSE event stream** — add `tracing::info!` before every `tx.send()` in `handler.rs`:
   ```
   [sse] sending: event: content_block_delta index=0 text_chunk="..."
   [sse] sending: event: message_delta stop_reason=end_turn
   [sse] sending: event: content_block_delta index=1 input_json_delta=...
   [sse] sending: event: message_stop  ← BAD! This should be last!
   ```

2. **If `content_block_delta` or `content_block_stop` appears AFTER `message_stop`** — the repeating bug is back. Check:
   - Is `message_stop` being emitted from `emit_message_delta()` again? (It shouldn't be after the fix)
   - Is the secondary parse path re-enabled? (It was removed)
   - Is `handle_done()` being called twice? (Check for missing guard)

3. **If `message_start` appears twice** — check `message_started` flag logic (line 354-378)

4. **If the stream hangs** — check `message_stop` is being sent at all. It should come from `handle_done()` at `[DONE]` or stream EOF.

### Key Log Points

| Log Tag | Location | What It Means |
|---------|----------|---------------|
| `[handler] POST /v1/messages` | handler.rs:109 | Request received |
| `[handler] Stream error` | handler.rs:165 | Stream failed mid-flight |
| `[handler] Stream read error` | handler.rs:500 | TCP-level read failure |
| `[handler] Upstream error` | handler.rs:231 | HTTP error from upstream |
| `[handler] Circuit breaker is OPEN` | handler.rs:196 | Too many failures |
| `[handler] Rate limit exceeded` | handler.rs:120 | Too many requests |

### Upstream SSE Format (DeepSeek/Kunlun)

The upstream sends standard OpenAI Chat Completions SSE:
```
data: {"id":"...","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"Hello"}}]}

data: {"id":"...","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":" world"},"finish_reason":"stop"}]}

data: {"id":"...","object":"chat.completion.chunk","choices":[],"usage":{"prompt_tokens":100,"completion_tokens":50}}

data: [DONE]
```

Note the `choices: []` chunk with usage — this is the separate usage chunk that the Rust Bridge handles specially (the `empty choices` path in `feed_chunk()`).
