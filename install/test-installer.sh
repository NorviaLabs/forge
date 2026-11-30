#!/bin/sh
# Exercise host selection without querying GitHub or installing anything.
set -eu
cd "$(dirname "$0")"
setup=$(sed '/^# --- main ---/,$d' forge-installer.sh)

check_target() (
    host=$1 arch=$2 expected=$3
    eval "$setup"
    uname() {
        case "$1" in
            -s) printf '%s\n' "$host" ;;
            -m) printf '%s\n' "$arch" ;;
        esac
    }
    detect_target
    [ "$TARGET" = "$expected" ]
)

check_target Darwin arm64 aarch64-apple-darwin
check_target Darwin x86_64 x86_64-apple-darwin
for host in Linux MINGW64_NT; do
    if output=$(check_target "$host" x86_64 unsupported 2>&1); then
        echo "installer accepted unsupported host $host" >&2
        exit 1
    fi
    case "$output" in
        *'Forge requires macOS'*) ;;
        *) printf '%s\n' "$output" >&2; exit 1 ;;
    esac
done
printf 'Installer target tests passed\n'
