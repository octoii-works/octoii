//! Native host runtime built on octoii_core and octoii_extensions.
pub const attachments = @import("attachments.zig");
pub const auth = @import("auth.zig");
pub const challenge = @import("challenge.zig");
pub const config = @import("config.zig");
pub const creation = @import("creation.zig");
pub const driver = @import("driver.zig");
pub const fs = @import("fs.zig");
pub const http = @import("http.zig");
pub const oauth = @import("oauth.zig");
pub const settings = @import("settings.zig");
pub const shell = @import("shell.zig");
pub const store = @import("store.zig");

pub const DiskStore = store.DiskStore;
pub const NativeFS = fs.NativeFS;
pub const NativeShell = shell.NativeShell;
pub const HttpProvider = http.HttpProvider;
pub const Credentials = http.Credentials;
pub const Driver = driver.Driver;
pub const CredentialRefresh = auth.Refresh;
pub const CredentialStore = auth.Store;

test {
    _ = attachments;
    _ = auth;
    _ = challenge;
    _ = config;
    _ = oauth;
    _ = shell;
    _ = @import("tests/model_http.zig");
    _ = @import("tests/shell.zig");
    _ = @import("tests/storage_native.zig");
    _ = @import("tests/storage_faults.zig");
    _ = @import("tests/storage_recovery.zig");
}
