//! Sensitive values with explicit local access and redacted output.

use serde::Serialize;

#[derive(Clone, Default, Eq, PartialEq)]
pub struct Redacted<T> {
    value: T,
}

impl<T> Redacted<T> {
    pub fn new(value: T) -> Self {
        Self { value }
    }

    pub fn with<R>(&self, destination: impl FnOnce(&T) -> R) -> R {
        destination(&self.value)
    }
}

impl From<String> for Redacted<String> {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}
impl From<&str> for Redacted<String> {
    fn from(value: &str) -> Self {
        Self::new(value.into())
    }
}

impl<T> std::fmt::Debug for Redacted<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

impl<T> Serialize for Redacted<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("[redacted]")
    }
}
