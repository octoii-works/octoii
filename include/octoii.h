#ifndef OCTOII_H
#define OCTOII_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct octoii_thread octoii_thread;
enum { OCTOII_ABI = 1, OCTOII_WIRE = 6 };
enum { OCTOII_JSON = 1, OCTOII_CBOR = 2 };
enum { OCTOII_BATCH = 1, OCTOII_SNAPSHOT = 2 };
enum { OCTOII_IDLE = 0, OCTOII_RUNNING = 1, OCTOII_WAITING = 2 };
enum {
    OCTOII_OK = 0, OCTOII_INVALID_ARGUMENT = 1, OCTOII_INCOMPATIBLE = 2,
    OCTOII_INVALID_EVENT = 3, OCTOII_INVALID_SNAPSHOT = 4, OCTOII_ALLOCATION_FAILED = 5,
    OCTOII_BUSY = 6, OCTOII_LIMIT = 7, OCTOII_CAPABILITY = 8
};

uint32_t octoii_abi_version(void);
uint32_t octoii_wire_version(void);
/* The setup is JSON. All inputs are borrowed until return. A failed create
 * clears *out. Serialize calls per handle. Destroy each successful handle once. */
int octoii_create(uint32_t abi, const void *setup, size_t len, octoii_thread **out);
int octoii_step(octoii_thread *, uint32_t wire, uint32_t format, const void *event, size_t len);
/* Restore on a fresh handle only. The snapshot is always opaque binary.
 * Format selects the returned batch encoding. */
int octoii_restore(octoii_thread *, uint32_t wire, uint32_t format, const void *snapshot, size_t len);
/* Borrowed until next successful transition or destroy. Persist the snapshot
 * and copy all effects before dispatch. Neither buffer is NUL terminated. */
const uint8_t *octoii_data(octoii_thread *, uint32_t kind);
size_t octoii_size(octoii_thread *, uint32_t kind);
int octoii_status(octoii_thread *);
uint64_t octoii_turn(octoii_thread *);
void octoii_destroy(octoii_thread *);
/* Optional host scratch memory. Free only original allocations with exact length. */
uint8_t *octoii_alloc(size_t len);
void octoii_free(uint8_t *ptr, size_t len);

#ifdef __cplusplus
}
#endif
#endif
