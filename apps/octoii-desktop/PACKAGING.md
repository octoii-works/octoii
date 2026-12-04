# Package Octoii on macOS

Use Octara CLI 0.4.0 to package the Apple Silicon desktop. The bundle includes the resident CLI, which also supplies the holder entry point and one-use display credentials.

```sh
cargo install --locked octara-cli --version 0.4.0
cargo build --locked --release --target aarch64-apple-darwin -p octoii-cli --bin octoii
install -m 755 target/aarch64-apple-darwin/release/octoii apps/octoii-desktop/bundle-assets/octoii
octara bundle macos --locked --package octoii-desktop --out-dir target/octoii-package
```

The desktop uses the selected profile's resident daemon. The CLI holds profile and holder credentials through the login Keychain. The desktop receives a one-use display ticket over a private pipe. Choose an isolated profile with `--data-dir` for packaging tests.

## Verify the native Stage

Run in a macOS desktop session. The smoke test creates its own profile and test Keychain, opens a host-generated artifact in the running desktop, verifies the exported image, and checks that closing the desktop leaves the PTY running.

```sh
cargo build --locked -p octoii-cli --bin octoii
OCTOII_NATIVE_SMOKE_CLI="$PWD/target/debug/octoii" \
  cargo test --locked -p octoii-desktop --test native_smoke -- --ignored
```
