//! Minimal boxed error with context chaining, without backtrace capture.

use std::fmt;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug)]
pub struct Error(Box<dyn std::error::Error + Send + Sync>);

impl Error {
    pub fn msg(msg: impl Into<String>) -> Self {
        Self(Box::new(Msg(msg.into())))
    }

    pub fn context(self, msg: impl Into<String>) -> Self {
        Self(Box::new(WithContext {
            msg: msg.into(),
            source: self.0,
        }))
    }

    #[must_use]
    pub fn downcast_ref<T: std::error::Error + 'static>(&self) -> Option<&T> {
        self.0.downcast_ref()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl<E: std::error::Error + Send + Sync + 'static> From<E> for Error {
    fn from(err: E) -> Self {
        Self(Box::new(err))
    }
}

#[derive(Debug)]
struct Msg(String);

impl fmt::Display for Msg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Msg {}

#[derive(Debug)]
struct WithContext {
    msg: String,
    source: Box<dyn std::error::Error + Send + Sync>,
}

impl fmt::Display for WithContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.msg, self.source)
    }
}

impl std::error::Error for WithContext {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

pub trait Context<T> {
    /// Wrap the error with a static message.
    ///
    /// # Errors
    /// Propagates the underlying error wrapped with `msg`.
    fn context(self, msg: impl Into<String>) -> Result<T>;

    /// Wrap the error with a lazily formatted message.
    ///
    /// # Errors
    /// Propagates the underlying error wrapped with `f()`.
    fn with_context<M: Into<String>>(self, f: impl FnOnce() -> M) -> Result<T>;
}

impl<T, E: std::error::Error + Send + Sync + 'static> Context<T> for std::result::Result<T, E> {
    fn context(self, msg: impl Into<String>) -> Result<T> {
        self.map_err(|e| Error::from(e).context(msg))
    }

    fn with_context<M: Into<String>>(self, f: impl FnOnce() -> M) -> Result<T> {
        self.map_err(|e| Error::from(e).context(f()))
    }
}
