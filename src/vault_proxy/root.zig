//! Octoii Ring 0 Vault egress proxy: SSRF IP/DNS pinning, per-secret host/scheme
//! policy authorization, `std.http.Client` TLS transport, and streaming redaction.

const std = @import("std");

pub const ssrf = @import("ssrf.zig");
pub const policy = @import("policy.zig");
pub const redact = @import("redact.zig");
pub const egress = @import("egress.zig");
pub const server = @import("server.zig");

pub const isForbiddenIp4 = ssrf.isForbiddenIp4;
pub const isForbiddenIp6 = ssrf.isForbiddenIp6;
pub const validateIpAddress = ssrf.validateIpAddress;
pub const validateLiteralHost = ssrf.validateLiteralHost;
pub const resolveAndValidateHost = ssrf.resolveAndValidateHost;

pub const HttpHeader = policy.HttpHeader;
pub const AuthInjection = policy.AuthInjection;
pub const SecretRule = policy.SecretRule;
pub const AuthorizedRequest = policy.AuthorizedRequest;
pub const VaultStore = policy.VaultStore;

pub const REDACTED_MARKER = redact.REDACTED_MARKER;
pub const StreamRedactor = redact.StreamRedactor;

pub const HttpMethod = egress.HttpMethod;
pub const Transport = egress.Transport;
pub const TransportRequest = egress.TransportRequest;
pub const TransportResponseHead = egress.TransportResponseHead;
pub const ProxyRequest = egress.ProxyRequest;
pub const ProxyResponse = egress.ProxyResponse;
pub const VaultProxy = egress.VaultProxy;
pub const StdHttpTransport = egress.StdHttpTransport;
pub const MockTransport = egress.MockTransport;

pub const VaultProxyServer = server.VaultProxyServer;
pub const CallerGrant = server.CallerGrant;

test {
    std.testing.refAllDecls(@This());
    std.testing.refAllDecls(ssrf);
    std.testing.refAllDecls(policy);
    std.testing.refAllDecls(redact);
    std.testing.refAllDecls(egress);
    std.testing.refAllDecls(server);
}
