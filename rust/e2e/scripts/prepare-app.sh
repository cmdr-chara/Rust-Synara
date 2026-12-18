#!/bin/bash
# Builds the SynaraShell.app test bundle for the e2e desktop suite.
# The bundle is a thin wrapper: it injects an isolated SYNARA_HOME, a free
# port and the backend path, then execs the real shell binary. Rebuild the
# shell (`cargo build` in rust/shell) and re-run this script after changes.
set -euo pipefail

E2E_DIR="$(cd "$(dirname "$0")/.." && pwd)"
RUST_DIR="$(cd "$E2E_DIR/.." && pwd)"
SHELL_BIN="$RUST_DIR/shell/target/debug/synara-shell"
BACKEND_BIN="$RUST_DIR/app/target/debug/index"
APP="$E2E_DIR/SynaraShell.app"
RUNTIME="$E2E_DIR/.runtime"

if [ ! -f "$SHELL_BIN" ]; then
  echo "shell binary missing: build it with (cd rust/shell && cargo build)" >&2
  exit 1
fi
if [ ! -f "$BACKEND_BIN" ]; then
  echo "backend binary missing: build it with (cd rust/app && cargo build)" >&2
  exit 1
fi

mkdir -p "$APP/Contents/MacOS" "$RUNTIME/home"
# These tests start in an existing workspace, past the two first-run dialogs.
touch "$RUNTIME/home/onboarding-seen" "$RUNTIME/home/tour-seen"

cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>synara-shell</string>
  <key>CFBundleIdentifier</key><string>dev.synara.shell-e2e</string>
  <key>CFBundleName</key><string>SynaraShell</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSMicrophoneUsageDescription</key><string>Record voice notes for the chat composer.</string>
</dict>
</plist>
PLIST

cp "$SHELL_BIN" "$APP/Contents/MacOS/synara-shell-bin"
swiftc "$E2E_DIR/scripts/island-ax.swift" -o "$RUNTIME/island-ax"
node "$RUST_DIR/native/scripts/build-appsnap-helper.mjs" --arch "$(node -p process.arch)" \
  --output "$APP/Contents/Helpers/appsnap-native"
cp "$E2E_DIR/scripts/appsnap-test.sh" "$APP/Contents/Helpers/synara-appsnap-helper"
cp "$E2E_DIR/scripts/appsnap-fixture.mjs" "$APP/Contents/Helpers/"
chmod +x "$APP/Contents/Helpers/synara-appsnap-helper"

# A fixed port can attach this suite to a different Synara home, including
# a running Alto development backend. Pick a port for this bundle instead.
E2E_PORT=$(node -e '
  const server = require("node:net").createServer();
  server.listen(0, "127.0.0.1", () => {
    console.log(server.address().port);
    server.close();
  });
')
rm -f "$RUNTIME/home/userdata/backend.port"
cat > "$APP/Contents/MacOS/synara-shell" <<WRAP
#!/bin/bash
# e2e test launcher: isolated home and port, managed backend
export SYNARA_HOME="$RUNTIME/home"
unset SYNARA_DESIGN_CANVAS
# The desktop driver launches bundles through LaunchServices, so test
# process environment overrides do not reach the managed backend.
request="$RUNTIME/library-launch"
if [[ -f "\$request" ]]; then
  read -r worker directory < "\$request"
  rm -f "\$request"
  if [[ "\$worker" =~ ^[0-9]+$ && "\$directory" =~ ^library-[a-zA-Z0-9]+$ ]] && kill -0 "\$worker" 2>/dev/null; then
    export SYNARA_HOME="$RUNTIME/home/\$directory"
    export HOME="\$SYNARA_HOME"
    export SYNARA_DESIGN_CANVAS=1
    if [ -e "\$SYNARA_HOME/mates-enabled" ]; then
      export SYNARA_DESKTOP_FLAVOR=canary
    fi
    export SYNARA_NODE="$(command -v node)"
    export PATH="\$SYNARA_HOME/bin:\${SYNARA_NODE%/*}:\$PATH"
    # Keep the isolated workspace's gh and editor ahead of the login shell's tools.
    export SYNARA_PATH_HYDRATED=1
    export SYNARA_CODEX_CLI="$E2E_DIR/scripts/local-codex.py"
  fi
fi
export PORT=$E2E_PORT
unset SYNARA_HTTP SYNARA_WS
export SYNARA_NATIVE=1
export SYNARA_NO_UPSTREAM=1
export SYNARA_BACKEND_BIN="$BACKEND_BIN"
exec "\$(dirname "\$0")/synara-shell-bin" "\$@"
WRAP
chmod +x "$APP/Contents/MacOS/synara-shell"
echo "bundle ready: $APP"
