//! Native capabilities supplied by the embedding application.

use std::{path::PathBuf, sync::Arc};

use octoii_runtime::profile::CredentialStore;

use crate::Result;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SystemAppearance {
    Light,
    Dark,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FilePickerRequest {
    pub title: String,
    pub extensions: Vec<String>,
    pub multiple: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostNotification {
    pub title: String,
    pub body: String,
}

/// Owns a platform observation until dropped. A platform can enqueue the
/// cleanup onto its UI thread when the subscription is dropped elsewhere.
pub struct SubscriptionGuard(Option<Box<dyn FnOnce() + Send>>);

impl SubscriptionGuard {
    pub fn new(unsubscribe: impl FnOnce() + Send + 'static) -> Self {
        Self(Some(Box::new(unsubscribe)))
    }
}

impl Drop for SubscriptionGuard {
    fn drop(&mut self) {
        if let Some(unsubscribe) = self.0.take() {
            unsubscribe();
        }
    }
}

pub trait PlatformAdapter: Send + Sync + 'static {
    fn system_appearance(&self) -> SystemAppearance;
    fn subscribe_appearance(
        &self,
        on_change: Box<dyn Fn(SystemAppearance) + Send + Sync>,
    ) -> SubscriptionGuard;
    fn open_external_url(&self, url: &url::Url) -> Result<()>;
    fn pick_files(&self, request: FilePickerRequest) -> Result<Vec<PathBuf>>;
    fn show_notification(&self, note: HostNotification);
    fn credential_store(&self) -> Arc<dyn CredentialStore>;
}
