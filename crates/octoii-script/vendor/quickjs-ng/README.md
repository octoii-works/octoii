# QuickJS-NG

The core library sources are vendored from QuickJS-NG commit
`6ec23107805f2bec02cd06d70eceee037c6095b9` on `master`, after the
`v0.18.0` release. The upstream license is in [LICENSE](LICENSE).

The embedded library compiles `dtoa.c`, `libregexp.c`, `libunicode.c`, and
`quickjs.c`. The build enables `QJS_ENABLE_REF_COUNT_SATURATION` from
upstream change #1956 (`ba8db47f2ed77b73cee26d3beb5a82ddaa4318ed`).

QuickJS-NG seeds its private keyed hash tables from OS entropy. Octoii installs
the invocation's seeded `Math.random` and host clock before evaluating the
script.
