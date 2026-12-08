//! Browser commands on the authenticated display connection.

use octoii_core::browser::{
    BrowserDiagnostic, BrowserError, BrowserHandle, BrowserOp, BrowserOwner, BrowserProfile,
    BrowserRect, BrowserTarget, BrowserViewport, PageState, PageView,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct BrowserPane {
    pub handle: BrowserHandle,
    pub native_url: String,
    pub target: BrowserTarget,
    pub profile: BrowserProfile,
    pub viewport: Option<BrowserViewport>,
    pub created_by: BrowserOwner,
    pub controller: BrowserOwner,
    pub revision: u64,
    pub capture: bool,
}

impl std::fmt::Debug for BrowserPane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserPane")
            .field("handle", &self.handle)
            .field("profile", &self.profile)
            .field("controller", &self.controller)
            .field("revision", &self.revision)
            .field("capture", &self.capture)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum BrowserCommand {
    Inspect {
        after: Option<u64>,
    },
    Act {
        op: BrowserOp,
        revision: u64,
        human: bool,
    },
    Cite,
    Close {
        revision: u64,
        human: bool,
    },
    Update(BrowserPane),
    Upload {
        revision: u64,
        human: bool,
        reference: String,
        files: Vec<BrowserUpload>,
    },
}

pub const MAX_BROWSER_UPLOAD_BYTES: usize = 128 * 1024;

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct BrowserUpload {
    pub name: String,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for BrowserUpload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserUpload")
            .field("size", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum BrowserCommandReply {
    View(Box<PageView>),
    State(PageState),
    Cited(BrowserCitation),
    Ack,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BrowserCitation {
    pub selector: String,
    pub markup: String,
    pub rect: BrowserRect,
    pub diagnostics: Vec<BrowserDiagnostic>,
}

pub type BrowserCommandResult = Result<BrowserCommandReply, BrowserError>;
