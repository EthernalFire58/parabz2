#define _CRT_SECURE_NO_WARNINGS

#include "bzlib.h"

#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CHECK(cond)                                                                                \
    do {                                                                                           \
        if (!(cond)) {                                                                             \
            fprintf(stderr, "FAIL [%s:%d]: %s\n", __FILE__, __LINE__, #cond);                      \
            return 1;                                                                              \
        }                                                                                          \
    } while (0)

#define CHECK_EQ_INT(actual, expected)                                                             \
    do {                                                                                           \
        int _a = (actual);                                                                         \
        int _e = (expected);                                                                       \
        if (_a != _e) {                                                                            \
            fprintf(stderr, "FAIL [%s:%d]: %s == %d, expected %d\n", __FILE__, __LINE__, #actual,  \
                    _a, _e);                                                                       \
            return 1;                                                                              \
        }                                                                                          \
    } while (0)

typedef struct {
    int alloc_count;
    int free_count;
    size_t total_bytes;
    int fail_after;
} AllocTracker;

static void *tracked_alloc(void *opaque, int items, int size) {
    AllocTracker *t = (AllocTracker *)opaque;
    if (t == NULL) {
        return NULL;
    }
    if (t->fail_after >= 0 && t->alloc_count >= t->fail_after) {
        return NULL;
    }
    if (items <= 0 || size <= 0) {
        return NULL;
    }
    size_t total = (size_t)items * (size_t)size;
    void *ptr = malloc(total);
    if (ptr != NULL) {
        t->alloc_count += 1;
        t->total_bytes += total;
    }
    return ptr;
}

static void tracked_free(void *opaque, void *addr) {
    AllocTracker *t = (AllocTracker *)opaque;
    if (addr != NULL) {
        if (t != NULL) {
            t->free_count += 1;
        }
        free(addr);
    }
}

static void fill_mixed_corpus(unsigned char *buf, size_t len) {
    static const char *phrases[] = {
        "{\"id\":1042,\"service\":\"parabz2\",\"status\":\"ok\",\"level\":\"info\",\"msg\":\"",
        "block-parallel bzip2 compression pipeline processing structured JSON telemetry ",
        "with repeated headers, timestamps 2026-12-18T15:30:00Z, and mixed payloads.\"}",
        "\n"
    };
    uint64_t rng = 0x9E3779B97F4A7C15ULL;
    size_t pos = 0;
    size_t chunk_idx = 0;

    while (pos < len) {
        if ((chunk_idx % 3) != 2) {
            const char *s = phrases[chunk_idx % 4];
            size_t slen = strlen(s);
            size_t take = (len - pos < slen) ? (len - pos) : slen;
            memcpy(buf + pos, s, take);
            pos += take;
        } else {
            size_t rlen = 256;
            if (len - pos < rlen) {
                rlen = len - pos;
            }
            for (size_t i = 0; i < rlen; i++) {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                buf[pos + i] = (unsigned char)(rng >> 56);
            }
            pos += rlen;
        }
        chunk_idx++;
    }
}

static int test_abi_layout(void) {
    printf("=== ABI Layout Check ===\n");
    printf("sizeof(bz_stream)      = %zu\n", sizeof(bz_stream));
    printf("offset next_in         = %zu\n", offsetof(bz_stream, next_in));
    printf("offset avail_in        = %zu\n", offsetof(bz_stream, avail_in));
    printf("offset total_in_lo32   = %zu\n", offsetof(bz_stream, total_in_lo32));
    printf("offset total_in_hi32   = %zu\n", offsetof(bz_stream, total_in_hi32));
    printf("offset next_out        = %zu\n", offsetof(bz_stream, next_out));
    printf("offset avail_out       = %zu\n", offsetof(bz_stream, avail_out));
    printf("offset total_out_lo32  = %zu\n", offsetof(bz_stream, total_out_lo32));
    printf("offset total_out_hi32  = %zu\n", offsetof(bz_stream, total_out_hi32));
    printf("offset state           = %zu\n", offsetof(bz_stream, state));
    printf("offset bzalloc         = %zu\n", offsetof(bz_stream, bzalloc));
    printf("offset bzfree          = %zu\n", offsetof(bz_stream, bzfree));
    printf("offset opaque          = %zu\n", offsetof(bz_stream, opaque));

#if UINTPTR_MAX == 0xffffffffffffffffULL
    CHECK(sizeof(bz_stream) == 80);
    CHECK(offsetof(bz_stream, next_in) == 0);
    CHECK(offsetof(bz_stream, avail_in) == 8);
    CHECK(offsetof(bz_stream, total_in_lo32) == 12);
    CHECK(offsetof(bz_stream, total_in_hi32) == 16);
    CHECK(offsetof(bz_stream, next_out) == 24);
    CHECK(offsetof(bz_stream, avail_out) == 32);
    CHECK(offsetof(bz_stream, total_out_lo32) == 36);
    CHECK(offsetof(bz_stream, total_out_hi32) == 40);
    CHECK(offsetof(bz_stream, state) == 48);
    CHECK(offsetof(bz_stream, bzalloc) == 56);
    CHECK(offsetof(bz_stream, bzfree) == 64);
    CHECK(offsetof(bz_stream, opaque) == 72);
#elif UINTPTR_MAX == 0xffffffffUL
    CHECK(sizeof(bz_stream) == 48);
    CHECK(offsetof(bz_stream, next_in) == 0);
    CHECK(offsetof(bz_stream, avail_in) == 4);
    CHECK(offsetof(bz_stream, total_in_lo32) == 8);
    CHECK(offsetof(bz_stream, total_in_hi32) == 12);
    CHECK(offsetof(bz_stream, next_out) == 16);
    CHECK(offsetof(bz_stream, avail_out) == 20);
    CHECK(offsetof(bz_stream, total_out_lo32) == 24);
    CHECK(offsetof(bz_stream, total_out_hi32) == 28);
    CHECK(offsetof(bz_stream, state) == 32);
    CHECK(offsetof(bz_stream, bzalloc) == 36);
    CHECK(offsetof(bz_stream, bzfree) == 40);
    CHECK(offsetof(bz_stream, opaque) == 44);
#else
#error "Unsupported pointer width"
#endif

    CHECK_EQ_INT(BZ_RUN, 0);
    CHECK_EQ_INT(BZ_FLUSH, 1);
    CHECK_EQ_INT(BZ_FINISH, 2);
    CHECK_EQ_INT(BZ_OK, 0);
    CHECK_EQ_INT(BZ_RUN_OK, 1);
    CHECK_EQ_INT(BZ_FLUSH_OK, 2);
    CHECK_EQ_INT(BZ_FINISH_OK, 3);
    CHECK_EQ_INT(BZ_STREAM_END, 4);
    CHECK_EQ_INT(BZ_SEQUENCE_ERROR, -1);
    CHECK_EQ_INT(BZ_PARAM_ERROR, -2);
    CHECK_EQ_INT(BZ_MEM_ERROR, -3);
    CHECK_EQ_INT(BZ_DATA_ERROR, -4);
    CHECK_EQ_INT(BZ_DATA_ERROR_MAGIC, -5);
    CHECK_EQ_INT(BZ_IO_ERROR, -6);
    CHECK_EQ_INT(BZ_UNEXPECTED_EOF, -7);
    CHECK_EQ_INT(BZ_OUTBUFF_FULL, -8);
    CHECK_EQ_INT(BZ_CONFIG_ERROR, -9);
    CHECK_EQ_INT(BZ_MAX_UNUSED, 5000);

    printf("PASS: ABI layout and constants match bzlib.h\n");
    return 0;
}

static int test_version(void) {
    const char *ver = BZ2_bzlibVersion();
    CHECK(ver != NULL);
    CHECK(strstr(ver, "1.0") != NULL);
    printf("PASS: BZ2_bzlibVersion() -> \"%s\"\n", ver);
    return 0;
}

static int test_buff_to_buff_multiblock(void) {
    const size_t raw_len = 2500000U; /* > 2 MB so multi-block is exercised */
    unsigned int comp_cap = (unsigned int)(raw_len + raw_len / 50U + 1024U);
    unsigned char *raw = (unsigned char *)malloc(raw_len);
    unsigned char *comp = (unsigned char *)malloc(comp_cap);
    unsigned char *decomp = (unsigned char *)malloc(raw_len);
    CHECK(raw != NULL && comp != NULL && decomp != NULL);

    fill_mixed_corpus(raw, raw_len);

    unsigned int comp_len = comp_cap;
    int rc = BZ2_bzBuffToBuffCompress(
        (char *)comp, &comp_len, (char *)raw, (unsigned int)raw_len, 9, 0, 0);
    CHECK_EQ_INT(rc, BZ_OK);
    CHECK(comp_len > 14U);
    CHECK(comp[0] == 'B' && comp[1] == 'Z' && comp[2] == 'h' && comp[3] == '9');

    unsigned int decomp_len = (unsigned int)raw_len;
    rc = BZ2_bzBuffToBuffDecompress(
        (char *)decomp, &decomp_len, (char *)comp, comp_len, 0, 0);
    CHECK_EQ_INT(rc, BZ_OK);
    CHECK(decomp_len == (unsigned int)raw_len);
    CHECK(memcmp(raw, decomp, raw_len) == 0);

    /* BZ_OUTBUFF_FULL on compress and decompress */
    unsigned int tiny_len = 8;
    rc = BZ2_bzBuffToBuffCompress(
        (char *)comp, &tiny_len, (char *)raw, (unsigned int)raw_len, 9, 0, 0);
    CHECK_EQ_INT(rc, BZ_OUTBUFF_FULL);

    /* Re-compress because BZ_OUTBUFF_FULL test above wrote into comp */
    comp_len = comp_cap;
    rc = BZ2_bzBuffToBuffCompress(
        (char *)comp, &comp_len, (char *)raw, (unsigned int)raw_len, 9, 0, 0);
    CHECK_EQ_INT(rc, BZ_OK);
    unsigned int tiny_decomp = 16;
    rc = BZ2_bzBuffToBuffDecompress(
        (char *)decomp, &tiny_decomp, (char *)comp, comp_len, 0, 0);
    CHECK_EQ_INT(rc, BZ_OUTBUFF_FULL);

    /* BZ_PARAM_ERROR checks */
    unsigned int dummy_len = 64;
    CHECK_EQ_INT(BZ2_bzBuffToBuffCompress(NULL, &dummy_len, (char *)raw, 16, 9, 0, 0),
                 BZ_PARAM_ERROR);
    CHECK_EQ_INT(BZ2_bzBuffToBuffCompress((char *)comp, NULL, (char *)raw, 16, 9, 0, 0),
                 BZ_PARAM_ERROR);
    CHECK_EQ_INT(BZ2_bzBuffToBuffCompress((char *)comp, &dummy_len, NULL, 16, 9, 0, 0),
                 BZ_PARAM_ERROR);
    CHECK_EQ_INT(BZ2_bzBuffToBuffCompress((char *)comp, &dummy_len, (char *)raw, 16, 0, 0, 0),
                 BZ_PARAM_ERROR);
    CHECK_EQ_INT(BZ2_bzBuffToBuffCompress((char *)comp, &dummy_len, (char *)raw, 16, 10, 0, 0),
                 BZ_PARAM_ERROR);
    CHECK_EQ_INT(BZ2_bzBuffToBuffDecompress(NULL, &dummy_len, (char *)comp, comp_len, 0, 0),
                 BZ_PARAM_ERROR);
    CHECK_EQ_INT(BZ2_bzBuffToBuffDecompress((char *)decomp, NULL, (char *)comp, comp_len, 0, 0),
                 BZ_PARAM_ERROR);
    CHECK_EQ_INT(BZ2_bzBuffToBuffDecompress((char *)decomp, &dummy_len, NULL, comp_len, 0, 0),
                 BZ_PARAM_ERROR);

    free(raw);
    free(comp);
    free(decomp);
    printf("PASS: BuffToBuff multi-block (>2 MB) round-trip + OUTBUFF_FULL + PARAM_ERROR\n");
    return 0;
}

static int test_low_level_streaming(void) {
    const size_t part1_len = 600000U;
    const size_t part2_len = 600000U;
    const size_t total_len = part1_len + part2_len;
    const size_t comp_cap = total_len + total_len / 50U + 4096U;

    unsigned char *raw = (unsigned char *)malloc(total_len);
    unsigned char *comp = (unsigned char *)malloc(comp_cap);
    unsigned char *decomp = (unsigned char *)malloc(total_len);
    CHECK(raw != NULL && comp != NULL && decomp != NULL);

    fill_mixed_corpus(raw, total_len);

    bz_stream cst;
    memset(&cst, 0, sizeof(cst));
    CHECK_EQ_INT(BZ2_bzCompressInit(&cst, 5, 0, 30), BZ_OK);

    /* Phase 1: BZ_RUN on part1 */
    cst.next_in = (char *)raw;
    cst.avail_in = (unsigned int)part1_len;
    size_t comp_written = 0;

    while (cst.avail_in > 0) {
        cst.next_out = (char *)(comp + comp_written);
        cst.avail_out = 4096U;
        if (comp_written + cst.avail_out > comp_cap) {
            cst.avail_out = (unsigned int)(comp_cap - comp_written);
        }
        int rc = BZ2_bzCompress(&cst, BZ_RUN);
        CHECK_EQ_INT(rc, BZ_RUN_OK);
        comp_written = (size_t)((unsigned char *)cst.next_out - comp);
    }

    /* Phase 2: BZ_FLUSH */
    for (;;) {
        cst.next_out = (char *)(comp + comp_written);
        unsigned int chunk_out = 4096U;
        if (comp_written + chunk_out > comp_cap) {
            chunk_out = (unsigned int)(comp_cap - comp_written);
        }
        cst.avail_out = chunk_out;
        int rc = BZ2_bzCompress(&cst, BZ_FLUSH);
        comp_written = (size_t)((unsigned char *)cst.next_out - comp);
        if (rc == BZ_RUN_OK) {
            break;
        }
        CHECK_EQ_INT(rc, BZ_FLUSH_OK);
    }

    /* Phase 3: BZ_RUN on part2 */
    cst.next_in = (char *)(raw + part1_len);
    cst.avail_in = (unsigned int)part2_len;
    while (cst.avail_in > 0) {
        cst.next_out = (char *)(comp + comp_written);
        unsigned int chunk_out = 4096U;
        if (comp_written + chunk_out > comp_cap) {
            chunk_out = (unsigned int)(comp_cap - comp_written);
        }
        cst.avail_out = chunk_out;
        int rc = BZ2_bzCompress(&cst, BZ_RUN);
        comp_written = (size_t)((unsigned char *)cst.next_out - comp);
        CHECK_EQ_INT(rc, BZ_RUN_OK);
    }

    /* Phase 4: BZ_FINISH */
    for (;;) {
        cst.next_out = (char *)(comp + comp_written);
        unsigned int chunk_out = 4096U;
        if (comp_written + chunk_out > comp_cap) {
            chunk_out = (unsigned int)(comp_cap - comp_written);
        }
        cst.avail_out = chunk_out;
        int rc = BZ2_bzCompress(&cst, BZ_FINISH);
        comp_written = (size_t)((unsigned char *)cst.next_out - comp);
        if (rc == BZ_STREAM_END) {
            break;
        }
        CHECK_EQ_INT(rc, BZ_FINISH_OK);
    }

    uint64_t c_in = ((uint64_t)cst.total_in_hi32 << 32) | (uint64_t)cst.total_in_lo32;
    uint64_t c_out = ((uint64_t)cst.total_out_hi32 << 32) | (uint64_t)cst.total_out_lo32;
    CHECK(c_in == (uint64_t)total_len);
    CHECK(c_out == (uint64_t)comp_written);
    CHECK_EQ_INT(BZ2_bzCompressEnd(&cst), BZ_OK);

    /* Decompress streaming */
    bz_stream dst;
    memset(&dst, 0, sizeof(dst));
    CHECK_EQ_INT(BZ2_bzDecompressInit(&dst, 0, 0), BZ_OK);

    size_t in_off = 0;
    size_t out_off = 0;
    for (;;) {
        if (dst.avail_in == 0 && in_off < comp_written) {
            size_t avail = comp_written - in_off;
            if (avail > 8192U) {
                avail = 8192U;
            }
            dst.next_in = (char *)(comp + in_off);
            dst.avail_in = (unsigned int)avail;
            in_off += avail;
        }
        dst.next_out = (char *)(decomp + out_off);
        size_t out_avail = total_len - out_off;
        if (out_avail > 8192U) {
            out_avail = 8192U;
        }
        dst.avail_out = (unsigned int)out_avail;

        int rc = BZ2_bzDecompress(&dst);
        out_off = (size_t)((unsigned char *)dst.next_out - decomp);
        if (rc == BZ_STREAM_END) {
            break;
        }
        CHECK_EQ_INT(rc, BZ_OK);
    }

    uint64_t d_in = ((uint64_t)dst.total_in_hi32 << 32) | (uint64_t)dst.total_in_lo32;
    uint64_t d_out = ((uint64_t)dst.total_out_hi32 << 32) | (uint64_t)dst.total_out_lo32;
    CHECK(d_in == (uint64_t)comp_written);
    CHECK(d_out == (uint64_t)total_len);
    CHECK(memcmp(raw, decomp, total_len) == 0);
    CHECK_EQ_INT(BZ2_bzDecompressEnd(&dst), BZ_OK);

    free(raw);
    free(comp);
    free(decomp);
    printf("PASS: Low-level streaming (BZ_RUN/BZ_FLUSH/BZ_FINISH + 64-bit totals)\n");
    return 0;
}

static int test_custom_allocators(void) {
    AllocTracker tracker;
    tracker.alloc_count = 0;
    tracker.free_count = 0;
    tracker.total_bytes = 0;
    tracker.fail_after = -1;

    const char *msg = "Custom allocator callback test payload repeated for bzip2 block!";
    unsigned char comp[512];
    unsigned char decomp[512];

    bz_stream cst;
    memset(&cst, 0, sizeof(cst));
    cst.bzalloc = tracked_alloc;
    cst.bzfree = tracked_free;
    cst.opaque = &tracker;

    CHECK_EQ_INT(BZ2_bzCompressInit(&cst, 1, 0, 0), BZ_OK);
    CHECK(tracker.alloc_count > 0);

    cst.next_in = (char *)msg;
    cst.avail_in = (unsigned int)strlen(msg);
    cst.next_out = (char *)comp;
    cst.avail_out = (unsigned int)sizeof(comp);

    int rc = BZ2_bzCompress(&cst, BZ_FINISH);
    while (rc == BZ_FINISH_OK) {
        rc = BZ2_bzCompress(&cst, BZ_FINISH);
    }
    CHECK_EQ_INT(rc, BZ_STREAM_END);
    unsigned int comp_len = (unsigned int)((unsigned char *)cst.next_out - comp);
    CHECK_EQ_INT(BZ2_bzCompressEnd(&cst), BZ_OK);
    CHECK(tracker.alloc_count == tracker.free_count);

    int prev_allocs = tracker.alloc_count;
    bz_stream dst;
    memset(&dst, 0, sizeof(dst));
    dst.bzalloc = tracked_alloc;
    dst.bzfree = tracked_free;
    dst.opaque = &tracker;

    CHECK_EQ_INT(BZ2_bzDecompressInit(&dst, 0, 0), BZ_OK);
    CHECK(tracker.alloc_count > prev_allocs);

    dst.next_in = (char *)comp;
    dst.avail_in = comp_len;
    dst.next_out = (char *)decomp;
    dst.avail_out = (unsigned int)sizeof(decomp);
    rc = BZ2_bzDecompress(&dst);
    CHECK_EQ_INT(rc, BZ_STREAM_END);
    CHECK(memcmp(decomp, msg, strlen(msg)) == 0);
    CHECK_EQ_INT(BZ2_bzDecompressEnd(&dst), BZ_OK);
    CHECK(tracker.alloc_count == tracker.free_count);

    /* OOM test: fail_after = 0 must return BZ_MEM_ERROR */
    tracker.alloc_count = 0;
    tracker.free_count = 0;
    tracker.fail_after = 0;
    bz_stream oom_st;
    memset(&oom_st, 0, sizeof(oom_st));
    oom_st.bzalloc = tracked_alloc;
    oom_st.bzfree = tracked_free;
    oom_st.opaque = &tracker;
    CHECK_EQ_INT(BZ2_bzCompressInit(&oom_st, 1, 0, 0), BZ_MEM_ERROR);

    memset(&oom_st, 0, sizeof(oom_st));
    oom_st.bzalloc = tracked_alloc;
    oom_st.bzfree = tracked_free;
    oom_st.opaque = &tracker;
    CHECK_EQ_INT(BZ2_bzDecompressInit(&oom_st, 0, 0), BZ_MEM_ERROR);

    printf("PASS: Custom bzalloc/bzfree/opaque callbacks + BZ_MEM_ERROR on OOM\n");
    return 0;
}

static int test_error_codes(void) {
    /* 1. BZ_DATA_ERROR_MAGIC */
    char bad_magic[32] = "NOT_A_BZIP2_STREAM_1234567890";
    char out_buf[256];
    unsigned int out_len = sizeof(out_buf);
    CHECK_EQ_INT(BZ2_bzBuffToBuffDecompress(out_buf, &out_len, bad_magic, 29, 0, 0),
                 BZ_DATA_ERROR_MAGIC);

    /* 2. BZ_DATA_ERROR (corrupted CRC on a valid stream) */
    char src_text[] = "Hello bzip2 error code verification payload! 0123456789abcdef";
    char comp_buf[512];
    unsigned int comp_len = sizeof(comp_buf);
    CHECK_EQ_INT(
        BZ2_bzBuffToBuffCompress(comp_buf, &comp_len, src_text, (unsigned int)sizeof(src_text), 1,
                                 0, 0),
        BZ_OK);
    CHECK(comp_len > 14U);
    comp_buf[comp_len - 1] ^= 0xFF; /* corrupt final combined CRC byte */
    out_len = sizeof(out_buf);
    CHECK_EQ_INT(BZ2_bzBuffToBuffDecompress(out_buf, &out_len, comp_buf, comp_len, 0, 0),
                 BZ_DATA_ERROR);

    /* 3. BZ_SEQUENCE_ERROR */
    bz_stream st;
    memset(&st, 0, sizeof(st));
    CHECK_EQ_INT(BZ2_bzCompressInit(&st, 1, 0, 0), BZ_OK);
    st.next_in = src_text;
    st.avail_in = (unsigned int)sizeof(src_text);
    st.next_out = comp_buf;
    st.avail_out = 1; /* force BZ_FINISH_OK before stream ends */
    int rc = BZ2_bzCompress(&st, BZ_FINISH);
    CHECK(rc == BZ_FINISH_OK || rc == BZ_STREAM_END);
    /* Calling BZ_RUN after BZ_FINISH has been initiated/finished is BZ_SEQUENCE_ERROR */
    CHECK_EQ_INT(BZ2_bzCompress(&st, BZ_RUN), BZ_SEQUENCE_ERROR);
    CHECK_EQ_INT(BZ2_bzCompressEnd(&st), BZ_OK);

    /* 4. BZ_PARAM_ERROR */
    CHECK_EQ_INT(BZ2_bzCompressInit(NULL, 9, 0, 0), BZ_PARAM_ERROR);
    CHECK_EQ_INT(BZ2_bzDecompressInit(NULL, 0, 0), BZ_PARAM_ERROR);
    memset(&st, 0, sizeof(st));
    CHECK_EQ_INT(BZ2_bzCompressInit(&st, 0, 0, 0), BZ_PARAM_ERROR);
    CHECK_EQ_INT(BZ2_bzCompressInit(&st, 10, 0, 0), BZ_PARAM_ERROR);
    CHECK_EQ_INT(BZ2_bzCompressInit(&st, 9, 0, -1), BZ_PARAM_ERROR);
    CHECK_EQ_INT(BZ2_bzCompressInit(&st, 9, 0, 251), BZ_PARAM_ERROR);
    CHECK_EQ_INT(BZ2_bzDecompressInit(&st, -1, 0), BZ_PARAM_ERROR);
    CHECK_EQ_INT(BZ2_bzDecompressInit(&st, 0, 2), BZ_PARAM_ERROR);
    CHECK_EQ_INT(BZ2_bzCompress(NULL, BZ_RUN), BZ_PARAM_ERROR);
    CHECK_EQ_INT(BZ2_bzDecompress(NULL), BZ_PARAM_ERROR);
    CHECK_EQ_INT(BZ2_bzCompressEnd(NULL), BZ_PARAM_ERROR);
    CHECK_EQ_INT(BZ2_bzDecompressEnd(NULL), BZ_PARAM_ERROR);

    printf("PASS: Error codes (DATA_ERROR_MAGIC, DATA_ERROR, SEQUENCE_ERROR, PARAM_ERROR)\n");
    return 0;
}

static int test_high_level_file_apis(void) {
    const char *path1 = "parabz2_abi_test_stdio.bz2";
    const char *path2 = "parabz2_abi_test_bzopen.bz2";
    const char *payload = "High-level FILE* and bzopen API test payload for parabz2!\n";
    const int payload_len = (int)strlen(payload);
    const char *trailing = "TRAILING";

    remove(path1);
    remove(path2);

    /* Part A: BZ2_bzWriteOpen -> BZ2_bzWrite -> BZ2_bzWriteClose64 */
    {
        FILE *fw = fopen(path1, "wb");
        CHECK(fw != NULL);
        int bzerr = BZ_OK;
        BZFILE *bz = BZ2_bzWriteOpen(&bzerr, fw, 1, 0, 0);
        CHECK(bz != NULL);
        CHECK_EQ_INT(bzerr, BZ_OK);

        for (int i = 0; i < 10; i++) {
            BZ2_bzWrite(&bzerr, bz, (void *)payload, payload_len);
            CHECK_EQ_INT(bzerr, BZ_OK);
        }

        unsigned int in_lo = 0, in_hi = 0, out_lo = 0, out_hi = 0;
        BZ2_bzWriteClose64(&bzerr, bz, 0, &in_lo, &in_hi, &out_lo, &out_hi);
        CHECK_EQ_INT(bzerr, BZ_OK);
        CHECK(in_lo == (unsigned int)(payload_len * 10));
        CHECK(in_hi == 0U);
        CHECK(out_lo > 0U);
        CHECK(fwrite(trailing, 1, 8, fw) == 8);
        fclose(fw);
    }

    /* Part B: BZ2_bzReadOpen -> BZ2_bzRead -> BZ2_bzReadGetUnused -> BZ2_bzReadClose */
    {
        FILE *fr = fopen(path1, "rb");
        CHECK(fr != NULL);
        int bzerr = BZ_OK;
        BZFILE *bz = BZ2_bzReadOpen(&bzerr, fr, 0, 0, NULL, 0);
        CHECK(bz != NULL);
        CHECK_EQ_INT(bzerr, BZ_OK);

        char read_buf[2048];
        int total_read = 0;
        while (bzerr == BZ_OK) {
            int n = BZ2_bzRead(&bzerr, bz, read_buf + total_read,
                               (int)sizeof(read_buf) - total_read);
            CHECK(n >= 0);
            total_read += n;
        }
        CHECK_EQ_INT(bzerr, BZ_STREAM_END);
        CHECK_EQ_INT(total_read, payload_len * 10);
        for (int i = 0; i < 10; i++) {
            CHECK(memcmp(read_buf + i * payload_len, payload, (size_t)payload_len) == 0);
        }

        void *unused_ptr = NULL;
        int n_unused = 0;
        BZ2_bzReadGetUnused(&bzerr, bz, &unused_ptr, &n_unused);
        CHECK_EQ_INT(bzerr, BZ_OK);

        char trailing_collected[64];
        int trailing_len = 0;
        if (n_unused > 0 && unused_ptr != NULL) {
            CHECK(n_unused <= (int)sizeof(trailing_collected));
            memcpy(trailing_collected, unused_ptr, (size_t)n_unused);
            trailing_len = n_unused;
        }
        while (trailing_len < 8) {
            int ch = fgetc(fr);
            if (ch == EOF) {
                break;
            }
            trailing_collected[trailing_len++] = (char)ch;
        }
        CHECK_EQ_INT(trailing_len, 8);
        CHECK(memcmp(trailing_collected, trailing, 8) == 0);

        BZ2_bzReadClose(&bzerr, bz);
        CHECK_EQ_INT(bzerr, BZ_OK);
        fclose(fr);
    }

    /* Part C: BZ2_bzopen -> BZ2_bzwrite -> BZ2_bzflush -> BZ2_bzclose -> read back */
    {
        BZFILE *bw = BZ2_bzopen(path2, "wb1");
        CHECK(bw != NULL);
        int written = BZ2_bzwrite(bw, (void *)payload, payload_len);
        CHECK_EQ_INT(written, payload_len);
        CHECK_EQ_INT(BZ2_bzflush(bw), 0);
        BZ2_bzclose(bw);

        BZFILE *br = BZ2_bzopen(path2, "rb");
        CHECK(br != NULL);
        char rbuf[256];
        int total = 0;
        for (;;) {
            int n = BZ2_bzread(br, rbuf + total, (int)sizeof(rbuf) - total);
            CHECK(n >= 0);
            if (n == 0) {
                break;
            }
            total += n;
        }
        CHECK_EQ_INT(total, payload_len);
        CHECK(memcmp(rbuf, payload, (size_t)payload_len) == 0);

        int errnum = -999;
        const char *errmsg = BZ2_bzerror(br, &errnum);
        CHECK(errmsg != NULL);
        CHECK(errnum == BZ_OK || errnum == BZ_STREAM_END);
        BZ2_bzclose(br);
    }

    remove(path1);
    remove(path2);
    printf("PASS: High-level FILE* and BZ2_bzopen/bzread/bzwrite/bzerror APIs\n");
    return 0;
}

int main(void) {
    if (test_abi_layout() != 0) return 1;
    if (test_version() != 0) return 1;
    if (test_buff_to_buff_multiblock() != 0) return 1;
    if (test_low_level_streaming() != 0) return 1;
    if (test_custom_allocators() != 0) return 1;
    if (test_error_codes() != 0) return 1;
    if (test_high_level_file_apis() != 0) return 1;

    printf("ALL ABI & LIVE C TESTS PASSED.\n");
    return 0;
}
