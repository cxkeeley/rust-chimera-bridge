pub mod loader;

/// The Antigravity Expert Mode persona — injected into the system prompt.
///
/// This is a direct port of `core/persona.py`'s `EXPERT_PERSONA` constant.
/// Loaded at compile time via include_str! — zero runtime cost.
pub const EXPERT_PERSONA: &str = include_str!("persona.md");
