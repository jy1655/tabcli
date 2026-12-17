# Trust Store Boundary

- A provider trust store, and a TAB consent record, is evidence only when nobody but
  the user can change it. On Unix that is the owner and the mode. On Windows it is the
  owner and the access list, both read from the handle that the content is read from: the
  owner must be the token's user or the token's default owner (the Administrators group
  for an elevated process, which is what a GitHub Windows runner is), and no access rule
  may let another account write, append, or change the access list or the owner. The
  system, the Administrators group and `OWNER RIGHTS` may. A missing access list and a
  rule that is neither a plain allow nor a plain deny are refused.
- A bound launch host's session directory follows the same rule with the directory-changing
  rights added (`windows_directory_is_private`). The rule can be judged for another process's
  owners (`windows_directory_is_private_to`): the caller judges a Herdr session directory for
  the core's token user and default owner before it creates the terminal, to reproduce the
  verdict of the host, which runs as the core; a read that TAB's own token is denied leaves
  the directory to the host. An elevated process's default owner is normally
  the Administrators group (a token's default owner can differ by policy or per process), so a
  directory an elevated TAB creates is normally not private to the user of a core that is not
  elevated. The rule itself is unchanged.
- The state root has its own [ownership and permissions rule](../security-and-data.md#local-records),
  including when shared consent creates it before a Session exists.
  Failure to establish root privacy refuses a Session start. If an existing root lacks the TAB
  entry required for ACL removal or owner repair, standalone revoke and reset also refuse.
  For other privacy failures they warn and attempt the requested consent write.
- The check describes the store at the time of the read. It cannot tell who wrote the
  content earlier, and it does not exclude a writer that has the store open. Do not open
  a provider store without write sharing to change that: TAB polls Agy's store every
  100 ms while Agy saves an approved decision, and a provider's own write would fail.
- The gate that withholds an initial paste on native Windows asks another question than
  workspace consent: not whether the user approved this exact workspace, but whether the
  provider takes input now. For Codex an exact project entry is not the only way past
  the trust dialog. Codex CLI 0.159.3 takes the trust of a workspace without an exact
  entry from its repository root, found by reading `.git` itself and checking a linked
  worktree's registration; it shows no dialog then and saves no exact entry, and "Trust
  and continue" in a subdirectory saves the repository root (measured 2026-10-02;
  `--yolo` does not suppress the dialog). A wait for the exact entry never ended there
  (issue #60). The Codex adapter therefore also opens the gate on positive evidence from
  the screen: the empty composer row, which Codex draws only when no onboarding screen
  and no view of the bottom pane is active. Do not infer the absence of the dialog from
  Codex's configuration, from Git, or from a screen that merely lacks the dialog's
  words: an empty screen is not evidence, and a wrong inference pastes an Enter onto
  "Trust and continue".
- Claude's trust store supplies an exact source only for an accepted workspace entry whose
  scope TAB then verifies. Granting another provider's consent to Claude also requires exact
  scope. A launch folder with its own `.git` directory or regular `.git` file has exact scope
  for store evidence. With no local `.git` entry, the nearest ancestor with one sets the scope.
  A folder with no such ancestor has exact scope. TAB refuses scope if the launch folder's
  `.git` is a link or another special file. Scope depends on filesystem entries alone. TAB
  runs no Git process and uses neither ambient `GIT_*` variables nor repository configuration.
- TAB records Claude's launch-dialog scope once before spawning Claude, and later scope
  observations can only withdraw eligibility for an automatic answer for the rest of that wait.
  TAB does not see a change to a `.git` entry in the launch folder or one of its ancestors
  that occurs after the record is written and is undone before the next scope observation,
  and these checks do not defend against a writer in those folders during launch.
- On Windows, a Codex grant requires a project key matching the folder spelling up to ASCII letter case.
  A folder has a second spelling where Codex keeps the verbatim form of its canonical path:
  `\\?\UNC\server\share\…` for every share (`\\server\share\…`), and `\\?\C:\…` for a drive path
  that dunce 1.0.5 does not shorten, because the verbatim path is longer than 260 UTF-16 units
  (the `C:\…` path longer than 256) or a name in it is invalid or a DOS device name (read in the
  Codex source, not run; the rule is in the [Codex boundary](codex.md)). The matches of both
  spellings count together. A drive path that dunce shortens has one spelling, as for Codex.
  TAB refuses multiple ASCII-case matches as ambiguous.
  A single untrusted match declines regardless of spelling.
  When there is no ASCII-case match, TAB declines if any untrusted key has the same Unicode
  lowercase spelling as a folder spelling. If none does, the lookup is absent.
  A single trusted match passes the worktree screen without inspecting the claimed folder.
  To grant consent under a different spelling, or under the exact spelling when the folder's path
  has no ASCII upper-case letter (Codex writes keys in ASCII lower case; the `UNC` of the verbatim
  spelling does not count), every directory from the volume root through the folder's parent
  must report case-insensitive names. Codex's `\\?\unc\` is a different spelling from `\\?\UNC\`.
  A case-sensitive directory or an unreadable flag leaves a grant only to an exact spelling of a
  path that contains an ASCII upper-case letter.
- Pi 1.8.0 writes a trust-store key as the folder's real path and compares keys after
  `path.resolve`, lowercased on Windows (`pathsEqual`). TAB reads Pi's store by three rules, so
  it can refuse where Pi would trust, never the reverse:
  1. A trust counts only under the exact spelling of the folder or of the ancestor being looked
     at. A trust under any other spelling is ignored: it neither trusts nor ends the walk.
  2. A key in the plain form Pi writes on this OS that holds a decline declines when it names the
     folder or an ancestor; on Windows the comparison is Rust's `to_lowercase`, which applies the
     same Unicode default mapping as JavaScript's `toLowerCase` up to the Unicode version each
     implements, with the final and the ordinary lowercase sigma taken as one. The plain form on
     Unix is `/` and segments separated by single slashes; on
     Windows it is an ASCII drive letter and `:\`, or `\\server\share\` other than a device
     path, then segments separated by single backslashes, with no `/`. Neither has a `.` or `..`
     segment or a trailing separator except at the root.
  3. Any other key that holds a decline declines every workspace.

  Pi rejects a store holding any value other than a boolean or null, and so does TAB; a `null`
  value is no decision and a leading byte order mark is skipped.
- When acquiring a source, TAB considers inheritance only if no provider trusts the workspace exactly
  (`exact_trust_comes_first_and_consent_extends_to_no_child_or_parent`).
- A linked worktree can inherit the consent of its main working tree when Git's registration
  identifies both trees and the main tree's pinned source, identity and consent still hold
  (`a_verified_linked_worktree_inherits_the_consent_of_its_main_working_tree`).
- Records without `repository_root` keep their earlier bytes and meaning, and an earlier release
  checking an inherited source pin reports `source-reset` and never grants it.
- A registration under another spelling of the worktree path, even one differing only in case,
  does not supply inherited consent; use `git -c core.ignorecase=false worktree repair <worktree>`
  to repair the registration.
- `tabcli consent revoke` or `tabcli consent reset` on the main working tree withdraws TAB's
  inherited consent and leaves providers' own trust and independent exact consent intact.
  After a reset, a new `ask` can acquire consent again.
- The worktree check verifies the registration by path, without directory-handle traversal,
  against any content of the launch folder and any local user who cannot write the main working
  tree's `.git` or an ancestor directory of either tree.
- The worktree verifier may inspect a claimed main tree only when a provider store lists it
  (`the_claimed_main_working_tree_is_screened_before_any_io_on_it`).
- A session recheck needs the original consent pins and acquires none
  (`a_recheck_requires_the_pins_and_acquires_nothing`).
- Inheritance for a target requires readable trust decisions with no decline from the source
  for the worktree or from the target for either tree
  (`a_target_that_declines_the_worktree_or_its_main_working_tree_refuses`).
- Consent is checked at the last point provider-neutral code controls for each trust-dependent act, so a change
  after that point affects the next act and terminal backends keep their existing behavior.
- Only a command carrying a trust option needs a spawn-time consent check
  (`a_command_without_a_launch_option_starts_whatever_the_consent_record_holds`).
- A grant must still match the provider, workspace, option and any settings file named by the
  plan (`the_spawn_fence_asks_about_the_commands_own_launch_option`).
- On a Surface that permits a guarded launch-dialog key, a committed Close withholds the key
  at its Claim check.
- Inherited consent never authorizes a dialog key
  (`applied_or_inherited_consent_takes_no_key`).
- A wait for workspace trust ends when its session has ended, and looks at the session
  before it looks at the evidence: the launcher of a closed session must not wait until
  its deadline, and an ended session is never pasted into. This holds for the Codex wait
  and for the Agy wait.
- Create a store fixture in a test the way a private record is created
  (`write_private`, `write_json_atomic`). A plain write inherits what the temporary
  directory allows, and on a PC with the Codex sandbox that directory lets another
  account modify its files (observed 2026-10-02: `CodexSandboxUsers`), so the fixture is
  refused there and accepted on CI.
- Every session start assesses workspace consent for the new session from the current
  stores, `reopen` exactly as `ask`: the source session's assessment is diagnostic history
  of another session and is never reused as consent (#202). A start that skipped the
  assessment would leave `authorized` false for good, so the session could not take the
  guarded dialog answer that a fresh `ask` can. Resolution may update shared consent before
  Session creation. A failed assessment leaves the reopen source available. Creation records
  the assessment before binding the Session to its source, and a failure to record it
  releases the reopen reservation.

