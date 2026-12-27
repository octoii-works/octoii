/* Minimal C host for the shared RFC-0001..0006 cross-host acceptance driver.
 * stdin carries one JSON StepInput per line. A blank line destroys the handle
 * and restores it from the committed JSONL batches (and checks checkpoint). */
#include "octoii.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CHECK(x) do { if (!(x)) { fprintf(stderr, "ABI check failed at line %d: %s\n", __LINE__, #x); exit(1); } } while (0)

static int simulate_shell;

typedef struct {
    char **items;
    size_t len;
    size_t cap;
} BatchLog;

static void log_push(BatchLog *log, const char *s, size_t n) {
    if (log->len == log->cap) {
        log->cap = log->cap ? log->cap * 2 : 16;
        log->items = realloc(log->items, log->cap * sizeof(char *));
        CHECK(log->items);
    }
    char *copy = malloc(n + 1);
    CHECK(copy);
    memcpy(copy, s, n);
    copy[n] = '\0';
    log->items[log->len++] = copy;
}

static void log_free(BatchLog *log) {
    for (size_t i = 0; i < log->len; ++i) free(log->items[i]);
    free(log->items);
    log->items = NULL;
    log->len = log->cap = 0;
}

static void buf_append(char **buf, size_t *len, size_t *cap, const char *s, size_t n) {
    while (*len + n + 1 > *cap) {
        *cap = *cap ? *cap * 2 : 1024;
        *buf = realloc(*buf, *cap);
        CHECK(*buf);
    }
    memcpy(*buf + *len, s, n);
    *len += n;
    (*buf)[*len] = '\0';
}

static void buf_append_json_str(char **buf, size_t *len, size_t *cap, const char *s, size_t n) {
    buf_append(buf, len, cap, "\"", 1);
    for (size_t i = 0; i < n; ++i) {
        unsigned char c = (unsigned char)s[i];
        if (c == '"' || c == '\\') {
            char esc[2] = {'\\', (char)c};
            buf_append(buf, len, cap, esc, 2);
        } else if (c == '\n') {
            buf_append(buf, len, cap, "\\n", 2);
        } else if (c == '\r') {
            buf_append(buf, len, cap, "\\r", 2);
        } else if (c == '\t') {
            buf_append(buf, len, cap, "\\t", 2);
        } else {
            buf_append(buf, len, cap, (const char *)&c, 1);
        }
    }
    buf_append(buf, len, cap, "\"", 1);
}

/* Extract a JSON string literal field value (unescaping \", \\, \n, \r, \t). */
static char *extract_json_string(const char *hay, const char *key, size_t *out_len) {
    const char *p = strstr(hay, key);
    if (!p) return NULL;
    p += strlen(key);
    while (*p == ' ' || *p == ':') p++;
    if (*p != '"') return NULL;
    p++;
    char *out = NULL;
    size_t len = 0, cap = 0;
    while (*p && *p != '"') {
        if (*p == '\\') {
            p++;
            char c = *p++;
            if (c == 'n') c = '\n';
            else if (c == 'r') c = '\r';
            else if (c == 't') c = '\t';
            else if (c == 'u') {
                unsigned int code = 0;
                for (int k = 0; k < 4; ++k) {
                    char h = *p++;
                    code = (code << 4) | (unsigned int)(h <= '9' ? h - '0' : (h | 32) - 'a' + 10);
                }
                c = (char)code;
            }
            buf_append(&out, &len, &cap, &c, 1);
        } else {
            buf_append(&out, &len, &cap, p++, 1);
        }
    }
    CHECK(*p == '"');
    if (out_len) *out_len = len;
    return out;
}

/* Extract a raw JSON object or scalar value after key (e.g. "\"ticket\":"). */
static char *extract_json_raw(const char *hay, const char *key) {
    const char *p = strstr(hay, key);
    if (!p) return NULL;
    p += strlen(key);
    const char *start = p;
    if (*p == '{' || *p == '[') {
        char open = *p, close = (*p == '{') ? '}' : ']';
        int depth = 0, in_str = 0;
        while (*p) {
            if (in_str) {
                if (*p == '\\') p++;
                else if (*p == '"') in_str = 0;
            } else {
                if (*p == '"') in_str = 1;
                else if (*p == open) depth++;
                else if (*p == close) {
                    depth--;
                    if (depth == 0) { p++; break; }
                }
            }
            p++;
        }
    } else if (*p == '"') {
        p++;
        while (*p && *p != '"') { if (*p == '\\') p++; p++; }
        if (*p == '"') p++;
    } else {
        while (*p && *p != ',' && *p != '}' && *p != ']') p++;
    }
    size_t n = (size_t)(p - start);
    char *copy = malloc(n + 1);
    CHECK(copy);
    memcpy(copy, start, n);
    copy[n] = '\0';
    return copy;
}

