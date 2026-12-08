//! Sensitive values with explicit local access and redacted output.

use serde::Serialize;
use zeroize::{Zeroize, ZeroizeOnDrop};

#[derive(Clone, Default, Eq, PartialEq)]
pub struct Redacted<T: Zeroize> {
    value: T,
}

impl<T: Zeroize> Redacted<T> {
    pub fn new(value: T) -> Self {
        Self { value }
    }

    pub fn with<R>(&self, destination: impl FnOnce(&T) -> R) -> R {
        destination(&self.value)
    }
}

impl<T: Zeroize> Zeroize for Redacted<T> {
    fn zeroize(&mut self) {
        self.value.zeroize();
    }
}

impl<T: Zeroize> ZeroizeOnDrop for Redacted<T> {}

impl<T: Zeroize> Drop for Redacted<T> {
    fn drop(&mut self) {
        self.zeroize();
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

impl<T: Zeroize> std::fmt::Debug for Redacted<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

impl<T: Zeroize> Serialize for Redacted<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("[redacted]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ProcToken, settings::ProviderKey};

    #[test]
    fn credentials_guarantee_zeroizing_drop() {
        fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}
        assert_zeroize_on_drop::<Redacted<String>>();
        assert_zeroize_on_drop::<ProcToken>();
        assert_zeroize_on_drop::<ProviderKey>();

        let mut token = ProcToken::from_bytes([42; 32]);
        token.zeroize();
        token.with_secret(|secret| assert_eq!(*secret, [0; 32]));
    }
}
