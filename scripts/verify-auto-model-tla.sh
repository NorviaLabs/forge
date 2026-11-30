#!/bin/sh
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/forge-tlc.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

jar=${TLA2TOOLS_JAR:-$scratch/tla2tools.jar}
if [ -z "${TLA2TOOLS_JAR:-}" ]; then
    curl -fsSL https://github.com/tlaplus/tlaplus/releases/download/v1.8.0/tla2tools.jar -o "$jar"
fi
case "$jar" in
    /*) ;;
    *) jar="$PWD/$jar" ;;
esac
expected=df7cef5d37bcca879817424c001696e07fd094d68a72690449af3045fd972469
actual=$(shasum -a 256 < "$jar" | cut -d ' ' -f 1)
if [ "$actual" != "$expected" ]; then
    echo 'TLC jar does not match the pinned TLA+ v1.8.0 release' >&2
    exit 1
fi
cp "$root/verification/auto-model/AutoModel.tla" "$root/verification/auto-model/AutoModel.cfg" "$scratch/"
cd "$scratch"
java=${JAVA:-java}
command -v "$java" >/dev/null 2>&1 || {
    echo "No Java runtime found. Install one (macOS: brew install openjdk@21) or set JAVA." >&2
    exit 1
}
"$java" -Djava.io.tmpdir="$scratch" -XX:+UseParallelGC -cp "$jar" tlc2.TLC AutoModel.tla
