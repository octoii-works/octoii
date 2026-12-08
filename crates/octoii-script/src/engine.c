/*
 * A script on QuickJS: an engine of its own — its runtime and its context — running JavaScript as the body of an async
 * function. The host's functions are under a global object the host names, as Math holds its own, each call a promise
 * the host settles. A step runs the script until it waits on calls, returns, throws or spends its steps; steps are the
 * engine's interrupt ticks and searches, counted, not timed, so a script stops at the same point every time. Its
 * clock tells the time the host gives each step and its random numbers come of the seed it starts with, so a host
 * replaying it with the same times, seed, search binding and settlements sees it run alike. What a script came to is
 * kept as it comes to it, and handed to the host through the functions it gives, which copy what they are given.
 */
#include <ctype.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "quickjs.h"

enum {
  ENGINE_WAITING = 0, ENGINE_RETURNED = 1, ENGINE_THREW = 2,
  ENGINE_OUT_OF_STEPS = 3, ENGINE_CONTINUED = 4, ENGINE_ABORTED = 5
};

/* Bytes the host gives: not ended by a NUL. */
typedef struct EngineName {
  const char *bytes;
  size_t len;
} EngineName;

/* What the host is handed, to copy. */
typedef void EngineTextFn(void *to, const char *bytes, size_t len);
typedef void EngineProgressFn(void *to, uint32_t id, const char *bytes, size_t len);
typedef void EngineIdFn(void *to, uint32_t id);
typedef void EngineCallFn(void *to, uint32_t id, const char *function, size_t function_len, const char *arguments,
                          size_t arguments_len);
typedef void EngineThrownFn(void *to, const char *name, size_t name_len, const char *message, size_t message_len,
                            const char *stack, size_t stack_len);

typedef enum { SEARCH_OK, SEARCH_INVALID_QUERY, SEARCH_FAILED } SearchStatus;
typedef SearchStatus EngineSearchFn(const void *binding, const char *query, size_t query_len, size_t limit,
                                    EngineTextFn *receive, void *to);
typedef bool EngineModuleFn(const void *binding, const char *name, size_t name_len,
                            EngineTextFn *receive, void *to);
typedef bool EngineNormalizeModuleFn(const void *binding, EngineName base, EngineName name, EngineTextFn *receive, void *to);

/* Bytes the engine owns, ended by a NUL. */
typedef struct Text {
  char *bytes;
  size_t len;
} Text;

typedef struct JsonText {
  const char *bytes;
  size_t len;
} JsonText;

typedef struct Call {
  uint32_t id;
  uint32_t function;
  Text arguments;
  JSValue resolve;
  JSValue reject;
  int reported;
  uint32_t line;
  uint32_t col;
  Text source_file;
  struct Call *next;
} Call;

/* A growing buffer of bytes, its memory the runtime's, so it counts against the script's. */
typedef struct Buffer {
  char *bytes;
  size_t len;
  size_t capacity;
} Buffer;

typedef struct ProgressEvent {
  uint32_t id;
  JsonText json;
  struct ProgressEvent *next;
} ProgressEvent;

typedef struct Engine {
  JSRuntime *runtime;
  JSContext *context;
  JSValue body;
  JSValue images;
  JSValue entry;
  JSAtom argument_error;
  uint32_t image_count;
  char *namespace_name;
  char **functions;
  size_t function_count;
  EngineSearchFn *search;
  const void *search_binding;
  EngineModuleFn *module;
  EngineNormalizeModuleFn *normalize_module;
  const void *module_binding;
  /* The calls it waits on, oldest first. */
  Call *calls;
  Call *last_call;
  Call *cancelled;
  Call *last_cancelled;
  uint32_t next_id;
  uint32_t next_progress_id;
  size_t progress_bytes;
  size_t progress_count;
  ProgressEvent *progress;
  ProgressEvent *last_progress;
  uint64_t steps;
  uint64_t steps_max;
  int out_of_steps;
  int state;
  JsonText continuation;
  Text returned;
  Text thrown_name;
  Text thrown_message;
  Text thrown_stack;
  Text thrown_details;
  Text unknown_path;
  uint32_t unknown_line;
  uint32_t unknown_col;
  /* The lines written since they were last taken: their bytes, and where each ends. */
  Buffer output;
  size_t *line_ends;
  size_t line_count;
  size_t line_capacity;
  int64_t now;
  uint64_t random[4];
} Engine;

static void free_call(Engine *engine, Call *call) {
  JS_FreeValue(engine->context, call->resolve);
  JS_FreeValue(engine->context, call->reject);
  js_free_rt(engine->runtime, call->arguments.bytes);
  js_free_rt(engine->runtime, call->source_file.bytes);
  js_free_rt(engine->runtime, call);
}

static int append(JSRuntime *runtime, Buffer *buffer, const char *bytes, size_t len) {
  if (buffer->len + len + 1 > buffer->capacity) {
    size_t capacity = buffer->capacity ? buffer->capacity * 2 : 256;
    while (capacity < buffer->len + len + 1) capacity *= 2;
    char *grown = js_realloc_rt(runtime, buffer->bytes, capacity);
    if (!grown) return -1;
    buffer->bytes = grown;
    buffer->capacity = capacity;
  }
  memcpy(buffer->bytes + buffer->len, bytes, len);
  buffer->len += len;
  buffer->bytes[buffer->len] = 0;
  return 0;
}

/* A copy of `len` bytes; 0, or -1 with no memory. */
static int text_of(Text *text, const char *bytes, size_t len) {
  free(text->bytes);
  text->bytes = malloc(len + 1);
  text->len = 0;
  if (!text->bytes) return -1;
  memcpy(text->bytes, bytes, len);
  text->bytes[len] = 0;
  text->len = len;
  return 0;
}

static int interrupt(JSContext *context, void *opaque) {
  (void)context;
  Engine *engine = opaque;
  engine->steps += 1;
  if (engine->steps <= engine->steps_max) return 0;
  engine->out_of_steps = 1;
  return 1;
}

/* QuickJS reads to a NUL. Count the terminated buffer against the script's memory budget. */
static JSValue parse_json(JSContext *context, const char *bytes, size_t len, const char *name) {
  char *terminated = js_malloc(context, len + 1);
  if (!terminated) return JS_EXCEPTION;
  memcpy(terminated, bytes, len);
  terminated[len] = 0;
  JSValue value = JS_ParseJSON(context, terminated, len, name);
  js_free(context, terminated);
  return value;
}

typedef struct ModuleResult {
  JSContext *context;
  const char *name;
  JSValue value;
} ModuleResult;

static void compile_module(void *to, const char *bytes, size_t len) {
  ModuleResult *result = to;
  JSContext *context = result->context;
  char *terminated = js_malloc(context, len + 1);
  if (!terminated) return;
  memcpy(terminated, bytes, len);
  terminated[len] = 0;
  result->value = JS_Eval(context, terminated, len, result->name, JS_EVAL_TYPE_MODULE | JS_EVAL_FLAG_COMPILE_ONLY);
  js_free(context, terminated);
}

typedef struct ModuleNameResult {
  JSContext *context;
  char *name;
} ModuleNameResult;

static void receive_module_name(void *to, const char *bytes, size_t len) {
  ModuleNameResult *result = to;
  result->name = js_malloc(result->context, len + 1);
  if (result->name) {
    memcpy(result->name, bytes, len);
    result->name[len] = 0;
  }
}

