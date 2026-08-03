use serde::Deserialize;
use std::path::PathBuf;

/// Top-level configuration for the Chimera Bridge.
#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub upstream: UpstreamConfig,
    #[serde(default)]
    pub model: ModelConfig,
    #[serde(default)]
    pub rate_limit: RateLimitConfig,
    #[serde(default)]
    pub persona: PersonaConfig,
    #[serde(default)]
    pub logging: LoggingConfig,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ServerConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_max_payload")]
    pub max_payload_size: usize,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct UpstreamConfig {
    #[serde(default)]
    pub target_url: String,
    #[serde(default)]
    pub token: String,
    #[serde(default = "default_model_name")]
    pub model: String,
    #[serde(default = "default_true")]
    pub ssl_verify: bool,
    #[serde(default = "default_timeout")]
    pub timeout_secs: f64,
    #[serde(default = "default_retry_attempts")]
    pub retry_max_attempts: u32,
    #[serde(default = "default_retry_delay")]
    pub retry_base_delay_secs: f64,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ModelConfig {
    #[serde(default)]
    pub temperature: f64,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    #[serde(default)]
    pub model_params_enabled: bool,
    #[serde(default)]
    pub stream_usage_enabled: bool,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RateLimitConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_rl_requests")]
    pub max_requests: u32,
    #[serde(default = "default_rl_window")]
    pub window_seconds: f64,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct PersonaConfig {
    #[serde(default)]
    pub load: bool,
    #[serde(default = "default_persona_file")]
    pub file: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct LoggingConfig {
    #[serde(default = "default_log_level")]
    pub level: String,
    #[serde(default = "default_log_dir")]
    pub log_dir: String,
    #[serde(default = "default_max_log_files")]
    pub max_log_files: usize,
}

fn default_log_dir() -> String {
    "".to_string()
}

fn default_max_log_files() -> usize {
    7
}

// ── Defaults ────────────────────────────────────────────────────────────────

fn default_host() -> String {
    "0.0.0.0".to_string()
}
fn default_port() -> u16 {
    57123
}
fn default_max_payload() -> usize {
    52_428_800
}
fn default_model_name() -> String {
    "deepseek-v4-flash".to_string()
}
fn default_true() -> bool {
    true
}
fn default_timeout() -> f64 {
    300.0
}
fn default_retry_attempts() -> u32 {
    2
}
fn default_retry_delay() -> f64 {
    0.5
}
fn default_max_tokens() -> u32 {
    262_144
}
fn default_rl_requests() -> u32 {
    100
}
fn default_rl_window() -> f64 {
    1.0
}
fn default_persona_file() -> String {
    "persona.md".to_string()
}
fn default_log_level() -> String {
    "info".to_string()
}

impl Config {
    /// Load config from a TOML file, then overlay environment variables.
    pub fn from_env() -> anyhow::Result<Self> {
        let config_path =
            std::env::var("CHIMERA_CONFIG").unwrap_or_else(|_| "config.toml".to_string());

        let config_path = PathBuf::from(&config_path);
        let mut config: Config = if config_path.exists() {
            let content = std::fs::read_to_string(&config_path)?;
            toml::from_str(&content)?
        } else {
            Config::default()
        };

        // Override from env vars
        if let Ok(val) = std::env::var("BRIDGE_TARGET_URL") {
            config.upstream.target_url = val;
        }
        if let Ok(val) = std::env::var("BRIDGE_TOKEN") {
            config.upstream.token = val;
        }
        if let Ok(val) = std::env::var("BRIDGE_MODEL") {
            config.upstream.model = val;
        }
        if let Ok(val) = std::env::var("BRIDGE_SSL_VERIFY") {
            config.upstream.ssl_verify = val == "true";
        }
        if let Ok(val) = std::env::var("BRIDGE_TEMPERATURE") {
            if let Ok(v) = val.parse() {
                config.model.temperature = v;
            }
        }
        if let Ok(val) = std::env::var("BRIDGE_MAX_TOKENS") {
            if let Ok(v) = val.parse() {
                config.model.max_tokens = v;
            }
        }
        if let Ok(val) = std::env::var("BRIDGE_UPSTREAM_TIMEOUT") {
            if let Ok(v) = val.parse() {
                config.upstream.timeout_secs = v;
            }
        }
        if let Ok(val) = std::env::var("BRIDGE_RETRY_MAX_ATTEMPTS") {
            if let Ok(v) = val.parse() {
                config.upstream.retry_max_attempts = v;
            }
        }
        if let Ok(val) = std::env::var("BRIDGE_RETRY_BASE_DELAY") {
            if let Ok(v) = val.parse() {
                config.upstream.retry_base_delay_secs = v;
            }
        }
        if let Ok(val) = std::env::var("BRIDGE_MAX_PAYLOAD_SIZE") {
            if let Ok(v) = val.parse() {
                config.server.max_payload_size = v;
            }
        }
        if let Ok(val) = std::env::var("BRIDGE_RATE_LIMIT_ENABLED") {
            config.rate_limit.enabled = val == "true";
        }
        if let Ok(val) = std::env::var("BRIDGE_RATE_LIMIT_REQUESTS") {
            if let Ok(v) = val.parse() {
                config.rate_limit.max_requests = v;
            }
        }
        if let Ok(val) = std::env::var("BRIDGE_RATE_LIMIT_WINDOW") {
            if let Ok(v) = val.parse() {
                config.rate_limit.window_seconds = v;
            }
        }
        if let Ok(val) = std::env::var("BRIDGE_MODEL_PARAMS_ENABLED") {
            config.model.model_params_enabled = val == "true";
        }
        if let Ok(val) = std::env::var("BRIDGE_STREAM_USAGE_ENABLED") {
            config.model.stream_usage_enabled = val == "true";
        }
        if let Ok(val) = std::env::var("BRIDGE_LOG_LEVEL") {
            config.logging.level = val;
        }
        if let Ok(val) = std::env::var("BRIDGE_LOG_DIR") {
            config.logging.log_dir = val;
        }
        if let Ok(val) = std::env::var("BRIDGE_MAX_LOG_FILES") {
            if let Ok(v) = val.parse() {
                config.logging.max_log_files = v;
            }
        }
        if let Ok(val) = std::env::var("PORT") {
            if let Ok(v) = val.parse() {
                config.server.port = v;
            }
        }
        if let Ok(val) = std::env::var("HOST") {
            config.server.host = val;
        }
        if let Ok(val) = std::env::var("BRIDGE_LOAD_PERSONA") {
            config.persona.load = val == "true";
        }
        if let Ok(val) = std::env::var("BRIDGE_PERSONA_FILE") {
            config.persona.file = val;
        }

        Ok(config)
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: ServerConfig {
                host: default_host(),
                port: default_port(),
                max_payload_size: default_max_payload(),
            },
            upstream: UpstreamConfig {
                target_url: String::new(),
                token: String::new(),
                model: default_model_name(),
                ssl_verify: default_true(),
                timeout_secs: default_timeout(),
                retry_max_attempts: default_retry_attempts(),
                retry_base_delay_secs: default_retry_delay(),
            },
            model: ModelConfig {
                temperature: 0.0,
                max_tokens: default_max_tokens(),
                model_params_enabled: false,
                stream_usage_enabled: false,
            },
            rate_limit: RateLimitConfig {
                enabled: false,
                max_requests: default_rl_requests(),
                window_seconds: default_rl_window(),
            },
            persona: PersonaConfig {
                load: false,
                file: default_persona_file(),
            },
            logging: LoggingConfig {
                level: default_log_level(),
                log_dir: default_log_dir(),
                max_log_files: default_max_log_files(),
            },
        }
    }
}
