#!/usr/bin/env python3
"""Cross-platform benchmark and ABI/SHA-256 verification suite for parabz2."""

from __future__ import annotations

import argparse
import bz2
import ctypes
import hashlib
import json
import os
import platform
import subprocess
import sys
import tempfile
import time
from pathlib import Path

BZ_OK = 0

ALL_24_SYMBOLS = [
    "BZ2_bzCompressInit",
    "BZ2_bzCompress",
    "BZ2_bzCompressEnd",
    "BZ2_bzDecompressInit",
    "BZ2_bzDecompress",
    "BZ2_bzDecompressEnd",
    "BZ2_bzBuffToBuffCompress",
    "BZ2_bzBuffToBuffDecompress",
    "BZ2_bzReadOpen",
    "BZ2_bzReadClose",
    "BZ2_bzReadGetUnused",
    "BZ2_bzRead",
    "BZ2_bzWriteOpen",
    "BZ2_bzWrite",
    "BZ2_bzWriteClose",
    "BZ2_bzWriteClose64",
    "BZ2_bzlibVersion",
    "BZ2_bzopen",
    "BZ2_bzdopen",
    "BZ2_bzread",
    "BZ2_bzwrite",
    "BZ2_bzflush",
    "BZ2_bzclose",
    "BZ2_bzerror",
]


def default_lib_path() -> Path:
    root = Path(__file__).resolve().parent.parent
    lib_name = "bz2.dll" if sys.platform == "win32" else "libbz2.so"
    return root / "target" / "release" / lib_name


