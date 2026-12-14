//! Neutral error metadata consumed by the root output adapter.

use std::fmt;

#[derive(Debug)]
pub(crate) struct Diagnostic {
    pub(crate) code: &'static str,
    pub(crate) exit_code: i32,
    pub(crate) hints: Vec<String>,
    pub(crate) message: String,
}

impl Diagnostic {
    pub(crate) fn new(
        code: &'static str,
        exit_code: i32,
        message: impl Into<String>,
        hints: Vec<String>,
    ) -> Self {
        Self {
            code,
            exit_code,
            hints,
            message: message.into(),
        }
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Diagnostic {}
