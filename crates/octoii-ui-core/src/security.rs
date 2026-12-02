//! Requests the workbench can make of the host-owned security surface.

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SecurityRequest {
    Approval {
        thread: String,
        request: String,
        digest: [u8; 32],
    },
    SaveCredential,
}
