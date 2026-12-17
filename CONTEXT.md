# TAB

TAB launches, observes, continues, and closes first-party CLI sessions (Codex, Claude,
Agy, Pi) inside terminal surfaces the user can see. This glossary names the concepts the code
and its documents share; `AGENTS.md` holds the decisions about them.

**TAB** is the product name. Use it in status messages, diagnostics and documentation.
The repository, Cargo package and executable are named `tabcli`. Another terminal tool
already installs an executable named `tab`. [tab-rs](https://github.com/austinjones/tab-rs#installation)

## Language

### Sessions and their records

**Session**:
One managed provider conversation in one terminal surface, identified by a session id and
owned by TAB from launch to close.
_Avoid_: child, tab, process

**Copy**:
A Session whose records show evidence of another operating system. A bound active handle
can supply that evidence through its stated terminal kind or Herdr host birth, a completed
consumption marker through its stated kind, or a bound owner record through its process identity.

**Session directory**:
The private directory that holds every record of one session.
_Avoid_: state dir, workdir

**Record**:
One durable fact about a session that TAB wrote and later reads back (status, manifest,
owner, claim, receipt, event, journal, tombstone). A record is evidence, never a cache.
TAB's own (core) records are read under one policy: a regular file reached without a link
at its path, its text strict UTF-8; anything else is unreadable, never followed or guessed.
_Avoid_: file, state file, metadata

**Reader**:
The read-only view of a session's records. A query holds a Reader and can therefore observe
and nothing else.
_Avoid_: snapshot, inspector

**Observation**:
The read-only account of one session that a Reader yields: its recorded lifecycle, the
active request and its state, its published results, and what those records imply. A query
renders its Judgments rather than deriving its own; owner, surface, and Reopen marker facts are
observed only on request, including the named Session when a marker refers to one.
_Avoid_: view, summary, status report, listing row, snapshot (an internal read, not the account)

**Judgment**:
What an Observation concludes from its Records and, on request, from the owner and surface: owner
binding, verification and liveness, the stored lifecycle verdict, the turn, Claim without Receipt, recovery required, the request index, the
residual surface, Hold, Cancel, the surface record and its presence, the unreadable parts, Reopen
marker eligibility, and the next `result` address. The Observation decides each once; every renderer
(status, doctor, inspect, wait) maps a judgment to its own vocabulary and derives none of its own.
_Avoid_: flag, check, attention, reason (renderer vocabularies)

**Public vocabulary**:
The fixed names through which public queries and self-test reports express observations and
outcomes; a name conveys evidence, never permission to act.
_Avoid_: schema, judgment, protocol

**Store**:
The read-write view of a session's records, held by a command that changes a session (ask,
tell, hook, close, repair). A Store converges unfinished work before it is used.
_Avoid_: state, repository, manager

**Adapter-private record**:
A record whose name and schema one provider or terminal adapter owns. It lives in the session
directory and is written with the Store's primitives, but no other module reads it.
A component installed inside a provider by its adapter may read that adapter's private
records, and core records only through a contract declared in its boundary file (currently
`docs/agents/pi.md`, for the Pi extension that a session launched before startup schema 3
keeps: `turn.claim`, and for schema 2 also `cancel.json`).
_Avoid_: scratch file, side file

### Turns

**Turn**:
One prompt delivered to the provider and the provider's one answer to it.
_Avoid_: message, round, exchange

