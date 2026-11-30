#!/bin/sh
# Show that the Auto verification can fail: break crates/forge-core/src/models/auto.rs
# in one way at a time, run the check, and expect it to fail. Restores the
# file after each mutant. Run from the repository root.
set -eu
FILE=crates/forge-core/src/models/auto.rs
scratch=$(mktemp -d)
cp "$FILE" "$scratch/original"
trap 'cp "$scratch/original" "$FILE" && rm -r "$scratch"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

mutant() {
    name=$1 from=$2 to=$3
    cp "$scratch/original" "$FILE"
    FROM="$from" TO="$to" python3 -I -c '
import os, sys
p = sys.argv[1]; s = open(p).read()
f, t = os.environ["FROM"], os.environ["TO"]
assert s.count(f) == 1, f"mutation anchor not found exactly once: {f!r}"
open(p, "w").write(s.replace(f, t))' "$FILE" || exit 2
    if cargo test -p forge-core --locked --lib auto_verify -q >"$scratch/result" 2>&1; then
        printf 'SURVIVED  %s\n' "$name"; status=1
    elif grep -q '^test result: FAILED. 0 passed; 1 failed;' "$scratch/result"; then
        printf 'caught    %s\n' "$name"
    else
        cat "$scratch/result" >&2
        exit 2
    fi
}

status=0
mutant "step_on ignores the ladder's top" \
    "-> usize {
        self.position.min(top)" "-> usize {
        self.position"
mutant "a failure at the top still climbs" \
    "if self.position >= top {
                    return None;
                }" ""
mutant "higher efforts include the current one" \
    "efforts.options[index + 1..]" "efforts.options[index..]"
mutant "one success steps down" \
    "self.successes < SUCCESSES_TO_STEP_DOWN" "self.successes < 1"
mutant "restored success counter overflows" \
    "self.successes = self.successes.saturating_add(1);" "self.successes += 1;"
exit $status
