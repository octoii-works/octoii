# Package Octoii on macOS

Build the resident CLI first. Octara 0.1.7 packages the `octoii-desktop` binary for Apple Silicon and stages the resident CLI as an executable resource. The bundled app runs the same native hooks as the directly launched desktop for window state, draft carets, and reply selection.

```sh
cargo install --git ssh://git@github.com/devxiyang/octara.git --tag 0.1.7 --locked octara-cli
cargo build --locked --release --target aarch64-apple-darwin -p octoii-cli --bin octoii
install -m 755 target/aarch64-apple-darwin/release/octoii apps/octoii-desktop/bundle-assets/octoii
octara bundle macos --locked --package octoii-desktop --out-dir target/octoii-package
```

The application uses the bundled CLI to initialize the selected profile and launch its resident daemon. Use a new profile directory with `--data-dir` or `OCTOII_DATA_DIR` when testing the v4 cutover. App launch at login is available under **Settings → Daemon → Desktop app**. The daemon has its own login registration. The workbench shortcut is **⌘⌥⇧O**.

The ad hoc desktop uses the macOS login Keychain. The bundled CLI owns the profile authority keys and accesses them for the resident daemon. The desktop reads signed per-scope envelopes. macOS Keychain ACLs and unlock settings govern access. Data Protection accessibility classes require a signed application with an authorized Keychain access group.

M3.5 uses a fresh profile directory for the authority-record and membership cutover. Keep existing profile directories intact.

## Verify the bundle

Run the bundle smoke in a macOS desktop session. It launches the packaged executable twice against a temporary profile and Keychain, checks the native frame and restored window state, and verifies that the staged resident CLI serves both launches and stores the profile authority in the temporary Keychain.

```sh
hdiutil verify target/octoii-package/octoii-desktop.dmg
OCTOII_DESKTOP_TEST_BUNDLE="$PWD/target/octoii-package/octoii-desktop.app" \
  cargo test --locked -p octoii-desktop --test native_smoke
cargo test --locked -p octoii-desktop --lib native_keychain_round_trip -- --ignored
```

The standalone Keychain smoke exercises the desktop's Octara module policy. It requires an unlocked login Keychain and writes, reads, and deletes a synthetic entry under a unique account in the desktop's smoke-test service.

## Run the debug Inspector

Use an isolated profile containing only synthetic data for captures.

```sh
cargo build --locked -p octoii-cli --bin octoii
scratch=$(mktemp -d /tmp/octoii-inspect.XXXXXX)
keychain="$scratch/Library/Keychains/authority.keychain"
password=$(uuidgen)
mkdir -p "$scratch/Library/Keychains" "$scratch/Library/Preferences"
HOME="$scratch" CFFIXED_USER_HOME="$scratch" security create-keychain -p "$password" "$keychain"
HOME="$scratch" CFFIXED_USER_HOME="$scratch" security unlock-keychain -p "$password" "$keychain"
unset password
OCTOII_DATA_DIR="$scratch/profile" \
  OCTOII_DAEMON="$PWD/target/debug/octoii" \
  OCTOII_PROFILE_KEYCHAIN="$keychain" \
  OCTARA_INSPECT="$scratch/inspect.sock" \
  cargo run --locked -p octoii-desktop --example inspect_desktop
```

Open the HUD with **⌘⇧D**. Capture files are saved beside the Inspector socket. DevTools is included in the debug Inspector example.

After stopping the scratch daemon, remove its Keychain with `HOME="$scratch" CFFIXED_USER_HOME="$scratch" security delete-keychain "$keychain"`.
