# Current Attestation Boundary

- One rule decides whether a recorded incarnation is still the live process (`process_identity`):
  Live, Gone(Exited), Gone(Reused) or Unknown. Only the platform observer confirms absence: raw
  `ESRCH` on macOS, `ERROR_INVALID_PARAMETER` from `OpenProcess` or a signalled handle on Windows.
  An inspection failure of a process whose identity was recorded is Unknown, and so is a live
  identity that contradicts the record (`Comparison::Contradictory`). Never derive a death
  from the liveness bool when an identity was recorded: on Windows that bool turns every open
  failure but access denial into "dead". The bool answers only pid-only records.
- Unknown is not conservative by itself. Prune blocks, repair fails, the `wait` poll and the
  owner check of an attached `ask` or `tell` wait continue, and the exact-intent close resume
  refuses. An attached wait runs Repair first, so where Repair examines the owner it returns
  Repair's error. A dead owner must reach Gone through the observer, or every
  command on that session fails: "every unverified open failure is Unknown" would have made every
  dead Windows owner Unknown (plan defect found in review, 2026-10-15, #190).
- A reused pid is the verified death of the recorded incarnation and grants no authority over its
  surface. A changed control identity (controlling TTY, process groups) of a live incarnation is
  not a death. A second observation of the same pid is checked against the attested incarnation
  before its control fields are compared; a later snapshot with another birth is reuse (#190),
  and one that finds no process at the pid is the attested incarnation's exit.
- For a native session Repair treats Gone from exit or reuse the same, whatever the owner record's binding.
  All consumers use a copy's records without consulting local processes or probing a local surface.
- Regardless of session binding, attestation returns Unknown before any local PID lookup when
  a decoded owner record carries another platform's identity fields, including nested fields.
  On Windows, a controlling TTY and process groups count as foreign fields.
- For a Herdr close, only a session-bound, platform-consistent
  owner record with an attested live incarnation selects the close with a live owner (see [Herdr close](herdr.md#close-by-creation-record)).
- Ordinary explicit close of a macOS application surface without a verified owner requires
  positive absence. Only a complete, session-bound owner record with a controlling TTY and
  no other platform's identity can supply the Terminal.app incarnation on that path, including
  after wrapper PID reuse.
- Without a verified owner, a retained Windows console requires proof of root absence before tab-host cleanup and settlement.
  A bound owner whose process may still be live and whose ownership cannot be verified prevents both.
- When the Herdr core proves the terminal absent, explicit close on macOS and Linux ends the
  live attested owner's foreground process group and settles the session. On Windows, explicit
  close ends the recorded provider and then the wrapper, confirming their exits before settling.
  A valid provider record whose process may be live and whose identity cannot be verified
  blocks both stops.
  The wrapper's end closes its job, which ends every process in it (see Current Windows Surface
  Boundary).
- Only an explicit close ends a live attested owner whose surface is proven absent, on every OS.
  The cleanup after a refused reopen keeps the ownership proof's error and the handle.
- The close decision judges the owner record that the close transaction read after claiming the
  handle. The close acts only while the record is still that one: a record that a writer ignoring
  the lifecycle lock changed refuses the close and keeps the handle, and the macOS and Linux owner
  teardown stops only that record's owner.
- An owned Windows console close whose root has ended (exited, or its PID reused) reads and
  attests the bound owner record again after the close decision: a live incarnation is the
  console's presence and the close goes on through it, a gone one (including one whose PID is
  reused before the close holds it) or no bound record settles with the root, and a record that
  has become unreadable since the decision, or an owner that may be live but cannot be
  verified, prevents both tab-host cleanup and settlement
  ([#460](https://github.com/jy1655/tabcli/issues/460)). A record with just a PID names an
  ended owner only when the process observer confirms its absence.
  While the root runs, the owner only orders the close's termination requests.
- While a launch is pending, the registered owner is visible to startup repair before the provider version check.
  The spawn fence binds the owner record to the spawning wrapper under the lifecycle lock.
  Once an owner is recorded, no other wrapper can settle its launch or release the Claim.
  Before registration, a wrapper error settles its pending launch only when the lifecycle lock
  confirms the absence of both an owner and a spawn attempt.
- For native sessions startup repair consumes the typed owner attestation too: only Gone fails an unconfirmed
  launch as an exited wrapper. Live with changed or unknown control is still live; process
  Unknown or an unreadable owner returns an error without retiring the claim. A missing owner
  can still be registering. The launch deadline independently fails startup, without calling
  the owner observer or implying process death.
- Attestation reads the owner value and OS evidence only and takes no session lock; launch repair
  and close call it under their own lock. Callers (prune, repair, wait, close resume, the
  terminal adapters, reopen, the Claude registry) map the four answers in their own vocabulary
  and keep their messages and authority.
- Windows: the creation time names the incarnation, and the executable path, compared with
  ASCII case ignored, must agree with it; record and surface handle equality stay exact.
  Windows Attestation and identity-bound Close use `WindowsIncarnation` to compare the
  recorded and observed identities. An incomplete recorded Windows identity leaves an
  observed live process unverified. A Windows observer that confirms absence can establish
  exit for an incomplete identity. For a complete record, another creation time proves reuse,
  and the recorded creation time with another image leaves the process unverified.
  The observer opens with `PROCESS_QUERY_LIMITED_INFORMATION |
  SYNCHRONIZE`, so a process that grants only query access is Unknown, never absent. The
  image-path query of an exited process fails (os error 31, GitHub runner, 2026-10-15), so an
  exited process whose object is still retained is Gone through the signalled handle (#191).

