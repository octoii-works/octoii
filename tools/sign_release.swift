// Build with swiftc. The publisher's private key lives in the login Keychain.
import CryptoKit
import Foundation
import Security

private let service = "com.octoii.release.ed25519"

private struct SigningError: LocalizedError {
    let errorDescription: String?
    init(_ description: String) { errorDescription = description }
}

private func publisher(create: Bool) throws -> Curve25519.Signing.PrivateKey {
    let account: [String: Any] = [
        kSecClass as String: kSecClassGenericPassword,
        kSecAttrService as String: service,
        kSecAttrAccount as String: "octoii publisher"
    ]
    var query = account
    query[kSecReturnData as String] = true
    query[kSecMatchLimit as String] = kSecMatchLimitOne
    var item: CFTypeRef?
    let status = SecItemCopyMatching(query as CFDictionary, &item)
    if status == errSecSuccess, let seed = item as? Data {
        return try Curve25519.Signing.PrivateKey(rawRepresentation: seed)
    }
    guard status == errSecItemNotFound && create else {
        throw SigningError("Publisher Keychain lookup returned \(status)")
    }
    let key = Curve25519.Signing.PrivateKey()
    var record = account
    record[kSecValueData as String] = key.rawRepresentation
    let stored = SecItemAdd(record as CFDictionary, nil)
    guard stored == errSecSuccess else {
        throw SigningError("Could not store publisher in Keychain (\(stored))")
    }
    return key
}

private func hex(_ data: some Sequence<UInt8>) -> String {
    data.map { String(format: "%02x", $0) }.joined()
}

private struct Manifest: Encodable {
    let version: [UInt32]
    let target: String
    let size: UInt64
    let sha256: [UInt8]
    let signature: [[UInt8]]
}

private func sign(binary: URL, version: String, target: String, output: URL) throws {
    let parts = version.split(separator: ".", omittingEmptySubsequences: false)
    let numbers = parts.compactMap { UInt32($0) }
    guard parts.count == 3, numbers.count == 3,
          ["aarch64-macos", "x86_64-macos", "aarch64-linux", "x86_64-linux"].contains(target) else {
        throw SigningError("Expected a numeric release version and an Octoii platform")
    }
    let artifact = binary.lastPathComponent
    guard ["octoii", "octoii-daemon"].contains(artifact) else {
        throw SigningError("Expected an octoii or octoii-daemon release executable")
    }
    let stream = try FileHandle(forReadingFrom: binary)
    defer { try? stream.close() }
    var hasher = SHA256()
    var total: UInt64 = 0
    while let bytes = try stream.read(upToCount: 64 * 1024), !bytes.isEmpty {
        total += UInt64(bytes.count)
        guard total <= 256 * 1024 * 1024 else { throw SigningError("Release binary is too large") }
        hasher.update(data: bytes)
    }
    guard total > 0 else { throw SigningError("Release binary is empty") }
    let digest = Array(hasher.finalize())
    let normalized = numbers.map(String.init).joined(separator: ".")
    let message = "octoii/signed-release/v1\n\(artifact)\n\(normalized)\n\(target)\n\(total)\n\(hex(digest))\n"
    let key = try publisher(create: false)
    let signature = try key.signature(for: Data(message.utf8))
    let encoder = JSONEncoder()
    encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
    let decoded = Manifest(
        version: numbers, target: target, size: total, sha256: digest,
        signature: [Array(signature.prefix(32)), Array(signature.suffix(32))]
    )
    try encoder.encode(decoded).write(to: output, options: .atomic)
}

do {
    let args = Array(CommandLine.arguments.dropFirst())
    if args == ["public-key"] {
        print(hex(try publisher(create: true).publicKey.rawRepresentation))
    } else if args.count == 5 && args[0] == "sign" {
        try sign(
            binary: URL(fileURLWithPath: args[1]), version: args[2], target: args[3],
            output: URL(fileURLWithPath: args[4])
        )
    } else {
        throw SigningError("Usage: release-sign public-key | sign <binary> <version> <arch-os> <manifest>")
    }
} catch {
    FileHandle.standardError.write(Data("\(error.localizedDescription)\n".utf8))
    exit(1)
}
