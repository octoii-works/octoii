# Octoii Sandbox

The `local` feature exposes descriptor-relative filesystem access and local
process and PTY isolation. A caller supplies an authorized workspace or directory
descriptor and owns its returned process handle. Termination signals the
verified group before reaping its leader.

The bounded file reader rejects symlinks and special files. Callers with extra
ownership or link-count requirements can check the opened descriptor's metadata
before reading by using `fs::read_regular_bounded_checked`.

The remote execution wire format, signed approval policy, and output retention
live in the sibling `octoii-exec-proto` crate.