static octoii_thread *create_handle(int durable) {
    const char *after = getenv("OCTOII_TEST_AFTER") ? "all" : "none";
    const char *sh = simulate_shell ? "true" : "false";
    char setup[1024];
    int n = snprintf(setup, sizeof setup,
        "{\"v\":1,\"threadId\":\"00000000000000000000000000000007\","
        "\"durable\":%s,\"seed\":43,\"beforeToolCall\":\"mutations\","
        "\"afterToolCall\":\"%s\",\"workspace\":{\"shell\":%s},\"tools\":{\"shell\":%s}}",
        durable ? "true" : "false", after, sh, sh);
    CHECK(n > 0 && (size_t)n < sizeof setup);

    octoii_thread *h = NULL;
    CHECK(octoii_create(999, setup, (size_t)n, &h) == OCTOII_INCOMPATIBLE);
    CHECK(h == NULL);
    CHECK(octoii_create(OCTOII_ABI, setup, (size_t)n, &h) == OCTOII_OK);
    CHECK(h && octoii_status(h) == OCTOII_IDLE && octoii_seq(h) == 0);
    return h;
}

/* Drive any emitted commit effects synchronously against the in-memory BatchLog. */
static void drive_commits(octoii_thread *h, BatchLog *log, uint64_t now_ms) {
    for (;;) {
        const uint8_t *data = octoii_data(h, OCTOII_BATCH);
        size_t len = octoii_size(h, OCTOII_BATCH);
        CHECK(data && len > 0);
        char *buf = malloc(len + 1);
        CHECK(buf);
        memcpy(buf, data, len);
        buf[len] = '\0';
        const char *commit_pos = strstr(buf, "\"effects\":[{\"commit\":{");
        if (!commit_pos) {
            free(buf);
            return;
        }
        const char *inner = commit_pos + strlen("\"effects\":[{\"commit\":");
        char *ticket = extract_json_raw(inner, "\"ticket\":");
        char *expected_seq = extract_json_raw(inner, "\"expected_seq\":");
        char *end_seq = extract_json_raw(inner, "\"end_seq\":");
        char *digest = extract_json_raw(inner, "\"digest\":");
        size_t jsonl_len = 0;
        char *jsonl = extract_json_string(inner, "\"jsonl\":", &jsonl_len);
        CHECK(ticket && expected_seq && end_seq && digest && jsonl);
        log_push(log, jsonl, jsonl_len);

        char ack[2048];
        int ack_n = snprintf(ack, sizeof ack,
            "{\"v\":1,\"delivery\":{\"now_ms\":%llu,\"data\":{\"result\":{\"committed\":{"
            "\"ticket\":%s,\"expected_seq\":%s,\"end_seq\":%s,\"digest\":%s}}}}}",
            (unsigned long long)now_ms, ticket, expected_seq, end_seq, digest);
        CHECK(ack_n > 0 && (size_t)ack_n < sizeof ack);
        CHECK(octoii_step(h, OCTOII_WIRE, ack, (size_t)ack_n) == OCTOII_OK);

        free(ticket);
        free(expected_seq);
        free(end_seq);
        free(digest);
        free(jsonl);
        free(buf);
    }
}

static octoii_thread *reopen_handle(octoii_thread *h, BatchLog *log, uint64_t now_ms) {
    /* Verify optional checkpoint export and corrupt checkpoint rejection. */
    CHECK(octoii_checkpoint(h) == OCTOII_OK);
    size_t cp_len = octoii_size(h, OCTOII_CHECKPOINT);
    CHECK(cp_len > 0);
    const uint8_t *cp_data = octoii_data(h, OCTOII_CHECKPOINT);
    CHECK(cp_data);

    char *bad_req = NULL;
    size_t bad_len = 0, bad_cap = 0;
    buf_append(&bad_req, &bad_len, &bad_cap, "{\"v\":1,\"checkpoint\":\"{bad\",\"batches\":[]}", 41);

    octoii_destroy(h);
    h = create_handle(1);
    CHECK(octoii_restore(h, OCTOII_WIRE, bad_req, bad_len) == OCTOII_INVALID_SNAPSHOT);
    free(bad_req);

    /* Restore from authoritative JSONL batches. */
    char *req = NULL;
    size_t req_len = 0, req_cap = 0;
    buf_append(&req, &req_len, &req_cap, "{\"v\":1,\"batches\":[", 18);
    for (size_t i = 0; i < log->len; ++i) {
        if (i > 0) buf_append(&req, &req_len, &req_cap, ",", 1);
        buf_append_json_str(&req, &req_len, &req_cap, log->items[i], strlen(log->items[i]));
    }
    buf_append(&req, &req_len, &req_cap, "]}", 2);
    CHECK(octoii_restore(h, OCTOII_WIRE, req, req_len) == OCTOII_OK);
    free(req);
    drive_commits(h, log, now_ms);
    return h;
}