static char *module_name(JSContext *context, const char *base, const char *name, void *opaque) {
  Engine *engine = opaque;
  ModuleNameResult result = {context, NULL};
  if (engine->module_binding && base && name &&
      engine->normalize_module(engine->module_binding, (EngineName){base, strlen(base)},
                               (EngineName){name, strlen(name)}, receive_module_name, &result)) {
    return result.name;
  }
  JS_ThrowReferenceError(context, "script module specifier is unavailable");
  return NULL;
}

static JSModuleDef *load_module(JSContext *context, const char *name, void *opaque) {
  Engine *engine = opaque;
  ModuleResult result = {context, name, JS_EXCEPTION};
  if (!engine->module_binding || !engine->module(engine->module_binding, name, strlen(name), compile_module, &result)) {
    JS_ThrowReferenceError(context, "script module source is unavailable: %s", name);
    return NULL;
  }
  if (JS_IsException(result.value)) return NULL;
  JSModuleDef *module = JS_VALUE_GET_PTR(result.value);
  JS_FreeValue(context, result.value);
  return module;
}

typedef struct SearchResult {
  JSContext *context;
  JSValue value;
} SearchResult;

static void receive_search_result(void *to, const char *bytes, size_t len) {
  SearchResult *result = to;
  result->value = parse_json(result->context, bytes, len, "search result");
}

/* Search the host's fixed catalog synchronously, without scheduling a call. */
static JSValue search_catalog(JSContext *context, JSValueConst this_value, int argc, JSValueConst *argv) {
  (void)this_value;
  enum { QUERY_MAX_BYTES = 1024, DEFAULT_LIMIT = 5, MAX_LIMIT = 20 };
  Engine *engine = JS_GetContextOpaque(context);
  if (interrupt(context, engine)) {
    JS_ThrowInternalError(context, "interrupted");
    JSValue error = JS_GetException(context);
    JS_SetUncatchableError(context, error);
    return JS_Throw(context, error);
  }
  if (argc == 0 || !JS_IsString(argv[0])) return JS_ThrowTypeError(context, "search query must be a string");
  double limit = DEFAULT_LIMIT;
  if (argc > 1 && !JS_IsUndefined(argv[1])) {
    if (!JS_IsNumber(argv[1])) return JS_ThrowTypeError(context, "search limit must be a number");
    if (JS_ToFloat64(context, &limit, argv[1])) return JS_EXCEPTION;
    if (!isfinite(limit) || trunc(limit) != limit)
      return JS_ThrowRangeError(context, "search limit must be a finite integer");
    if (limit < 1) limit = 1;
    if (limit > MAX_LIMIT) limit = MAX_LIMIT;
  }
  /* A string's UTF-8 cannot be shorter than its UTF-16 length. Reject long strings before converting them. */
  int64_t units = 0;
  if (JS_GetLength(context, argv[0], &units)) return JS_EXCEPTION;
  if (units > QUERY_MAX_BYTES) return JS_ThrowRangeError(context, "search query exceeds 1024 UTF-8 bytes");
  size_t len = 0;
  const char *query = JS_ToCStringLen(context, &len, argv[0]);
  if (!query) return JS_EXCEPTION;
  if (len > QUERY_MAX_BYTES) {
    JS_FreeCString(context, query);
    return JS_ThrowRangeError(context, "search query exceeds 1024 UTF-8 bytes");
  }

  SearchResult result = {context, JS_UNDEFINED};
  SearchStatus status = engine->search(engine->search_binding, query, len, (size_t)limit, receive_search_result, &result);
  JS_FreeCString(context, query);
  if (status == SEARCH_INVALID_QUERY) return JS_ThrowTypeError(context, "search query must be valid UTF-8");
  if (status == SEARCH_FAILED) return JS_ThrowInternalError(context, "host search failed");
  if (JS_IsException(result.value) || JS_IsArray(result.value)) return result.value;
  JS_FreeValue(context, result.value);
  return JS_ThrowTypeError(context, "host search must return a JSON array");
}

/* The next of the seeded numbers, xoshiro256**: the same seed, the same numbers, on every machine. */
static uint64_t next_random(Engine *engine) {
  uint64_t *s = engine->random;
  uint64_t result = ((s[1] * 5) << 7 | (s[1] * 5) >> 57) * 9;
  uint64_t t = s[1] << 17;
  s[2] ^= s[0];
  s[3] ^= s[1];
  s[1] ^= s[2];
  s[0] ^= s[3];
  s[2] ^= t;
  s[3] = s[3] << 45 | s[3] >> 19;
  return result;
}

/* The state xoshiro starts from, made of the seed by splitmix64. */
static void seed_random(Engine *engine, uint64_t seed) {
  for (int i = 0; i < 4; i++) {
    uint64_t z = (seed += 0x9e3779b97f4a7c15);
    z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9;
    z = (z ^ (z >> 27)) * 0x94d049bb133111eb;
    engine->random[i] = z ^ (z >> 31);
  }
}

static JSValue clock_now(JSContext *context, JSValueConst this_value, int argc, JSValueConst *argv) {
  (void)this_value, (void)argc, (void)argv;
  Engine *engine = JS_GetContextOpaque(context);
  return JS_NewFloat64(context, (double)engine->now);
}

static JSValue clock_random(JSContext *context, JSValueConst this_value, int argc, JSValueConst *argv) {
  (void)this_value, (void)argc, (void)argv;
  Engine *engine = JS_GetContextOpaque(context);
  return JS_NewFloat64(context, (double)(next_random(engine) >> 11) * 0x1.0p-53);
}

/*
 * Date follows the script clock and uses UTC for local operations. Math.random follows the invocation seed.
 */
