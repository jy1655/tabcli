# Architecture

Follow an `ask` from launch preparation to a retained result to find the module you need to change.
Public vocabulary is owned by the status renderer, `diagnostics::vocabulary`, and `self_test`, with `tests/fixtures/public_vocabulary.json` checking their agreement with Python consumers and the attention catalog.
The Rust CLI manages one provider conversation per session in a visible surface. A request crosses
these boundaries:

```text
native.rs: dispatch into session_start, which parses ask, checks inputs and prepares the
  session directory
  -> session::turn + session::requests: acquire the initial claim and write its receipt
  -> provider + terminal: prepare the CLI and bind a newly created surface
  -> session::launch::launcher: write the launch receipt, run the bootstrap in the bound surface,
     wait for the confirmed startup
  -> session::launch::wrapper (inside the surface): admit the wrapper, record the owner, take the
     adapter's complete provider command, spawn it, finalize the launch record
  -> turn_run -> delivery: the Turn run uses the adapter-declared Transport and settles delivery
     of the claimed turn
  -> provider: recognize the matching completion
  -> session::turn: write the completion journal
  -> session::turn: publish the result, update status, release the claim, remove the journal

result / inspect
  -> query: read the published result without changing records

close-session
  -> session::close: claim the surface handle for close
  -> terminal::close_authority: decide close authority over the observation seam
  -> terminal::ownership and the platform adapters: act on the owned surface
  -> session::close: settle the close records and retain the tombstones
```

A follow-up enters through `native.rs`, which dispatches into the `tell` module; `tell` parses
the command and claims the existing session before delivery.
The admission checks read Hold without taking another lock; `claim_ready` identifies follow-up
claims so the final `begin_delivery` hold gate excludes initial delivery.
After its admission checks and the provider-specific reopened-conversation refusal, `tell` hands
the claimed follow-up to `turn_run`; session-start hands it a launched, consent-completed initial
turn. Both callers keep their early report addressing. `turn_run` composes delivery settlement,
the optional Claim-addressed wait and success rendering. Follow-ups skip initial readiness and
launch gates. Preparation, optional surface checks, remaining timeout and budget precede
`begin_delivery`; no lifecycle lock is held across the transport operation. Detached commands
still await delivery settlement and skip only result waiting. Both paths use the same completion
journal and publication path. If delivery is uncertain, the claim stays held; neither a query nor
repair resends the prompt.

A record is durable evidence of an operation, not a disposable cache. Use the terms in
[CONTEXT.md](../CONTEXT.md) when reading the lifecycle code. The rules for changes live in
[AGENTS.md](../AGENTS.md).

## Module map and dependencies

