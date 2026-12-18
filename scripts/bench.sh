#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

LIB_PATH="$ROOT_DIR/target/release/libbz2.so"
if [[ ! -f "$LIB_PATH" ]]; then
    echo "Building release library..."
    cargo build --release
fi

echo "=== 1. SONAME Check ==="
readelf -d "$LIB_PATH" | grep SONAME

echo "=== 2. Exported 24 BZ2_* Symbols Check (nm -D) ==="
SYMBOLS=(
    BZ2_bzCompressInit
    BZ2_bzCompress
    BZ2_bzCompressEnd
    BZ2_bzDecompressInit
    BZ2_bzDecompress
    BZ2_bzDecompressEnd
    BZ2_bzBuffToBuffCompress
    BZ2_bzBuffToBuffDecompress
    BZ2_bzReadOpen
    BZ2_bzReadClose
    BZ2_bzReadGetUnused
    BZ2_bzRead
    BZ2_bzWriteOpen
    BZ2_bzWrite
    BZ2_bzWriteClose
    BZ2_bzWriteClose64
    BZ2_bzlibVersion
    BZ2_bzopen
    BZ2_bzdopen
    BZ2_bzread
    BZ2_bzwrite
    BZ2_bzflush
    BZ2_bzclose
    BZ2_bzerror
)

NM_OUT="$(nm -D --defined-only "$LIB_PATH")"
for sym in "${SYMBOLS[@]}"; do
    if ! grep -Eq "[[:space:]]${sym}$" <<<"$NM_OUT"; then
        echo "ERROR: Missing exported symbol: $sym" >&2
        exit 1
    fi
done
echo "PASS: All ${#SYMBOLS[@]} BZ2_* symbols found in $LIB_PATH"

echo "=== 3. LD_PRELOAD Compatibility (tar, bzip2 -t, python3 bz2) ==="
TMP_DIR="$(mktemp -d)"
cleanup() {
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT

mkdir -p "$TMP_DIR/src" "$TMP_DIR/dst"
python3 - "$TMP_DIR/src" <<'PY'
import os, sys
base = sys.argv[1]
for i in range(4):
    with open(os.path.join(base, f"part_{i}.bin"), "wb") as f:
        f.write((f"parabz2 LD_PRELOAD tar verification chunk {i}\n" * 4000).encode())
        f.write(os.urandom(256 * 1024))
PY

ARCHIVE="$TMP_DIR/test.tar.bz2"
LD_PRELOAD="$LIB_PATH" tar -cjf "$ARCHIVE" -C "$TMP_DIR/src" .
bzip2 -t "$ARCHIVE"
LD_PRELOAD="$LIB_PATH" bzip2 -t "$ARCHIVE"
LD_PRELOAD="$LIB_PATH" tar -xjf "$ARCHIVE" -C "$TMP_DIR/dst"
diff -rq "$TMP_DIR/src" "$TMP_DIR/dst"
echo "PASS: tar -cjf / bzip2 -t / tar -xjf round-trip verified"

LD_PRELOAD="$LIB_PATH" python3 -c '
import bz2, hashlib
data = (b"parabz2 python3 LD_PRELOAD check\n" * 100000)
comp = bz2.compress(data, compresslevel=9)
decomp = bz2.decompress(comp)
assert hashlib.sha256(data).digest() == hashlib.sha256(decomp).digest()
print("PASS: python3 import bz2 round-trip under LD_PRELOAD verified")
'

echo "=== 4. Running scripts/bench.py ==="
python3 "$ROOT_DIR/scripts/bench.py" --lib "$LIB_PATH" --size-mb "${PARABZ2_BENCH_SIZE_MB:-100}"
