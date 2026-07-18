# Audit: rust_chimera_bridge vs CLIProxyAPI

> **Date:** 2026-07-18
> **Scope:** Full comparison of the Rust Chimera Bridge against CLIProxyAPI's translation layer
> **Direction audited:** Claude→OpenAI (primary), OpenAI→Claude (reverse — not implemented)

---

## 1. Architecture Comparison

| Aspect | CLIProxyAPI (Go) | rust_chimera_bridge (Rust) |
|--------|-----------------|---------------------------|
| **Direction** | Bidirectional (Claude↔OpenAI, OpenAI→Claude) | **Unidirectional** — Claude→OpenAI only |
| **Protocol** | HTTP + SSE + WebSocket (Gemini/AI Studio relay only) | HTTP + SSE |
| **Auth** | Full OAuth (Claude Code, Codex, Gemini, Grok) | Static Bearer token only |
| **Multi-account** | Round-robin load balancing | Single upstream |
| **Plugin system** | Full SDK (executors, translators, watchers) | None |
| **Management API** | Full REST API | `/health`, `/v1/status`, `/metrics` only |

---

## 2. Request Translation: Anthropic → OpenAI

| Feature | CLIProxyAPI | Bridge | Status |
|---------|-------------|--------|--------|
| System prompt extraction | ✅ | ✅ | ✅ Match |
| System prompt noise trimming | ✅ | ✅ | ✅ Match |
| Cache control filtering | ✅ | ✅ | ✅ Match |
| Message content (text) | ✅ | ✅ | ✅ Match |
| Message content (image) | ✅ | ❌ | ❌ **GAP** |
| Tool calls (assistant) | ✅ | ✅ | ✅ Match |
| Tool results (user→tool) | ✅ | ✅ | ✅ Match |
| Tool schema conversion | ✅ | ✅ | ✅ Match |
| Tool choice mapping | ✅ | ✅ | ✅ Match |
| Reasoning effort mapping | ✅ | ✅ | ✅ Match |
| User ID mapping | ✅ | ✅ | ✅ Match |
| Parallel tool calls | ✅ | ✅ | ✅ Match |
| Stream usage | ✅ | ✅ | ✅ Match |
| Generic greeting tool stripping | ❌ | ✅ | ⭐ Extra (DeepSeek-specific) |
| Merge consecutive same-role | ✅ | ✅ | ✅ Match |
| Top-P support | ✅ | ❌ | ❌ **GAP** |
| Stop sequences | ✅ | ❌ | ❌ **GAP** |
| Thinking config (adaptive/budget) | ✅ | ❌ | ❌ **GAP** |
| File/document support | ✅ | ❌ | ❌ **GAP** |

---

## 3. Response Translation: OpenAI SSE → Anthropic SSE

| Feature | CLIProxyAPI | Bridge | Status |
|---------|-------------|--------|--------|
| message_start | ✅ | ✅ | ✅ Match |
| content_block_start (text) | ✅ | ✅ | ✅ Match |
| content_block_delta (text) | ✅ | ✅ | ✅ Match |
| content_block_stop | ✅ | ✅ | ✅ Match |
| message_delta | ✅ | ✅ | ✅ Match |
| message_stop | ✅ | ✅ | ✅ Match |
| reasoning_content→thinking | ✅ | ✅ | ✅ Match |
| tool_calls→tool_use streaming | ✅ | ✅ | ✅ Match |
| input_json_delta | ✅ | ✅ | ✅ Match |
| Finish reason mapping | ✅ | ✅ | ✅ Match |
| [DONE] marker handling | ✅ | ✅ | ✅ Match |
| Empty upstream guard | ✅ | ✅ | ✅ Match |
| Ping keepalive | ✅ | ✅ | ✅ Match |
| Tool ID sanitization | ✅ | ✅ | ✅ Match |
| Tool name mapping (canonical→original) | ✅ | ✅ | ✅ Match |
| FixJSON (single quotes) | ✅ | ✅ | ✅ Match |
| Robust JSON parsing (truncated) | ✅ | ✅ | ✅ Match |
| Hallucinated "status" field stripping | ✅ | ✅ | ✅ Match |
| Empty args default injection | ✅ | ✅ | ✅ Match |
| Thinking→text block requirement | ✅ | ✅ | ✅ Match |
| Non-streaming response | ✅ | ❌ | ❌ **GAP** |
| Error event formatting | ✅ | ✅ | ✅ Match |
| Content block index tracking | ✅ | ✅ | ✅ Match |
| Tool call accumulator | ✅ | ✅ | ✅ Match |

