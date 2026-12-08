# Personal memory

1. Keep durable user preferences, repeated corrections, architectural decisions, and constraints that cannot be recovered from the project.
2. Leave project facts in Git and one-off debug output in the original Session. Never record passwords, tokens, private keys, cookies, or other credentials.
3. Write new observations to `memory/daily/YYYY-MM-DD-<host>.md`. Promote stable facts to `memory/topics/*.md` and keep `memory/MEMORY.md` as short, one-line pointers.
4. Start with the `MEMORY.md` index, then read the linked Markdown or use `rg` through an authorized file tool. Use `session.search` for the original wording and `proc.read` for its context.
