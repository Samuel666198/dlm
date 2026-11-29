#!/bin/bash
set -euo pipefail

if [[ $(uname -s) != Darwin || $# -ne 2 ]]; then
    echo "Usage: $0 chrome|edge /path/to/DLM.app" >&2
    exit 2
fi
case "$1" in
    chrome) browser='Google/Chrome' ;;
    edge) browser='Microsoft Edge' ;;
    *) echo "Choose chrome or edge." >&2; exit 2 ;;
esac

contents=$(cd "$2/Contents" && pwd)
host="$contents/MacOS/dlm-native-host"
test -x "$host"
manifest_dir="$HOME/Library/Application Support/$browser/NativeMessagingHosts"
mkdir -p "$manifest_dir"
python3 - "$host" "$manifest_dir" <<'PY'
import json
import os
import pathlib
import sys
import tempfile

host, directory = sys.argv[1:]
destination = pathlib.Path(directory) / "com.dlm.host.json"
manifest = {
    "name": "com.dlm.host",
    "description": "DLM Native Messaging Host",
    "path": host,
    "type": "stdio",
    "allowed_origins": ["chrome-extension://fkebhmogekekphpcggaclfgpfmofhdjk/"],
}
with tempfile.NamedTemporaryFile(mode="w", dir=directory, delete=False) as temporary:
    json.dump(manifest, temporary, indent=2)
    temporary.write("\n")
os.replace(temporary.name, destination)
print(destination)
PY