**Claim**:
The exclusive right to deliver the next turn of a session. One claim exists at a time; it is
released when the turn completes, fails, or is rolled back.
_Avoid_: lock, lease, token (the token is the claim's identifier, not the claim)

**Claim retirement**:
The step every release of a Claim takes first, under the lifecycle lock: an adapter whose own
Launch decision shows that it installed a component for the session removes the private records
that would let that component treat the Claim as current or act for it, and only then is the
claim file removed. A retirement that fails keeps the Claim. Today only Pi retires anything: its
pending turn, cancel request and acceptance, in a session that has Pi's launch decision record.
A session without that record retires nothing, and other private records that name a Claim stay.
_Avoid_: cleanup, teardown

**Claim currency**:
Whether a claim still identifies the current delivery right under the caller's session-state,
close-tombstone, and expiry policies. An advisory observation does not reserve that right.
A Surface input attempt checks the Claim that Delivery holds.
_Avoid_: liveness, validity, ownership

**Request**:
The caller-facing identity of one turn (`request-…`), fixed before delivery and never reused.
_Avoid_: job, task, message id

**Request outcome**:
The caller-facing state of a Request, including whether it ends a wait, whether it succeeded,
and the refusal text when no successful Result is available.
_Avoid_: session state, delivery outcome, Result

**Receipt**:
The record that binds a request to its claim and, once published, to its result event.
_Avoid_: mapping, index entry

**Pending launch**:
A launch whose launch receipt is still `pending` for the current Claim of a Session that is
launching and that no close tombstone ends. Whether its deadline has passed is each caller's
policy: the spawn fence and the hosts judge it, the wrapper's admission does not, and the
binding wait adds its own budget.
_Avoid_: eligible launch, live launch, open launch

**Completion journal**:
The record of a provider completion that TAB accepted but has not yet published as an
event. Recovery publishes or discards it.
_Avoid_: pending result, buffer

**Result**:
The published event of a completed turn, as `result` reports it.
_Avoid_: output, response, answer

**Delivery**:
The act of putting a prompt in front of the provider. Its outcome is sent, not sent, or
uncertain; an uncertain delivery is never retried blindly.
_Avoid_: send, submit, paste (these name transports, not the act)

**Input evidence** (Agy):
What Agy's own log and transcript prove about TAB's input: the readiness gate before a
paste, its `HandleUserInput` receipt, and the marker in exactly one `USER_INPUT` step for
an argument-delivered initial turn. A tool confirmation is an observation correlated to
that input, not proof of approval or a dialog that remains open.
_Avoid_: acceptance signal, approval, delivery guarantee

**Question emission**:
Request-scoped evidence that a provider emitted a structured question, retained independently
of a Result or Close without implying a pending question or an answer.
Emissions can be incomplete, absence is unknown, and a later Follow-up creates another
Request without resolving an earlier emission.
_Avoid_: needs input, unanswered, waiting for an answer

**Question cursor**:
A caller's position in one Request's retained Question emissions, naming the last emission
already observed. It records neither an answer nor acknowledgement by the provider.
_Avoid_: answer receipt, resolution, pending question id

**Context attachment**:
The copy of a recorded Result that `--context-result` places in a later Request's prompt as
reference material, never as instructions.
_Avoid_: context injection, memory

**Compact attachment**:
A Context attachment reduced to a bounded excerpt, a visible elision and the command that
retrieves the full Result.
_Avoid_: summary (it is not summarised), truncation (the elision is declared and the whole Result stays retrievable)

**Transport**:
The provider-chosen way to deliver an initial prompt or follow-up, including the evidence
needed before input and whether a failed attempt is known not sent or uncertain.
_Avoid_: delivery (the act), channel, shared fallback

**Startup readiness**:
A provider adapter's record that its session-local extension reached its startup hook for a
Claim, and which turn capabilities that extension offers (cancel, input acknowledgement).
It is evidence for one session, carried to later Claims, and never inferred from a version.
_Avoid_: capability flag, handshake, version check

**Launch decision**:
A provider adapter's record of what it decided and configured for one launch, such as which hooks it
injected and why it left one out. Every later command reads the record, never the current settings or a
new probe. It records configuration, not evidence that the provider trusted or ran what was configured.
_Avoid_: launch mode (one record's name), setting, capability flag

**Initial prompt**:
The first turn's prompt, delivered as part of launching the session.

**Follow-up**:
Any later turn's prompt, delivered with `tell` into the running session.
_Avoid_: continuation, reply

**Framed prompt**:
The text a provider adapter delivers for a Turn: the caller's prompt, the adapter's correlation
marker and only the wording that adapter's correlation needs (Codex keeps a start header). The
frame lets the adapter's correlation recognise TAB's turn; it is never turn identity by
itself. The receipt records the Request source. Only Claude sessions launched with an older
completion hook still need a visible Source line.
_Avoid_: wrapped prompt, payload, marker (the marker is one part of the frame)

**Request source**:
The id of the managed session that TAB recorded as having issued one request, or the
external mark when the request came from outside TAB. Without that record, or when it
cannot be read, the source is unknown. It is not an authenticated identity of the caller and
not an Owner.
_Avoid_: parent, caller process

**Origin**:
The managed session recorded as having requested a session's Initial prompt. An external
Initial prompt has no managed Origin, and a session without readable initial evidence has an
Origin that cannot be determined. It is independent of a Follow-up's source and of the
conversation a Reopen resumed.
_Avoid_: parent, launcher, owner

**Origin ended**:
The observation that a managed Origin's recorded lifecycle has ended, or that the Gone of its
recorded native Owner incarnation was confirmed. It does not mean that a surface ended, that a
session was abandoned, or that anyone may close it. Only the recorded lifecycle can establish
that a copied Origin ended.
_Avoid_: orphan, abandoned, stranded

**Hold**:
The user's recorded request that a session take no further follow-up: a follow-up whose delivery
TAB has not yet allowed to start is refused until the hold is released. A hold does not stop
the current turn or direct input to the surface.
_Avoid_: pause, freeze, mute, lock (the lock is a different thing)

**Cancel**:
The user's recorded request to interrupt the current turn instead of waiting for its response.
It belongs to that turn's Request, which ends as cancelled only when the provider's own signal,
correlated to that turn, confirms interruption. Cancel does not close the session, change Hold,
or deliver a follow-up. Requested means the intent is recorded, accepted means the provider
integration handled the call, and cancelled means a correlated provider interruption was
published as a Result.
_Avoid_: stop, kill; abort and interrupt are provider API names only.

### Surfaces and ownership

**Surface**:
The terminal tab, window, pane, or console in which a session's provider runs.
_Avoid_: terminal (the application), screen

**Console client**:
The caller-side link to a managed Windows Surface. It prepares addressed requests and
interprets the console helper's replies; it does not establish authority over the Surface.
_Avoid_: console owner, input policy

**Owner**:
The TAB process that launched a session and is attested as controlling its surface.
_Avoid_: parent, launcher process

**Owner record**:
The record of a session's owner, read under one policy by every reader (no link, a regular
file, a bound size, UTF-8; anything else is unreadable) and judged by its binding: bound to the
session, unbound (a legacy record) or foreign (naming another session). For a native session Repair attests the
recorded process whatever the binding. A Copy has no local owner liveness. Only a bound record
grants control authority.
_Avoid_: owner file, native-session record

**Residual surface**:
A surface left by a failed launch whose cleanup has not been confirmed. Recording it does
not grant close authority; a closed session can still have a residual surface.
_Avoid_: orphan (absence of an owner does not prove this observation)

**Attestation**:
The proof that a recorded owner is the live process it names: its PID, birth, controlling
TTY and process groups (on Windows its process identity) match what the system reports now.
It answers in one of four ways: live, gone because the process exited, gone because its PID
now belongs to another incarnation, or unknown when the evidence cannot decide: for example the
live process could not be inspected, its live identity contradicts the record (on Windows, the
recorded creation time with another executable path), or the record carries another platform's
identity. A reused PID proves
the recorded process gone and grants no authority over its surface. A record that names only a
PID can be observed alive or gone, but never attested.
Attestation has two parts: the incarnation (PID and birth) decides whether the recorded process
is still there; the control identity (controlling TTY and process groups) is compared only for
a live matching incarnation, and its change is not a death.
_Avoid_: liveness check, validation

**Incarnation**:
One run of a process, identified by its PID and birth. A PID alone names whichever process
holds it now; only the incarnation names the process a record was written about.
_Avoid_: process (ambiguous between the PID and the run), instance

**App incarnation**:
The incarnation of a terminal application. A Terminal.app window id and tty are identities
only inside the incarnation that created them.
_Avoid_: app instance, app process

**Close**:
The explicit end of a session, committed by a closed tombstone. An eligible Copy is
closed from its records alone.
_Avoid_: kill, teardown, cleanup

**Close authority**:
What a close may do to a surface, decided from the session's records and what is observed
now: act with a live attested owner, act on the surface alone, remove a verified finished
surface by its [creation record](docs/agents/herdr.md#close-by-creation-record), end a live attested owner whose surface is proven absent, or
do nothing because the surface is proven absent. A native close that needs surface authority
keeps the handle if it cannot establish that authority.
_Avoid_: permission, ownership check

**Repair**:
Converging a session whose owner has died or whose close was interrupted to a consistent
recorded state, without resending anything.
_Avoid_: recovery (reserved for the completion journal), fix-up

**Reopen**:
Starting a new session that continues the provider conversation of a closed session. The
source remains closed; the new session has its own identity and surface.
_Avoid_: restart, unclose

**Reopen marker**:
The record in a closed source session that identifies the reopen holding or consuming it.
_Avoid_: resume lock, continuation token

**Reopen reservation**:
One attempt's exclusive hold on a closed source Session. Creating the new Session consumes
that hold; a refused launch releases it only when its provider is verified gone or never spawned.
A recorded provider process in a copied target stays unverified.
_Avoid_: provider conversation lock, resume lease

**Reopen gate**:
The named reason a Reopen or input to a reopened Session is refused, retained separately
from the explanation for that particular refusal.
_Avoid_: error code, failure phase

### Trust

**Workspace trust**:
A provider's own recorded consent to work in an exact workspace, read from a store only the
user can change.
_Avoid_: approval, permission (TAB's own permission mode is a different axis)

For inherited consent and when consent is checked, see the [Trust Store Boundary](docs/agents/trust.md).

**Launch dialog**:
The dialog a provider shows at startup, asking whether to trust the workspace. TAB answers
it at most once with a guarded key, and only for a launch whose Workspace trust consent is
verified; which screens count and what the provider's bypass option changes is each provider
adapter's own policy.
_Avoid_: trust prompt, popup, permission dialog (a tool-permission dialog is never answered)