static const char host_clock[] =
    "(function (now, random) {\n"
    "  const Real = globalThis.Date;\n"
    "  const utc = Real.UTC;\n"
    "  const parse = Real.parse;\n"
    "  const proto = Real.prototype;\n"
    "  const utcString = Function.prototype.call.bind(proto.toUTCString);\n"
    "  const getTime = Function.prototype.call.bind(proto.getTime);\n"
    "  const construct = Reflect.construct;\n"
    "  const StringType = String;\n"
    "  const trim = Function.prototype.call.bind(String.prototype.trim);\n"
    "  const matches = Function.prototype.call.bind(RegExp.prototype.test);\n"
    "  const isoDate = /^[+-]?\\d{4,6}(-\\d{2}(-\\d{2})?)?$/;\n"
    "  const isoLocal = /^[+-]?\\d{4,6}-\\d{2}-\\d{2}[T ]\\d{2}:\\d{2}(:\\d{2}(\\.\\d+)?)?$/i;\n"
    "  const isoZoned = /^[+-]?\\d{4,6}-\\d{2}-\\d{2}[T ]\\d{2}:\\d{2}(:\\d{2}(\\.\\d+)?)?(Z|[+-]\\d{2}:?\\d{2})$/i;\n"
    "  const rfcZoned = /^[a-z, 0-9+-]+\\d{2}:\\d{2}:\\d{2} ((GMT|UTC)([+-]\\d{4})?|[+-]\\d{4})( \\(Coordinated Universal Time\\))?$/i;\n"
    "  function parseInUtc(value) {\n"
    "    if (typeof value === 'symbol') throw new TypeError('Cannot convert symbol to string');\n"
    "    const text = trim(StringType(value));\n"
    "    if (matches(isoLocal, text)) return parse(text + 'Z');\n"
    "    return matches(isoDate, text) || matches(isoZoned, text) || matches(rfcZoned, text) ? parse(text) : NaN;\n"
    "  }\n"
    "  function primitive(value) {\n"
    "    if (value === null || (typeof value !== 'object' && typeof value !== 'function')) return value;\n"
    "    try { return getTime(value); } catch (_) {}\n"
    "    const toPrimitive = value[Symbol.toPrimitive];\n"
    "    if (toPrimitive !== undefined && toPrimitive !== null) {\n"
    "      const result = toPrimitive.call(value, 'default');\n"
    "      if (result === null || (typeof result !== 'object' && typeof result !== 'function')) return result;\n"
    "      throw new TypeError('Cannot convert object to primitive value');\n"
    "    }\n"
    "    for (const key of ['valueOf', 'toString']) {\n"
    "      const method = value[key];\n"
    "      if (typeof method !== 'function') continue;\n"
    "      const result = method.call(value);\n"
    "      if (result === null || (typeof result !== 'object' && typeof result !== 'function')) return result;\n"
    "    }\n"
    "    throw new TypeError('Cannot convert object to primitive value');\n"
    "  }\n"
    "  function Clock(...args) {\n"
    "    if (!new.target) return proto.toString.call(new Real(now()));\n"
    "    let value;\n"
    "    if (args.length === 0) value = now();\n"
    "    else if (args.length > 1) value = utc(...args);\n"
    "    else {\n"
    "      value = primitive(args[0]);\n"
    "      if (typeof value === 'string') value = parseInUtc(value);\n"
    "    }\n"
    "    return construct(Real, [value], new.target);\n"
    "  }\n"
    "  Object.defineProperty(Clock, 'prototype', { value: proto });\n"
    "  Object.defineProperty(Clock, 'name', { value: 'Date' });\n"
    "  Object.defineProperty(Clock, 'length', { value: 7 });\n"
    "  Clock.now = function now_() { return now(); };\n"
    "  Clock.UTC = utc;\n"
    "  Clock.parse = parseInUtc;\n"
    "  for (const field of ['FullYear', 'Month', 'Date', 'Day', 'Hours', 'Minutes', 'Seconds', 'Milliseconds']) {\n"
    "    proto['get' + field] = proto['getUTC' + field];\n"
    "    if (proto['setUTC' + field]) proto['set' + field] = proto['setUTC' + field];\n"
    "  }\n"
    "  proto.getTimezoneOffset = function () { return Number.isNaN(getTime(this)) ? NaN : 0; };\n"
    "  proto.getYear = function () { return this.getUTCFullYear() - 1900; };\n"
    "  proto.setYear = function (year) {\n"
    "    year = Math.trunc(+year);\n"
    "    return this.setUTCFullYear(year >= 0 && year <= 99 ? year + 1900 : year);\n"
    "  };\n"
    "  proto.toDateString = function () {\n"
    "    const [day, date, month, year] = utcString(this).split(' ');\n"
    "    return day === 'Invalid' ? 'Invalid Date' : day.slice(0, -1) + ' ' + month + ' ' + date + ' ' + year;\n"
    "  };\n"
    "  proto.toTimeString = function () {\n"
    "    const time = utcString(this).split(' ')[4];\n"
    "    return time ? time + ' GMT+0000 (Coordinated Universal Time)' : 'Invalid Date';\n"
    "  };\n"
    "  proto.toString = function () {\n"
    "    const date = this.toDateString();\n"
    "    return date === 'Invalid Date' ? date : date + ' ' + this.toTimeString();\n"
    "  };\n"
    "  proto.toLocaleString = proto.toString;\n"
    "  proto.toLocaleDateString = proto.toDateString;\n"
    "  proto.toLocaleTimeString = proto.toTimeString;\n"
    "  Object.defineProperty(proto, 'constructor', { value: Clock, writable: true, configurable: true });\n"
    "  Object.defineProperty(globalThis, 'Date', { value: Clock, writable: true, configurable: true });\n"
    "  Object.defineProperty(Math, 'random', { value: function random_() { return random(); }, writable: true, configurable: true });\n"
    "})";

static int install_clock(JSContext *context) {
  JSValue made = JS_Eval(context, host_clock, sizeof host_clock - 1, "<clock>", JS_EVAL_TYPE_GLOBAL);
  if (JS_IsException(made)) return -1;
  JSValue arguments[2] = {JS_NewCFunction(context, clock_now, "now", 0), JS_NewCFunction(context, clock_random, "random", 0)};
  JSValue done = JS_Call(context, made, JS_UNDEFINED, 2, arguments);
  JS_FreeValue(context, arguments[0]);
  JS_FreeValue(context, arguments[1]);
  JS_FreeValue(context, made);
  int failed = JS_IsException(done);
  JS_FreeValue(context, done);
  return failed ? -1 : 0;
}

static Call *take_call(Engine *engine, uint32_t id) {
  Call *previous = NULL;
  Call *call = engine->calls;
  while (call && call->id != id) previous = call, call = call->next;
  if (!call) return NULL;
  if (previous) previous->next = call->next;
  else engine->calls = call->next;
  if (engine->last_call == call) engine->last_call = previous;
  call->next = NULL;
  return call;
}

static void abort_call(Engine *engine, uint32_t id) {
  Call *call = take_call(engine, id);
  if (!call) return;
  JSContext *context = engine->context;
  JSValue error = JS_NewError(context);
  JS_DefinePropertyValueStr(context, error, "name", JS_NewString(context, "AbortError"), JS_PROP_C_W_E);
  JS_DefinePropertyValueStr(context, error, "message", JS_NewString(context, "The operation was aborted"), JS_PROP_C_W_E);
  JSValue rejected = JS_Call(context, call->reject, JS_UNDEFINED, 1, (JSValueConst *)&error);
  JS_FreeValue(context, rejected);
  JS_FreeValue(context, error);
  if (!call->reported) {
    free_call(engine, call);
    return;
  }
  if (engine->last_cancelled) engine->last_cancelled->next = call;
  else engine->cancelled = call;
  engine->last_cancelled = call;
}

static JSValue cancel_function(JSContext *context, JSValueConst this_value, int argc, JSValueConst *argv,
                               int magic, JSValue *data) {
  (void)this_value;
  (void)argc;
  (void)argv;
  (void)magic;
  uint32_t id;
  if (JS_ToUint32(context, &id, data[0])) return JS_EXCEPTION;
  abort_call(JS_GetContextOpaque(context), id);
  return JS_UNDEFINED;
}

static const char opening[] = "(async () => {";

static void get_location(const char *stack, bool wrapped, uint32_t *line_out, uint32_t *col_out) {
  const char *at = strstr(stack, "script.js:");
  if (at) {
    char *end;
    unsigned long line = strtoul(at + strlen("script.js:"), &end, 10);
    if (*end == ':') {
      unsigned long col = strtoul(end + 1, NULL, 10);
      if (line == 1 && wrapped) {
        const size_t prefix = sizeof opening - 1;
        col = col >= prefix ? col - prefix + 1 : 1;
      }
      if (line <= UINT32_MAX && col <= UINT32_MAX) {
        *line_out = (uint32_t)line;
        *col_out = (uint32_t)col;
      }
    }
  }
}