- `src/main.rs` contains top-level dispatch and help; `src/native.rs` holds the native command
  table, the dispatch, session creation and the delegation prompt, and declares the native
  modules. Each command parses and runs in its own module: `ask` in `session_start`, `reopen`
  in `reopen`, and `tell`, `sessions`, `close`, `prune`, `hook`, `console_control`, `hold` and
  `cancel` in the modules of those names; `args.rs` holds the shared argument helpers and the
  explicit-workspace resolution. No test reaches another module's internals through
  `native.rs`. After their pre-checks, `tell` and session-start hand the claimed turn to
  `turn_run`. The launch protocol is two operations in `session::launch`: `launcher.rs`
  holds the start-in-surface operation and both bootstrap builders; `wrapper.rs` holds the
  native-session wrapper with its admission and provision steps (including its re-check of the
  recorded executable's version) and the fd handoff consumer; `mod.rs` keeps the launch
  records and their rules (receipt, phases, failure handoff, repair, wait, spawn, finalize);
  the launcher's wait reads time through the `Clock` and the surface through a presence port.
  `pending.rs` holds the one Pending launch judgment that every launch admission check uses
  (the binding waits, the launch hosts, the wrapper's admission and the spawn fence),
  and reads the bound surface of a Session for the hosts. It takes no lock: each caller reads
  the receipt first, keeps its own locks, deadline policy and error text, and the judgment
  reads in one order (status, close tombstone, the receipt's Claim, phase and deadline, then
  the current Claim). `host.rs` owns the launch-owned host record (`launch-host.json`): its
  decoder (whose `terminal` is a `TerminalKind` that uses the launch host) and identity
  judgment, which the timeline and doctor share, and the forward-only, lock-held writers
  through which the macOS launch host records its stages and failure, with the check that the
  admitted host incarnation may still act for the pending launch. A bound Linux or Windows
  Herdr host can write a failure for its input flush or shell start. The write checks the same
  pending Claim and exact Surface under the lock and preserves any existing host record.
  It also owns what the
  renderers share about the record: the words of its stages and failure reasons, the one
  responsibility class of each reason (startup files, deadline, surface identity or TAB's
  host step), which status.error and doctor's action each map to their own words, the
  capture timeout's detail, and the record fields that the timeline and doctor both show
  (each places `updated_unix_ms` itself). Doctor judges the record once, in its Observation,
  and takes the probe's terminal from that judgment.
- `src/native/provider_installation.rs` observes the installed provider CLI: resolving its
  executable from absolute `PATH` entries, the validity test (an absolute path to a regular,
  executable file), the version text of a `--version` probe, and the support verdict against
  the adapter's minimum (supported, too old, unrecognized). Each caller runs the probe with its own executor and keeps its own
  vocabulary: the `ask`/`reopen` preflight (bounded by the start deadline) and the wrapper's
  re-check refuse through `check_provider_version_until`, a version below the minimum as
  `Unsupported`; `doctor` runs `process_env::probe` and reports rows, except the version that
  decides a version-dependent Surface choice inside hc, which it reads with the launch's own
  command and reading (`read_installed_version`) under its diagnostic limits
  (`process_env::probe_output`). The wrapper's re-check
  is bounded by the launch record's deadline plus a short grace, so that the launcher's
  deadline settles the launch first, through the preflight's executor, which ends only the
  probe's direct child at that bound (a runtime under a shim script can outlive it); a
  session without a launch record keeps an unbounded re-check.
- `src/native/process_identity.rs` classifies process evidence as Live (Incarnation or PID-only
  compatibility), Gone (Exited or Reused), or Unknown. It performs no OS or record reads;
  platform adapters own absence and identity observations. A reused incarnation grants no
  Surface authority.
  Terminal adapters, Reopen provider observations, and the Claude registry use
  `process_identity::classify` for incarnation comparison; messages and authority remain
  adapter-owned.
- `src/native/process_env.rs` owns child environment policy and deadline-bounded command execution;
  provider-specific execution remains in its adapter. Provider commands (launches, version and
  doctor probes, messengers and the Codex queue) apply only their adapter's removal list. An
  adapter may select another adapter's owned list by reference, never by copy: Claude, Agy and
  Pi select the Codex caller markers, and Claude adds them to its own. Codex, Agy and Pi also
  select Claude's caller-identity subset, which excludes its four execution hints; Codex's
  queue uses the same selection as its probes and launches. Claude's own list and diagnostic
  stay unchanged. Non-provider children on
  macOS and Windows remove the union of adapter caller-session markers and TAB's four session
  variables; helpers and the bootstrap explicitly supply the context each child needs.
  Windows Terminal and both console roots use the same filtered environment block.
- `src/native/delivery.rs` consumes one Claim and owns readiness, injected reopen gates,
  prompt-file framing, surface ownership verification, remaining timeout and send-budget
  checks, begin/send/settlement, and initial-prompt cleanup. Provider adapters explicitly
  declare initial and follow-up Transport values with `facts`, `prepare`, `send`, and
  `discard_prepared`. Only known NotSent discards preparation; Uncertain retains the Claim.
  `LaunchArgument` settles Sent without reading the prompt or repeating wrapper work.
  The terminal module owns the Windows submit-delay budget; Transport facts supply the count
  and provider-selected console newline encoding. The console helper resolves both from
  the verified session's provider; its CLI carries the session identity and prompt file name.
  The surface-ownership timeout, remaining-timeout and paste-framing helpers
  (`verify_terminal_surface_ownership_until`, `remaining_turn_timeout`, `terminal_input_bytes`)
  live here now; `tell`'s pre-check imports the first two.
- `src/native/turn_run.rs` runs one Turn from a held Claim to its Result for `ask`, `tell` and
  `reopen`: it repeats the report address idempotently, composes delivery settlement through
  `delivery::deliver`, the optional Claim-addressed `turn::wait`, and success rendering.
  `run_initial` takes the initial `Transport` selected by `provider::admit_surface` so initial
  delivery cannot diverge from surface admission; `run_follow_up` takes the adapter's follow-up
  `Transport`. `emit_session_result_with` lives there. The caller's delivery-error hook is called
  exactly once for a Delivery failure; wait and emission errors never reach it. `run_with` takes
  the Transport and the `Checks` so the tail is tested at its own interface with the shared fake
  Transport.
- `src/native/turn_report.rs` keeps `TurnReport`: address-aware failure finishing. Callers call
  `TurnReport::finish` outside the Turn run, with their own extra fields.
- `src/native/session_start.rs` owns the original start deadline and the Initial prompt
  operation for an already prepared Session. Fresh and Reopen resolution and creation finish
  before that operation; their explicit `InitialSource` implementations supply result fields,
  holder gates, and phase-specific failure handling. Consent failure remains separate from
  launcher and Delivery failures. Launch failure publication and Claim retirement use the
  same lifecycle lock. A refused Reopen keeps its source marker until the launch records
  and, where needed, process verification establish that the launch cannot still hold the
  conversation. The launchable-spec resolution that `ask` and `reopen`
  share lives here. It admits the selected surface through `provider::admit_surface` before probing (refusing
  unconditionally unsupported platform/surface pairs) and again with the probed version right
  after the provider version probe (refusing surface-specific version requirements before title,
  consent, session, or terminal creation) and carries the admitted initial `Transport` into
  `Start::run` and `turn_run::run_initial`. The surface it admits comes from one entry,
  `choose_launch_surface`, which creates nothing and is the same on every OS: the requested
  terminal, else the caller's environment (`terminal::select_for`: inside hc Herdr, with the
  platform's own choice as its fallback). An automatic Herdr choice gets the caller check
  (`terminal::admit_selection`) there, where 0.4.49 ran it, and its outcome
  (`CallerCheck`) goes with the selection. `resolve_at` decides that choice with the provider and
  its probed version (`admit_choice`): Herdr where admitted, its fallback otherwise, while an
  explicit choice is refused; a Herdr choice whose check failed is refused. Reopen requires
  representable launch paths before recovering an interrupted child launch. Workspace consent
  can create the state root before Session creation, under the same root privacy rule. An
  expired request is refused at the first deadline check it reaches.
  `doctor` reports the same decision without the caller check (`automatic_surface` and
  `choose_before_probe`), deciding a version-dependent choice with the launch's own probe
  (`read_installed_version`). The common option
  validation they share lives in `args.rs`, and `tell` parses through the same option helper
  with the follow-up option set.
- `src/native/reopen.rs` owns Reopen resolution, provenance, and the initial operation's
  integration with `reopen/reservation.rs`, which owns source reservations, launch refusals,
  and their settlement, including read-only marker diagnostics. Session owns the refusal record
  shape. Reopen creates the new Session and records its provenance before finalizing the source
  marker. The resulting `ReopenAttempt` owns settlement after the Initial prompt operation,
  including failures before a Request address exists. Launch and delivery keep their existing
  holder-check timing; provider adapters supply the holder evidence.
  `Reservation::claim` rechecks the closed source under its lock, and consuming `finalize`
  leaves its marker in place; an unfinalized Drop releases only its own marker. Settlement
  preserves the durable refusal re-read and checks provider-process evidence before release.
  `reopen/gate.rs` owns typed `ReopenGate` reasons, their unchanged JSON spellings and
  recognition through error context. `reopen/reservation/marker.rs` observes the marker,
  its named Session and refused-launch cleanup once,
  then maps that Judgment to command eligibility or doctor diagnostics. Only these callers
  request the cross-session observation. The command repeats it under the source lock before
  replacing a stale marker; doctor never acquires mutation authority.
- `src/providers/` defines the CLI identities, minimum versions, and model, effort, and bypass
  argument mappings. The native adapters call these mappings when they build their complete
  command; shared launch code no longer does.
- `src/native/provider/` owns each provider's launch and resume plans, trust interpretation,
  transports, completion correlation, hooks, diagnostics, and adapter-private records. Each
  adapter owns its provider home, resolved from the environment snapshot: the trust store, and
  for Claude the session registry, for Agy the brain root, for Codex the memories directory. Each
  adapter's launch and resume plan is the complete provider command (the policy flags in the fixed
  order, the adapter's own arguments, the Initial prompt's place), the environment removals, the
  initial-prompt disposition the wrapper applies after the spawn, and an unstarted completion
  watcher the wrapper starts and stops; `provider/mod.rs` holds only provider-neutral contracts.
  `provider/question_retention.rs` implements the retention rules that every adapter's record of
  Question emissions keeps ([Codex boundary](agents/codex.md)); each adapter keeps its record's
  name, schema and floor, its detection and id order, how reports merge into the record, and the
  lock it checks before a write.
  Claude's cross-session messenger (the initial and follow-up Transport on all supported platforms, and
  the `message-guard` and `message-receipt` controls) is its own module under `claude/`, built
  per send from a clock and a retry policy so that its timeout and retry tests inject both; the
  messenger keeps its per-request protocol, executed-input proof and retry evidence. Claude's
  Turn identity, legacy/native pending records and Stop correlation live in `claude/turn.rs`,
  and trust reads with the injected
  Git scope check live in `claude/trust.rs`; the adapter keeps launch, resume, the hook router,
  Reopen and doctor.
  Claude's native completion adapter owns the immutable exact-frame binding, the unmarked
  bound-answer candidate and the selected marked continuation. New macOS, Linux, and Windows launches
  select native completion from the recorded stable version, load the session-local module,
  and await its actual readiness before messaging. No initial prompt travels in argv.
  The two official turn ids stay private; core publication retains the TAB correlation id.
  Candidate and selection writes
  use the lifecycle lock; core Report rechecks the claim at publication. `inspect` asks the
  adapter for a read-only candidate observation under its existing reader lock, without
  reconstructing missing records or changing completion. The provider's turn-final event does
  not prove request finality or parentage; see the explicit marker fallback in [Providers](providers.md).
  Codex decides surface admission, the Herdr 0.169.0 stable version floor, `--no-daemon`, and
  its initial-prompt route in one decision in `codex/mod.rs`, shared by `surface_support`
  (returning the initial `Transport` before creation) and `prepare_launch` (from the recorded
  surface and version).
  Codex's bound turn Records and guarded hook operations live in `codex/turn.rs`;
  settlement remains in `codex/transcript.rs`; the framed-prompt grammar (the frame, its
  recognition and the marker line) lives in `codex/correlation.rs`. Codex's two launch
  decisions (lifecycle hooks and question notice: their names, schema and writers, and the one
  bounded, strict reader that answers absent, unreadable or present) live in
  `codex/launch_decision.rs`; `codex/hooks.rs` decides and writes them through it.
  Pi's Windows input operation owns its receipt-first polling and final retirement recheck.
  Its internal runtime supplies console dispatch, Record observations and the existing Clock;
  tests substitute that runtime while retaining the real Record readers and delivery settlement.
  Pi's startup-readiness record (its reader, validity floor and carry-forward) lives in
  `pi/startup_ready.rs`.
  Claude's completion records live in `claude/completion/records.rs`: the completion and
  question modes recorded at launch, the module's readiness and its latest rejection, and each
  Claim's binding, candidate, selected continuation and retained questions. It owns their names,
  schemas and writers, the validity floor each must meet and the answers read from them;
  `claude/completion.rs` and `claude/completion/questions.rs` keep the decisions and add each
  caller's own condition on top of a floor (the pending correlation id of a binding, the
  incoming or bound turn of a selected continuation). The read policies differ on purpose: the
  live read takes the whole file through lossy UTF-8, inspection requires a candidate's binding
  and reads it as strict UTF-8, the question record is read within 64 KiB of strict UTF-8, and
  doctor's read takes at most 16 KiB of strict UTF-8.
  It uses the session seam and terminal operations. Keep provider schemas and transport selection
  in `src/native/provider/<provider>/` (or a single `<provider>.rs` file), not in shared
  orchestration.
