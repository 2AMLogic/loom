#!/usr/bin/env bash
# Clean release build of the spike per backend: wall time, binary size
# (unstripped and stripped) and distinct crates in the normal dependency graph.
# usage: measure-size.sh <target-root>   (one fresh target dir per backend)
set -euo pipefail
root="$1"
cd "$(dirname "$0")"
now() { python3 -c 'import time; print(time.time())'; }
printf '| backend | clean build s | binary bytes | stripped bytes | crates |\n|---|---|---|---|---|\n'
for f in none brush ts conch; do
    feat=()
    [[ $f != none ]] && feat=(--features "$f")
    dir="$root/$f"
    s=$(now)
    CARGO_TARGET_DIR="$dir" cargo build -q --release "${feat[@]}" -j 8
    e=$(now)
    bin="$dir/release/guard-parser-spike"
    cp "$bin" "$dir/stripped"
    strip "$dir/stripped"
    crates=$(cargo tree -q -e normal "${feat[@]}" --prefix none | sed 's/ (\*)//' | sort -u | wc -l | tr -d ' ')
    printf '| %s | %.1f | %s | %s | %s |\n' "$f" "$(python3 -c "print($e-$s)")" \
        "$(stat -f %z "$bin" 2>/dev/null || stat -c %s "$bin")" \
        "$(stat -f %z "$dir/stripped" 2>/dev/null || stat -c %s "$dir/stripped")" "$crates"
done
