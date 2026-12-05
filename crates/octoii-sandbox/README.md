# Siphon Sandbox managed remote execution

The `remote` feature provides the v1 managed wire codec, client, server and
journal contract. A trusted host supplies each session's authenticated scope
and fencing epoch and owns lease advancement. The server records a launch
reservation before starting a process. A retry looks up the record by scope,
effect ID and idempotency key. Attach and Poll reconcile an existing record.
Reap verifies the complete process identity captured by the executor.

The `signed-approval` feature provides `ApprovalGate`. Install the trusted
human verification key and a policy-enforcing local executor. The gate verifies
the signed scope, epoch, effect ID, command digest and expiry before managed
startup. The digest covers the actual command and all fields of its effect key.

Restore the journal before hosting requests after a restart. The Linux reaper
uses the recorded process identity. On platforms that cannot safely verify a
recovered process group, the host leaves the newer epoch fenced. An interrupted
launch without a recorded identity also fences newer starts until the host
independently confirms that the process has stopped. Legacy process opcodes
remain part of the codec. The managed dispatcher accepts the managed protocol.