- `src/native/console_control.rs` owns the Windows helper's argv, payload, reply, and failure
  protocol; its private client owns process invocation, private payload lifetime, and asynchronous
  window lookup. `Client<H: HelperProcess>` owns the dependency for send, text-only send, screen,
  guarded dialog/submit, and close. Production constructs it with `installed()`; each test gives
  its client its own helper, with no thread-local selection inside the process adapter.
  Codex's Windows paste holds one client across its text, screen and submit operations; its
  portable recognizer/protocol tests still run on every platform. `WindowLookup` retains its
  separate asynchronous child, polling and Drop cleanup.
  Command parsing builds an opaque `ConsoleControlRequest`; after session and
  surface verification, provider facts resolve it to an action for the Windows executor. The
  in-process test adapter uses the same decoder, provider resolution, and reply interpretation.
- `src/native/terminal/` selects and implements platform-specific surfaces, input, observation,
  and close. Windows retains console attachment, Win32 effects, and lifecycle-locked input dispatch.
  The eight Windows surface operations (open, send, screen, guarded key, verify, close,
  presence and launch probe) resolve their adapter through one lookup (`windows/dispatch.rs`), as the shared
  POSIX dispatch does on macOS and Linux: the Herdr adapter, or `ManagedConsole` in
  `windows/mod.rs` for a managed console (see [Stored terminal handles](terminals.md#stored-terminal-handles)); screen and guarded key first answer with the kind's
  declared refusal. That module is compiled into every test build, so a test builds the lookup
  over recording adapters on every target.
  Its `close_authority` module owns the observation seam (the Records read when the decision
  asks, and the OS and surface observations), the decision and the dispatch, with a production
  adapter and an in-memory test adapter; `ownership` keeps the owner record types with the
  rules that judge an owner record (its binding to an expected Session as bound, unbound or
  foreign; the five-field control record of the ownership proof and close authority; and
  attestation's narrower rule, which compares control when any of the TTY device and the two
  process groups is recorded), control proof and the owner stop, and the platform
  adapters keep the surface close. Each reader maps the rules' answers itself.
  The owner stop (`stop_attested_owner`) is one sequence for the owner teardown and for every
  kind's close with a live owner: the close budget, the ownership proof, the shell check after
  it, the kind's record of the owner, the budget, the intent and the stop. Terminal.app and
  Warp observe the shell again after the proof; only the teardown attests the owner again
  after its intent. A kind supplies the surface TTY its proof compares, what it records about
  the owner before the intent (Terminal.app: a missing App incarnation) and what it stops
  (Terminal.app: SIGTERM to the owner's group and SIGKILL to the shell's; Warp: the owner's
  foreground group; WezTerm: nothing); iTerm2 and Ghostty record no intent.
  The macOS owner wrapper reads the record and calls the same ordered verifier as portable tests;
  live-process and TTY observations are lazy so that an earlier refusal prevents later OS reads.
  `session::owner` owns the one observation of the Owner record and
  attestation. The Terminal.app adapter owns app incarnation. Process reuse alone never
  supplies control proof or ordinary dead-owner Surface authority.
  Each terminal kind is registered once: its portable `facts.rs` declares its surface facts,
  host command, whether its launch runs the launch host, owner survival, close-evidence choice, refusal
  messages for screen reads and guarded dialog input, how its bound host admits the Session
  directory (the account the host runs as, and whether it is given the directory as text) and,
  where used, its binding facts. The shared lookups (`facts`, `close_evidence`, `host`,
  `bound_host`, the command table) read that registration.
  Command parsing and historical `launch-host.json` reads use the portable launch-host form.
  The local handoff uses bash for Linux Herdr, PowerShell for Windows Herdr, and shell
  environment capture for iTerm2, WezTerm and macOS Herdr. The installed
  macOS dispatch is a value built from each adapter's injectable dependency (the AppleScript
  automation, the Ghostty and Warp runners, the WezTerm host); a test builds one with a
  recording automation or a fake runner. The shared macOS operations refuse an operation the kind declares unsupported from
  its facts before any adapter is reached, so an adapter implements only what its kind
  supports. Shared `open_with` preserves binding and cleanup order; Warp owns its open flow.
  `applescript` owns execution and common response vocabulary, while each adapter owns its
  screen and presence scripts.
  `terminal/bound_host.rs` admits a bound host's directory in one order (absolute path,
  session-id file name, existing real directory, private to the current user). Before any
  Surface exists, the launcher reproduces that verdict for a host this platform runs, as far as
  it can establish the host's account and on the text the host is given
  (`refuse_before_launch`: tmux as this process; the macOS applications, and Herdr before its
  core is reached, without an account), and the Herdr adapter for the core's account on the
  connection that sends `terminal.run` (`refuse_before_core_launch`). It refuses only what it
  read; a read that fails other than by absence leaves the directory to the host. A refusal
  (`DirectoryRefusal`) uses the early directory-refusal decision.
  The launcher's wait probes its surface through the adapter's `launch_surface` (by default
  its presence): a Herdr terminal its core reports finished before startup fails the launch
  through the settlement the deadline uses. Both are early
  decisions under the bar in `docs/agents/herdr.md`: facts about this launch's own records,
  read under the existing lifecycle lock before the deadline, or nothing is decided. It owns
  the
  registered launch-host dispatch, the shared binding wait, startup input flush and refusal
  log. Direct handoffs recheck the pending Claim and exact binding under the lifecycle lock
  before flushing input. The Windows Terminal tab host uses its own offer protocol.
  An ordinary open error without a retained surface waits for the lifecycle lock within the
  launch budget, with a final attempt even at or after the deadline. Settlement requires the
  current Claim and launch receipt to match the launcher's expected Claim. With Launching status,
  a Pending receipt records the open error and releases the Claim, and a Spawning receipt records
  delivery uncertainty and retains the Claim. The failed status and best-effort launch log carry
  the same reason, including the no-handle/no-prompt suffix only for a Pending receipt without
  a bound or closing handle. An already Failed status with a Pending receipt releases its Claim
  without replacing the reason or appending a log line. If there is nothing to settle, a caller
  whose Claim remains gets a retention diagnostic and, for a receipt past Pending, a warning
  against resending. A different current Claim leaves the original error alone. A lock still
  held at the deadline adds a lock-timeout diagnostic and reports retention if the Claim is
  still seen.
  Shared macOS procedures run close re-probes with adapter-owned actions, budgets and
  inspection-error policies.
  Each adapter owns the rule by which a binding names its host. Terminal.app passes its rule to
  the shared check; iTerm2 (its `ITERM_SESSION_ID` session) and WezTerm (its pane and GUI
  socket) apply theirs in the adapter, where both the legacy host and the launch host use it.
  The macOS command form for iTerm2, WezTerm and Herdr runs
  `terminal/macos/launch_host.rs` as the surface program (#376): it admits itself into the
  launch-owned host record, prepares the shell environment without a terminal while it waits
  for the binding, recognizes its surface by the check the kind registers, and then replaces
  itself with the non-startup shell on the bound terminal. It reads core records only through
  `session::launch` (the receipt, the host record and its writers, and the bound surface).
  `run` performs the OS acts (identity, the capture thread, the input flush and the exec);
  the wait between them decides on the crate's `Clock` and two ports, the capture result and
  the binding observation, whether the host keeps waiting, refuses or hands off.
  `terminal/macos/shell_environment.rs` owns that preparation: the zsh login and interactive
  startup run once without a terminal under a supervisor that owns its cleanup, bounded by the
  launch receipt, returning counts and the environment, never startup output. The capture
  decides its budget when it starts and returns it with either outcome; the host records that
  enforced budget with the next stage or the capture's failure, and doctor's probe reports it.
  The launch receipt gives the wall-clock half of its deadline's conversion to the monotonic
  clock once (`launch::Record::remaining`); the host, the binding wait and the wrapper's
  re-check each read the monotonic clock in their own order around it (the wait and the
  re-check after the wall clock, so that a pause between the readings only lengthens their
  deadline) and keep their own cap and grace. The host and the binding wait saturate
  (`launch::saturating_deadline`); the re-check has no bound when the time does not fit.
  Ghostty's frame host lives in `terminal/macos/ghostty/host.rs`. It proves the bound PTY, carries
  the session directory only after binding, and discards startup input. Ghostty 1.4.0 adds a
  scripted `tty` property, which this adapter does not yet consume; replacing the frame must
  also preserve the launch ordering and input protection, not just identify the PTY.
  Terminal.app's app incarnation (its capture from the shell's ancestry, and the liveness and
  uniqueness recheck in one order around each close transaction and another around an absence
  observation) lives in `terminal/macos/apple_terminal/incarnation.rs`.
  iTerm2 and Terminal.app carry an internal Automation dependency. Osascript owns execution,
  deadlines and delivery-failure classification; scripts, arguments, ordering and close
  authority remain adapter-owned. Tests inject recording or script-executing Automation
  implementations through the dispatch they build. The Windows submit budget and the macOS
  terminal selection live in portable children of their platform modules (`windows/budget.rs`,
  `macos/selection.rs`), compiled and tested on every target, and so does the capture's budget
  rule (`macos/shell_environment/budget.rs`: what the deadline leaves after the handoff and
  cleanup reserves, at most 10 s), whose limit doctor reads on every platform.