static void note_location(Engine *engine, JSValueConst stack, uint32_t *line, uint32_t *col) {
  if (!JS_IsString(stack)) return;
  const char *text = JS_ToCString(engine->context, stack);
  if (!text) return;
  get_location(text, JS_IsUndefined(engine->entry), line, col);
  JS_FreeCString(engine->context, text);
}

static void note_module_location(Engine *engine, JSValueConst stack, Call *call) {
  if (!JS_IsString(stack)) return;
  const char *text = JS_ToCString(engine->context, stack);
  if (!text) return;
  for (const char *frame = text; *frame;) {
    const char *end = strchr(frame, '\n');
    if (!end) end = frame + strlen(frame);
    const char *open = end;
    while (open > frame && open[-1] != '(') open--;
    if (open > frame && end > open && end[-1] == ')' && *open != '<') {
      const char *column = end - 1;
      while (column > open && column[-1] >= '0' && column[-1] <= '9') column--;
      if (column > open && column < end - 1 && column[-1] == ':') {
        const char *line = column - 1;
        while (line > open && line[-1] >= '0' && line[-1] <= '9') line--;
        if (line > open + 1 && line < column - 1 && line[-1] == ':' && line - open - 1 < 256) {
          unsigned long row = strtoul(line, NULL, 10);
          unsigned long col = strtoul(column, NULL, 10);
          if (row > 0 && row <= UINT32_MAX && col <= UINT32_MAX) {
            size_t length = (size_t)(line - open - 1);
            char *filename = js_malloc_rt(engine->runtime, length + 1);
            if (!filename) break;
            memcpy(filename, open, length);
            filename[length] = 0;
            call->source_file = (Text){filename, length};
            call->line = (uint32_t)row;
            call->col = col ? (uint32_t)col : 1;
            break;
          }
        }
      }
    }
    frame = *end ? end + 1 : end;
  }
  JS_FreeCString(engine->context, text);
}

static JSValue note_missing(JSContext *context, JSValueConst this_value, int argc, JSValueConst *argv) {
  (void)this_value;
  if (argc != 2 || !JS_IsString(argv[0])) return JS_UNDEFINED;
  Engine *engine = JS_GetContextOpaque(context);
  uint32_t line = 0, col = 0;
  note_location(engine, argv[1], &line, &col);
  if (!line || !col) return JS_UNDEFINED;
  size_t len;
  const char *name = JS_ToCStringLen(context, &len, argv[0]);
  if (name && len <= 256 && !text_of(&engine->unknown_path, name, len)) {
    engine->unknown_line = line;
    engine->unknown_col = col;
  }
  JS_FreeCString(context, name);
  return JS_UNDEFINED;
}

/* A call of the host's function: its argument as JSON, a promise the host settles. */
static JSValue call_function(JSContext *context, JSValueConst this_value, int argc, JSValueConst *argv, int magic) {
  (void)this_value;
  Engine *engine = JS_GetContextOpaque(context);
  if (engine->state != ENGINE_WAITING) return JS_ThrowTypeError(context, "script has ended");
  if (engine->continuation.bytes) return JS_ThrowTypeError(context, "script generation is sealed");
  if (engine->next_id == UINT32_MAX) return JS_ThrowRangeError(context, "script call IDs exhausted");
  JSValue json = JS_JSONStringify(context, argc > 0 ? argv[0] : JS_UNDEFINED, JS_UNDEFINED, JS_UNDEFINED);
  if (JS_IsException(json)) return json;
  /* No argument, or none JSON holds, is null. */
  size_t len = 4;
  const char *arguments = JS_IsUndefined(json) ? "null" : JS_ToCStringLen(context, &len, json);
  if (!arguments) {
    JS_FreeValue(context, json);
    return JS_EXCEPTION;
  }
  Call *call = js_mallocz(context, sizeof(Call));
  char *copy = call ? js_malloc(context, len + 1) : NULL;
  if (copy) {
    memcpy(copy, arguments, len);
    copy[len] = 0;
  }
  if (!JS_IsUndefined(json)) JS_FreeCString(context, arguments);
  JS_FreeValue(context, json);
  if (!copy) {
    js_free(context, call);
    return JS_EXCEPTION;
  }
  JSValue resolving[2];
  JSValue promise = JS_NewPromiseCapability(context, resolving);
  if (JS_IsException(promise)) {
    js_free(context, copy);
    js_free(context, call);
    return promise;
  }
  call->id = ++engine->next_id;
  call->function = (uint32_t)magic;
  call->arguments = (Text){copy, len};
  call->resolve = resolving[0];
  call->reject = resolving[1];
  if (argc > 1) {
    if (!JS_IsUndefined(engine->entry)) note_module_location(engine, argv[1], call);
    else note_location(engine, argv[1], &call->line, &call->col);
  }
  JSValue pair = JS_NewArray(context);
  JSValue call_id = JS_NewUint32(context, call->id);
  JSValue cancel = JS_NewCFunctionData(context, cancel_function, 0, 0, 1, &call_id);
  JS_FreeValue(context, call_id);
  if (JS_IsException(pair) || JS_IsException(cancel)) {
    JS_FreeValue(context, pair);
    JS_FreeValue(context, cancel);
    JS_FreeValue(context, promise);
    free_call(engine, call);
    return JS_EXCEPTION;
  }
  if (JS_SetPropertyUint32(context, pair, 0, promise) < 0) {
    JS_FreeValue(context, pair);
    JS_FreeValue(context, cancel);
    free_call(engine, call);
    return JS_EXCEPTION;
  }
  if (JS_SetPropertyUint32(context, pair, 1, cancel) < 0) {
    JS_FreeValue(context, pair);
    free_call(engine, call);
    return JS_EXCEPTION;
  }
  if (engine->last_call) engine->last_call->next = call;
  else engine->calls = call;
  engine->last_call = call;
  return pair;
}

/* `console.log`, `info`, `warn`, `error` and `debug`: a line of the output, its values apart by spaces — a string as
   it is, an object as JSON, anything else as its text. */
static JSValue console_line(JSContext *context, JSValueConst this_value, int argc, JSValueConst *argv) {
  (void)this_value;
  Engine *engine = JS_GetContextOpaque(context);
  size_t start = engine->output.len;
  for (int i = 0; i < argc; i++) {
    if (i > 0 && append(engine->runtime, &engine->output, " ", 1)) goto fail;
    JSValue shown = JS_IsString(argv[i]) || !JS_IsObject(argv[i])
                        ? JS_DupValue(context, argv[i])
                        : JS_JSONStringify(context, argv[i], JS_UNDEFINED, JS_UNDEFINED);
    if (JS_IsException(shown)) goto fail;
    size_t len = 0;
    const char *text = JS_ToCStringLen(context, &len, shown);
    JS_FreeValue(context, shown);
    if (!text) goto fail;
    int appended = append(engine->runtime, &engine->output, text, len);
    JS_FreeCString(context, text);
    if (appended) goto fail;
  }
  if (engine->line_count == engine->line_capacity) {
    size_t capacity = engine->line_capacity ? engine->line_capacity * 2 : 16;
    size_t *grown = js_realloc(context, engine->line_ends, capacity * sizeof(size_t));
    if (!grown) goto fail;
    engine->line_ends = grown;
    engine->line_capacity = capacity;
  }
  engine->line_ends[engine->line_count++] = engine->output.len;
  return JS_UNDEFINED;
fail:
  /* The line is no part of the output; its values' exception, or the memory's, is the script's. */
  engine->output.len = start;
  return JS_HasException(context) ? JS_EXCEPTION : JS_ThrowOutOfMemory(context);
}

