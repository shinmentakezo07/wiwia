//! Port of `wiwi.config.ConfigError` — raised with file/line context when
//! the config is invalid. `load_config`/`load_config_from_string` are the
//! only producers; the CLI catches this type (and only this type) and turns
//! it into a clean `wiwi: config error: …` line, so every failure on the
//! config path — unreadable file, invalid YAML, bad model — must fold into
//! it rather than escaping as a raw panic or io::Error (AUDIT #392).

use thiserror::Error as ThisError;

/// Raised with file/line context when the config is invalid.
#[derive(Debug, Clone, PartialEq, Eq, ThisError)]
#[error("{message}")]
pub struct ConfigError {
    message: String,
    /// 1-based YAML line, when the failure came from the parser (Python's
    /// `yaml.YAMLError` text embeds it; serde_yaml carries it separately, so
    /// we surface it as a field instead).
    line: Option<usize>,
}

impl ConfigError {
    /// A config error without parser position (validator failures, missing
    /// file, unreadable file).
    pub fn new(message: impl Into<String>) -> Self {
        ConfigError {
            message: message.into(),
            line: None,
        }
    }

    /// A config error carrying the YAML line the parser choked on.
    pub fn with_line(message: impl Into<String>, line: usize) -> Self {
        ConfigError {
            message: message.into(),
            line: Some(line),
        }
    }

    /// The human-readable message (what the CLI prints).
    pub fn message(&self) -> &str {
        &self.message
    }

    /// 1-based YAML line when the error came from the parser.
    pub fn line(&self) -> Option<usize> {
        self.line
    }
}