- `src/native/terminal/linux/mod.rs` owns Linux surface dispatch. `linux/process.rs` reads
  procfs owner identity (boot id and start ticks, process group, session, controlling TTY,
  and foreground group); a zombie retains its incarnation until reaped. `linux/pidfd.rs`
  verifies process incarnations for observation and signalling. `linux/tmux.rs` owns the
  per-session server, socket, pane binding, input, screen capture, and close;
  `linux/tmux/facts.rs` registers its capabilities and guarded-dialog refusal. The shared
  POSIX seam is `terminal/posix.rs`, `terminal/posix_ownership.rs`, `terminal/bound_host.rs`,
  and `terminal/process.rs`; Linux transport remains in its adapter.
- `src/native/session/` owns durable record schemas, record access, and durability.
  `schema` defines the shared manifest, event, provider-process, reopen-marker and reopen-refusal records and
  their constants; `primitives` owns session environment names, identity validation, time
  helpers, and the one listing of a session's `events` directory. That listing refuses a link,
  a junction or a non-directory at `events` rather than following it or listing it as empty,
  lists a missing directory as empty, and takes the caller's `EventListing` policy: the
  general listing passes over entries that are not regular event files, while the bounded one
  gives no answer past its entry bound and refuses an event-named entry that is not a regular
  file. `close::budget` owns the close deadline scope and its optional test clock. `requests`
  binds public requests to claims and events; `turn` owns delivery settlement, completion and
  recovery; `close` owns
  close-record transitions and dead-owner repair; `launch` coordinates spawn, cancellation,
  and the full macOS binding wait, and holds the two launch operations: `launcher` starts a
  created session in a surface and `wrapper` runs the native-session command inside it.
  Terminal adapters supply surface identity checks and declare binding diagnostics and wait
  budgets.
  `enumerate` owns lazy state-root entry traversal and exact workspace/provider scope matching.
  It returns root-open errors separately from typed entry and file-type faults; callers retain
  their error policies and validation order. `sessions` repairs and `prune-sessions` deletes in
  encounter order; `status` and `search` collect ids and sort before observation.
  `state` owns the serialized status and its writes: `Store::update_status` applies
  permitted transitions and generations, while `Store::record_residual_surface` amends
  diagnostics without changing lifecycle fields. Both preserve closed tombstones.
- Within `src/native/session/`, start with `record.rs`: one decoder per JSON core Record
  (manifest, status and the closed tombstone, completion journal, launch record, Receipt), the
  byte-source seam and the Snapshot assembly, with three adapters: the live source (the shared
  lifecycle lock and the before/after check of the four state files), the timeline's cached
  source (read once, strict, bounded, whole-map recheck) and Origin's budgeted source
  (per-record cap, byte and time allowance, selective reads, no Snapshot). Every other reader
  of those Records (the lifecycle paths, reopen provenance, the Claude projection) calls the
  same decoders while keeping its own missing-record policy and error context. The auxiliary
  reopen-marker, reopen-refusal and provider-process shape decoders, and the Owner record's,
  also live here, preserving their historical serde policy; the Snapshot timestamp rule is not
  added to those records.
  Reopen still judges refusal validity and release authority after decoding. Then
  `core_record.rs` for the core read policy every core Record is read through, `reads.rs`
  for event reads, read budgets and the bounded regular-file read, `primitives.rs` for the
  policy's one regular-file read, filesystem durability and private-record permissions, and
  `owner.rs` for the Owner record.
  `owner.rs` owns its one observation, shaped like `launch::host::observe`/`judge`: `read`
  yields the record's bytes under one policy (no link at the final component, a regular file,
  at most 128 KiB, strict UTF-8; any violation is unreadable), `judge` decodes them and judges
  their binding to the Session (bound, unbound or foreign), and attestation is made on request.
  On native sessions Repair, launch repair and prune attest the recorded process whatever the binding.
  An active handle bound to the session can identify a copy by a stated unsupported kind or
  another platform's Herdr host birth. A completed consumption marker with a stated unsupported
  kind or a bound owner with another platform's recorded identity can also identify a copy.
  A claimed handle, an implicit kind and a marker with repeated `consumed` or `terminal` fields
  supply no copy evidence. Once an explicit close consumes a Herdr handle whose birth was the
  only evidence of a copy, the remaining records are indistinguishable from a local session's.
  The close authority and surface-ownership probe require a bound owner for owner control.
  Origin uses the same owner decoder within its 128 KiB read bound.
  Every consumer relies on the copy's records alone for process and surface liveness.
  `terminal::foreign::OwnerEvidence` reads the Owner record with the records that can show a
  copy; the Observation, the `wait` poll, prune and the standalone launch repair read it there,
  and none of them attests a copy's recorded process.
  Owner attestation separates incarnation birth from recorded TTY/process-group control,
  preserves inspection errors, and projects the
  public OwnerObservation. It takes only an owner value and OS observations, never a Store
  or session lock. Caller policy for prune, repair, wait and exact close-intent resumption
  remains in session; control proof and the close authority table remain in terminal.
  R1 removes duplicated execution lookups, not the type dependency on terminal::ownership.