/* Explicit image outputs, serialized at emission so later mutations cannot change them. */
static JSValue image_output(JSContext *context, JSValueConst this_value, int argc, JSValueConst *argv) {
  (void)this_value;
  if (argc != 1 || !JS_IsObject(argv[0])) return JS_ThrowTypeError(context, "image expects an image content block");
  Engine *engine = JS_GetContextOpaque(context);
  JSValue json = JS_JSONStringify(context, argv[0], JS_UNDEFINED, JS_UNDEFINED);
  if (JS_IsException(json)) return json;
  if (JS_SetPropertyUint32(context, engine->images, engine->image_count, json) < 0) return JS_EXCEPTION;
  engine->image_count++;
  return JS_UNDEFINED;
}

static JSValue emit_progress(JSContext *context, JSValueConst this_value, int argc, JSValueConst *argv) {
  (void)this_value;
  Engine *engine = JS_GetContextOpaque(context);
  if (engine->continuation.bytes) return JS_ThrowTypeError(context, "script generation is sealed");
  if (engine->next_progress_id == UINT32_MAX) return JS_ThrowRangeError(context, "script progress IDs exhausted");
  if (argc != 1) return JS_ThrowTypeError(context, "progress expects a JSON value");
  JSValue json = JS_JSONStringify(context, argv[0], JS_UNDEFINED, JS_UNDEFINED);
  if (JS_IsException(json)) return json;
  if (JS_IsUndefined(json)) return JS_ThrowTypeError(context, "progress expects a JSON value");
  size_t bytes = 0;
  const char *text = JS_ToCStringLen(context, &bytes, json);
  JS_FreeValue(context, json);
  if (!text) return JS_EXCEPTION;
  if (bytes > 16 * 1024 - engine->progress_bytes || engine->progress_count >= 128) {
    JS_FreeCString(context, text);
    return JS_ThrowRangeError(context, "script progress exceeds its per-step budget");
  }
  ProgressEvent *event = js_mallocz(context, sizeof(ProgressEvent));
  if (!event) {
    JS_FreeCString(context, text);
    return JS_EXCEPTION;
  }
  event->id = ++engine->next_progress_id;
  event->json = (JsonText){text, bytes};
  if (engine->last_progress) engine->last_progress->next = event;
  else engine->progress = event;
  engine->last_progress = event;
  engine->progress_bytes += bytes;
  engine->progress_count++;
  return JS_UNDEFINED;
}

static JSValue continue_as_new(JSContext *context, JSValueConst this_value, int argc, JSValueConst *argv) {
  (void)this_value;
  Engine *engine = JS_GetContextOpaque(context);
  if (engine->calls) return JS_ThrowTypeError(context, "continue_as_new requires all child calls to settle or abort");
  if (engine->continuation.bytes) return JS_ThrowTypeError(context, "script generation is sealed");
  if (argc != 1) return JS_ThrowTypeError(context, "continue_as_new expects a JSON state value");
  JSValue json = JS_JSONStringify(context, argv[0], JS_UNDEFINED, JS_UNDEFINED);
  if (JS_IsException(json)) return json;
  if (JS_IsUndefined(json)) return JS_ThrowTypeError(context, "continue_as_new expects a JSON state value");
  size_t len = 0;
  const char *value = JS_ToCStringLen(context, &len, json);
  JS_FreeValue(context, json);
  if (!value) return JS_EXCEPTION;
  /* Serialization can call user code. Recheck that it neither dispatched nor sealed a generation. */
  if (engine->calls || engine->continuation.bytes) {
    JS_FreeCString(context, value);
    return JS_ThrowTypeError(context, "continue_as_new is not at a safe boundary");
  }
  engine->continuation = (JsonText){value, len};
  JSValue error = JS_NewError(context);
  if (JS_IsException(error)) return error;
  JS_SetUncatchableError(context, error);
  return JS_Throw(context, error);
}

/* The object at `path` — `a.b` — under `root`, made without inherited properties where it is missing. */
static JSValue object_at(JSContext *context, JSValueConst root, const char *path, size_t len) {
  JSValue at = JS_DupValue(context, root);
  for (size_t start = 0, i = 0; i <= len; i++) {
    if (i < len && path[i] != '.') continue;
    JSAtom name = JS_NewAtomLen(context, path + start, i - start);
    JSValue next = JS_GetProperty(context, at, name);
    if (!JS_IsObject(next)) {
      JS_FreeValue(context, next);
      next = JS_NewObjectProto(context, JS_NULL);
      JS_SetProperty(context, at, name, JS_DupValue(context, next));
    }
    JS_FreeAtom(context, name);
    JS_FreeValue(context, at);
    at = next;
    start = i + 1;
  }
  return at;
}

/* Puts the host's functions — `group.name` — under the global object it names, and installs the primitives. */
static int install(Engine *engine, JSContext *context, EngineName host_tools) {
  JSValue wrap = JS_Eval(context, host_tools.bytes, host_tools.len, "<host>", JS_EVAL_TYPE_GLOBAL);
  if (JS_IsException(wrap)) return -1;
  JSValue global = JS_GetGlobalObject(context);
  JSValue named = JS_NewObjectProto(context, JS_NULL);
  for (size_t i = 0; i < engine->function_count; i++) {
    const char *name = engine->functions[i];
    const char *dot = strrchr(name, '.');
    JSValue holder = dot ? object_at(context, named, name, (size_t)(dot - name)) : JS_DupValue(context, named);
    const char *leaf = dot ? dot + 1 : name;
    JSValue native = JS_NewCFunctionMagic(context, call_function, leaf, 1, JS_CFUNC_generic_magic, (int)i);
    JSValue method = JS_Call(context, wrap, JS_UNDEFINED, 1, (JSValueConst *)&native);
    JS_FreeValue(context, native);
    JS_SetPropertyStr(context, holder, leaf, method);
    JS_FreeValue(context, holder);
  }
  JSValue namespace = JS_GetPropertyStr(context, wrap, "namespace");
  JSValue namespace_args[2] = {named, JS_NewCFunction(context, note_missing, "missing", 2)};
  JSValue tools = JS_Call(context, namespace, JS_UNDEFINED, 2, (JSValueConst *)namespace_args);
  JS_FreeValue(context, namespace_args[1]);
  JS_FreeValue(context, namespace);
  JS_FreeValue(context, named);
  JS_SetPropertyStr(context, global, engine->namespace_name, tools);
  if (engine->search_binding)
    JS_SetPropertyStr(context, global, "search", JS_NewCFunction(context, search_catalog, "search", 1));
  engine->images = JS_NewArray(context);
  JS_SetPropertyStr(context, global, "text", JS_NewCFunction(context, console_line, "text", 1));
  JS_SetPropertyStr(context, global, "image", JS_NewCFunction(context, image_output, "image", 1));
  JS_SetPropertyStr(context, global, "progress", JS_NewCFunction(context, emit_progress, "progress", 1));
  JS_SetPropertyStr(context, global, "continue_as_new", JS_NewCFunction(context, continue_as_new, "continue_as_new", 1));
  JSValue console = JS_NewObject(context);
  const char *levels[] = {"log", "info", "warn", "error", "debug"};
  for (size_t i = 0; i < sizeof levels / sizeof levels[0]; i++)
    JS_SetPropertyStr(context, console, levels[i], JS_NewCFunction(context, console_line, levels[i], 1));
  JS_SetPropertyStr(context, global, "console", console);
  JS_FreeValue(context, global);
  JS_FreeValue(context, wrap);
  return JS_HasException(context) ? -1 : 0;
}

