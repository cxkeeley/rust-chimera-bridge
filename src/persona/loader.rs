use std::path::Path;

use crate::persona::EXPERT_PERSONA;

/// Load a persona from a file, falling back to the embedded EXPERT_PERSONA.
///
/// When `enabled` is true, tries to load from `file_path`. If the file doesn't
/// exist or can't be read, falls back to the embedded persona with a warning.
/// When `enabled` is false, returns the embedded persona directly (no file I/O).
pub fn load_persona(file_path: &str, enabled: bool) -> Option<String> {
    if enabled {
        let path = Path::new(file_path);
        if path.exists() {
            match std::fs::read_to_string(path) {
                Ok(content) => {
                    let trimmed = content.trim().to_string();
                    if trimmed.is_empty() {
                        tracing::warn!(
                            "Persona file is empty: {} — falling back to embedded persona",
                            file_path
                        );
                        Some(EXPERT_PERSONA.to_string())
                    } else {
                        tracing::info!(
                            "Loaded persona from {} ({} chars)",
                            file_path,
                            trimmed.len()
                        );
                        Some(trimmed)
                    }
                }
                Err(e) => {
                    tracing::error!(
                        "Failed to read persona file {}: {} — falling back to embedded persona",
                        file_path,
                        e
                    );
                    Some(EXPERT_PERSONA.to_string())
                }
            }
        } else {
            tracing::warn!(
                "Persona file not found: {} — falling back to embedded persona",
                file_path
            );
            Some(EXPERT_PERSONA.to_string())
        }
    } else {
        // File loading disabled — use embedded persona directly
        tracing::info!(
            "Using embedded EXPERT_PERSONA ({} chars)",
            EXPERT_PERSONA.len()
        );
        Some(EXPERT_PERSONA.to_string())
    }
}
