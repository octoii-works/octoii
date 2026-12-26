/* A small C host for the shared acceptance driver. stdin carries one JSON
 * event per line. A blank line destroys the instance and restores its image. */
#include "octoii.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CHECK(x) do { if (!(x)) { fprintf(stderr, "ABI check failed at line %d: %s\n", __LINE__, #x); exit(1); } } while (0)

static int simulate_shell;

static octoii_thread *create(void) {
    const char *setup = simulate_shell
        ? "{\"v\":6,\"id\":7,\"options\":{\"seed\":43,\"before_tool_call\":\"mutations\",\"tools\":{\"shell\":true}}}"
        : "{\"v\":6,\"id\":7,\"options\":{\"seed\":43,\"before_tool_call\":\"mutations\"}}";
    if (getenv("OCTOII_TEST_AFTER"))
        setup = "{\"v\":6,\"id\":7,\"options\":{\"seed\":43,\"before_tool_call\":\"mutations\",\"after_tool_call\":\"all\"}}";
    octoii_thread *h = NULL;
    CHECK(octoii_create(999, setup, strlen(setup), &h) == OCTOII_INCOMPATIBLE);
    CHECK(h == NULL);
    CHECK(octoii_create(OCTOII_ABI, setup, strlen(setup), &h) == OCTOII_OK);
    CHECK(h && octoii_status(h) == OCTOII_IDLE);
    return h;
}

static octoii_thread *reopen(octoii_thread *h) {
    size_t len = octoii_size(h, OCTOII_SNAPSHOT);
    CHECK(len > 0);
    uint8_t *copy = malloc(len);
    CHECK(copy);
    memcpy(copy, octoii_data(h, OCTOII_SNAPSHOT), len);
    octoii_destroy(h);
    h = create();
    copy[len - 1] ^= 1;
    CHECK(octoii_restore(h, OCTOII_WIRE, OCTOII_JSON, copy, len) == OCTOII_INVALID_SNAPSHOT);
    copy[len - 1] ^= 1;
    CHECK(octoii_restore(h, OCTOII_WIRE, OCTOII_JSON, copy, len) == OCTOII_OK);
    free(copy);
    return h;
}

static void check_cancel(void) {
    const char input[] = "{\"v\":6,\"event\":{\"now_ms\":1,\"data\":{\"input\":{\"id\":1,\"text\":\"task\"}}}}";
    const uint8_t cancel[] = {0x82, 6, 0x82, 2, 0x82, 8, 1};
    octoii_thread *h = create();
    uint8_t *buf = octoii_alloc(sizeof input - 1);
    CHECK(buf);
    memcpy(buf, input, sizeof input - 1);
    CHECK(octoii_step(h, OCTOII_WIRE, OCTOII_JSON, buf, sizeof input - 1) == OCTOII_OK);
    octoii_free(buf, sizeof input - 1);
    CHECK(octoii_turn(h) == 1);
    const uint8_t *batch = octoii_data(h, OCTOII_BATCH);
    CHECK(batch && *batch == '{');
    CHECK(octoii_step(h, OCTOII_WIRE, OCTOII_CBOR, cancel, sizeof cancel - 1) == OCTOII_INVALID_EVENT);
    CHECK(batch == octoii_data(h, OCTOII_BATCH) && *batch == '{');
    CHECK(octoii_step(h, OCTOII_WIRE, OCTOII_CBOR, cancel, sizeof cancel) == OCTOII_OK);
    CHECK(octoii_status(h) == OCTOII_IDLE);
    octoii_destroy(h);
}

int main(int argc, char **argv) {
    simulate_shell = argc == 2 && strcmp(argv[1], "--simulate-shell") == 0;
    for (int i = 0; i < 16; ++i) check_cancel();
    CHECK(octoii_abi_version() == OCTOII_ABI && octoii_wire_version() == OCTOII_WIRE);
    octoii_thread *h = create();
    CHECK(octoii_step(h, OCTOII_WIRE, OCTOII_JSON, NULL, 0) == OCTOII_INVALID_ARGUMENT);
    char line[32768];
    while (fgets(line, sizeof line, stdin)) {
        size_t n = strlen(line);
        CHECK(n && line[n - 1] == '\n');
        const uint64_t previous = octoii_turn(h);
        const int idle = octoii_status(h) == OCTOII_IDLE;
        if (n == 1) {
            h = reopen(h);
        } else {
            CHECK(octoii_step(h, OCTOII_WIRE, OCTOII_JSON, line, n) == OCTOII_OK);
            memset(line, 0, n);
        }
        const uint8_t *batch = octoii_data(h, OCTOII_BATCH);
        n = octoii_size(h, OCTOII_BATCH);
        const uint64_t turn = octoii_turn(h);
        CHECK(batch && n && turn > 0);
        CHECK(turn == previous || (idle && turn == previous + 1));
        CHECK(octoii_step(h, 0, OCTOII_JSON, "{}", 2) == OCTOII_INCOMPATIBLE);
        CHECK(octoii_step(h, OCTOII_WIRE, OCTOII_JSON, "{", 1) == OCTOII_INVALID_EVENT);
        CHECK(octoii_data(h, OCTOII_BATCH) == batch && octoii_size(h, OCTOII_BATCH) == n);
        CHECK(octoii_turn(h) == turn);
        CHECK(fwrite(batch, 1, n, stdout) == n);
        CHECK(putchar('\n') != EOF && fflush(stdout) == 0);
    }
    CHECK(!ferror(stdin) && octoii_status(h) == OCTOII_IDLE);
    octoii_destroy(h);
    return 0;
}
