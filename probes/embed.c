/* Line transport for the C consumer. The first frame creates a Thread.
 * A blank line closes it, so the next frame creates a fresh instance. */
#include "octoii.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CHECK(test) do { if (!(test)) { fprintf(stderr, "C ABI check failed at %d\n", __LINE__); exit(1); } } while (0)

typedef struct {
    char *items[32];
    size_t head;
    size_t tail;
} InputQueue;

static void queue_push(InputQueue *q, const char *json) {
    CHECK(q->tail < 32);
    size_t n = strlen(json);
    char *copy = malloc(n + 1);
    CHECK(copy != NULL);
    memcpy(copy, json, n + 1);
    q->items[q->tail++] = copy;
}

static char *queue_pop(InputQueue *q) {
    if (q->head == q->tail) return NULL;
    return q->items[q->head++];
}

static void queue_free(InputQueue *q) {
    while (q->head < q->tail) free(q->items[q->head++]);
}

/* Locate the matching closing brace/bracket for a JSON compound starting at p. */
static const char *skip_json(const char *p) {
    int depth = 0;
    int in_str = 0;
    while (*p) {
        if (in_str) {
            if (*p == '\\' && p[1]) p += 2;
            else {
                if (*p == '"') in_str = 0;
                p++;
            }
            continue;
        }
        if (*p == '"') in_str = 1;
        else if (*p == '{' || *p == '[') depth++;
        else if (*p == '}' || *p == ']') {
            if (--depth == 0) return p + 1;
        }
        p++;
    }
    return NULL;
}

/* Extract a JSON string value for "key":"value" within [start, end). */
static int json_str(const char *start, const char *end, const char *key, char *out, size_t cap) {
    char needle[64];
    int n = snprintf(needle, sizeof(needle), "\"%s\":\"", key);
    CHECK(n > 0 && (size_t)n < sizeof(needle));
    const char *p = start;
    while (p < end) {
        const char *hit = strstr(p, needle);
        if (!hit || hit >= end) return 0;
        hit += (size_t)n;
        const char *q = hit;
        size_t len = 0;
        while (q < end && *q != '"') {
            if (*q == '\\' && q + 1 < end) q++;
            CHECK(len + 1 < cap);
            out[len++] = *q++;
        }
        CHECK(q < end && *q == '"');
        out[len] = '\0';
        return 1;
    }
    return 0;
}

/* Extract a raw JSON object value for "key":{...} within [start, end). */
static int json_obj(const char *start, const char *end, const char *key, char *out, size_t cap) {
    char needle[64];
    int n = snprintf(needle, sizeof(needle), "\"%s\":{", key);
    CHECK(n > 0 && (size_t)n < sizeof(needle));
    const char *hit = strstr(start, needle);
    if (!hit || hit >= end) return 0;
    const char *obj = hit + (size_t)n - 1;
    const char *stop = skip_json(obj);
    CHECK(stop != NULL && stop <= end);
    size_t len = (size_t)(stop - obj);
    CHECK(len < cap);
    memcpy(out, obj, len);
    out[len] = '\0';
    return 1;
}

/* Exercise empty, events-only, actions-only and interleaved output arrays in C:
 * copy the borrowed output before dispatching, enforce non-reentrancy even on
 * immediate completions, and verify copied payloads survive later steps. */
