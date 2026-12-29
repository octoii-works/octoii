/* Line transport for the C consumer. The first frame creates a Thread.
 * A blank line closes it, so the next frame creates a fresh instance. */
#include "octoii.h"
#include <stdio.h>
#include <stdlib.h>

#define CHECK(test) do { if (!(test)) { fprintf(stderr, "C ABI check failed at %d\n", __LINE__); exit(1); } } while (0)

/* Keep the harness portable to Windows and bound allocation before parsing. */
static int frame(char **line, size_t *cap, size_t *len) {
    const size_t limit = 192u * 1024u * 1024u;
    *len = 0;
    int ch;
    while ((ch = fgetc(stdin)) != EOF && ch != '\n') {
        CHECK(*len < limit);
        if (*len == *cap) {
            const size_t next = *cap ? *cap * 2 : 4096;
            *cap = next > limit ? limit : next;
            char *grown = realloc(*line, *cap);
            CHECK(grown != NULL);
            *line = grown;
        }
        (*line)[(*len)++] = (char)ch;
    }
    if (*len && (*line)[*len - 1] == '\r') --*len;
    return ch != EOF || *len != 0;
}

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
    size_t len;
    while (frame(&line, &cap, &len)) {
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