static char *copied(EngineName name) {
  char *copy = malloc(name.len + 1);
  if (!copy) return NULL;
  memcpy(copy, name.bytes, name.len);
  copy[name.len] = 0;
  return copy;
}

void engine_free(Engine *engine);

/* An engine for a script: the global object the host's functions are under, by its name, and the functions, each
   `group.name` under it; its memory in bytes and its steps; the seed of its random numbers; and its optional search
   binding. NULL with no memory. */
Engine *engine_new(EngineName namespace_name, const EngineName *functions, size_t function_count, size_t memory_max,
                   uint64_t steps_max, uint64_t seed, EngineSearchFn *search, const void *search_binding,
                   EngineModuleFn *module, const void *module_binding, EngineNormalizeModuleFn *normalize_module,
                   EngineName host_tools) {
  Engine *engine = calloc(1, sizeof(Engine));
  if (!engine) return NULL;
  engine->body = JS_UNDEFINED;
  engine->images = JS_UNDEFINED;
  engine->entry = JS_UNDEFINED;
  engine->steps_max = steps_max;
  engine->state = ENGINE_WAITING;
  engine->search = search;
  engine->search_binding = search_binding;
  engine->module = module;
  engine->module_binding = module_binding;
  engine->normalize_module = normalize_module;
  seed_random(engine, seed);
  engine->namespace_name = copied(namespace_name);
  engine->functions = calloc(function_count ? function_count : 1, sizeof(char *));
  if (!engine->namespace_name || !engine->functions) goto fail;
  for (; engine->function_count < function_count; engine->function_count++) {
    engine->functions[engine->function_count] = copied(functions[engine->function_count]);
    if (!engine->functions[engine->function_count]) goto fail;
  }
  engine->runtime = JS_NewRuntime();
  if (!engine->runtime) goto fail;
  JS_SetMemoryLimit(engine->runtime, memory_max);
  JS_SetMaxStackSize(engine->runtime, 256 * 1024);
  JS_SetCanBlock(engine->runtime, false);
  JS_SetInterruptHandler(engine->runtime, interrupt, engine);
  JS_SetModuleLoaderFunc(engine->runtime, module_name, load_module, engine);
  engine->context = JS_NewContext(engine->runtime);
  if (!engine->context) goto fail;
  JS_SetContextOpaque(engine->context, engine);
  JSValue error_key = JS_NewPrivateSymbol(engine->context, "ScriptToolArgumentError");
  engine->argument_error = JS_ValueToAtom(engine->context, error_key);
  JS_FreeValue(engine->context, error_key);
  if (engine->argument_error == JS_ATOM_NULL) goto fail;
  if (install(engine, engine->context, host_tools) || install_clock(engine->context)) goto fail;
  return engine;
fail:
  engine_free(engine);
  return NULL;
}

/* What the script threw, kept: an Error's name, message and stack, a column on the body's first line told as the
   script's own; any other value its JSON as the message. */
static void keep_thrown(Engine *engine, JSValueConst error);

static void throw_with(Engine *engine, const char *name, const char *message) {
  text_of(&engine->thrown_name, name, strlen(name));
  text_of(&engine->thrown_message, message, strlen(message));
  text_of(&engine->thrown_stack, "", 0);
  engine->state = ENGINE_THREW;
}

/* The state the script is in once an exception came: out of its steps, or what it threw. */
static int failed(Engine *engine) {
  if (engine->continuation.bytes) return engine->state = ENGINE_CONTINUED;
  if (engine->out_of_steps) return engine->state = ENGINE_OUT_OF_STEPS;
  JSValue error = JS_GetException(engine->context);
  keep_thrown(engine, error);
  JS_FreeValue(engine->context, error);
  return engine->state;
}

/* Keep an explicit return as JSON. Undefined has no output; values JSON cannot hold are errors. */
static int keep_returned(Engine *engine) {
  JSContext *context = engine->context;
  JSValue value;
  if (JS_IsUndefined(engine->entry)) {
    value = JS_PromiseResult(context, engine->body);
  } else {
    JSValue exports = JS_GetModuleNamespace(context, JS_VALUE_GET_PTR(engine->entry));
    if (JS_IsException(exports)) return failed(engine);
    value = JS_GetPropertyStr(context, exports, "default");
    JS_FreeValue(context, exports);
    if (JS_IsException(value)) return failed(engine);
  }
  if (JS_IsUndefined(value)) {
    JS_FreeValue(context, value);
    return engine->state = ENGINE_RETURNED;
  }
  JSValue json = JS_JSONStringify(context, value, JS_UNDEFINED, JS_UNDEFINED);
  JS_FreeValue(context, value);
  if (JS_IsException(json)) return failed(engine);
  if (JS_IsUndefined(json)) {
    JS_FreeValue(context, json);
    throw_with(engine, "TypeError", "the return value cannot be represented as JSON");
    return engine->state;
  }
  size_t len = 0;
  const char *text = JS_ToCStringLen(context, &len, json);
  if (!text) {
    JS_FreeValue(context, json);
    return failed(engine);
  }
  int made = text_of(&engine->returned, text, len);
  JS_FreeCString(context, text);
  JS_FreeValue(context, json);
  if (made) {
    throw_with(engine, "InternalError", "out of memory");
    return engine->state;
  }
  return engine->state = ENGINE_RETURNED;
}

/* Runs the script on, its clock telling `time`, until it waits on calls, returns, throws or spends its steps. */
int engine_step(Engine *engine, int64_t time) {
  if (engine->state != ENGINE_WAITING) return engine->state;
  JS_UpdateStackTop(engine->runtime);
  engine->now = time;
  for (;;) {
    if (engine->continuation.bytes) return engine->state = ENGINE_CONTINUED;
    JSContext *context;
    int ran = JS_ExecutePendingJob(engine->runtime, &context);
    if (ran == 0) break;
    if (ran < 0) return failed(engine);
  }
  if (engine->out_of_steps) return engine->state = ENGINE_OUT_OF_STEPS;
  switch (JS_PromiseState(engine->context, engine->body)) {
    case JS_PROMISE_FULFILLED:
      return keep_returned(engine);
    case JS_PROMISE_REJECTED: {
      JSValue error = JS_PromiseResult(engine->context, engine->body);
      keep_thrown(engine, error);
      JS_FreeValue(engine->context, error);
      return engine->state;
    }
    default:
      if (engine->calls) return ENGINE_WAITING;
      throw_with(engine, "Error", "the script waits on nothing that will settle");
      return engine->state;
  }
}

/*
 * What a script's body is wrapped in: an async function, so it awaits and returns, opened on the body's first line so
 * the lines stay the script's. A column the engine tells on that line is past the opening, and is told less it.
 */
static const char closing[] = "\n})";
static const char first_line[] = "script.js:1:";

