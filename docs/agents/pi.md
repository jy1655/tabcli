# Current Pi Boundary

- The Pi-installed extension (startup schema 3) reads only this adapter's records, never
  a core record. `pi-pending-turn.json` is its Claim: token, marker and currency guard. An
  absent, changed or invalid record gives a new prompt no correlation and a timer tick no
  abort; a run already correlated keeps its result identity, which the Report checks
  against the core Claim. A record that `read_pending_turn` rejects must be invalid to the
  extension too.
  `pi-cancel-request.json` is its cancel intent: schema 1 and the Claim's token. A link at
  a record's path, anything but a regular file or more than 4096 bytes reads as no record,
  and each record is accepted only as exactly the bytes its writer produces: the pending
  turn as TAB writes `schema`, `claim_token`, `marker` and an optional `windows_input`,
  the request as TAB writes `schema` and `claim_token` for the current Claim, the
  acceptance as the extension writes it. A member added to a TAB-written record needs a
  new startup schema, and a session of an older schema must keep getting the bytes its
  extension accepts; keep other per-turn adapter state in another record.
  `pi-launch-decision.json` is this adapter's Launch decision: the launch plan writes it
  once, before the pending turn, the extension copy and the Pi process exist, and nothing
  rewrites it. It alone decides whether a release retires Pi's records. Only a regular
  file holding exactly the bytes the plan writes is that evidence; no manifest, completion
  journal or startup record stands in for it, and a session without it retires nothing and
  never fails for it, whether it is another provider's session holding Pi-named files or a
  Pi session an earlier binary launched. The record is the same bytes in every session, so
  TAB treats whatever session directory holds it as a Pi installation: it does not tell a
  record placed there by something else from its own. A later extension schema writes
  its own record and must keep accepting the exact record of every earlier schema from 3
  on: a session whose record a release does not recognise is no longer retired.
  In a session whose releases read that record, the pending turn and the request exist
  only while the core Claim they name is installed. Every release of a Claim goes through
  `retire_and_remove_claim_locked` (`src/native/session/turn.rs`): under the lifecycle
  lock every adapter retires (`provider::retire_claim`) before the claim file is removed,
  and Pi removes the request, `pi-cancel-accepted.json` and the pending turn.
  A retirement failure keeps the Claim installed. Never remove the claim file by another
  route, and never retire outside the lifecycle lock. The extension takes no lock: a timer
  tick that has read both records can still abort its own run after retirement, and the
  acceptance it then writes names a retired Claim and grants nothing. A hook that finds no
  pending turn finishes an interrupted settlement before it returns success, because Pi
  drops its payload then. Read the pending turn under the lifecycle lock wherever a read
  error is reported as a session failure (the failure monitor).
  `cancel` records core `cancel.json` first and never takes it back, then forwards the
  request record under the same lock. A forward error keeps the intent and is completed by
  repeating `cancel` while that Request is still the active one and the session still
  supports cancel; the repeat addresses whichever Request is active when it runs.
  "Already recorded" applies only when the request record holds exactly the bytes written
  for the current Claim. Another readable entry at its path is replaced, which can fail (a
  directory there); a path that cannot be inspected, or a file of that length that cannot
  be read, is an error. A recorded intent that names another Request than the Claim's
  Receipt is an error and is never forwarded.
  A session launched before schema 3 keeps the extension it was launched with, which
  reported schema 1 or 2. Both read core `turn.claim` (the whole UTF-8 text, trimmed) as
  their Claim, and schema 2 also reads `cancel.json` as its cancel intent, read-only under
  the core read policy (owner's decision, 2026-11-16; a copy made before it follows a link
  and decodes lossily), as a declared exception to the adapter-private record boundary.
  For schema 2 the recorded intent is the delivery and nothing is forwarded; schema 1 has
  no cancel. Such a session has no launch decision record, so nothing is retired in it:
  the wrapper that launched it can be an older binary, whose failure monitor reads the
  pending turn without the lifecycle lock and reports a record that vanishes under that
  read as a session failure. Keep both core records in their current form while such a
  session can be open, and never rewrite a carried startup record to another schema.
  Do not downgrade the installed binary or `AGENT_BRIDGE_EXECUTABLE` while a Pi session
  launched by a newer binary is open: an older `cancel` refuses schema 3, and an older
  `tell` or hook into such a session is unsupported, because it releases Claims without
  retirement.
  Tests execute both extensions (the schema 2 one as a fixture) with real writer output and
  round-trip their output through Rust readers. Replace the pending-turn currency, the
  request record and the polling when Pi provides an addressed interruption endpoint for a
  running interactive session.