static int check_consumption(void) {
    const char *opts = "{\"wire\":2,\"storage\":1,\"options\":{\"id\":\"00000000000070008000000000000001\",\"model\":\"demo/one\",\"durable\":true,\"env\":{\"id\":\"mem\",\"cwd\":\"/project\",\"writable\":true}}}";
    octoii_thread *h = NULL;
    CHECK(octoii_create(OCTOII_ABI, (const uint8_t *)opts, strlen(opts), &h) == OCTOII_OK && h);

    InputQueue priority = {0};
    InputQueue queue = {0};
    char *saved_a = NULL;
    char *saved_b = NULL;
    char *saved_delta = NULL;
    char *saved_progress = NULL;
    int saw_empty = 0, saw_events_only = 0, saw_actions_only = 0, saw_interleaved = 0;
    int in_dispatch = 0;
    int model_calls = 0;
    int reads_done = 0;
    unsigned long long ts = 1;
    char turn_id[32] = {0};
    char model_ticket[128] = {0};
    char tool_a_ticket[128] = {0};
    char tool_b_ticket[128] = {0};

    char trace[8192];
    size_t trace_len = 0;
    trace[trace_len++] = '[';

    queue_push(&queue, "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"prompt\",\"requestId\":\"p1\",\"timestamp\":1,\"content\":[{\"type\":\"text\",\"text\":\"read both\"}]}}");

    char *current = NULL;
    int step_index = 0;
    while ((current = queue_pop(&priority)) != NULL || (current = queue_pop(&queue)) != NULL) {
        CHECK(!in_dispatch);
        uint32_t rc = octoii_step(h, (const uint8_t *)current, strlen(current));
        /* Destroy input buffer immediately after step returns. */
        memset(current, 'X', strlen(current));
        free(current);
        CHECK(rc == OCTOII_OK);

        /* Copy the borrowed output buffer before dispatching the first item. */
        const size_t size = octoii_len(h, 0);
        const uint8_t *borrowed = octoii_data(h, 0);
        CHECK(size > 0 && borrowed != NULL);
        char *owned = malloc(size + 1);
        CHECK(owned != NULL);
        memcpy(owned, borrowed, size);
        owned[size] = '\0';

        const char *arr = strstr(owned, "\"outputs\":[");
        CHECK(arr != NULL);
        const char *p = arr + strlen("\"outputs\":[");
        const char *arr_end = skip_json(arr + strlen("\"outputs\":"));
        CHECK(arr_end != NULL);

        in_dispatch = 1;
        int events = 0, effects = 0, transitions = 0, last_kind = 0;
        if (step_index++ > 0) trace[trace_len++] = ',';
        trace[trace_len++] = '[';
        int item_index = 0;

        while (p < arr_end - 1) {
            if (*p == ',' || *p == ' ') { p++; continue; }
            CHECK(*p == '{');
            const char *item_end = skip_json(p);
            CHECK(item_end != NULL && item_end <= arr_end);

            int is_event = strncmp(p, "{\"event\":{", 10) == 0;
            int is_effect = strncmp(p, "{\"effect\":{", 11) == 0;
            CHECK(is_event ^ is_effect);
            if (is_event) {
                events++;
                if (last_kind == 2) transitions++;
                last_kind = 1;
            } else {
                effects++;
                if (last_kind == 1) transitions++;
                last_kind = 2;
            }

            char kind_type[64] = {0};
            CHECK(json_str(p, item_end, "type", kind_type, sizeof(kind_type)));
            int wrote = snprintf(trace + trace_len, sizeof(trace) - trace_len, "%s\"%s:%s\"",
                                 item_index++ ? "," : "", is_event ? "event" : "effect", kind_type);
            CHECK(wrote > 0 && trace_len + (size_t)wrote + 4 < sizeof(trace));
            trace_len += (size_t)wrote;

            /* Immediate reactions must enqueue rather than reenter octoii_step. */
            if (is_event) {
                if (strcmp(kind_type, "turn_start") == 0) {
                    CHECK(json_str(p, item_end, "value", turn_id, sizeof(turn_id)));
                } else if (strcmp(kind_type, "message_update") == 0 && !saved_delta) {
                    char delta[64] = {0};
                    CHECK(json_str(p, item_end, "text", delta, sizeof(delta)));
                    saved_delta = strdup(delta);
                    CHECK(saved_delta != NULL);
                } else if (strcmp(kind_type, "tool_update") == 0 && !saved_progress) {
                    char prog[64] = {0};
                    CHECK(json_str(p, item_end, "output", prog, sizeof(prog)));
                    saved_progress = strdup(prog);
                    CHECK(saved_progress != NULL);
                }
            } else if (strcmp(kind_type, "cancel") != 0) {
                char ticket[128] = {0};
                CHECK(json_obj(p, item_end, "ticket", ticket, sizeof(ticket)));
                char next[2048];
                if (strcmp(kind_type, "discover") == 0) {
                    char binding[128] = {0};
                    CHECK(json_str(p, item_end, "binding", binding, sizeof(binding)));
                    snprintf(next, sizeof(next),
                             "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"discovered\",\"ticket\":%s,\"timestamp\":%llu,\"binding\":\"%s\",\"result\":{\"type\":\"found\"}}}",
                             ticket, ++ts, binding);
                    queue_push(&queue, next);
                } else if (strcmp(kind_type, "commit") == 0) {
                    char pos[256] = {0};
                    char expected[256] = "null";
                    CHECK(json_obj(p, item_end, "position", pos, sizeof(pos)));
                    (void)json_obj(p, item_end, "expected", expected, sizeof(expected));
                    snprintf(next, sizeof(next),
                             "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"committed\",\"ticket\":%s,\"expected\":%s,\"position\":%s}}",
                             ticket, expected, pos);
                    queue_push(&priority, next);
                } else if (strcmp(kind_type, "model") == 0) {
                    model_calls++;
                    strcpy(model_ticket, ticket);
                    if (model_calls == 1) {
                        /* Events-only -> empty -> tool arg stream -> steer commit -> dup -> stale cancel -> parallel interleaved reads */
                        snprintf(next, sizeof(next),
                                 "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"model_event\",\"ticket\":%s,\"timestamp\":%llu,\"data\":{\"type\":\"began\",\"index\":0,\"part\":\"text\"}}}",
                                 ticket, ++ts);
                        queue_push(&queue, next);
                        snprintf(next, sizeof(next),
                                 "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"model_event\",\"ticket\":%s,\"timestamp\":%llu,\"data\":{\"type\":\"delta\",\"index\":0,\"part\":\"text\",\"text\":\"hi\"}}}",
                                 ticket, ++ts);
                        queue_push(&queue, next);
                        snprintf(next, sizeof(next),
                                 "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"model_event\",\"ticket\":%s,\"timestamp\":%llu,\"data\":{\"type\":\"ended\",\"index\":0,\"part\":\"text\"}}}",
                                 ticket, ++ts);
                        queue_push(&queue, next);
                        snprintf(next, sizeof(next),
                                 "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"model_event\",\"ticket\":%s,\"timestamp\":%llu,\"data\":{\"type\":\"began\",\"index\":1,\"part\":\"arguments\",\"name\":\"read\"}}}",
                                 ticket, ++ts);
                        queue_push(&queue, next);
                        snprintf(next, sizeof(next),
                                 "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"model_event\",\"ticket\":%s,\"timestamp\":%llu,\"data\":{\"type\":\"ended\",\"index\":1,\"part\":\"arguments\",\"snapshot\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}}}",
                                 ticket, ++ts);
                        queue_push(&queue, next);
                        snprintf(next, sizeof(next),
                                 "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"model_event\",\"ticket\":%s,\"timestamp\":%llu,\"data\":{\"type\":\"began\",\"index\":2,\"part\":\"arguments\",\"name\":\"read\"}}}",
                                 ticket, ++ts);
                        queue_push(&queue, next);
                        snprintf(next, sizeof(next),
                                 "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"model_event\",\"ticket\":%s,\"timestamp\":%llu,\"data\":{\"type\":\"ended\",\"index\":2,\"part\":\"arguments\",\"snapshot\":\"{\\\"path\\\":\\\"b.txt\\\"}\"}}}",
                                 ticket, ++ts);
                        queue_push(&queue, next);
                        snprintf(next, sizeof(next),
                                 "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"prompt\",\"requestId\":\"steer\",\"timestamp\":%llu,\"content\":[{\"type\":\"text\",\"text\":\"note\"}]}}",
                                 ++ts);
                        queue_push(&queue, next);
                        snprintf(next, sizeof(next),
                                 "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"prompt\",\"requestId\":\"steer\",\"timestamp\":%llu,\"content\":[{\"type\":\"text\",\"text\":\"note\"}]}}",
                                 ++ts);
                        queue_push(&queue, next);
                        snprintf(next, sizeof(next),
                                 "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"cancel\",\"turn\":\"999\",\"timestamp\":%llu}}",
                                 ++ts);
                        queue_push(&queue, next);
                        snprintf(next, sizeof(next),
                                 "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"model_event\",\"ticket\":%s,\"timestamp\":%llu,\"data\":{\"type\":\"finished\"}}}",
                                 ticket, ++ts);
                        queue_push(&queue, next);
                    } else {
                        /* Cancel second model step -> interleaved commit + cancel + step_end + commit */
                        snprintf(next, sizeof(next),
                                 "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"cancel\",\"turn\":\"%s\",\"timestamp\":%llu}}",
                                 turn_id, ++ts);
                        queue_push(&queue, next);
                        snprintf(next, sizeof(next),
                                 "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"cancel\",\"turn\":\"%s\",\"timestamp\":%llu}}",
                                 turn_id, ++ts);
                        queue_push(&queue, next);
                    }
                } else if (strcmp(kind_type, "tool") == 0) {
                    char path[64] = {0};
                    CHECK(json_str(p, item_end, "path", path, sizeof(path)));
                    if (strcmp(path, "a.txt") == 0) {
                        saved_a = strdup(path);
                        strcpy(tool_a_ticket, ticket);
                    } else {
                        CHECK(strcmp(path, "b.txt") == 0);
                        saved_b = strdup(path);
                        strcpy(tool_b_ticket, ticket);
                    }
                    reads_done++;
                    if (reads_done == 2) {
                        /* Enqueue progress + immediate results only after both tools are copied. */
                        snprintf(next, sizeof(next),
                                 "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"tool_progress\",\"ticket\":%s,\"output\":\"chunk-a\"}}",
                                 tool_a_ticket);
                        queue_push(&queue, next);
                        snprintf(next, sizeof(next),
                                 "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"tool_result\",\"ticket\":%s,\"timestamp\":%llu,\"status\":\"completed\",\"output\":[{\"type\":\"text\",\"text\":\"alpha\"}]}}",
                                 tool_a_ticket, ++ts);
                        queue_push(&queue, next);
                        snprintf(next, sizeof(next),
                                 "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"tool_progress\",\"ticket\":%s,\"output\":\"chunk-b\"}}",
                                 tool_b_ticket);
                        queue_push(&queue, next);
                        snprintf(next, sizeof(next),
                                 "{\"wire\":2,\"storage\":1,\"input\":{\"type\":\"tool_result\",\"ticket\":%s,\"timestamp\":%llu,\"status\":\"completed\",\"output\":[{\"type\":\"text\",\"text\":\"beta\"}]}}",
                                 tool_b_ticket, ++ts);
                        queue_push(&queue, next);
                    }
                }
            }
            p = item_end;
        }
        trace[trace_len++] = ']';
        in_dispatch = 0;

        if (events == 0 && effects == 0) saw_empty++;
        else if (events > 0 && effects == 0) saw_events_only++;
        else if (events == 0 && effects > 0) saw_actions_only++;
        else if (transitions >= 2) saw_interleaved++;

        /* Free the owned frame copy before stepping again; saved copies remain valid. */
        free(owned);
    }

    trace[trace_len++] = ']';
    trace[trace_len] = '\0';

    CHECK(saw_empty >= 4);
    CHECK(saw_events_only >= 6);
    CHECK(saw_actions_only >= 4);
    CHECK(saw_interleaved >= 1);
    CHECK(saved_a && strcmp(saved_a, "a.txt") == 0);
    CHECK(saved_b && strcmp(saved_b, "b.txt") == 0);
    CHECK(saved_delta && strcmp(saved_delta, "hi") == 0);
    CHECK(saved_progress && strcmp(saved_progress, "chunk-a") == 0);

    puts(trace);
    CHECK(fflush(stdout) == 0);

    free(saved_a);
    free(saved_b);
    free(saved_delta);
    free(saved_progress);
    queue_free(&priority);
    queue_free(&queue);
    octoii_destroy(h);
    return 0;
}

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

int main(int argc, char **argv) {
    CHECK(octoii_abi_version() == OCTOII_ABI);
    CHECK(octoii_wire_version() == OCTOII_WIRE);
    CHECK(octoii_storage_version() == OCTOII_STORAGE);
    if (argc == 2 && strcmp(argv[1], "--check-consumption") == 0) return check_consumption();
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