/* Runs `source`, JavaScript, from its start, its clock telling `time`, as engine_step runs it on. */
int engine_run(Engine *engine, EngineName source, bool module, const char *filename, EngineName state, int64_t time,
               uint32_t call_base) {
  JS_UpdateStackTop(engine->runtime);
  engine->now = time;
  engine->next_id = call_base;
  JSContext *context = engine->context;
  JSValue input = state.len ? parse_json(context, state.bytes, state.len, "script state") : JS_UNDEFINED;
  if (JS_IsException(input)) return failed(engine);
  JSValue global = JS_GetGlobalObject(context);
  int installed = JS_DefinePropertyValueStr(context, global, "state", input, 0);
  JS_FreeValue(context, global);
  if (installed < 0) return failed(engine);
  if (module) {
    ModuleResult result = {context, filename, JS_EXCEPTION};
    compile_module(&result, source.bytes, source.len);
    if (JS_IsException(result.value)) return failed(engine);
    engine->entry = JS_DupValue(context, result.value);
    engine->body = JS_EvalFunction(context, result.value);
    if (JS_IsException(engine->body)) return failed(engine);
    return engine_step(engine, time);
  }
  Buffer wrapped = {0};
  if (append(engine->runtime, &wrapped, opening, sizeof opening - 1) || append(engine->runtime, &wrapped, source.bytes, source.len) ||
      append(engine->runtime, &wrapped, closing, sizeof closing - 1)) {
    js_free_rt(engine->runtime, wrapped.bytes);
    throw_with(engine, "InternalError", "out of memory");
    return engine->state;
  }
  JSValue body = JS_Eval(engine->context, wrapped.bytes, wrapped.len, "script.js", JS_EVAL_TYPE_GLOBAL);
  js_free_rt(engine->runtime, wrapped.bytes);
  if (JS_IsException(body)) return failed(engine);
  /* Called from here, so no frame of what wraps it is in an error's stack. */
  engine->body = JS_Call(engine->context, body, JS_UNDEFINED, 0, NULL);
  JS_FreeValue(engine->context, body);
  if (JS_IsException(engine->body)) {
    engine->body = JS_UNDEFINED;
    return failed(engine);
  }
  return engine_step(engine, time);
}

/* Hands the host the calls the script made since it was last handed them, oldest first. */
void engine_calls(Engine *engine, EngineCallFn *each, void *to) {
  for (Call *call = engine->calls; call; call = call->next) {
    if (call->reported) continue;
    const char *function = engine->functions[call->function];
    each(to, call->id, function, strlen(function), call->arguments.bytes, call->arguments.len);
    call->reported = 1;
  }
}

typedef enum { SETTLEMENT_REJECTED = 0, SETTLEMENT_FULFILLED = 1, SETTLEMENT_DETAILS = 2 } SettlementStatus;

/* Tests a pending call without consuming its notification. */
int engine_has_call(const Engine *engine, uint32_t id) {
  for (const Call *call = engine->calls; call; call = call->next) if (call->id == id) return 1;
  return 0;
}

bool engine_call_location(const Engine *engine, uint32_t id, uint32_t *line, uint32_t *col) {
  for (const Call *call = engine->calls; call; call = call->next) {
    if (call->id == id && call->line && call->col) {
      *line = call->line;
      *col = call->col;
      return true;
    }
  }
  return false;
}

void engine_call_source(const Engine *engine, uint32_t id, EngineTextFn *receive, void *to) {
  for (const Call *call = engine->calls; call; call = call->next) {
    if (call->id == id && call->source_file.bytes) {
      receive(to, call->source_file.bytes, call->source_file.len);
      return;
    }
  }
}

/* Settles call `id`: with JSON `text` when fulfilled, else rejected with an Error whose message is `text`. 0, or -1
   where the script waits on no such call. */
int engine_settle(Engine *engine, uint32_t id, SettlementStatus status, const char *text, size_t len) {
  Call *call = take_call(engine, id);
  if (!call) return -1;
  JSContext *context = engine->context;
  JS_UpdateStackTop(engine->runtime);
  JSValue value;
  if (status == SETTLEMENT_FULFILLED) {
    value = parse_json(context, text, len, "settled");
    if (JS_IsException(value)) {
      value = JS_GetException(context);
      status = SETTLEMENT_REJECTED;
    }
  } else {
    value = JS_NewError(context);
    if (status == SETTLEMENT_DETAILS) {
      JSValue details = parse_json(context, text, len, "tool failure");
      JS_DefinePropertyValueStr(context, value, "name", JS_NewString(context, "ToolError"), JS_PROP_C_W_E);
      if (JS_IsException(details)) JS_FreeValue(context, JS_GetException(context));
      if (JS_IsObject(details)) {
        static const char *fields[] = {"code", "status", "effect_id", "expected_signature", "did_you_mean", "line", "col"};
        JS_DefinePropertyValueStr(context, value, "message", JS_GetPropertyStr(context, details, "error"), JS_PROP_C_W_E);
        for (size_t i = 0; i < sizeof(fields) / sizeof(fields[0]); ++i) {
          JSValue field = JS_GetPropertyStr(context, details, fields[i]);
          if (!JS_IsUndefined(field)) JS_DefinePropertyValueStr(context, value, fields[i], field, JS_PROP_C_W_E);
        }
      }
      JS_FreeValue(context, details);
      JS_DefinePropertyValue(context, value, engine->argument_error, JS_NewStringLen(context, text, len), 0);
    } else {
      JS_DefinePropertyValueStr(context, value, "message", JS_NewStringLen(context, text, len), JS_PROP_C_W_E);
    }
  }
  JSValue settled = JS_Call(context, status == SETTLEMENT_FULFILLED ? call->resolve : call->reject, JS_UNDEFINED, 1, (JSValueConst *)&value);
  JS_FreeValue(context, settled);
  JS_FreeValue(context, value);
  free_call(engine, call);
  return 0;
}

void engine_abort(Engine *engine) {
  JS_UpdateStackTop(engine->runtime);
  if (engine->state == ENGINE_WAITING) engine->state = ENGINE_ABORTED;
  while (engine->calls) abort_call(engine, engine->calls->id);
}

/* `name` of `object` as a text, empty where it has none or reading it throws. */
static void property_text(JSContext *context, JSValueConst object, const char *name, Text *text) {
  JSValue value = JS_GetPropertyStr(context, object, name);
  size_t len = 0;
  const char *bytes = JS_IsUndefined(value) || JS_IsException(value) ? NULL : JS_ToCStringLen(context, &len, value);
  JS_FreeValue(context, value);
  if (!bytes) JS_FreeValue(context, JS_GetException(context));
  text_of(text, bytes ? bytes : "", bytes ? len : 0);
  if (bytes) JS_FreeCString(context, bytes);
}

/* An error's stack, a column on the body's first line told as the script's own: less the opening's, from 1. */
static void stack_text(Engine *engine, JSValueConst error) {
  if (!JS_IsUndefined(engine->entry)) {
    property_text(engine->context, error, "stack", &engine->thrown_stack);
    return;
  }
  Text raw = {0};
  property_text(engine->context, error, "stack", &raw);
  const char *stack = raw.bytes ? raw.bytes : "";
  size_t len = raw.len;
  const size_t mark = sizeof first_line - 1;
  const unsigned long opened = sizeof opening - 1;
  Text *out = &engine->thrown_stack;
  free(out->bytes);
  out->bytes = malloc(len + 24);
  out->len = 0;
  for (size_t i = 0; out->bytes && i < len;) {
    if (len - i > mark && memcmp(stack + i, first_line, mark) == 0 && isdigit((unsigned char)stack[i + mark])) {
      char *after = NULL;
      unsigned long column = strtoul(stack + i + mark, &after, 10);
      memcpy(out->bytes + out->len, first_line, mark);
      out->len += mark;
      /* The engine tells the first line's columns from 0 and the others' from 1: the script's first line is told from
         1, as the others are, less the opening. Never longer than it was. */
      out->len += (size_t)snprintf(out->bytes + out->len, 21, "%lu", column >= opened ? column - opened + 1 : 1);
      i = (size_t)(after - stack);
    } else {
      out->bytes[out->len++] = stack[i++];
    }
  }
  if (out->bytes) out->bytes[out->len] = 0;
  free(raw.bytes);
}

