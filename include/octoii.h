#ifndef OCTOII_H
#define OCTOII_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct octoii_thread octoii_thread;

enum { OCTOII_ABI = 2, OCTOII_WIRE = 1, OCTOII_JOURNAL = 1 };
enum { OCTOII_BATCH = 1, OCTOII_CHECKPOINT = 2 };
enum { OCTOII_IDLE = 0, OCTOII_RUNNING = 1, OCTOII_WAITING = 2 };
enum {
    OCTOII_OK = 0,
    OCTOII_INVALID_ARGUMENT = 1,
    OCTOII_INCOMPATIBLE = 2,
    OCTOII_INVALID_EVENT = 3,
    OCTOII_INVALID_SNAPSHOT = 4,
    OCTOII_ALLOCATION_FAILED = 5,
    OCTOII_BUSY = 6,
    OCTOII_LIMIT = 7,
    OCTOII_CAPABILITY = 8
};

uint32_t octoii_abi_version(void);
uint32_t octoii_wire_version(void);
uint32_t octoii_journal_version(void);

/* All structured payloads are versioned UTF-8 JSON. Inputs are borrowed until
 * return. A failed create clears *out. Serialize calls per handle. Destroy
 * each successful handle exactly once. */
int octoii_create(uint32_t abi, const void *setup_json, size_t len, octoii_thread **out);
int octoii_step(octoii_thread *, uint32_t wire, const void *delivery_json, size_t len);
/* Restore on a fresh handle from optional rebuildable checkpoint JSON and
 * incremental JSONL batches after the checkpoint. */
int octoii_restore(octoii_thread *, uint32_t wire, const void *restore_json, size_t len);
/* Export an optional rebuildable checkpoint.json at the last committed Seq. */
int octoii_checkpoint(octoii_thread *);

/* Borrowed until next successful transition, checkpoint export, or destroy.
 * Copy all needed outputs before dispatching asynchronous host work.
 * Buffers are not NUL terminated. */
const uint8_t *octoii_data(octoii_thread *, uint32_t kind);
size_t octoii_size(octoii_thread *, uint32_t kind);

/* Dedicated bounded binary attachment boundary (RFC-0006).
 * Put blobs before step/restore; read emitted commit blobs after step. */
int octoii_put_blob(octoii_thread *, const void *bytes, size_t len, uint8_t *digest_hex64_out);
size_t octoii_blob_count(octoii_thread *);
const uint8_t *octoii_blob_data(octoii_thread *, size_t index);
size_t octoii_blob_size(octoii_thread *, size_t index);
const uint8_t *octoii_blob_digest(octoii_thread *, size_t index);

int octoii_status(octoii_thread *);
uint64_t octoii_turn(octoii_thread *);
uint64_t octoii_seq(octoii_thread *);
void octoii_destroy(octoii_thread *);

/* Optional host scratch memory. Free only original allocations with exact length. */
uint8_t *octoii_alloc(size_t len);
void octoii_free(uint8_t *ptr, size_t len);

#ifdef __cplusplus
}
#endif
#endif
