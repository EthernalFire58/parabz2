# `parabz2`

[![CI](https://github.com/EthernalFire58/parabz2/actions/workflows/ci.yml/badge.svg)](https://github.com/EthernalFire58/parabz2/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/EthernalFire58/parabz2)](https://github.com/EthernalFire58/parabz2/releases)
[![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue.svg)](LICENSE)

**Drop-in multi-threaded `libbz2` replacement — speed up `tar`, Python `bz2`, and legacy C/C++ applications by 10.4x on compression and 10.0x on decompression with zero code changes.** Built in Rust (`cdylib` + `rlib`), `parabz2` exports all 24 standard `BZ2_*` C ABI symbols while parallelizing independent blocks with strictly bounded streaming memory.

## Download / Prebuilt Binaries

Prebuilt shared libraries and headers are published on **GitHub Releases (`v0.1.0+`)**:

- **Linux (`x86_64-unknown-linux-gnu`)**: `parabz2-v0.1.0-linux-x86_64.tar.gz` — contains `libbz2.so.1.0`, symlink `libbz2.so -> libbz2.so.1.0`, `bzlib.h`, `README.md`, and `LICENSE`.
- **Windows (`x86_64-pc-windows-msvc`)**: `parabz2-v0.1.0-windows-x86_64.zip` — contains `bz2.dll`, `bz2.dll.lib`, `bzlib.h`, `README.md`, and `LICENSE`.
- **Checksums**: verify downloads against `SHA256SUMS.txt` attached to each release.

## Architecture

```text
  Input Stream ──► [ Staging Chunk <= 719,984 B ] ──► [ Bounded Global Pool (2*T in-flight) ]
                                                               │   (ThreadSlab + Buffer Recyclers)
                                                               ▼
  Output Stream ◄── [ u64 Word-at-a-Time BitStitcher (seq_id order + rotated combinedCRC) ]

  Compressed Stream ──► [ 4-Byte-Stride 16-bit LUT StreamScanner (0x314159265359 / 0x177245385090) ]
                             │   (Sliding VecDeque window + backpressure + immediate prefix trim)
                             ▼
                        [ Bounded Worker Pool ] ──► False-positive magic? Merge & retry / SysDecompressor
                             │
                             ▼
  Output Stream ◄─────── [ seq_id Ordered Drain + Exact EOS Byte Stop (Concatenated Streams) ]
```

- **Standard Single-Block Framing & `u64` Bit-Stitching ([src/codec/](src/codec/mod.rs))**:
  - Splits compression inputs into chunks of at most `((100_000 * level) - 20) * 4 / 5` bytes (`719,984` B at level 9), mathematically guaranteeing one standard bzip2 block per chunk even under worst-case RLE1 5/4 expansion.
  - `BitStitcher` concatenates bit-unaligned blocks in deterministic `seq_id` order using `u64` word-at-a-time shifting, rotating `combinedCRC = combinedCRC.rotate_left(1) ^ blockCRC`.
- **4-Byte-Stride 16-bit Bitset Scanner & False-Positive Recovery ([src/codec/scanner.rs](src/codec/scanner.rs))**:
  - Scans all 8 bit alignments simultaneously with an 8 KiB L1-resident bitset (~24 ms for 38.6 MB compressed / 100 MiB raw).
  - Validates each candidate block span independently; discards false-positive magic sequences inside compressed Huffman payloads by merging spans and retrying, or falls back to `SysDecompressor` on corrupt/truncated streams for canonical `libbz2` error codes.
  - Stops at the exact EOS byte boundary so concatenated multi-stream `.bz2` inputs leave trailing streams untouched.
- **Bounded Streaming Memory & Zero-Churn Recycling ([src/pipeline/](src/pipeline/mod.rs), [src/ffi/sys_codec.rs](src/ffi/sys_codec.rs))**:
  - `ParallelDecompressor` uses a `VecDeque` match window with `2 * threads` backpressure and immediate prefix trimming, keeping RAM strictly `O(threads * block_size)` even across multi-gigabyte streams.
  - Thread-local `bzalloc`/`bzfree` slab caching (`ThreadSlab`) + bounded worker buffer recyclers + `spare_capacity_mut` writes eliminate cross-thread `VirtualAlloc`/`VirtualFree` TLB shootdowns and redundant zero-fills.
- **Strict FFI Safety ([src/ffi/](src/ffi/mod.rs))**:
  - `src/codec/` and `src/pipeline/` enforce `#![forbid(unsafe_code)]`; all `unsafe` code is isolated in `src/ffi/` with documented `// SAFETY:` invariants.
  - Every `extern "C"` entry point is wrapped in `std::panic::catch_unwind` and supports custom `bzalloc`/`bzfree`/`opaque` and 64-bit `total_in`/`total_out`.

## Benchmarks (100 MiB Mixed Corpus)

Measured on an idle plugged-in **13th Gen Intel(R) Core(TM) i7-13650HX (14 physical / 20 logical cores)** over a **100 MiB (`104,857,600` B)** mixed corpus (~65% structured text/JSON + ~35% incompressible binary) against Python 3.13 stdlib `bz2` (stock `libbz2`, level 9), SHA-256 verified (`f1f0f6348ba6bd11...`):

| Implementation | Operation | Time (s) | Throughput (MB/s) | Speedup vs Stock | Output Size |
| --- | --- | ---: | ---: | ---: | ---: |
| Stock `libbz2` | Compress | 10.349 | 9.66 | 1.00x | 38,274,994 B |
| `parabz2` (`PARABZ2_THREADS=1`) | Compress | 9.399 | 10.64 | 1.10x | 38,274,994 B |
| `parabz2` (`PARABZ2_THREADS=14`, default) | Compress | **1.000** | **99.99** | **10.35x** | 38,282,393 B |
| `parabz2` (`PARABZ2_THREADS=20`) | Compress | 0.991 | 100.90 | 10.44x | 38,282,393 B |
| Stock `libbz2` | Decompress | 2.551 | 39.21 | 1.00x | 104,857,600 B |
| `parabz2` (`PARABZ2_THREADS=1`) | Decompress | 2.736 | 36.54 | 0.93x | 104,857,600 B |
| `parabz2` (`PARABZ2_THREADS=14`, default) | Decompress | **0.255** | **392.37** | **10.01x** | 104,857,600 B |
| `parabz2` (`PARABZ2_THREADS=20`) | Decompress | 0.267 | 374.40 | 9.55x | 104,857,600 B |

*Speedup scales linearly with available CPU cores (~2–3x on 2-physical / 4-vCPU CI VMs; ~10x on a 14-core CPU).*

## Usage

### Build from Source
```sh
cargo build --release
```
- **Linux**: `target/release/libbz2.so` with ELF `SONAME` set to `libbz2.so.1.0` via `build.rs`.
- **Windows**: `target/release/bz2.dll` and `target/release/bz2.dll.lib`.

### Linux Drop-in (`LD_PRELOAD` / `LD_LIBRARY_PATH`)
```sh
LD_PRELOAD=./target/release/libbz2.so tar -cjf archive.tar.bz2 my_dir/
LD_PRELOAD=./target/release/libbz2.so tar -xjf archive.tar.bz2
LD_PRELOAD=./target/release/libbz2.so python3 -c "import bz2; print(len(bz2.compress(b'hello' * 100000)))"
```
Or extract the Linux release tarball into a directory on `LD_LIBRARY_PATH` (contains both `libbz2.so.1.0` and `libbz2.so`).

### Windows Drop-in (`bz2.dll`)
Place `bz2.dll` on `PATH` or alongside your executable. C/C++ callers passing `FILE*` handles to `BZ2_bzReadOpen` / `BZ2_bzWriteOpen` must compile with `/MD` so the caller and `bz2.dll` share the dynamic UCRT.

### Thread Configuration
```sh
# Default: physical CPU cores (num_cpus::get_physical())
export PARABZ2_THREADS=20   # override worker count (Linux/macOS)
set PARABZ2_THREADS=20      # Windows cmd
$env:PARABZ2_THREADS="20"   # Windows PowerShell

# Force single-threaded inline execution (A/B debugging)
export PARABZ2_THREADS=1
```

## Known Tradeoffs

- **Physical Cores Default**: `configured_threads()` defaults to `num_cpus::get_physical()` (`14` on i7-13650HX) rather than logical threads (`20`), avoiding L2/L3 cache thrashing during inverse BWT pointer-chasing (decompression `0.255 s` / `392.37 MB/s` vs `0.267 s` / `374.40 MB/s`) and reducing in-flight memory by ~30%, while allowing `PARABZ2_THREADS` overrides.
- **Independent Block Boundaries (~0.02% size delta)**: Multi-threaded compression splits at raw chunk boundaries (`719,984` B at level 9) rather than sequential RLE1-driven boundaries, trading ~0.02% larger compressed output (`38,282,393 B` vs `38,274,994 B` on 100 MiB) for zero serial preprocessing; output remains 100% standard bzip2 (`bzip2 -t` & SHA-256 identical).
- **Small Inputs & Windows `FILE*`**: Single-block inputs `< 128 KiB` in `BuffToBuffDecompress` run single-threaded to avoid thread-pool dispatch overhead. MSVC consumers using `FILE*` APIs must link `/MD` (dynamic UCRT).

## Testing & Verification

```sh
cargo clippy --all-targets -- -D warnings
cargo test --release
python scripts/bench.py
```

- **Windows C ABI Check (`vcvars64.bat`)**:
  ```bat
  cl.exe /nologo /MD /W3 /I tests tests\abi_check.c /Fe:abi_check.exe /link target\release\bz2.dll.lib
  set PATH=%CD%\target\release;%PATH%
  abi_check.exe
  ```
- **Linux C ABI & `LD_PRELOAD` Check**:
  ```sh
  ln -sf libbz2.so target/release/libbz2.so.1.0
  cc -O2 -Wall -Wextra -I tests tests/abi_check.c -L target/release -lbz2 -Wl,-rpath,'$ORIGIN/target/release' -o abi_check
  ./abi_check
  ./scripts/bench.sh
  ```

## License

Dual-licensed under [MIT OR Apache-2.0](LICENSE).