static void keep_thrown(Engine *engine, JSValueConst error) {
  JSContext *context = engine->context;
  engine->state = ENGINE_THREW;
  if (JS_IsError(error)) {
    property_text(context, error, "name", &engine->thrown_name);
    property_text(context, error, "message", &engine->thrown_message);
    stack_text(engine, error);
    if (engine->unknown_path.bytes && engine->thrown_stack.bytes && engine->thrown_name.bytes &&
        engine->thrown_message.bytes && !strcmp(engine->thrown_name.bytes, "TypeError") &&
        (!strcmp(engine->thrown_message.bytes, "not a function") || strstr(engine->thrown_message.bytes, " of undefined"))) {
      uint32_t line = 0, col = 0;
      get_location(engine->thrown_stack.bytes, false, &line, &col);
      /* The proxy trap's frame can point to the start of the access expression. */
      if (line == engine->unknown_line && col >= engine->unknown_col && col - engine->unknown_col <= engine->unknown_path.len + 4) {
        text_of(&engine->thrown_name, "UnknownToolError", strlen("UnknownToolError"));
        text_of(&engine->thrown_message, engine->unknown_path.bytes, engine->unknown_path.len);
      }
    }
    JSValue details = JS_GetProperty(context, error, engine->argument_error);
    if (JS_IsString(details)) {
      size_t len = 0;
      const char *text = JS_ToCStringLen(context, &len, details);
      if (text) text_of(&engine->thrown_details, text, len);
      JS_FreeCString(context, text);
    }
    JS_FreeValue(context, details);
    return;
  }
  JSValue json = JS_JSONStringify(context, error, JS_UNDEFINED, JS_UNDEFINED);
  size_t len = 0;
  const char *text = JS_IsException(json) || JS_IsUndefined(json) ? NULL : JS_ToCStringLen(context, &len, json);
  text_of(&engine->thrown_name, "Thrown", 6);
  text_of(&engine->thrown_message, text ? text : "undefined", text ? len : 9);
  text_of(&engine->thrown_stack, "", 0);
  if (text) JS_FreeCString(context, text);
  /* A value JSON cannot hold leaves the message "undefined", its exception no one's. */
  if (JS_IsException(json)) JS_FreeValue(context, JS_GetException(context));
  JS_FreeValue(context, json);
}

/* Hands the host the JSON of what the script returned, where it returned. */
void engine_returned(Engine *engine, EngineTextFn *each, void *to) {
  if (engine->state == ENGINE_RETURNED && engine->returned.bytes) each(to, engine->returned.bytes, engine->returned.len);
}

void engine_continued(Engine *engine, EngineTextFn *each, void *to) {
  if (engine->state == ENGINE_CONTINUED) each(to, engine->continuation.bytes, engine->continuation.len);
}

/* Hands the host what the script threw — an error's name, message and stack — where it threw. */
void engine_thrown(Engine *engine, EngineThrownFn *each, void *to) {
  if (engine->state != ENGINE_THREW) return;
  Text *name = &engine->thrown_name, *message = &engine->thrown_message, *stack = &engine->thrown_stack;
  each(to, name->bytes ? name->bytes : "", name->len, message->bytes ? message->bytes : "", message->len,
       stack->bytes ? stack->bytes : "", stack->len);
}

void engine_thrown_details(Engine *engine, EngineTextFn *each, void *to) {
  if (engine->state == ENGINE_THREW && engine->thrown_details.bytes)
    each(to, engine->thrown_details.bytes, engine->thrown_details.len);
}

/* Hands the host the lines the script wrote since it was last handed them. */
void engine_output(Engine *engine, EngineTextFn *each, void *to) {
  for (size_t i = 0, start = 0; i < engine->line_count; start = engine->line_ends[i++])
    each(to, engine->output.bytes + start, engine->line_ends[i] - start);
  engine->output.len = 0;
  engine->line_count = 0;
}

/* Hands the host explicitly selected image blocks as JSON. */
void engine_images(Engine *engine, EngineTextFn *each, void *to) {
  for (uint32_t i = 0; i < engine->image_count; i++) {
    JSValue json = JS_GetPropertyUint32(engine->context, engine->images, i);
    size_t len = 0;
    const char *text = JS_ToCStringLen(engine->context, &len, json);
    if (text) each(to, text, len);
    JS_FreeCString(engine->context, text);
    JS_FreeValue(engine->context, json);
  }
}

void engine_progress(Engine *engine, EngineProgressFn *each, void *to) {
  while (engine->progress) {
    ProgressEvent *event = engine->progress;
    engine->progress = event->next;
    each(to, event->id, event->json.bytes, event->json.len);
    JS_FreeCString(engine->context, event->json.bytes);
    js_free_rt(engine->runtime, event);
  }
  engine->last_progress = NULL;
  engine->progress_bytes = 0;
  engine->progress_count = 0;
}

void engine_cancelled(Engine *engine, EngineIdFn *each, void *to) {
  while (engine->cancelled) {
    Call *call = engine->cancelled;
    engine->cancelled = call->next;
    each(to, call->id);
    free_call(engine, call);
  }
  engine->last_cancelled = NULL;
}

uint32_t engine_call_cursor(const Engine *engine) { return engine->next_id; }

uint64_t engine_steps(const Engine *engine) { return engine->steps; }

/* Frees the engine and all it holds. */
void engine_free(Engine *engine) {
  if (!engine) return;
  if (engine->runtime) JS_UpdateStackTop(engine->runtime);
  while (engine->calls) {
    Call *call = engine->calls;
    engine->calls = call->next;
    free_call(engine, call);
  }
  while (engine->cancelled) {
    Call *call = engine->cancelled;
    engine->cancelled = call->next;
    free_call(engine, call);
  }
  while (engine->progress) {
    ProgressEvent *event = engine->progress;
    engine->progress = event->next;
    JS_FreeCString(engine->context, event->json.bytes);
    js_free_rt(engine->runtime, event);
  }
  if (engine->context) {
    JS_FreeCString(engine->context, engine->continuation.bytes);
    JS_FreeAtom(engine->context, engine->argument_error);
    JS_FreeValue(engine->context, engine->body);
    JS_FreeValue(engine->context, engine->images);
    JS_FreeValue(engine->context, engine->entry);
    JS_FreeContext(engine->context);
  }
  if (engine->runtime) {
    js_free_rt(engine->runtime, engine->output.bytes);
    js_free_rt(engine->runtime, engine->line_ends);
    JS_FreeRuntime(engine->runtime);
  }
  for (size_t i = 0; i < engine->function_count; i++) free(engine->functions[i]);
  free(engine->functions);
  free(engine->namespace_name);
  free(engine->returned.bytes);
  free(engine->thrown_name.bytes);
  free(engine->thrown_message.bytes);
  free(engine->thrown_stack.bytes);
  free(engine->thrown_details.bytes);
  free(engine->unknown_path.bytes);
  free(engine);
}
