/* Native drain: presentation only (docs/app-push.md; docs/guidelines/envelopes.md E3). */
#ifndef FLARE_FFI_H
#define FLARE_FFI_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define FLARE_MAX_ANSWER_BYTES 262144

#if defined(__clang__)
#define FLARE_NULLABLE _Nullable
#else
#define FLARE_NULLABLE
#endif

typedef struct FlareDrainAnswer {
    uint8_t *FLARE_NULLABLE bytes;
    size_t len;
} FlareDrainAnswer;

/* dir: absolute UTF-8 path, no trailing NUL, 1..4096 bytes.
 * vault: exactly 97 bytes (v1 or v4) or 129 bytes (v2). Inputs are borrowed, immutable, and readable for
 * this call only. within_ms: 1..25000; synchronous store work can overrun it.
 * Returns immutable JSON bytes (not NUL-terminated), or {NULL, 0}. */
FlareDrainAnswer flare_drain(const uint8_t *FLARE_NULLABLE dir, size_t dir_len,
                             const uint8_t *FLARE_NULLABLE vault, size_t vault_len,
                             uint32_t within_ms);

/* Release the unchanged answer once, after the last read. Accepts {NULL, 0}. */
void flare_free(FlareDrainAnswer answer);

#undef FLARE_NULLABLE

#ifdef __cplusplus
}
#endif
#endif
