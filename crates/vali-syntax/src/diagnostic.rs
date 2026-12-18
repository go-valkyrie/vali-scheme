//! Diagnostics: what is wrong with source text, and where (ADR 0014,
//! ADR 0028 #4).

use std::fmt;

use crate::span::{Location, Sources, Span};

/// Why source text does not compile: a message, and where, by span and,
/// once the source is known, by line and column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    /// What is wrong.
    pub message: String,
    /// Where, if known.
    pub span: Option<Span>,
    /// Where, in lines and columns, if the source is known: what
    /// `Display` shows.
    pub location: Option<Location>,
}

impl Diagnostic {
    /// A diagnostic with no place.
    pub fn new(message: impl Into<String>) -> Diagnostic {
        Diagnostic {
            message: message.into(),
            span: None,
            location: None,
        }
    }

    /// This diagnostic, located in `sources` if its span is in one.
    pub fn located(mut self, sources: &Sources) -> Diagnostic {
        if self.location.is_none() {
            self.location = self.span.and_then(|span| sources.locate(span));
        }
        self
    }
}

/// `source:line:column: message` where the source is known.
impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(location) = &self.location {
            return write!(f, "{location}: {}", self.message);
        }
        match self.span {
            Some(span) => write!(
                f,
                "{} (bytes {}..{})",
                self.message,
                u32::from(span.range.start()),
                u32::from(span.range.end())
            ),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for Diagnostic {}
