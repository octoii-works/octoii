//! Octoii Ring 0 durable storage layer: `O1` versioned envelopes, canonical volume keys,
//! POSIX `0600` atomic `LocalStore`, and `VolumeStore` fencing/sync interface.

const std = @import("std");

pub const envelope = @import("envelope.zig");
pub const home_file = @import("home_file.zig");
pub const keys = @import("keys.zig");
pub const local = @import("local.zig");
pub const siphon = @import("siphon.zig");
pub const volume = @import("volume.zig");

pub const ENVELOPE_MAGIC = envelope.ENVELOPE_MAGIC;
pub const ENVELOPE_HEADER_BYTES = envelope.ENVELOPE_HEADER_BYTES;
pub const MAX_ENVELOPE_BYTES = envelope.MAX_ENVELOPE_BYTES;
pub const FamilyId = envelope.FamilyId;
pub const RecordSchema = envelope.RecordSchema;

pub const validateVolumeKey = keys.validateVolumeKey;
pub const writeFileAtomic0600 = local.writeFileAtomic0600;
pub const LocalStore = local.LocalStore;

pub const Lease = volume.Lease;
pub const WriteOp = volume.WriteOp;
pub const VolumeStore = volume.VolumeStore;
pub const HomeFileRecord = home_file.HomeFileRecord;
pub const HomeFileSchema = home_file.HomeFileSchema;
pub const MemVolumeStore = volume.MemVolumeStore;
pub const pushLocalToVolume = volume.pushLocalToVolume;
pub const restorePrefixToLocal = volume.restorePrefixToLocal;

test {
    std.testing.refAllDecls(@This());
    std.testing.refAllDecls(envelope);
    std.testing.refAllDecls(home_file);
    std.testing.refAllDecls(keys);
    std.testing.refAllDecls(local);
    std.testing.refAllDecls(siphon);
    std.testing.refAllDecls(volume);
}
