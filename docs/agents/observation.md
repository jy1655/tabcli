# Observation and Self-Test Boundary

- A query observes and nothing else: `inspect`, `inspect --timeline`, `result`, `search`
  and the read-only form of the sessions query never repair, recover, resend, close or
  write. A new query reuses the readers and the publication rules of the existing ones,
  so that the same request has the same state everywhere.
- The timeline shows what the records hold. It reads every record once for one answer,
  strictly as UTF-8 and within a bound, reports a record it could not read as such, and
  fails when a record changed while it read. What it derives is marked: the request
  summaries are what `result` reports at the time of the query and carry `derived_from`.
  Do not add an entry for something no record holds.
- Doctor's `state_root` row reads the selected root under the Session creator's privacy rule in
  both report modes. The observation never creates or repairs the root.
- For a `launch-failed` refusal, doctor's `reopen_marker` row takes the target's lifecycle
  lock only from an existing lock file, without creating it or changing its permissions, and
  reports cleanup as unverified when the file is absent, while `reopen` attempts to acquire
  the lock with creation enabled.
- Doctor's `terminal_selection` row reports the Surface `ask` would choose
  (`session_start::automatic_surface`), with the fallback as `evidence.fallback` inside hc. It
  opens no connection, so it never runs the caller check of an automatic Herdr choice. Where
  the provider's adapter declares that the choice depends on the version
  (`surface_version_requirement`; Codex on Herdr off Windows), the row carries the outcome of
  the version check: the Surface for a version the launch admits, and otherwise no Surface
  (`terminal: null`, with `herdr_requires`) and the reason of the version row
  (`probe_not_requested`, `executable_unavailable`, `version_probe_failed`,
  `version_unsupported`, `version_unrecognized`). Only there is the version probed before that
  row, and through the launch's own command and reading
  (`provider_installation::read_installed_version`: the invoking directory and environment,
  less the adapter's removals, read as `ask` reads it) under doctor's diagnostic limits
  (`process_env::probe_output`: output cap, process tree ended with the probe), so the report
  cannot drift from the launch's decision; a limit that stops the reading leaves the terminal
  unknown. Elsewhere, outside hc included, the `--version` probe keeps its 0.4.49 place after
  the terminal rows and its isolation (`process_env::probe`: a scratch directory, and
  `AGENT_BRIDGE_NATIVE_SESSION_DIR` removed besides the adapter's removals). A
  provider whose choice does not depend on the version gets no version wording. The report
  keeps its row order.
- A copied session has unknown local owner liveness in status, inspect, doctor, `wait` and
  `result --wait`: each renders the Observation's owner Judgment (a wait makes it afresh at each
  poll), which looks up no process for a copy. Its surface cannot be verified by a doctor probe
  or either screen binding check. Its launch configuration remains historical evidence and
  doctor omits local installation, provider-adapter and shell diagnostics.
- The Windows managed-console presence probe observes the recorded root process. A matching
  creation time and ASCII-case-insensitive executable path prove presence. A confirmed exit or a
  different creation time proves the recorded root is gone. An invalid record, an inspection
  error or a conflicting image at the same creation time leaves presence unverified.
- Doctor uses the retained launch host diagnosis. For a bound Linux or Windows Herdr host,
  its `launch_stage` row keeps `launch_host_failed` and directs the caller to the launch
  log for an input-flush or shell-start error. The shell-environment probe guidance applies
  to the macOS capture host. A session directory the caller refused before any Surface adds
  no row: no host ran, and a macOS capture kind keeps only its initial `awaiting_host` stage.
  The returned error holds the host's reason with the directory. If the early facts are not
  established, the refusal writes nothing: the status and the launch log stay as they were (for
  example `Launching` with TAB's earlier `launch_pending` line, or a status already `Failed` or
  `Closed`). On established facts launch failure settlement writes
  the failed status with the fixed reason, then releases the Claim, then appends the same line
  to the launch log. An error writing the status or releasing the Claim ends it there and is
  returned with the refusal; when the Claim cannot be released, no refusal line is appended and
  the earlier lines from TAB stay. The log append is best effort: its failure is not reported
  and changes nothing else. What the status becomes after a refusal that wrote nothing is left
  to Reopen or Repair under the [Herdr settlement rules](herdr.md).
- `screen` observes the bound surface only. It reads the surface record under the Snapshot's
  shared lock and releases the lock; a kind's declared screen-read refusal then answers before
  any adapter, `tell`'s surface ownership check runs, one read goes through the shared
  dispatch, and the text is withheld unless a fresh binding read is the same handle and the
  check passes again for an owner record identical to the one it first verified. That shows one
  owner incarnation at both checks, not throughout the read. It sends no input, writes the text
  to no record, log or diagnostic, addresses no terminal application that is not running when
  it checks (one that quits before the read can be started again, as with the presence and
  close scripts), and claims nothing about the request.
- The initial-wait observation: a waiting command whose initial prompt travelled as a launch
  argument (today `ask codex`; Codex refuses `reopen`) runs the provider adapter's
  `initial_wait_observation` (only Codex declares one; every other adapter states that it has
  none) inline in its wait loop, after a round found no result and no ended session. A look is
  due at the declared delay, then at the declared interval, until the declared end of looking,
  and is taken only while the Claim is still this request's and the adapter reports no turn
  bound to it (a binding it cannot read counts as one). It reads with the `screen` reader
  (`query::screen::read_launch_surface`), bounded by 2 s and never begun in the last 3 s before
  the request deadline, so a result published meanwhile waits at most one read and is still
  found. The reader resolves the handle once and reads only if it is the launch handle and its kind's registration declares `background_screen_read`
  (tmux, Herdr, WezTerm and the Windows console; not Terminal.app and iTerm2, whose reads are
  Apple events that can raise the Automation prompt, nor Ghostty and Warp, which refuse screen
  reads), before any ownership check. A screen the adapter recognizes ends the wait with the
  adapter's error only in the next round, once that round again found no result and no ended
  session and the Claim is still current and unbound; the Claim, the receipt and the status stay
  as they are. Without a lock, a result whose commit is under way between that round's event
  read and its Claim read can still be reported as the sign-in error; that needs a
  turn that completed without a binding, whether or not its hooks were injected. A failed or refused
  read and any other screen change nothing. Nothing outlives the command. `--detach`, `wait`
  and `result --wait` read records only and do not run it.
- `created_unix_ms` of a receipt and of an event is optional only when a record is read,
  so that a damaged record can be reported with a reason. Every writer writes it, and no
  path may publish an event without it: the completion-journal validation rejects one.
- The elapsed time is what TAB observed between two records. Do not present it as
  model time or billing time, and do not collect provider usage from a signal that the
  provider does not document as usage. Usage a query shows is what the event records
  (`usage`, or `usage_reason` with the bounded `usage_error`); never estimate or total it.
- A copy cannot authorize follow-up input. Hold and record-only completion recovery keep their
  ordinary precedence over the surface check.
- A delivery refusal (`Delivery::NotSent`) is settled by `settle_delivery_refusal_locked`
  as the receipt's failed event: TAB-owned evidence of what was not sent, with
  `provenance: "delivery_not_sent"`, the refusal text as `error`, the session's provider
  from the manifest and no provider session or turn id. It is journaled through the same
  completion machinery under the one lifecycle lock, after a pending completion is
  recovered and only for the installed claim of a session that is not closed; a failed
  journal write leaves the claim installed. Every query reads it as `failed`; the timeline
  marks it `stage: delivery_refusal` and `delivery: refused_not_sent`; reopen accepts it.
  Historical receipts without an event stay `unresolved`: never infer a refusal from
  `status.error`, never repair such a receipt, and the reopened-conversation refusal in
  `reopen.rs` still leaves one on purpose.
- An initial prompt that was not delivered can carry a version note: the provider version
  of the failing session beside that of the newest other session of the same provider that
  completed a request on the state root, when the two differ. It is a read of manifests
  and events at failure time, written to no record and added to the returned error only.
  It states the two recorded versions and never that the update caused the failure. The
  start's own error must not wait on it: the scan runs on its own thread, the caller waits
  at most 5 s and abandons a scan that has not answered, and the scan is bounded (20,000
  entries of the state root, 64 KiB a manifest, the 64 newest sessions of the provider,
  1,024 events a session, 16 MiB of events read as strict UTF-8). A spent bound, a
  manifest or event it cannot read or decode, an `events` that is not a real directory or
  an event name that is not a regular file ends it without a note, because the unread
  session could be the newest one. The same version adds nothing.
- The self-test runs in the ordinary state root by default and in a private directory
  only with `--isolated` (owner's decision, 2026-10-02): its purpose is to check the
  installed setup as it is. It closes only what it created, bounds every command it
  runs, never resends after an uncertain delivery, and never deletes a record. It
  follows `ask`'s workspace-consent rules (owner's decision, 2026-10-06): verified
  consent for the exact workspace is reused through the provider's own approval, as
  in `ask`, and without it the self-test approves no workspace trust itself. An
  explicit `--yolo` only forwards the provider's own bypass option. `--isolated`
  separates TAB's records, not a provider's trust store. Nothing else may call it.

