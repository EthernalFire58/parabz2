# `parabz2` Engineering Rules & Non-Negotiable Invariants

All contributors and agents working on `parabz2` MUST strictly adhere to the following rules:

1. **100% C ABI Compatibility with Official `bzlib.h`**:
   - `bz_stream` field order, types, sizes, and offsets MUST exactly match `bzlib.h`.
   - All 24 standard `BZ2_*` symbols MUST be exported with exact C signatures:
     - Low-level streaming (6): `BZ2_bzCompressInit`, `BZ2_bzCompress`, `BZ2_bzCompressEnd`, `BZ2_bzDecompressInit`, `BZ2_bzDecompress`, `BZ2_bzDecompressEnd`
     - Buff-to-buff (2): `BZ2_bzBuffToBuffCompress`, `BZ2_bzBuffToBuffDecompress`
     - High-level `FILE*` & utility (16): `BZ2_bzReadOpen`, `BZ2_bzReadClose`, `BZ2_bzReadGetUnused`, `BZ2_bzRead`, `BZ2_bzWriteOpen`, `BZ2_bzWrite`, `BZ2_bzWriteClose`, `BZ2_bzWriteClose64`, `BZ2_bzlibVersion`, `BZ2_bzopen`, `BZ2_bzdopen`, `BZ2_bzread`, `BZ2_bzwrite`, `BZ2_bzflush`, `BZ2_bzclose`, `BZ2_bzerror`
   - All status and error codes (`BZ_OK` through `BZ_CONFIG_ERROR`, `BZ_RUN`/`BZ_FLUSH`/`BZ_FINISH`, `BZ_MAX_UNUSED`) MUST match `bzlib.h` bit-for-bit.
   - Maintain 64-bit `total_in` / `total_out` (`lo32` / `hi32`) and support custom `bzalloc` / `bzfree` / `opaque` callbacks.

2. **Standard Bzip2 Stream Compliance**:
   - Compressed output MUST be 100% valid standard bzip2 streams (`BZh1`–`BZh9`, block magic `0x314159265359`, EOS magic `0x177245385090`, rotated `combinedCRC`) verifiable by reference `bzip2 -t` / Python `bz2`.
   - Parallel decompression MUST handle bit-unaligned blocks, concatenated multi-stream `.bz2` inputs (preserving trailing unconsumed bytes), and false-positive magic sequences inside compressed payloads without corrupting output.

3. **FFI Safety & `unsafe` Isolation**:
   - **ALL `unsafe` code MUST live strictly inside `src/ffi/`**.
   - `src/codec/` and `src/pipeline/` MUST enforce `#![forbid(unsafe_code)]` (or `#[forbid(unsafe_code)]` on the modules).
   - Every `unsafe` block and `unsafe fn` inside `src/ffi/` MUST have a clear `// SAFETY:` comment documenting the exact invariant.
   - Zero panics may cross FFI boundaries: wrap EVERY `extern "C"` entry point in `std::panic::catch_unwind(AssertUnwindSafe(...))`, returning `BZ_CONFIG_ERROR` (or null/0/void as appropriate) if a panic occurs.

4. **Concurrency, Re-entrancy & Resource Discipline**:
   - Zero data races, zero deadlocks, zero thread leaks, and zero memory leaks across `Init -> Process -> End` lifecycles.
   - Fully re-entrant across independent `bz_stream` instances called concurrently from multiple host threads.
   - Bound in-flight blocks to `2 * threads` for memory backpressure and preserve deterministic block output order by `seq_id`.
   - Honor `PARABZ2_THREADS` environment variable (default: physical CPU cores via `num_cpus::get_physical().max(1)`, reducing L2/L3 cache thrashing during inverse BWT pointer-chasing and cutting in-flight RAM by ~30% on hybrid P/E+SMT CPUs; `1` forces single-threaded execution for A/B debugging).
