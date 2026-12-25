use thiserror::Error;

/// Unified error type shared across Kestrel browser, renderer, network, and search crates.
#[derive(Debug, Error)]
pub enum KestrelError {
    #[error("invalid URL `{url}`: {reason}")]
    InvalidUrl { url: String, reason: String },

    #[error("network error: {0}")]
    Network(String),

    #[error("request blocked by ad/tracker shield ({rule}): {url}")]
    BlockedByShield { url: String, rule: String },

    #[error("request blocked by robots.txt: {url}")]
    BlockedByRobots { url: String },

    #[error("HTML/CSS parse error: {0}")]
    Parse(String),

    #[error("layout computation error: {0}")]
    Layout(String),

    #[error("rendering error: {0}")]
    Render(String),

    #[error("JavaScript execution error: {0}")]
    JsExecution(String),

    #[error("search index error: {0}")]
    SearchIndex(String),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("serialization error: {0}")]
    Serialization(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("{0}")]
    Other(String),
}

/// Convenience result alias used across Kestrel workspace crates.
pub type KestrelResult<T> = Result<T, KestrelError>;

impl From<serde_json::Error> for KestrelError {
    fn from(err: serde_json::Error) -> Self {
        Self::Serialization(err.to_string())
    }
}
