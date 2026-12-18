#!/bin/bash
# Test bundle only. Record the preflight in the app's own TCC context.
set -eu
native="$(dirname "$0")/appsnap-native"
if [[ -f "$SYNARA_HOME/appsnap-fixture" && "$1" != "--island" ]]; then
  exec "$SYNARA_NODE" "$(dirname "$0")/appsnap-fixture.mjs" "$@"
fi
if [[ "$1" == "--check-permissions" ]]; then
  "$native" "$@" | tee "$SYNARA_HOME/appsnap-permissions.json"
else
  exec "$native" "$@"
fi