static void check_abi_basics(void) {
    const char input[] = "{\"v\":1,\"delivery\":{\"now_ms\":1,\"data\":{\"command\":{\"prompt\":{\"id\":\"1\",\"text\":\"task\"}}}}}";
    const char cancel[] = "{\"v\":1,\"delivery\":{\"now_ms\":2,\"data\":{\"command\":{\"cancel\":\"1\"}}}}";
    octoii_thread *h = create_handle(0);
    uint8_t digest[64];
    CHECK(octoii_put_blob(h, "hello", 5, digest) == OCTOII_OK);
    CHECK(octoii_blob_count(h) == 0);
    uint8_t *buf = octoii_alloc(sizeof input - 1);
    CHECK(buf);
    memcpy(buf, input, sizeof input - 1);
    CHECK(octoii_step(h, OCTOII_WIRE, buf, sizeof input - 1) == OCTOII_OK);
    octoii_free(buf, sizeof input - 1);
    CHECK(octoii_turn(h) == 1 && octoii_seq(h) >= 2);
    const uint8_t *batch = octoii_data(h, OCTOII_BATCH);
    CHECK(batch && *batch == '{');
    CHECK(octoii_step(h, OCTOII_WIRE, "{", 1) == OCTOII_INVALID_EVENT);
    CHECK(batch == octoii_data(h, OCTOII_BATCH) && *batch == '{');
    CHECK(octoii_step(h, OCTOII_WIRE, cancel, sizeof cancel - 1) == OCTOII_OK);
    CHECK(octoii_status(h) == OCTOII_IDLE);
    octoii_destroy(h);
}

int main(int argc, char **argv) {
    simulate_shell = argc == 2 && strcmp(argv[1], "--simulate-shell") == 0;
    CHECK(octoii_abi_version() == OCTOII_ABI);
    CHECK(octoii_wire_version() == OCTOII_WIRE);
    CHECK(octoii_journal_version() == OCTOII_JOURNAL);
    for (int i = 0; i < 8; ++i) check_abi_basics();

    BatchLog log = {0};
    octoii_thread *h = create_handle(1);
    CHECK(octoii_step(h, OCTOII_WIRE, NULL, 0) == OCTOII_INVALID_ARGUMENT);

    char line[65536];
    uint64_t last_now = 0;
    while (fgets(line, sizeof line, stdin)) {
        size_t n = strlen(line);
        CHECK(n && line[n - 1] == '\n');
        if (n == 1) {
            h = reopen_handle(h, &log, last_now);
        } else {
            const char *ms_p = strstr(line, "\"now_ms\":");
            if (ms_p) last_now = strtoull(ms_p + 9, NULL, 10);
            CHECK(octoii_step(h, OCTOII_WIRE, line, n) == OCTOII_OK);
            memset(line, 0, n);
            drive_commits(h, &log, last_now);
        }
        const uint8_t *batch = octoii_data(h, OCTOII_BATCH);
        size_t blen = octoii_size(h, OCTOII_BATCH);
        CHECK(batch && blen > 0);
        CHECK(octoii_step(h, 0, "{}", 2) == OCTOII_INCOMPATIBLE);
        CHECK(octoii_step(h, OCTOII_WIRE, "{", 1) == OCTOII_INVALID_EVENT);
        CHECK(octoii_data(h, OCTOII_BATCH) == batch && octoii_size(h, OCTOII_BATCH) == blen);
        CHECK(fwrite(batch, 1, blen, stdout) == blen);
        CHECK(putchar('\n') != EOF && fflush(stdout) == 0);
    }
    CHECK(!ferror(stdin) && octoii_status(h) == OCTOII_IDLE);
    octoii_destroy(h);
    log_free(&log);
    return 0;
}