- `src/native/session/origin.rs` owns Origin observation. It selects a session's Origin only
  from the receipt of the claim its launch record names (from a read Snapshot or by a bounded
  direct read), and judges whether that one Origin, in the same state root, ended: a valid close
  tombstone first, then a recorded `closed`, `failed` or `exited` status, then
  `attest_owner(owner).process` for a bound owner of a native Origin, never the projected
  liveness bools. A copied Origin at this point has unknown owner liveness. The owner
  record is read within the Owner record's own 128 KiB bound inside the observation budget. A missing
  Origin directory is undecided, not ended. It reads through `CoreRecordReader`'s bounded strict
  regular-file reads within a `ReadBudget`, without opening a Store, taking a lock, repairing,
  recovering or writing. With no close tombstone, stability requires its continued absence,
  unchanged status, and unchanged owner bytes or absence when used. Only a copy verdict also
  rechecks the readable active-handle and consumption-marker slots, including their absence.
  It renders the public `origin` and `origin_observation` fields once for `status`, `sessions`, `inspect` and `doctor`,
  and owns the bounded started-from scan that `close-session` reports after a successful close,
  with the re-verification of each listed session that `--with-started-from` runs before its
  close.
  The scan enumerates lazily and reads per session only the manifest, tombstone, status, launch
  record and one receipt; it never closes or repairs another session and never fails the close.
- `src/native/query.rs` and `query/timeline.rs` own command-specific observations and fields for
  read-only inspection, result, search, and timeline output using the session readers and common
  publication rules. Queries get a `Reader`,
  not a `Store`. To expose an adapter-private fact, add an observation to that adapter's interface;
  do not read its private record from the query or call repair.
  `query/request.rs` owns the Request observation, which precedes JSON rendering.
  It owns the Request outcome vocabulary: terminality, success, refusal text, and public
  `request_state` names.
  `with_owner` is the only adjustment of that observation, and only `wait` applies it.
  `query/search.rs` owns search with its budgets.
  Context attachment resolution uses the same
  observation and requires strict event decoding, an exact event name, and verifiable provenance;
  it does not reconstruct Request meaning from command JSON. Compact rendering in `context.rs`
  is deterministic over the resolved message and the retained question emissions, read under
  the same Snapshot, and its mode and counts are recorded on the receipt. Timeline retains its cached strict
  reads, and search retains its cumulative byte budget.
  Codex lifecycle diagnostics read the typed Request state and event identity, release the
  Snapshot's shared lock, then perform their existing strict event reread for provenance.
  `query::observation::PartialObservation` owns doctor's fallback when no Snapshot can be read:
  Cancel and Hold retain separate lock attempts and failure scopes, with the best-effort manifest
  read after both. Rendering partial evidence does not repair it or grant control authority.
  Inspect, doctor, and `status` render one Observation per session from these readers and publication rules.
  Stored lifecycle, owner verification, and elapsed-time reasons (including unreadable Results) are judged before rendering.
  Status carries owned active/latest summaries and the selected question focus to its renderer,
  without intermediate JSON or retained Result bodies. Missing and unreadable Results remain
  distinct observations, and the lifecycle lock is released before owner observation and rendering.
  Owner process observations and surface probes are added on request, while `sessions` keeps
  its own lock-free listing after its optional repair. The Observation's judgments live in
  `query/observation/judgment.rs` as pure functions over the Records, with the owner attestation
  and the surface probe made on request and memoized per Observation; `wait` makes a fresh owner
  judgment per poll, `inspect`'s renderer is `query/inspect.rs`, and no renderer (status, doctor,
  inspect, wait) derives a rule of its own. All four add the Origin fields through the
  session origin reader; that reading stays observation-only even in the repairing `sessions`. Its `results` counts event paths admitted
  by the publication predicate used by status and result. `Reader::published_result_count`
  reads receipts and claim/journal evidence with a before/after consistency check, without
  locking, retrying, or decoding ordinary event bodies. The journal event comparison uses the
  existing 64 MiB bound (plus one byte to detect growth). Receipt indexing is read twice for
  consistency; a count read failure keeps the row with `results: 0`.
- `src/native/envelope.rs` owns shared envelope defaults, conditional parse-error JSON emission,
  and pretty JSON output. Commands retain their fields, override order, plain-text rendering,
  and error propagation. The module performs no session reads or writes.
  The schema-less success output of `prune-sessions` and `close-session`, and the reports of
  `doctor`, `consent`, and `self_test`, retain their separate formats. The `sessions` array and
  `settings` output are also separate and are not wrapped in an envelope.
- `src/native/doctor.rs` combines read-only shared observations with provider diagnostics and
  optional bounded probes. `assemble_checks` performs its record reads and probes in one fixed
  order; `doctor/installation.rs` computes the provider executable, version and workspace rows
  from what it observed; `doctor/shell_startup.rs` reports the launch host's recorded stage
  and, with `--probe`, an opt-in run of the shell environment preparation, neither of which
  writes anything or shows startup output or an environment value. The diagnostic vocabulary (`Check`, `Availability`, `Context`,
  `ResultTimeoutDiagnostic`) lives in `src/native/diagnostics.rs`; provider adapters and the
  Reopen marker observation depend on it rather than on the command. `process_env` owns `probe`
  and the shared bounded executor, including optional output limits, process-tree containment,
  and probe scratch working directories. Providers choose which observation can explain a result
  timeout;
  `diagnostics` assembles that read and `self_test` bounds its execution. A diagnostic report is not
  proof of successful delivery. The report states its scope using the check inputs and existing
  observations.
- `src/native/self_test.rs` runs the explicit public self-test through bounded commands, checks
  initial and follow-up results, and closes only its own sessions. It uses the ordinary state
  root unless isolation is requested; it is not called implicitly by another command.
