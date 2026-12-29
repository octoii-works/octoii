/* Line transport for the C consumer. The first frame creates a Thread.
 * A blank line closes it, so the next frame creates a fresh instance. */
#define _POSIX_C_SOURCE 200809L
#include "octoii.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CHECK(test) do { if (!(test)) { fprintf(stderr, "C ABI check failed at %d\n", __LINE__); exit(1); } } while (0)

int main(void) {
    CHECK(octoii_abi_version() == OCTOII_ABI);
    CHECK(octoii_wire_version() == OCTOII_WIRE);
    CHECK(octoii_storage_version() == OCTOII_STORAGE);
    octoii_thread *handle = NULL;
    char *line = NULL;
    size_t cap = 0;
    CHECK(octoii_create(0, NULL, 0, &handle) == OCTOII_VERSION && !handle);
    CHECK(octoii_step(NULL, NULL, 0) == OCTOII_ARGUMENT);
    CHECK(octoii_create(OCTOII_ABI, (const uint8_t *)"{}", 2, &handle) == OCTOII_INVALID && !handle);
    while (getline(&line, &cap, stdin) >= 0) {
        const size_t len = strcspn(line,"\n");
        if (!len) {
            octoii_destroy(handle);
            handle = NULL;
            puts("null");
        } else if (!handle) {
            CHECK(octoii_create(OCTOII_ABI, (const uint8_t *)line, len, &handle) == OCTOII_OK && handle);
            CHECK(!octoii_data(handle, 0) && !octoii_len(handle, 0));
            CHECK(octoii_retry_output(handle) == OCTOII_ARGUMENT);
            puts("null");
        } else {
            const uint32_t result = octoii_step(handle,(const uint8_t *)line,len);
            if (result != OCTOII_OK) {
                printf("{\"error\":%u}\n", result);
            } else {
                const size_t size = octoii_len(handle,0);
                CHECK(size && octoii_data(handle,0));
                CHECK(fwrite(octoii_data(handle,0),1,size,stdout) == size);
                putchar('\n');
            }
        }
        CHECK(fflush(stdout) == 0);
    }
    free(line);
    octoii_destroy(handle);
    return ferror(stdin) ? 1 : 0;
}