- Native Windows Pi input has no verified addressed first-party endpoint with per-turn
  acceptance. TAB requires the installed extension's actual schema 2 or 3 startup record
  with `input_ack_schema: 1` before one console attempt, never a version inference.
  Windows startup and the paste use Delivery's Claim.
  The extension matches the complete framed prompt's SHA-256 and UTF-8 byte length to
  Pi pending state at `before_agent_start`. Reading that Claim's pending turn again at the
  correlated `agent_start` (a schema 2 extension: core `turn.claim`) witnesses
  historical submission, without acquiring result or cancel authority. Latch one receipt
  publication attempt per claim before writing `pi-input-accepted-<claim>.json` through
  exclusive temporary creation and rename. Retirement after the witness read or a Pi
  conversation change does not invalidate that history. Retain receipts through later
  installs, rollback and close; they grant no input, result or abort authority. Sent
  requires a matching receipt within the original deadline. Read it before interpreting
  retirement or close, then re-read once; later publication can still leave Uncertain.
  Delivery counts it sent when the request's own published result released the claim
  ([turn lifecycle](../architecture.md#turn-lifecycle-and-publication)).
  Never resend text or Return. This fallback assumes no concurrent input and cannot
  distinguish a manual exact copy of the framed prompt. Keep open sessions on the same
  or a newer TAB binary, including `AGENT_BRIDGE_EXECUTABLE`: older follow-ups can
  strip the startup input capability. Replace this fallback when Pi exposes addressed
  interactive input with per-turn acceptance identity.
  A Windows Herdr terminal keeps this contract unchanged (the same framing, startup wait and
  receipt); only the attempt is Herdr's `terminal.send`, whose refusal before typing is not
  sent and whose uncertain outcome is never resent. Live evidence is in the Herdr boundary.

- A Pi pending turn is installed (the launch plan while the session is Launching, and a
  follow-up before delivery) only for the current Claim of a session that has no close
  tombstone and whose stored state is not ended; the rollback cancel removes the exact
  Claim's pending record in any state. Decided 2026-10-30 after the Claim-currency guard
  (#324) made the token-only installation visible.
- Pi v1.0.4 exposes `ctx.abort()` to an interactive extension, but no verified official
  endpoint addresses that running interactive session from outside. Cancel therefore
  reaches the official API through Pi-owned records and polling fallback. Replace the
  polling and those records when Pi provides that addressed interruption endpoint.
- A captured context resolves the runtime at call time; it does not identify a turn.
  Start the 200 ms timer at `agent_start`, invalidate its run before clearing it at
  `agent_end`, `agent_settled`, shutdown or a new run, and require both the current Claim
  and its correlated prompt before aborting. A callback of an old run stops nothing.
  The interval is not a response-time guarantee.
- Call abort at most once for a Claim. The call and the atomic publication of
  `pi-cancel-accepted.json` cannot be one operation; a failed publication never permits
  another call. Acceptance is not completion. Only the same Claim's accepted call,
  the last assistant's abort outcome at `agent_end`, and matching cancel intent permit
  a cancelled Result at settlement. Recognize `stopReason: "aborted"`, or `"error"`
  with exactly `errorMessage: "This operation was aborted"` (tool abort observed on
  Pi 1.0.4, 2026-10-11). Do not classify other errors by an abort substring. Direct Esc
  stays an ordinary failure and identifies no actor. Exit before reporting keeps the
  ordinary recovery semantics.
- The installed extension proves cancel capability with schema 2 or 3 startup readiness.
  The adapter carries that evidence to the next Claim and clears its acceptance record
  at pending-turn installation and rollback, and at Claim retirement in a session that
  has the launch decision record. Never upgrade a schema 1 session by version inference.
  Other modules do not read Pi's acceptance record.
- Retry and compaction can settle without a new aborted `agent_end`; record what Pi
  reports, not what the cancel intended. Pi returns queued messages to the editor on
  abort. TAB uses no Pi queue and deletes no editor input. Tell the user to check
  the surface before another `tell`, whose paste can combine with restored input.
- Usage comes only from the signal Pi documents as usage: the `usage` of every assistant
  message, which the extension sums over every `agent_end` of the correlated claim until
  settlement (`source: pi_extension_agent_end`, `scope: request`). Tool-result usage,
  compaction summaries and Pi's computed `cost` are excluded; `reasoning_tokens` only when
  every message reports it; `coverage: complete` only when every run's final assistant
  message stopped ordinarily. A malformed operand or sum becomes a bounded `usage_error`
  and no partial sum. Usage never changes the outcome, and the size policy drops usage
  (`usage_error: "omitted: event size"`), then the usage error itself, before it fails a
  message that fits on its own.
  The event fields are optional and omitted when absent, so an older binary reads a new
  event but drops the fields and sees a journaled completion as `Mismatched`: do not
  downgrade the installed binary or `AGENT_BRIDGE_EXECUTABLE` while a session whose turn
  this binary journaled is open; upgrading is supported. Replace the accumulation when Pi
  reports a turn's usage through an addressed first-party signal.