- `src/native/consent.rs` preserves the public consent path and exposes the [workspace consent rules](agents/trust.md):
  `consent/store.rs` owns the exact-workspace trust-store reader used by provider adapters;
  `consent/record.rs` owns TAB's consent Record and command and the interpretation and
  transitions of the Record's `applied` field;
  `consent/authority.rs` answers the consent question for trust-dependent acts;
  `consent/worktree.rs` verifies linked worktree registration; `consent/launch_dialog.rs` owns
  a launch's workspace dialog step in one entry, from the decision whether to wait for the
  dialog at all to the one guarded response, through its `DialogSurface` seam (which also
  answers whether the surface takes a guarded key) and each provider adapter's launch-dialog
  policy: an adapter states that it does not answer the dialog, or builds the policy for one
  launch from that launch's facts (session directory, workspace, bypass), which answers the key
  for a screen, the provider's start report under bypass and its deadline diagnostic, and the
  settle time (an adapter's applied marker is a separate fact), and states what it records from
  those facts before the provider is spawned (the wrapper asks for this under the lifecycle lock
  after the spawn fence, for a fresh launch and a reopen); and `consent/wait.rs` owns the one
  trust wait. Consent snapshots the caller's environment once per boundary and asks each
  adapter for a workspace's trust against the adapter's own home, or the recorded source store
  for a recheck, and asks the target adapter whether its own rules let consent stand for a
  folder; it knows no provider path and no rule of one provider. Provider stores are still read
  through consent's store reader and never written by TAB. The wait checks the ended-session rule
  first and serves the Codex paste gate and the Agy delivery gate with their own readiness and
  messages.
  The Session consent observation exposes known consent states and preserves raw diagnostic JSON,
  including unrecognized applied values. Unknown or damaged diagnostic records are not authorization; the
  strict consent record and current-source revalidation remain separate. Doctor retains its
  later normal-path consent reread.
- `src/native/settings.rs` owns user preferences for surface creation, one launch admission
  preference, `codex-memory-workspace`, and the provider launch choices `codex-lifecycle-hooks`,
  `claude-question-deflection` and `codex-question-notice`. A preference cannot grant or remove
  close authority over an existing session or surface.
- `src/native/session_start/admission.rs` applies that admission preference to a resolved
  workspace for `ask`, `reopen`, and `self-test`, before any session record, consent record,
  provider check, or surface exists. It reads the caller's environment through the same
  `Environment` snapshot as workspace trust; the protected `memories` location is declared by the
  Codex adapter, and no other adapter takes part. A refusal writes nothing.

## Session lifecycle

Codex's `launch/lexical.rs` holds its pinned screen labels, numbered-label decoding and
confirmation-hint lexemes. Initial readiness, legacy submission and addressed draft
acceptance retain separate predicates. In particular, a hook-review label anywhere vetoes
injected readiness, while the same unnumbered words inside an addressed draft are content.
The paste module owns the span, footer, overlay and rendered-cardinality policies.

A launch creates a private session directory, records its manifest and initial request, and binds
one newly created surface. The wrapper records its owner and provider spawn evidence. Depending
on the provider, initial delivery is a launch argument or occurs after readiness in the running
surface. A created surface does not prove spawn or delivery: the wrapper can fail before it starts
the provider.

The serialized state strings and permitted changes are:

| From | To (in addition to writing the same state again) |
| --- | --- |
| `launching` | `running`, `awaiting-initial-input`, `failed`, `closed` |
| `running` | `ready`, `exited`, `failed`, `closed` |
| `awaiting-initial-input` | `working`, `exited`, `failed`, `closed` |
| `ready` | `claimed`, `exited`, `failed`, `closed` |
| `claimed` | `working`, `ready`, `exited`, `failed`, `closed` |
| `working` | `ready`, `exited`, `failed`, `closed` |
| `resume-pending` | `working`, `ready`, `exited`, `failed`, `closed` |
| `exited`, `failed` | `closed` |
| `closed` | None |

Hold is orthogonal to this state table: it refuses follow-ups whose delivery TAB has not yet
allowed to start, without changing the current turn.

`resume-pending` remains readable for compatibility; it is not the modern `reopen` mechanism.
Unknown state strings remain readable, but cannot transition to a known state. Status writes
advance a generation; a closed tombstone instead fixes the terminal status and preserves its
generation and time. A session that exited is distinct from one explicitly closed.

`reopen` creates a new session after the source is closed; it does not move the source back to
`ready`. A marker in the source admits one reopen. Provider ownership checks and reconciliation
of refused launches remain part of that operation; see [provider support](providers.md).

## Session records

Start with `src/native/session/names.rs` for the shared record names. Some exist only during a
transition. When handling a missing record, check the writer's ordering and interruption tests
before deciding that the operation never happened.

| Record | Evidence or role |
| --- | --- |
| `manifest.json` | Recorded provider, workspace, launch choices, and session identity |
| `cancel.json` | Latest cancel intent: `{schema: 1, request_id, claim_token, created_unix_ms}` |
| `hold.json` | User follow-up hold: `{held: true, created_unix_ms}`; absent means released, unreadable means unknown |
| `status.json` | Current recorded state, generation, time, diagnostic error, and optional residual-surface observation |
| `initial-prompt.txt` | Initial prompt retained for launch/delivery |
| `native-session.json` | Recorded owner identity used for attestation |
| `provider-process.json` | Spawned provider identity, including refused-reopen checks |
| `launch.json` | Launch claim, deadline, and spawn phase |
| `launch-host.json` | Host evidence for the launch receipt's Claim. On macOS iTerm2, WezTerm and Herdr, it records admission, capture stages and final failure. `capture_budget_ms` is the estimate at `environment_preparing` and the enforced budget from `environment_ready` on and in a capture failure. Linux and Windows Herdr can write a failure-only record after binding, using `awaiting_host` with no separate host admission, as the incarnation is in the Surface record. |
| `turn.claim` | Current exclusive right to deliver a turn |
| `turn.claim.lock` | Synchronizes claim, completion, exit, and close transitions |
| `status.lock` | Synchronizes status updates |
| `requests/` | Request receipts binding public requests, claims, and event addresses |
| `turn.completion.json` | Accepted completion journal awaiting convergence |
| `events/` | Published turn events and preserved unpublished evidence |
| `terminal.json` | Bound surface handle available to the lifecycle |
| `terminal.closing.json` | Surface handle held by an in-progress close |
| `terminal.closed.json` | Consumed surface handle retained as a tombstone |
| `terminal.close-intent.json` | macOS attested intent for an interrupted explicit close |
| `closed.json` | Terminal session-status tombstone |
| `reopen.marker.json` | Source reservation naming its one reopen |
| `reopen.refusal.json` | New session's recorded launch-phase reopen refusal |

When close writes `terminal.closed.json` for a handle that omits its terminal kind, it records
`"terminal": null`. Earlier releases recorded `"iterm2"`. Native close preserves the bytes
of a committed marker. Settlement of a copy preserves them only when the marker contains
one `consumed` field set to `true` and at most one `terminal` field whose value is a string or null.

For launch failure details, read `status.json` and `launch.log` alongside `launch.json` and the
claim. The receipt records spawn phase, not a failed or cancelled state.

Compatibility records `resume.pending.json` and `resume.running.json` can occur in older Windows
Claude sessions. New sessions do not create them; close and pruning account for them. The
`unpublished-` prefix marks an event set aside during close because its journal did not verify it.
At the state root, `state-root.durable` records completion of the ancestry durability barrier;
it is not a per-session result. Session creation and the settings setters write it only after
the ancestry walk: they sync the directory that holds the root's entry, then the directory that
holds that one's entry, and so on, and stop after syncing `HOME`, `USERPROFILE`, a filesystem
root or, for a relative root, the current directory, or after 16 directories. On Windows a sync
opens the directory for writing. A directory in the walk that cannot be synced stops neither
writer: the receipt stays absent, so the next one walks again, and session creation records
`state root ancestry was not made durable` with the cause in the new session's `launching`
status. A test that needs the walk to complete creates its state root inside a directory of its
own and takes that directory as durable, so that the walk syncs only a directory the test
created. Taking the root itself as durable bounds nothing: the walk starts with the directory
that holds the root's entry.

Adapters own additional names and schemas for hook settings, transport evidence, input prompts,
logs, and surface identity. They access these through the session primitives, but the shared name
list is not a registry of every adapter-private record. [Security and data](security-and-data.md)
describes storage locations, permissions, and retention.

## Turn lifecycle and publication

A request is the caller-facing address of one turn. A claim is its exclusive delivery right;
a receipt binds that request to the claim and the event address chosen before delivery.
The session layer owns the Claim-currency guard; adapters supply their policy and map its outcome.
Only one claim may exist at a time. Provider-owned correlation decides whether a completion
belongs to it; shared request identity does not replace that correlation.

A proven not-sent delivery can roll back its own claim. A sent or uncertain delivery keeps the
claim until completion, failure, or explicit lifecycle action; uncertainty is never resolved by
blindly repeating delivery. Queue acceptance and terminal-input success are not results.
A send that an adapter reports uncertain counts as sent when its own request's published
result already released the claim. Delivery decides this once, for every adapter, after `send`
returns, from records read under the lifecycle lock taken before the request's deadline and
released before settlement: the claim file no longer holds the token, no close tombstone
exists, the receipt stored for the token has the request ID and event file of the receipt the
claim holds, `events/` is a real directory, that event is recorded and readable, and a
completion journal that names it matches it byte for byte. A failure that a result monitor
records about itself (`provenance: "monitor_failure"`) says nothing about the prompt and does
not count; a provider failure correlated to the turn does. The run then reads that event by
name, not by the event baseline, including a failed one. A lock not taken in time, any other
missing or replaced claim, or a record that cannot be read leaves the send uncertain. Neither of
these waits for the lock past the deadline: settling an uncertain send writes `status.error`, and
the read by name first converges a journal left behind, only when the lock can be taken by then
(settlement tries once more after it). The claim is kept and the caller gets the uncertainty, or
the published result, either way.

Each round of an attached `ask`, `tell` or `reopen` result wait first converges the session.
Outside the close budget that Windows Repair keeps for settling a dead owner, that convergence
waits for each lifecycle and status lock only until the request's deadline, after trying it at
least once; inside it, a busy lock fails with the budget's own error, which ends the wait. A lock
that another holder keeps past the request's deadline ends that convergence without an error;
Repair does not count it as damage of the completion journal and settles nothing on it, and
while a completion journal is in place that round gives no answer. The round still checks for
the request's released result, an ended session, owner failure and any applicable initial
observation. If none ends the wait, the expired request deadline yields a timeout without
cancelling the request.

The answer of that wait is the event that the claim's receipt named when the claim was created,
read once the claim is released, and with a correlation only when that event is of the expected
turn; the wait reads no other event. Without that answer, an ended session reports its status
error and another installed claim leaves the wait to its next round (it can time out);
otherwise the wait fails at once, saying that the result cannot be identified and how to read
the session's results. A completion that could not read the receipt and named its event itself
ends there, and its result stays readable through `result`.

Every release of a claim retires it first: under the lifecycle lock an adapter whose own launch
decision record shows that it installed a component for the session removes the private records
that would let that component treat the claim as current or act for it, and the claim file is
removed only after that. Nothing else read at release decides this: not the manifest, a
completion journal or a record the component writes. Today that is Pi's pending turn, cancel
request and acceptance in a session that has Pi's launch decision record; a session without it
retires nothing, and other adapter records that name a claim stay. A retirement that fails
keeps the claim installed and fails the release.

Under the lifecycle lock, an accepted completion is written as a completion journal. Recovery
validates it, publishes its event, updates status, releases the matching claim, and removes the
journal. Publication requires `created_unix_ms`, validates the journal's identity and status,
and checks the event bytes and size limit. Every non-null field whose name ends in `_unix_ms`
must be an unsigned integer that fits in 64 bits; within that range there is no plausibility or
elapsed-time bound. A damaged receipt does not suppress an independently verified provider completion, but
request lookup remains explicitly unresolved rather than guessing another result.

Readers apply the same publication predicate without completing these writes. Thus a timeline
or result query can report recovery needed without making an unpublished completion into a
result. Timeline entries describe observed records; derived request summaries are identified as
such rather than invented as historical events.

Commands hold a Claim for Delivery and settlement; provider adapters report completion through
`turn::Report`. Completion tests use that same interface, including interrupted publication and
late delivery outcomes. Agy keeps its Result evidence reader inside its adapter: both the monitor
and diagnostics resolve truncated transcript rows and correlate the complete body there, while
only the monitor publishes the Result or records a subsequent failure.
`agy/evidence.rs` owns the input-evidence rules read by both the monitor and doctor checks.

## Record and adapter seams

`session::Reader` opens a read-only view without recovery or mutation. `session::Store` exposes
writes and a reader view. Constructing a Store performs no recovery. `Store::converge` calls dead-owner repair, which recovers accepted completions first and
retains recovery damage in a dead owner's close diagnostic; call it from a mutating command
where needed.
`session::hold` writes and removes `hold.json` under the lifecycle lock using the atomic private
writer and directory-synced removal, without a status write or status lock. Tell's read-only hold
pre-check precedes convergence; admission repeats under the lifecycle lock before a claim and
before delivery. Inspect, status, and doctor read Hold as a separate `SessionEvidence` part while
holding the shared lifecycle lock, with legacy no-lock change detection. It is not a publication
Snapshot input; damaged Hold records do not affect result, wait, search, or context reads.
Timeline does not record hold history. Close preserves the record; prune removes its directory.

Cancel records intent for one Request under the lifecycle lock using the private atomic writer
(and `persist_record` for replacement on Windows). It admits running or working sessions only
with a Claim, its Receipt, no published Result, and session-specific adapter support. The record
survives settlement and later Claims; a new cancel replaces stale intent. Report marks a
provider interruption `cancelled` only with matching cancel evidence, otherwise it is an ordinary
failure. A cancelled event has an error and no successful body; false is omitted to preserve
legacy journal bytes. Cancel never changes the publication predicate or Claim-release barrier.
Readers treat it as auxiliary evidence: malformed intent cannot hide a Result, and timeline
marks its interpretation as derived. Replacement removes the earlier intent from observation.

`RecordReader` and `RecordStore` provide the primitives for names and schemas owned by adapters,
with their own read policies. Every core Record, and every event and receipt in its core
directories, is read through `session/core_record.rs` instead: `Reader::record`,
`Store::record`, `Reader::event` and `requests::receipt_record` return a `CoreRecordReader` (or a
`CoreRecordStore`, whose reads are the same), the one "read this Record" interface, required or
optional, bytes or decoded text. Its read policy refuses a link at the record's final
component, dangling or not, and any entry that is not a regular file, through the same
lstat-then-read primitive the queries use, and decodes interpreted text as strict UTF-8; its
presence check refuses what a read refuses. A Record decoded from bytes (the Hold, the macOS
retained handle, every `record.rs` decoder) is checked whole as UTF-8 first (`record::utf8`):
serde's byte decoder skips an unknown field's value without checking it. Readers keep their own missing-record semantics,
error context and existing byte bounds. Two paths compare bytes instead of decoding them: the
publication predicate's comparison of a journaled event with its journal, and Close's handling
of a completion journal that does not decode, so invalid UTF-8 never keeps Close or prune from
converging. The search charges an event's bytes and read before it decodes them.
Core Record decoding is not an adapter concern: it lives in `session/record.rs`, one decoder per
Record, and every reader of a core Record calls it. The Owner record's decoder there checks
only its shape; its one read policy and binding judgment are `session::owner`'s, the rules that
judge an owner record stay beside its type in `terminal::ownership`, and each reader keeps its
own error text and authority.

The native provider contract requires explicit launch configuration, initial delivery,
follow-up transport, completion handling, trust, diagnostics, and reopen behavior from every
provider. There is no default adapter that silently gives all CLIs the same transport. Launch
plans also state which caller environment markers must be removed. Each list has one owning
adapter, which keeps its spelling and evidence, whatever a name's prefix: the Codex adapter owns
the five Codex caller markers, and the Claude adapter owns the companion names that the Claude
Code Codex plugin sets. Another adapter removes an owned list by referencing it, never by copy.
Claude owns the narrower caller-identity view for non-Claude adapters too: it excludes
`AI_AGENT`, `CLAUDE_EFFORT`, `CLAUDE_CODE_ENTRYPOINT` and `CLAUDE_CODE_EXECPATH` from its full
list. Those direct provider commands keep the four hints; helpers still apply the full union.
Read-only question emissions and completion observations dispatch through the adapter like every other provider operation.

The terminal seam binds a concrete surface to a session and reports whether delivery was known
not to start or may have occurred. `terminal::ownership` checks the recorded owner against the
live process and surface: PID birth, TTY and process groups on macOS, and process identity on
Windows. Terminal.app also records the app incarnation: a window identity in one run of the app
is not authority over the same apparent identity after a restart.

The terminal seam passes the session directory to verification, presence, close (including
owned and dead-owner close). Adapters read their session records
from that directory. Warp requires the handle's managed session id to match the supplied
private directory. macOS guarded input checks the current Claim, ended state and original
expiry under the lifecycle lock, then releases it before AppleScript. A busy lifecycle or
unreadable evidence refuses the response before automation. This is a precheck, not an
atomic check-and-write: retirement or repaint can occur before key consumption. iTerm2 and
Terminal.app compare their captured screen considering case in the same automation call
that sends the key. Both platforms mark a proven pre-write refusal with the terminal's
`StaleDialogClaim` error; consent reports no response sent only for that typed evidence.
An automation error retains possible-response uncertainty and never retries input.
Windows guarded input
receives the directory and requires it to match the helper
child's state-root lookup; the child still resolves the session by id under its own root.

Herdr's launch identity and recorded identity live in `terminal/herdr/identity.rs`. Before
confirmation, the launch request identifies the terminal by its argv, label and name. With a
handle, the operation supplies its requirement and the module connects to the recorded Core
and verifies the addressed terminal. Ordinary close applies that proof to fresh observations
on the same connection.
The socket, named pipe and scripted test Core use the existing `Core` and `Connection` seams.

Identity stays with each adapter, and each terminal kind selects its close evidence in
`close_evidence::for_kind`: Terminal.app's evidence is its own (app incarnation), and the
presence-only kinds share one adapter whose only declared variation is the ownerless-startup
message context (Warp and WezTerm). Terminal.app keeps `terminal_app` in
the owner record. Warp keeps its control binding in adapter-private `warp-control.json`.
WezTerm keeps `wezterm_mux` in the surface handle. Windows keeps the console root's process
identity in the handle and also uses `console-host-process.json` and owner and launch
evidence for close. iTerm2 and Ghostty use their native ids.

The launcher owns the residual-surface compatibility marker in stored and returned launch
diagnostics; adapters return the typed retained-surface handoff and its cleanup uncertainty.
The recovery close in #87 is not implemented. Its authority decision waits for Warp runtime
evidence from a `warp_control_cli` build or an upstream change.

`terminal::close_authority` decides what a native explicit Close may do to a Surface. It can act
with a live attested owner, act on a proven Surface alone, remove a verified finished Surface,
end a live attested owner whose Surface is proven absent, or settle a proven absence or
completed teardown. An ambiguous identity required for Close retains the handle. The platform adapters perform
surface close. Owner teardown uses `terminal::ownership` on POSIX and the two recorded process
identities for Windows Herdr. `session::close` claims the
handle, records the transition and tombstones, and converges interrupted Close.

An ordinary application surface without a verified owner requires independent proof of absence
for explicit Close. Repair scans active then claimed
handles through the same reader and retains damaged evidence. On macOS and Linux, Repair
preserves an intent or a Surface that can outlive its owner for explicit Close. For a
core-retained terminal see [Herdr close](agents/herdr.md#close-by-creation-record).
Windows Repair retains an active managed console for explicit Close and settles an exited
or failed session from its Records. When the Herdr core proves the terminal absent, explicit Close
on macOS and Linux ends the live attested owner's foreground process group and settles the session.
On Windows, Close ends the recorded provider and then the wrapper and settles after confirming
their exits. If a validly recorded provider could still be live and its identity cannot be verified, Close
retains the handle and ends neither process. Windows has no foreground process group: the wrapper
enters a job that allows no breakaway before it starts its provider, and the job closes when the
wrapper ends, which ends every process in it. A wrapper of an earlier release enters no job of
its own, so its provider's descendants can survive.
An owned Windows console close whose root has ended reaches the console through the live
attested wrapper and ends the processes attached to it; a wrapper that may be live but cannot
be verified, or whose record becomes unreadable after the close decision, keeps the handle
([#460](https://github.com/jy1655/tabcli/issues/460)).

## Where to add things

- For a new provider, start with `ProviderAdapter` in `src/providers/mod.rs` and
  `NativeProviderAdapter` in `src/native/provider/mod.rs`. Add the CLI identity and flag mappings
  in the former layer, then implement launch, delivery, completion, trust, diagnostics, and
  reopen decisions in the latter. Keep the provider's payloads and tests beside its adapter;
  unrelated adapters should not need changes. Document what upstream feature would let you
  remove each fallback.
- For a new terminal, start with `src/native/terminal/mod.rs` and its kind and delivery types.
  `terminal/record.rs` owns the Surface record's flat wire format and kind-specific identity
  construction/access. Keep its legacy aliases, optional fields and equality intact; decoding
  does not grant control authority. Other adapters should not initialize the new kind's fields.
  Before implementing close, read `src/native/terminal/close_authority.rs` for the decision and
  the seam, `close_evidence.rs` for selecting the kind's evidence, and `ownership.rs` for the
  owner stop that the teardown and the live-owner closes share. Add application-native
  operations under the platform module and tests that prove the target belongs to the session.
  Creation-proven host birth observation belongs to that adapter (currently tmux); the shared
  Close decision consumes its process observation before reading owner or intent records.
  Register the kind once: its `facts.rs` declares one `Registration` with the close facts,
  paste envelope and guarded-dialog capability (`SurfaceFacts`), the host command, whether its
  launch uses the portable launch-host form and its local `LaunchHost` handoff (including
  the adapter's binding check), how its bound host admits the Session directory
  (`DirectoryAdmission`: the account the host runs as, and whether it is given the directory as
  text), the close-evidence choice, the refusal message for each operation
  the kind does not support and, where used, its `BindingFacts` diagnostics and budgets. `TerminalKind::registration` is the one
  exhaustive lookup on every build target; the shared lookups and the declared screen and
  guarded-key refusals of the POSIX and Windows dispatches read it, so the surface operations
  need no per-kind match of their own. `attach_command` and `admit_selection` check kinds outside
  those operations. For Windows dead-owner Repair, read `close_authority/owner_exit.rs` and the
  kind's registration. For a Windows surface, implement `WindowsTerminalAdapter` and add it
  to the lookup in `windows/dispatch.rs`.
  For macOS operations, implement the
  `MacTerminalAdapter` methods for the operations the kind supports, behind an injectable
  dependency, and add the adapter to the `Dispatch` in `macos/mod.rs`; an operation the
  registration declares unsupported is refused before the adapter is called. What an adapter
  does for a live owner before ending its surface is its part of the shared owner stop,
  called from its `close_owned_session`. Reuse `open_with` for binding and cleanup unless the adapter
  owns a distinct open protocol, as Warp does. Keep screen and presence scripts in the adapter.
  A creation preference in settings cannot substitute for recorded close authority.
- For a new platform, start with the dispatch in `src/native/terminal/mod.rs` and the refusal
  paths in `src/native/terminal/refusing.rs`. Then read the process-identity code under the
  existing platform directories, private-record permissions in
  `src/native/session/primitives.rs`, and trust-store checks in `src/native/consent.rs`. Implement
  those checks along with terminal operations before claiming support. Linux implements its
  surface through tmux; compilation and fixtures alone do not establish a live round trip.
  See the [Linux verification record](verification/2026-11-17-linux-6-tmux-3.6.md) for runtime evidence.

For a lifecycle race or partial transition, first add a deterministic test that reproduces it,
then change the implementation. Keep observation read-only and prefer the provider's own
mechanisms over extending a fallback. Follow [AGENTS.md](../AGENTS.md) for regression requirements
and [docs/testing.md](testing.md) to record authenticated terminal checks; its section "Simulated
time and the race hooks" names the one `Clock` seam, the deterministic hooks, and why an I/O
context on `Store` and `Reader` was declined.