def detect_cpu_info() -> tuple[str, int, int]:
    logical = os.cpu_count() or 1
    physical = logical
    model = platform.processor() or platform.machine() or "unknown"

    if sys.platform.startswith("linux"):
        try:
            cpuinfo = Path("/proc/cpuinfo").read_text(encoding="utf-8", errors="replace")
            pairs: set[tuple[str, str]] = set()
            phys_id = "0"
            core_id = None
            for line in cpuinfo.splitlines():
                if line.startswith("model name") and ":" in line:
                    model = line.split(":", 1)[1].strip()
                elif line.startswith("physical id") and ":" in line:
                    phys_id = line.split(":", 1)[1].strip()
                elif line.startswith("core id") and ":" in line:
                    core_id = line.split(":", 1)[1].strip()
                elif not line.strip():
                    if core_id is not None:
                        pairs.add((phys_id, core_id))
                    core_id = None
            if pairs:
                physical = len(pairs)
        except OSError:
            pass
    elif sys.platform == "win32":
        try:
            out = subprocess.check_output(
                [
                    "powershell",
                    "-NoProfile",
                    "-Command",
                    "(Get-CimInstance Win32_Processor | ForEach-Object { \"$($_.Name)|$($_.NumberOfCores)\" })",
                ],
                text=True,
                timeout=5,
            ).strip()
            if out:
                lines = [ln.strip() for ln in out.splitlines() if "|" in ln]
                if lines:
                    model = lines[0].split("|", 1)[0].strip()
                    physical = sum(int(ln.split("|", 1)[1]) for ln in lines)
        except Exception:
            physical = max(1, logical // 2) if logical > 1 else 1

    return model, max(1, physical), logical


def load_parabz2(lib_path: Path) -> ctypes.CDLL:
    if not lib_path.exists():
        raise FileNotFoundError(
            f"Compiled shared library not found at {lib_path}. Run `cargo build --release` first."
        )
    lib = ctypes.CDLL(str(lib_path))

    missing = [sym for sym in ALL_24_SYMBOLS if not hasattr(lib, sym)]
    if missing:
        raise RuntimeError(f"Missing exported BZ2_* symbols in {lib_path}: {missing}")

    lib.BZ2_bzlibVersion.argtypes = []
    lib.BZ2_bzlibVersion.restype = ctypes.c_char_p

    lib.BZ2_bzBuffToBuffCompress.argtypes = [
        ctypes.c_char_p,
        ctypes.POINTER(ctypes.c_uint),
        ctypes.c_char_p,
        ctypes.c_uint,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_int,
    ]
    lib.BZ2_bzBuffToBuffCompress.restype = ctypes.c_int

    lib.BZ2_bzBuffToBuffDecompress.argtypes = [
        ctypes.c_char_p,
        ctypes.POINTER(ctypes.c_uint),
        ctypes.c_char_p,
        ctypes.c_uint,
        ctypes.c_int,
        ctypes.c_int,
    ]
    lib.BZ2_bzBuffToBuffDecompress.restype = ctypes.c_int

    return lib


def generate_mixed_corpus(size_mb: int) -> bytes:
    """Generate a deterministic ~65% compressible text/JSON + ~35% incompressible binary corpus."""
    target_bytes = size_mb * 1024 * 1024
    chunk_size = 1024 * 1024  # 1 MiB
    text_budget = int(chunk_size * 0.65)
    rand_budget = chunk_size - text_budget

    # Build a base compressible text template (~650 KB)
    lines = []
    seq = 0
    current = 0
    while current < text_budget:
        rec = (
            f'{{"seq":{seq},"service":"parabz2-bench","region":"us-east-1",'
            f'"status":"OK","latency_ms":{(seq * 17) % 250},"msg":"'
            f'Parallel BWT block processing payload with structured JSON keys and source log lines."}}\n'
        )
        lines.append(rec)
        current += len(rec)
        seq += 1
    base_text = "".join(lines).encode("ascii")[:text_budget]

    # Deterministic 16 MiB pseudo-random pool via shake_256
    rand_pool = hashlib.shake_256(b"parabz2-incompressible-seed-v1").digest(16 * 1024 * 1024)

    out = bytearray()
    num_chunks = (target_bytes + chunk_size - 1) // chunk_size
    for idx in range(num_chunks):
        remaining = target_bytes - len(out)
        if remaining <= 0:
            break
        # Perturb text slightly per chunk so blocks are non-identical
        tag = f"/* chunk={idx:04d} */".encode("ascii")
        t_part = tag + base_text[len(tag) :]
        r_start = (idx * 97_531) % (len(rand_pool) - rand_budget)
        r_part = rand_pool[r_start : r_start + rand_budget]
        block = t_part + r_part
        out.extend(block[:remaining])
    return bytes(out)


def parabz2_compress_timed(
    lib: ctypes.CDLL, corpus: bytes, level: int = 9
) -> tuple[bytes, float]:
    src_len = len(corpus)
    comp_cap = src_len + src_len // 50 + 4096
    src_buf = ctypes.create_string_buffer(corpus, src_len)
    dst_buf = ctypes.create_string_buffer(comp_cap)
    # Pre-fault pages for steady-state timing
    ctypes.memset(dst_buf, 0, min(comp_cap, 4096))
    dst_len = ctypes.c_uint(comp_cap)

    t0 = time.perf_counter()
    rc = lib.BZ2_bzBuffToBuffCompress(
        dst_buf,
        ctypes.byref(dst_len),
        src_buf,
        ctypes.c_uint(src_len),
        ctypes.c_int(level),
        ctypes.c_int(0),
        ctypes.c_int(0),
    )
    elapsed = time.perf_counter() - t0
    if rc != BZ_OK:
        raise RuntimeError(f"BZ2_bzBuffToBuffCompress failed with code {rc}")
    return dst_buf.raw[: dst_len.value], elapsed


def parabz2_decompress_timed(
    lib: ctypes.CDLL, compressed: bytes, expected_len: int
) -> tuple[bytes, float]:
    src_len = len(compressed)
    src_buf = ctypes.create_string_buffer(compressed, src_len)
    dst_buf = ctypes.create_string_buffer(expected_len)
    dst_len = ctypes.c_uint(expected_len)

    t0 = time.perf_counter()
    rc = lib.BZ2_bzBuffToBuffDecompress(
        dst_buf,
        ctypes.byref(dst_len),
        src_buf,
        ctypes.c_uint(src_len),
        ctypes.c_int(0),
        ctypes.c_int(0),
    )
    elapsed = time.perf_counter() - t0
    if rc != BZ_OK:
        raise RuntimeError(f"BZ2_bzBuffToBuffDecompress failed with code {rc}")
    return dst_buf.raw[: dst_len.value], elapsed


def run_worker(args: argparse.Namespace) -> int:
    lib = load_parabz2(Path(args.lib))
    corpus = Path(args.corpus_file).read_bytes()
    expected_sha = hashlib.sha256(corpus).hexdigest()

    comp_bytes, comp_sec = parabz2_compress_timed(lib, corpus, level=args.level)
    decomp_bytes, decomp_sec = parabz2_decompress_timed(lib, comp_bytes, len(corpus))

    para_sha = hashlib.sha256(decomp_bytes).hexdigest()
    if para_sha != expected_sha:
        raise RuntimeError(f"parabz2 -> parabz2 SHA-256 mismatch: {para_sha} != {expected_sha}")

    # Cross-verify against stock Python bz2
    stock_decomp = bz2.decompress(comp_bytes)
    stock_decomp_sha = hashlib.sha256(stock_decomp).hexdigest()
    if stock_decomp_sha != expected_sha:
        raise RuntimeError(
            f"parabz2 -> stock bz2.decompress SHA-256 mismatch: {stock_decomp_sha} != {expected_sha}"
        )

    stock_comp = Path(args.stock_comp_file).read_bytes()
    para_from_stock, _ = parabz2_decompress_timed(lib, stock_comp, len(corpus))
    para_from_stock_sha = hashlib.sha256(para_from_stock).hexdigest()
    if para_from_stock_sha != expected_sha:
        raise RuntimeError(
            f"stock bz2.compress -> parabz2 SHA-256 mismatch: {para_from_stock_sha} != {expected_sha}"
        )

    result = {
        "threads": os.environ.get("PARABZ2_THREADS", "default"),
        "version": lib.BZ2_bzlibVersion().decode("utf-8", errors="replace"),
        "comp_sec": comp_sec,
        "decomp_sec": decomp_sec,
        "comp_size": len(comp_bytes),
        "sha256_ok": True,
    }
    print(json.dumps(result))
    return 0


def run_benchmark(args: argparse.Namespace) -> int:
    lib_path = Path(args.lib)
    lib = load_parabz2(lib_path)
    version = lib.BZ2_bzlibVersion().decode("utf-8", errors="replace")
    model, physical_cores, logical_cores = detect_cpu_info()

    print(f"parabz2 library : {lib_path}")
    print(f"BZ2_bzlibVersion: {version} (all 24 BZ2_* symbols verified via ctypes)")
    print(f"CPU             : {model}")
    print(f"Cores           : {physical_cores} physical / {logical_cores} logical")
    print(f"Corpus          : {args.size_mb} MiB mixed (~65% text/JSON + ~35% incompressible binary)")
    print()

    corpus = generate_mixed_corpus(args.size_mb)
    corpus_mb = len(corpus) / (1024 * 1024)
    expected_sha = hashlib.sha256(corpus).hexdigest()

    # 1. Benchmark stock Python bz2 (libbz2)
    t0 = time.perf_counter()
    stock_comp = bz2.compress(corpus, compresslevel=args.level)
    stock_comp_sec = time.perf_counter() - t0

    t0 = time.perf_counter()
    stock_decomp = bz2.decompress(stock_comp)
    stock_decomp_sec = time.perf_counter() - t0

    if hashlib.sha256(stock_decomp).hexdigest() != expected_sha:
        raise RuntimeError("Stock bz2 round-trip SHA-256 mismatch")

    # Run parabz2 benchmarks in isolated subprocesses so PARABZ2_THREADS is respected cleanly
    with tempfile.TemporaryDirectory() as tmpdir:
        corpus_file = Path(tmpdir) / "corpus.bin"
        stock_comp_file = Path(tmpdir) / "stock.bz2"
        corpus_file.write_bytes(corpus)
        stock_comp_file.write_bytes(stock_comp)

        thread_counts = [1, physical_cores]
        if logical_cores != physical_cores:
            thread_counts.append(logical_cores)

        results = {}
        for threads in thread_counts:
            env = os.environ.copy()
            env["PARABZ2_THREADS"] = str(threads)
            proc = subprocess.run(
                [
                    sys.executable,
                    str(Path(__file__).resolve()),
                    "--worker",
                    "--lib",
                    str(lib_path),
                    "--level",
                    str(args.level),
                    "--corpus-file",
                    str(corpus_file),
                    "--stock-comp-file",
                    str(stock_comp_file),
                ],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            results[threads] = json.loads(proc.stdout.strip().splitlines()[-1])

    rows = [
        ("Stock `libbz2`", "Compress", stock_comp_sec, 1.0, len(stock_comp)),
    ]
    for threads in thread_counts:
        rt = results[threads]
        rows.append(
            (
                f"`parabz2` (`PARABZ2_THREADS={threads}`)",
                "Compress",
                rt["comp_sec"],
                stock_comp_sec / rt["comp_sec"],
                rt["comp_size"],
            )
        )
    rows.append(("Stock `libbz2`", "Decompress", stock_decomp_sec, 1.0, len(corpus)))
    for threads in thread_counts:
        rt = results[threads]
        rows.append(
            (
                f"`parabz2` (`PARABZ2_THREADS={threads}`)",
                "Decompress",
                rt["decomp_sec"],
                stock_decomp_sec / rt["decomp_sec"],
                len(corpus),
            )
        )

    print(f"SHA-256 Cross-Verification: PASS (`{expected_sha[:16]}...`)")
    print()
    print("| Implementation | Operation | Time (s) | Throughput (MB/s) | Speedup vs Stock | Output Size |")
    print("| --- | --- | ---: | ---: | ---: | ---: |")
    for name, op, sec, speedup, out_sz in rows:
        mbps = corpus_mb / sec if sec > 0 else 0.0
        print(f"| {name} | {op} | {sec:.3f} | {mbps:.2f} | {speedup:.2f}x | {out_sz:,} B |")

    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="Benchmark parabz2 vs stock libbz2.")
    parser.add_argument("--lib", default=str(default_lib_path()), help="Path to bz2.dll / libbz2.so")
    default_size_mb = int(os.environ.get("PARABZ2_BENCH_SIZE_MB", "100"))
    parser.add_argument(
        "--size-mb",
        type=int,
        default=default_size_mb,
        help="Corpus size in MiB (default: $PARABZ2_BENCH_SIZE_MB or 100)",
    )
    parser.add_argument("--level", type=int, default=9, choices=range(1, 10), help="Compression level (1-9)")
    parser.add_argument("--worker", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--corpus-file", help=argparse.SUPPRESS)
    parser.add_argument("--stock-comp-file", help=argparse.SUPPRESS)
    args = parser.parse_args()

    if args.worker:
        return run_worker(args)
    return run_benchmark(args)


if __name__ == "__main__":
    raise SystemExit(main())
