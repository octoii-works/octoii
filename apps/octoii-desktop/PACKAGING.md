# Package Octoii on macOS

Build the resident CLI first. Octara 0.1.4 stages it as an executable resource and generates the application bundle and disk image from `octara.toml`.

```sh
cargo install --git ssh://git@github.com/devxiyang/octara.git --tag 0.1.4 --locked octara-cli
cargo build --locked --release --target aarch64-apple-darwin -p octoii-cli --bin octoii
install -m 755 target/aarch64-apple-darwin/release/octoii apps/octoii-desktop/bundle-assets/octoii
octara bundle macos --locked --package octoii-desktop --out-dir target/octoii-package
```

The application uses the bundled CLI to initialize the selected profile and launch its resident daemon. App launch at login is available under **Settings → Daemon → Desktop app**. The daemon has its own login registration. The workbench shortcut is **⌘⌥⇧O**.

## Run the debug Inspector

Use an isolated profile containing only synthetic data for captures.

```sh
cargo build --locked -p octoii-cli --bin octoii
scratch=$(mktemp -d)
OCTOII_DATA_DIR="$scratch/profile" \
  OCTOII_DAEMON="$PWD/target/debug/octoii" \
  OCTARA_INSPECT="$scratch/inspect.sock" \
  cargo run --locked -p octoii-desktop --example inspect_desktop
```

Open the HUD with **⌘⇧D**. Capture files are saved beside the Inspector socket. DevTools is an example dependency. The production app and Octara's generated release runner exclude it.
