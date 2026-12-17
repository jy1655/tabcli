# Current Windows Surface Boundary

- Codex owns injected paste evidence and guarded submission; see Current Codex Boundary (#124).

- The eight surface operations on Windows (open, send, screen, guarded key, verify, close,
  presence and launch probe) resolve their adapter through one lookup (`windows/dispatch.rs`), as `posix.rs`
  does on macOS and Linux: the Herdr adapter for a Herdr terminal, and `ManagedConsole`
  (`windows/mod.rs`) for a managed console. Screen and guarded key first answer with the kind's
  declared refusal, if it has one. See [Stored terminal handles](../terminals.md#stored-terminal-handles)
  for other kinds. Give a new
  Windows surface its own adapter in that lookup; do not branch one of these operations on the
  kind. `attach_command` and `admit_selection` still check kinds outside those operations.
  Dead-owner Repair retains an active managed console under either handle name.
  An exited or failed console session settles from the records. Herdr retains its terminal
  in both cases (see [Herdr close](herdr.md#close-by-creation-record)). The lookup's portable tests run
  on every CI target; the installed lookup, over the console helper and the core's pipe, is
  tested on the Windows runner only.
- A Herdr terminal is not a managed console: its handle never reaches the console control
  helper, the tab host or the focus guard (see Current Herdr Surface Boundary). Its launch
  host (`windows/launch_host.rs`) starts the same PowerShell root through
  `console_root_arguments`; change that root in one place for both surfaces.

- With a live attested Herdr owner, explicit close requires `not_found` from the bound core at
  the recorded local address before ending processes outside the terminal.
  The targets are the session's provider in `provider-process.json` and wrapper in
  `native-session.json`. Each verified target has one handle for its PID, creation time,
  case-insensitive image path, termination and bounded exit confirmation.
  Close skips the provider if its record is missing, unreadable, foreign, invalid, or changed
  during the close, or if its recorded incarnation is proven gone. The close result identifies
  the skipped provider or record error.
  If a validly recorded provider could still be live and its identity cannot be verified, close
  keeps the terminal handle and ends neither process.
  Ending the wrapper ends every process then in its job (next item), a skipped provider included.
- Windows has no foreground process group, so the wrapper enters a job of its own before it
  starts anything (`enter_provider_job`, `provider_process.rs`), and the process it spawns as
  the provider, the shim for a `.ps1` or `.cmd` provider, is created inside it. Stable
  `std::process::Command` cannot name a separate job for the child at its creation. Do not
  create the provider first and put it in a job afterwards: a wrapper that ends in between
  leaves it outside (measured 2026-12-09, Windows 11 26200). By default, a process that a
  member of the job creates is in the job too ([job
  objects](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)). The job
  allows no breakaway. A breakaway request from a process whose own job is this one fails with
  access denied, and no program starts: the cost the owner accepted with that decision
  (2026-12-09). From a nested job that allows breakaway, the program starts and stays in the
  first job up the chain that refuses breakaway, at the latest this one. Keep breakaway
  refused: in a job that allows it, `bash -c` (Git for Windows) left the `sleep` it started in
  no job (measured 2026-12-09, Windows 11 26200). No record names the job; its only handle is
  the wrapper's, and Windows closes it when the wrapper's process ends, however it ends, which
  ends every process then in the job (owner's decision, 2026-12-09). That a normal exit ends
  what is then in the job is Windows-only, by that decision; the macOS and Linux wrapper ends
  nothing when it exits. The job nests in a Herdr terminal's job and below a tab host's root,
  whether the host has released the root's job or still holds it. A wrapper of an earlier
  release enters no job of its own. Measured 2026-12-09 on Windows 11 (26200): a TAB session
  that a managed session's shell started in the console window form was in the outer session's
  job and ended with the outer session; started as a Windows Terminal tab or as a Herdr
  terminal it was outside that job and kept running.
- On a closed pseudoconsole, the provider attached to it finished a one-second close handler
  before the wrapper ended (`a_closed_console_lets_the_provider_finish_its_close_handling`).
  Do not give the wrapper a console control handler that ends it before its provider.

- A managed console on native Windows is a tab of Windows Terminal, and a console window
  of its own only when no tab can be had: `wt.exe` is not on an absolute `PATH` entry, the
  desktop has no shell window, a path is one that Windows Terminal would alter, or no tab
  host offers a root in time. The request for the tab is withdrawn before the console
  window is created, and a surface is bound only once, so a session never runs in two
  surfaces; an empty tab can exist beside the console window until its host notices.
- `wt.exe` creates the tab's process itself. The tab therefore runs `native-console-host`,
  which creates the same PowerShell root, suspended, in the tab's console, offers its
  attested identity through the session directory, and starts it only after the launcher
  has bound the surface. Keep the root, its command line and its environment identical to
  the console-window path, so that no control path depends on the host. Replace the host
  when Windows Terminal can adopt a process that its caller created.
- The tab host creates the root inside a job that ends it with the host, and releases
  the job only after it has started the root, so a host that dies before the root runs
  leaves no process. Whether the root is started is decided once, by whoever creates
  `console-host-decision` first: the host to start it, or the launcher to give up an
  offer it had accepted. Keep that decision atomic. A launcher that decides first ends
  the suspended root. A launcher that finds the host's decision ends nothing: the
  surface counts as started and stays bound, the launch goes on to wait for the
  provider, and a launch that fails there is fenced as on every platform. Do not end a
  console during startup with the close helper: it ends the processes it saw, and a root
  that has just started is about to start more. Never end a started root alone: a later
  close finds the console by its root. A root that was never started has reached no
  console, so a close cannot attach to it; the close ends it alone only when the
  session's own records show that the wrapper never ran (no owner record, no spawn
  attempt in the launch receipt).
- By default the tab goes to the window named `agent-bridge`, never to a window the user
  works in. Windows Terminal selects a new tab, cannot create one unselected, and offers
  no way to select the earlier tab again, so a tab in the user's window takes the keyboard
  inside that window for good (measured 2026-10-01, Windows Terminal 1.24). Only the
  user's own `settings windows-tab-window current` sends the tab to the most recently
  used window (`-w 0`). Do not change the default, and use the dedicated window when the
  settings record cannot be read.
- A new surface gives the keyboard back. Windows Terminal honours a show-without-activating
  request only for a window that `wt.exe` creates while another application is in front;
  it brings an existing window to the front whenever a command line is dispatched to it,
  and creates a console handed to it as the default terminal in front when one of its own
  windows already is. Give the foreground back only from the window that hosts the
  surface, and never guess that window: a process inside the console reads it from the
  console's own window (the tab host before it starts the root, the `window` control
  helper for a console window, whose console window belongs to the terminal's console
  host and not to the root). A terminal window that merely appeared during the launch may
  be one the user opened. A window the user goes to during the launch is remembered and
  gets the keyboard back from then on. The surface's own window keeps the keyboard when
  it comes to the front again later than a window does on its own (200 ms after the
  keyboard was given back; 54 ms was measured): the user selected it. Earlier than that
  the launch cannot tell the user from the window and gives the keyboard back, because
  leaving it in a session the user did not choose is the worse mistake. The foreground
  is watched by a thread of its own, so that this time is measured while the launch
  waits on files and processes. Never join that thread without a bound: giving the
  foreground back goes through the input queue of the window that holds it, and a window
  that has stopped answering can hold the call for good. The tab host discards the
  console input typed before it starts the root: an Enter would answer the first dialog
  the provider shows. A console window has no host, so a key typed while its window is
  in front reaches the console.
- Windows Terminal keeps a tab whose own process ended with a failure code. Once it has
  started the root, the tab host tries for a bounded time to leave the tab's console after
  the root has attached to it, and then confirms the start, so that closing a session, which
  ends its console processes with a failure code, still closes the tab. The confirmation does
  not prove that the host left the console or that the root still runs: a root that exits or
  never attaches in that time, or a failed detach, leaves the host attached. A close that
  finds the host still in the console ends it last and without a failure code. Close
  recognizes the recorded tab host by its PID and the
  [Windows process identity comparison](attestation.md), using the host record in
  `console-host-process.json`. The host offers no root before it has written that record.
  An unreadable host record or a failed identity read of a still-running host candidate in
  the console list stops close before it ends any process. If inspection fails during
  subsequent host cleanup, the root or other console processes may already have ended. In
  either case close reports the error and retains the handle for retry. A host still running
  a second after its root exits is stalled.
  An authorized close ends the recorded host with a successful exit code, including when
  explicit close settles a retained console on proven root absence.
- A separate console window can stay open while clients remain attached after the root exits.
  In Windows Terminal, successful host exit closes the tab and ends attached clients,
  including any wrapper or provider still attached.
- The console helper requires a valid manifest for every action. Only close accepts a
  provider name this binary does not recognize.
- An owned close ends the console processes it found when it attached. A process that the
  session starts while it is being closed can survive the close if it is outside the session's
  job; this holds for both surfaces.
- No record names the console's processes, so the console's own list is the evidence that a
  handle names one of them. The close opens each PID the console lists, then lists the console
  again while it holds every handle. A held handle keeps its PID from being given to another
  process, so the close keeps an opened handle when its PID was in the first list and the
  process it holds is in the console at the second listing; that is all the two listings
  establish. A listed process that exits before it is opened can leave its PID to a process
  outside the console, which the open would then hold (#508); the second listing omits it, and
  the close closes that handle without ending the process. A process that leaves the console
  between the listings is not ended by this close either. One that leaves and attaches again
  between them is kept, and so is one that took a listed PID before the open and attached by the
  second listing. A process the close does not keep can still end with the session's job or
  when the tab is torn down.
- While the root runs, an owned close attaches by the root as it always has. The owner lookup
  there only orders the termination requests: an owner record that cannot be read, or an owner
  that cannot be verified, only loses its place in that order.
- Once the root has ended, an owned close attaches by the session's owner while a bound owner
  record attests its live incarnation: the wrapper is attached to the console the root created
  (#460). A root (or owner) has ended when no process has its PID, or when the process that
  has it was created at another time than a complete recorded identity says. When a process
  has the PID, a recorded identity without its creation time or image, or the recorded
  creation time with another image, proves neither: for the root the close refuses, and an
  owner recorded so is one that cannot be verified. The console window and the tab take the
  same path. An owner that has
  ended, or no bound owner record (none, or one bound to no or another session), leaves the
  session ended with its root. An owner record that has become unreadable or undecodable since
  the close decision, or a bound owner that may run but cannot be verified, ends nothing, the
  tab host included, and settles nothing. An explicit close's decision reads the record first:
  it refuses a bound owner it cannot verify, and treats a record it cannot read or decode as no
  verified owner.
- For a native Windows console, a session-bound owner record with another platform's fields
  gives explicit close no live-owner authority. Attestation returns Unknown and blocks prune.
  Explicit close can still establish exit or PID reuse independently through Windows and
  proceed to tab-host cleanup and settlement only after proving the bound root absent.
- The close posts the window close message as a best effort, when the console has a window; a
  delivered close event can make clients exit before the termination requests, and the
  wrapper handles no console control event, so a wrapper can end before its provider. The
  close then ends every process it keeps that still runs, through the handle opened by its
  listed PID, whether or not the process it attached by still runs, and waits for that process
  to exit. It requests termination of the console's other processes before the verified live
  owner's, and the owner's before the root's; the recorded root ranks only while the close
  attaches by it. Windows ends a process after the request returns, so they can exit in
  another order.
- Windows refuses `TerminateProcess` on a member of a job whose last handle has closed until
  the member has exited: about a millisecond (measured 2026-12-09, #461). A close whose
  termination request is refused waits up to one second (`REFUSED_TERMINATION_EXIT_WAIT`) for
  the process to exit and counts the exit as an end; only a process still running then fails
  the close.
- The close's wait for the process it attached by judges that process by the handle the close
  has held since it opened it, which keeps the PID from being reused, and waits up to five
  seconds for its signal. It reads no identity, because Windows can refuse the identity read of
  a process that is ending (access denied for its image path, seen on the Windows CI runner,
  2026-12-09, #497).
- Windows refuses to replace a file while any other handle to it is open, and a launcher
  polls the records that a wrapper replaces. Replace such a record only through
  `persist_record`, which repeats the rename for a bounded time.
- The console launch passes its command to PowerShell as one double-quoted `-Command`
  argument. The bootstrap must not contain a double quote: 0.0.8 put one there, and every
  launch on native Windows was refused before a console existed. The Windows test that
  runs the bootstrap through the launch's own command line guards this.
- A full-width character fills two console cells and is returned once, so a screen row
  can hold fewer characters than cells. Do not treat a short row as a failed read.

## Claim-bound console input

The console helper checks the expected Claim, close tombstone, status and expiry under the
lifecycle lock for each Claim-bound write, including a launch-dialog key. It opens the console
input before that check, so a slow open cannot carry a write past the expiry. Screen reads, drains
and delays are outside that lock.
