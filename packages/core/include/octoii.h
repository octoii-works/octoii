#ifndef OCTOII_H
#define OCTOII_H
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif

#define OCTOII_ABI 3u
#define OCTOII_WIRE 2u
#define OCTOII_STORAGE 1u

typedef struct octoii_thread octoii_thread;
enum octoii_status {
    OCTOII_OK = 0,
    OCTOII_ARGUMENT = 1,
    OCTOII_VERSION = 2,
    OCTOII_INVALID = 3,
    OCTOII_BUSY = 4,
    OCTOII_MEMORY = 5,
    OCTOII_LIMIT = 6,
    OCTOII_OUTPUT_PENDING = 7,
    OCTOII_STORAGE_ERROR = 8
};
uint32_t octoii_abi_version(void);
uint32_t octoii_wire_version(void);
uint32_t octoii_storage_version(void);

/* Pass a live handle to one caller at a time. Inputs are borrowed during the call. */
uint32_t octoii_create(uint32_t abi, const uint8_t *json, size_t len, octoii_thread **out);
uint32_t octoii_step(octoii_thread *thread, const uint8_t *json, size_t len);
uint32_t octoii_fork(octoii_thread *child, const octoii_thread *parent, uint64_t timestamp_ms);
/* After OUTPUT_PENDING retry encoding only. Never resubmit the input. */
uint32_t octoii_retry_output(octoii_thread *thread);
/* Borrowed until the next mutating call. Slot zero is JSON, slot index+1 is binary. */
const uint8_t *octoii_data(const octoii_thread *thread, size_t slot);
size_t octoii_len(const octoii_thread *thread, size_t slot);
void octoii_destroy(octoii_thread *thread);

/* Optional input storage. Free only your own allocation with its original size. */
uint8_t *octoii_alloc(size_t len);
void octoii_free(uint8_t *ptr, size_t len);

#ifdef __cplusplus
}
#endif
#endif