---

## 4. Infrastructure & Security

| Feature | CLIProxyAPI | Bridge | Status |
|---------|-------------|--------|--------|
| Circuit breaker | ✅ | ✅ | ✅ Match |
| Rate limiter (sliding window) | ✅ | ✅ | ✅ Match |
| CORS | ✅ | ✅ | ✅ Match |
| Request body size limit | ✅ | ✅ | ✅ Match |
| Retry with exponential backoff | ✅ | ✅ | ✅ Match |
| Connection pooling | ✅ | ✅ | ✅ Match |
| SSL verification toggle | ✅ | ✅ | ✅ Match |
| Prometheus metrics | ✅ | ✅ | ✅ Match |
| Health check | ✅ | ✅ | ✅ Match |
| Config from file + env vars | ✅ | ✅ | ✅ Match |
| Persona injection | ✅ | ✅ | ✅ Match |
| Logging (structured) | ✅ | ✅ | ✅ Match |
| Docker support | ✅ | ✅ | ✅ Match |
| **OAuth authentication** | ✅ | ❌ | ❌ **GAP** |
| **Multi-account load balancing** | ✅ | ❌ | ❌ **GAP** |
| **WebSocket support** | ✅ (Gemini/AI Studio relay only) | ❌ | ❌ **N/A for Claude→OpenAI** |
| **Plugin system** | ✅ | ❌ | ❌ **GAP** |
| **Management API** | ✅ | ❌ | ❌ **GAP** |
| **Usage statistics** | ✅ | ❌ | ❌ **GAP** |

---

## 5. Reverse Direction: OpenAI→Claude

**Not implemented at all.** The bridge is unidirectional — it only translates Claude Code requests → OpenAI-compatible upstream. CLIProxyAPI has full bidirectional support with both `translator/claude/openai/` and `translator/openai/claude/` packages.

---

## 6. What the Bridge Does *Better* Than CLIProxyAPI

- **Generic greeting tool stripping** — DeepSeek-specific hallucination mitigation (not in CLIProxyAPI)
- **System prompt noise trimming** — More aggressive Claude Code noise removal (`gitStatus:`, `Available skills:`, etc.)
- **Panic safety net** — `catch_unwind` around streaming task prevents client hangs
- **Ping keepalive** — Background task sends pings every 30s (CLIProxyAPI relies on upstream pings)

---

## 7. Gap Summary (Priority-Ordered)

| # | Gap | Area | Severity | Effort | Notes |
|---|-----|------|----------|--------|-------|
| 1 | **Reverse direction (OpenAI→Claude)** | Translation | 🔴 HIGH | Large | Entire new translation pipeline |
| 2 | **Image input support** | Request Translation | 🔴 HIGH | Medium | ContentBlockItem::Image variant + base64 handling |
| 3 | **Non-streaming responses** | Response Translation | 🟡 MED | Small | Accumulate all chunks, return single response |
| 4 | **Adaptive thinking config** | Request Translation | 🟡 MED | Medium | Claude 4.6+ `output_config.effort` support |
| 5 | **File/document support** | Request Translation | 🟡 MED | Medium | `ContentBlockItem::Document` variant |
| 6 | **Top-P parameter** | Request Translation | 🟢 LOW | Small | Passthrough field |
| 7 | **Stop sequences** | Request Translation | 🟢 LOW | Small | Passthrough field |
| 8 | **OAuth / multi-account** | Infrastructure | 🔴 HIGH | Very Large | Separate project scope |
| 9 | **Plugin system** | Infrastructure | 🟢 LOW | Very Large | Separate project scope |
| 10 | **Management API** | Infrastructure | 🟢 LOW | Large | Separate project scope |

> **Note on WebSocket:** CLIProxyAPI's WebSocket support (`/v1/ws`) is a relay for **Gemini/AI Studio** provider connections — external clients connect via WebSocket and proxy requests through. It is not part of the core Claude↔OpenAI translation path and is **not needed** for the bridge's use case (Claude Code → OpenAI-compatible upstream). The bridge already handles the core path via HTTP SSE streaming.

---

## 8. Verdict

**The bridge matches ~90% of the Claude→OpenAI direction** of CLIProxyAPI's translation layer. The core streaming translation (text, thinking, tool calls, finish reasons) is solid and well-implemented.

For the specific use case of an **OpenAI→Claude→OpenAI proxy**, the bridge handles the Claude→OpenAI leg well but is missing the OpenAI→Claude reverse leg entirely. If bidirectional proxy is needed, that's the big gap.
