# Command reference

TAB is installed as `tabcli`.

## Discover the command contract

An agent can discover the binary's public commands without reading a skill or project instructions:

```sh
tabcli describe --json
tabcli describe wait --json
```

The versioned JSON envelope contains `contract_version: 1`, `binary_version`, `scope: "build"`,
and `commands`. Each command has a `name`, `summary`, `synopsis` array, `possible_effects`,
argv `examples`, `features`, and `notes`. Examples omit the executable; pass their elements as
separate argv arguments to `tabcli`, with your own ids and values. They are examples, not commands
to execute automatically. Synopsis strings are usage notation, not an input JSON schema.
Without `--json`, describe prints a concise human-readable summary. Pass `--json` for structured
errors too. Unknown commands and hidden helpers produce the same public-command error.

`tabcli <COMMAND> --help` (or `-h`) prints one public command's entry as a plain-text page: the
summary and synopsis block that `tabcli describe <COMMAND>` prints, then its notes, its argv
examples as `tabcli ...` lines, its features and its possible effects. An example argument that
is empty, contains a space or another shell-sensitive character, or starts with `@` or `=` is
shown in double quotes; pass it as one argument. The page reads no provider, setting, state root
or session and exits with status 0. `--help` must be the only argument after the command name:
`tabcli ask --help extra` fails with `--help does not accept arguments`, and a hidden helper or
unknown name fails with the same public-command error as `describe`. The removed TUI commands
(`open`, `prompt`, `read`, `list`, `close` and `hook`) keep their migration message with or without
`--help`. With no arguments or a legacy flag (`--restore`, `--yolo` or `-yolo`), TAB also prints the
migration message. Outside command help, an unrecognized bare first argument gets that message if it
is empty or names an existing directory. Other unknown bare words fail with
`unknown command: NAME; run tabcli --help`. A `--help` later in the arguments is still parsed by the
command itself.
`tabcli --help` prints the main help, which keeps the runtime, session-policy and platform details
that the command pages leave out.

`describe` does not inspect providers, settings or sessions, create a state root, repair records,
or run a probe. Its build contract is not runtime capability or authorization. `possible_effects`
lists effects across all forms of a command; consult `notes` for conditional effects. For example,
`sessions` can repair records while `status` only observes them. `reads_surface` means that the
command reads the visible text of a managed terminal surface: `screen` returns it, and `ask`,
`reopen` and `self-test` read it for their launch dialog and composer gates. Runtime evidence comes from
`status`, `inspect` and `doctor`; every action still checks its own current gates.

Feature keys are scoped to their command. `result.features` containing `question_emissions`
and `wait.features` containing `questions` and `after_question` advertise the existing question
observation interface. They do not prove that a particular provider/session can observe a question,
that a dialog is pending, or that TAB can answer it. A question return from `wait` with
`ended: null` is not completion. Keep the request address and use the returned cursor on the next wait.
`question_deflection` in the features of `ask`, `tell`, `reopen`, `result`, `wait`, `status` and
`inspect` advertises the [question deflection](#question-deflection) fields in that command's JSON,
and in `settings.features` `claude_question_deflection` advertises the setting. Neither proves that a
session was launched with deflection or that any call was refused. `question_notice` in
`inspect.features` advertises the `answer_after_turn` response state of the Codex
[question notice](#question-notice), and `codex_question_notice` in `settings.features` its
setting; neither proves that a session was launched with the notice or that a child followed it.

The `output` section describes common JSON envelope defaults and optional failure hints, not
every command's result fields. A command may override the defaults, and the section's first note
names the commands outside them: `consent`, `settings`, `sessions`, `prune-sessions` and
`close-session` print JSON without `schema_version`; `self-test` reports `outcome` instead of `ok`;
those commands and `doctor` report errors only on stderr; and with `--json` only `describe`, `hold`,
`cancel`, `screen`, `wait`, `status` and `search` print a JSON error object for an argument-parsing
failure. Neither an exit code nor
`failure_kind` grants retry authority; in particular, a wait timeout does not cancel the request.
This entry point is additive: callers supporting older binaries must handle an unavailable
`describe` before relying on this contract. Binaries without command pages print the main help
for `tabcli <COMMAND> --help`.

## Start and continue a session

Use `ask` to start a provider session, `result` to read its result, `tell` to continue it, and
`close-session` to close it when you are done. These commands leave the provider visible in a
terminal surface: the tab, window, pane, or console that TAB creates for the session.

Start in a project directory with an installed, authenticated provider. This example uses Codex with
its defaults. Replace `/path/to/project` with your directory, then use the ids printed by your own
run in the later commands. The ids and results shown here are invented; JSON output is trimmed to
the fields being discussed.

```sh
tabcli ask codex --workspace /path/to/project --prompt "Where does this program start?"
```

```text
session: session-K7m2Qx
request: request-1791285000000000000-4217-0

The program starts in src/main.rs.
```

The session is the provider conversation. The request identifies this prompt and its result. Read
that same result again without making another model call:

```sh
tabcli result session-K7m2Qx --request request-1791285000000000000-4217-0 --json
```

```json
{
  "ok": true,
  "session": "session-K7m2Qx",
  "request_id": "request-1791285000000000000-4217-0",
  "request_state": "completed",
  "result": "The program starts in src/main.rs."
}
```

The session stays open after a result. Send a follow-up to continue the same conversation; TAB
gives it a new request id.

```sh
tabcli tell session-K7m2Qx --prompt "Which function parses its arguments?"
```

```text
session: session-K7m2Qx
request: request-1791285060000000000-4281-0

parse_args_from parses the command-line arguments.
```

Close the surface when you have finished. The recorded results remain available afterward.

```sh
tabcli close-session session-K7m2Qx --explicit
```

```text
closed session-K7m2Qx
```

For a timeout or delivery error, use the
[shared recovery instructions](#shared-prompt-and-output-options) before sending another prompt.

The synopses below use `PROVIDER` for `codex`, `claude`, `agy`, or `pi`. `SESSION` and `REQUEST` are
TAB ids, not the provider's conversation or turn ids. See [providers](providers.md) for
installation requirements and [terminals](terminals.md) for terminal selection.

Run `tabcli --help` (or `-h`) for the main help and `tabcli --version` (or `-V`) for the
installed version; these flags take no further arguments. A public command followed only by
`--help` (or `-h`) prints that command's page; see
[Discover the command contract](#discover-the-command-contract).

## ask

Start a new provider conversation when you do not want to continue an existing session.

```text
tabcli ask PROVIDER [--workspace PATH] (--prompt TEXT | --prompt-file PATH)
    [--title NAME] [--model MODEL] [--effort EFFORT] [--terminal TERMINAL]
    [--yolo] [--timeout-secs N] [--detach] [--json]
    [--context-result SESSION/REQUEST]... [--context-mode <full|compact>]
```

```sh
tabcli ask codex --prompt "Summarize this project." --detach --json
```

```json
{
  "ok": true,
  "session": "session-N8v4Lc",
  "request_id": "request-1791285120000000000-4310-0",
  "request_state": "accepted",
  "result": null
}
```

The detached example returns the session and request ids without waiting for a result. To wait in
the same command, omit `--detach`.

`--workspace` defaults to the current directory and must resolve to an existing directory.
On every platform, the workspace, state root, TAB executable, provider executable found on
`PATH`, provider trust store that consent would record, `--prompt-file` path, selected Herdr
endpoint and values of `--prompt`, `--title`, `--model` and `--effort` must be Unicode text.
TAB refuses an unrepresentable value before creating a session and names the field, option or
endpoint source in its error.

`--title` defaults to `<provider> · <workspace-basename>` (or `workspace` when the basename is unavailable).
Titles must be Unicode text. TAB keeps at most 80 characters, replaces controls with spaces,
and collapses whitespace. The result must be nonempty. Titles are record labels. A terminal
can also use its own ownership title.

`--terminal` defaults to platform detection: inside an hc terminal, Herdr when the provider at its installed version can run there, otherwise the terminal the OS chooses (Ghostty on macOS, tmux on Linux, the managed console on Windows); outside hc, the invoking terminal on macOS (Terminal.app when it cannot identify one), tmux on Linux and the managed console on Windows. Documented values are `ghostty`, `herdr` (aliases `hc` and `herdr-core`; macOS, Linux, and Windows except Codex), `iterm2`, `terminal`,
`tmux`, `warp`, `wezterm`, and `windows-console`; only platform-supported values can launch. See [terminal
selection](terminals.md#selection-and-settings), including accepted aliases.
Before it creates the Surface, TAB reproduces the launch host's check of the new session
directory, as far as TAB can know it then. The host admits a real directory (not a symbolic
link or a junction) owned by the account it runs as; on macOS and Linux its permission bits
must give no other user or group access, and on Windows its access list must let no account
other than its owners, System and Administrators change its entries. TAB judges this for the
account the host runs as when TAB can name it (its own for tmux, the core's for Herdr); for a
macOS terminal application it judges the permission bits but not the owner, and the Windows
console's host makes no such check. For these hosts except tmux, the path must also be one
that can be sent to the host as text exactly. TAB refuses only what it read: when its own
read fails, for example because its token cannot read the directory's access list, the host
decides. TAB detects a directory the host would refuse at once and fails the start as a Surface
that cannot be opened does; the start returns when TAB has the session's lifecycle lock, which
another command can hold for up to the launch timeout. The error names the directory and the
host's reason. If TAB cannot establish, under the session's lifecycle lock and before the
launch timeout, that the start is still its own pending launch (for example because another
command holds the lock for the whole launch timeout, or a record cannot be read), it writes
nothing: the session's status, its claim and its launch log stay as they were (for example
`launching`, with the `launch_pending` line TAB wrote when the launch began), and the returned
error holds the reason. What the status becomes afterwards is left to the launch repair that
later commands such as `sessions` run, and to `reopen`, as for a Surface that cannot be opened
while another command holds the lock. When TAB can establish it, TAB settles the start as it
settles a Surface that cannot be opened, as in 0.4.49: it records `terminal launch failed: the
<host> launch host would refuse the session directory; no surface handle was recorded and no
prompt was sent` as the session's failed status, then releases the claim, then appends the same
line to the launch log. An error writing the status or releasing the claim ends the settlement
there and is returned with the refusal; the log line is best effort, and a failure to append it
is not reported. The directory is judged once, as TAB saw it: correcting it while the start
waits does not change the outcome, so correct it and run the command again. TAB cannot know a
change made after its check, a host started under another account than the one it named, or an
error only the host meets. A host that refuses the directory leaves its contents untouched.
A Herdr start then fails at TAB's next check of the terminal, normally about a second
after the core reports it finished, when TAB can read that the launch is still its own and
pending and that no provider was started (when TAB completes that settlement, the session
records `terminal surface finished before provider launch was confirmed` and the error adds the
terminal, its exit code when the core gives one, and the launch log's path), as a tmux start
does when its surface disappears. Otherwise TAB keeps waiting as for any surface, as in 0.4.49,
up to the launch deadline. A surface that disappears is handled by the ordinary settlement, as
in 0.4.49: it keeps a confirmed or ended outcome it reads under the lock, can return a record
error, and uses `terminal surface disappeared before provider launch was confirmed` for a
launch that is still pending and that it can settle.

`--model` and `--effort` default to no TAB override and must be nonempty Unicode text when
provided. Provider defaults apply. Effort is forwarded to Codex's reasoning configuration, Claude and Agy's effort
option, or Pi's thinking option; TAB does not enumerate allowed effort values. Model strings are
forwarded with provider-specific normalization described in
[providers](providers.md). These options configure the new session only.

`--yolo` defaults to off and is never inherited as a TAB option. When explicitly supplied, Codex,
Claude, and Agy receive their native bypass options; Pi receives its project-local trust approval
option, while its native tool policy remains in force. Provider settings and environment still
matter. This option is not a universal way to dismiss workspace trust dialogs: Claude Code
2.1.321 shows its workspace trust dialog under bypass too, and TAB answers it only with
verified consent for the exact workspace, as without `--yolo`. When the folder's
`.claude/settings.local.json` pre-approves tool permissions, Claude Code 2.1.322 adds a
paragraph about them to that dialog; TAB answers that form only for a session launched with
`--yolo`, because "Yes" there accepts those pre-approvals too, and only when the paragraph
lists exactly two permissions, the one form observed so far.

When the initial prompt of a new session is not delivered and the provider's version differs
from the one that last completed a request on the state root, the error names both versions.
This is a comparison of recorded versions, not a diagnosis, and it is left out whenever the
bounded read of the session records cannot make the comparison reliably.

The remaining options use the [shared prompt and output rules](#shared-prompt-and-output-options).
Human output prints `session:`, `request:`, then the result when waiting completes. A detached JSON
success has `request_state: "accepted"` and a null `result`; a waited success has `request_state:
"completed"`. See the [JSON field reference](#json-field-reference).
After arguments have been parsed successfully, with `--json`, failures before a request address exists
print an error object containing only `ok: false`, `error`, `schema_version`, and the optional
[`failure_kind`](#failure_kind) hint; later failures include the request address.

Without `--detach`, exit 0 means TAB received a successful result. With it, exit 0 means the
launch and delivery steps succeeded; retrieve the result using the returned request id.

Launch admission runs once the workspace is resolved and before the provider CLI is checked or any
session record, consent record, or terminal surface exists. With the default setting
`codex-memory-workspace refuse`, TAB refuses a workspace that is the Codex memory workspace or lies
inside it, whatever the target provider:

```text
launch refused: workspace <workspace> is within the Codex memory workspace <memory>; codex-memory-workspace is refuse. To allow launches here, run 'tabcli settings codex-memory-workspace allow' in the same state root.
```

The memory workspace is `memories` beside Codex's `config.toml`: `$CODEX_HOME/memories`, or
`.codex/memories` under `HOME` (then `USERPROFILE`) when `CODEX_HOME` is unset. It is read from the
caller's environment, exactly as workspace trust reads it: a relative `CODEX_HOME` is relative to the
caller's working directory, not to `--workspace`; `~` is not expanded; an empty value is not
rejected; and with neither `HOME` nor `USERPROFILE` the launch fails even when `CODEX_HOME` is set.
Both paths are compared after resolving links, by whole path components, so a sibling such as
`memories-other` is outside. A memory workspace that does not exist protects nothing; one that cannot
be resolved, or that is not a directory, fails the launch. The rule exists because Codex's
background memory consolidation started TAB sessions there that nobody closed; it also refuses a
launch you start there yourself. Run `tabcli settings codex-memory-workspace allow` in the same
state root to permit it. The refusal uses the error object above; no session or request id exists.

If the workspace cannot be resolved, check `--workspace` and use an existing directory. For a
missing or too-old CLI, run `tabcli doctor --provider PROVIDER --probe`, then correct the
installation it reports. An Automation error calls for the
[macOS permission checks](macos-permissions.md). If trust is unverified, look at the managed
surface and answer a workspace-trust dialog only if you intend to trust that directory. For Agy, if
the surface shows the composer instead of a trust dialog, or input remains withheld after approval,
close the session and start a new one. Do not resend after uncertain delivery. For other providers,
inspect the session if no dialog is present.

If answering the trust dialog with verified consent fails, the error keeps any note that a key may
have reached the dialog. A prompt that TAB delivers after launch (Claude, and Agy on native
Windows) was not sent. While the session is still `awaiting-initial-input` and the request still
holds its claim, TAB records the request as `failed` with `provenance: "delivery_not_sent"` and
the session as `failed`; close it and start a new one. Other outcomes are left as recorded for
inspection: an argument-delivered prompt (Agy on macOS) keeps its claim because Agy already has
it; a provider that exited first, or a close, leaves the request `unresolved`; if recording the
refusal is interrupted, the error says so, and `result` reports what was recorded.

For timeout or delivery errors, follow the
[shared recovery instructions](#shared-prompt-and-output-options).

Linux argument-delivered prompts and Codex queue follow-ups must fit the OS command budgets,
even with `--prompt-file`. See [Linux command limits](providers.md#linux-command-limits);
pass long workspace material by path.

## tell

Use `tell` for the next prompt in a session whose previous request has finished.

```text
tabcli tell SESSION (--prompt TEXT | --prompt-file PATH)
    [--timeout-secs N] [--detach] [--json] [--context-result SESSION/REQUEST]... [--context-mode <full|compact>]
```

See the command and output in the [opening workflow](#command-reference).

TAB checks the hold before changing any target records, then finishes interrupted record
updates and verifies that it still controls the surface. A copy is refused before ownership proof,
a new claim or input. The session must be `ready` and not held;
an unfinished request blocks another follow-up. A hold set after delivery began does not stop that
turn. All listed options follow the shared rules; the timeout defaults to 900 seconds. There are no workspace, model,
effort, title, terminal, or bypass options for a follow-up.

Human and JSON output, including detached `accepted` and waited `completed`, match `ask`.
After arguments have been parsed successfully, with `--json`, failures before a request address exists
also include the target `session` in the error object; later failures include the request address.

Codex uses its addressed native queue and does not require a shared daemon. There is no Codex
terminal-input fallback. Claude uses official cross-session messaging, including a messenger model
turn; unavailable messaging is an error, not a terminal fallback. Agy and Pi use their adapter-owned
terminal fallback. See [providers](providers.md) for readiness and receipt gates.
On native Windows, Codex follow-ups also have a measured command-line size refusal; see the
[Codex send-side limit](providers.md#codex) for the limit and remedy.
On native Windows, Pi waits for its extension's per-turn submission receipt even with `--detach`.
That wait shares the request deadline. TAB refuses input before typing when the session's
extension did not report the required capability. See
[Pi](providers.md#pi) for uncertain-delivery recovery and receipt limits.

Exit behaviour matches `ask`. If you see `tell requires the ready state`, inspect the session and
wait for its active request with `result SESSION --request REQUEST --wait`. A closed session cannot
accept `tell`; use `reopen` where supported or start a new session.

For an ownership error, run `doctor SESSION` and check the managed surface. TAB refuses input
when it cannot prove that it controls that surface. For `delivery uncertain`, inspect the request
named in the error. TAB has not proved whether the provider received it and keeps the claim to
block duplicate delivery. Wait for that request or close the session; do not repeat `tell`.

## hold

Record or release the user's request to refuse further follow-ups.

```text
tabcli hold SESSION [--release] [--json]
```

A hold refuses a follow-up whose delivery TAB has not yet allowed to start. It does not stop
an already allowed delivery, the current turn, the initial prompt, or direct input to the surface.
`hold SESSION --release` allows later follow-ups to pass the hold check; they still require `ready`.
An unreadable hold record also refuses admission until its intent can be read.

The command requires a valid session manifest. Set and release are idempotent in intent:
`changed` reports a change of hold intent, not an absence of filesystem writes or waiting.
An already held set preserves the timestamp. A malformed record is normalized by set, or removed
by release, with `previous: "malformed"` and `changed: true`. Filesystem read failures are errors.
Both operations refuse a closed session. Close preserves its hold record; prune removes it with
the session directory. Reopen creates a separate session and does not inherit the hold.

Human output is one line. JSON success has `schema_version`, `ok`, `session`, `held`, and
`changed`, plus `previous` when normalizing malformed intent. Errors exit nonzero; with `--json`,
argument errors also produce a structured error on stdout. A Hold refusal in `tell` before a claim is
returned has `{schema_version:1, ok:false, session, error}` and no request id. A receipt already
created during a concurrent admission refusal remains unresolved and can be found with
`result SESSION --list --json`; no request identity is invented for the error.

## cancel

Use `cancel` to request interruption of the session's active Request. This release supports
Pi only, when its installed extension has reported schema 2 or 3 startup readiness bound to
the current Claim; older sessions must be replaced.
See [provider support](providers.md) for the supported integrations and session requirements.

```text
tabcli cancel SESSION [--json]
```

The session must be `running` or `working`, with an active Claim and its Receipt, no
published Result for that Request, and cancel support verified for that session. A Receipt
exists before dispatch; recording a cancel does not prove the prompt has reached the provider.
The provider integration must confirm that the addressed prompt is running before interrupting it.

Success records intent and returns `state: "requested"`, the `request_id`, and
`created_unix_ms`. It does not confirm interruption. Use `result SESSION --request REQUEST --wait`
to await the outcome: only a correlated provider interruption produces `request_state: "cancelled"`.
A normal completion can win the race. Cancel leaves the session, Hold, and follow-up delivery
unchanged; a repeated cancel for the same Claim is refused once the provider integration's
copy of the request is published.

A recorded intent is never taken back, and a failed `cancel` does not prove that nothing was
recorded or forwarded: a write can fail after its record became visible. The error names the
request when it comes from recording the intent or from forwarding it.

`cancel` addresses the Request that is active when it runs, not the one an earlier `cancel`
named. If that Request settles and a follow-up starts before a repeated `cancel` takes the
session's lock, the repeat records and forwards a cancel for the follow-up. Repeat a failed
`cancel` only when no follow-up can be delivered to the session in between: you are its only
caller, or you set a [hold](#hold) first. Check the `request_id` the repeat reports. While
the same Request is active and the session still supports cancel, the repeat either forwards
the intent, or fails with an error saying that a cancel for that request is already recorded,
because the earlier forward was published (`inspect` reports that state as
`cancel_already_recorded`); in both cases the cancel stands. The repeat returns the original
`created_unix_ms` only when it finds the earlier intent recorded; when the earlier command
recorded nothing, it records a new intent with a new time. A forward that fails again returns
the same error.

`inspect` shows the retained request as `requested`, `applied`, `not_applied`, or `unreadable`.
The record survives completion and the next Claim; a later cancel replaces it, so its earlier
intent is no longer visible. A damaged cancel record does not hide a published Result.

## reopen

Use `reopen` to continue a closed Claude conversation on native Windows in a new TAB session.

```text
tabcli reopen SESSION (--prompt TEXT | --prompt-file PATH) [--title NAME]
    [--model MODEL] [--effort EFFORT] [--terminal windows-console|herdr] [--yolo]
    [--timeout-secs N] [--detach] [--json]
```

```powershell
tabcli reopen session-C4r8Ta --prompt "Continue the review." --json
```

```json
{
  "ok": true,
  "session": "session-P9c2Fr",
  "request_id": "request-1791285240000000000-4400-0",
  "source_session": "session-C4r8Ta",
  "resumed_from": {
    "session": "session-C4r8Ta",
    "provider_session_id": "de6896ba-1b03-4d72-8073-ecab40596c3e",
    "event_id": "event-1791285000000.json"
  }
}
```

This command supports only Claude Code on native Windows; the example assumes the source is a closed
Claude session. The source must be closed, have a recorded Claude conversation id, and have readable
results for its recorded requests. The workspace is reused from the source and must still exist.
TAB saves a marker on the source to allow only one reopen from it. Workspace consent is
assessed for the new session exactly as `ask` assesses it, from the current trust stores and
TAB's shared consent records, never from the source session's records; with verified consent
and without `--yolo`, a reopened session can take the same guarded trust-dialog answer as a fresh
`ask`. The assessment precedes the source marker. The new session is created and records the
assessment after the marker is saved, and the marker names the new session only after that. If a
step fails before the marker names the new session, TAB tries to mark any session it created as
failed and to remove its own marker. A marker left behind can block another reopen.

Options follow `ask`, with a 900-second default timeout. The default title is `<provider> ·
<workspace-basename> (reopened <source-session>)`. Model, effort, and bypass options are not copied
from the source manifest: TAB forwards only explicit overrides. Claude can restore its own
conversation settings, so omitting `--yolo` does not establish that bypass is off. There is no
`--workspace` or `--context-result` option.

Human output adds `source_session:`. JSON adds `source_session` and `resumed_from` to the `ask`
response; `resumed_from` contains `session`, `provider_session_id`, and `event_id`.
After arguments have been parsed successfully, with `--json`, failures before a request address exists
print an error object with `source_session`, `session: null`, `request_id: null`, and `gate` (null when no
refusal gate applies).
Later failures include the request address, `source_session`, and `gate`.

Exit behaviour otherwise matches `ask`. Refusal gates include `provider-unsupported`,
`workspace-refused`, `start-failed`, `launch-failed`, `reopen-conflict`, `reopen-verification-failed`, and
`already-reopened`. Source refusals include
`source-not-closed`, `source-not-converged`, `request-unresolved`, and `source-identity-missing`.
For `source-not-closed`, close the source first. For `source-not-converged`, repeat `close-session
SESSION --explicit` on the source, then inspect it again. `request-unresolved` and
`source-identity-missing` mean TAB cannot verify the recorded results or find a conversation to
resume; inspect the source and use a new `ask` if that evidence is unavailable. A request that this
release settled as `Delivery::NotSent` is a recorded `failed` request (`delivery_not_sent`) and does
not block reopen. A receipt without any event does: one recorded by an earlier release, or a
reopened-conversation follow-up refusal, which still leaves such a receipt.

`workspace-refused` is the launch admission of [`ask`](#ask) applied to the source's workspace. It
runs after the platform and provider check, so `provider-unsupported` still comes first, and before
the new session exists: the source's marker is not taken and no refusal record is written. Permit
the workspace with `tabcli settings codex-memory-workspace allow` in the same state root, or start a
new `ask` elsewhere.

`start-failed` means the new session existed but a record it needs before its launch (its result
context or its initial claim) could not be made. No provider process exists at that point, so the
new session is left failed with the refusal recorded, the source marker is released by the same
command, or by the next `reopen` if the command did not get that far, and a new `reopen` of the
source is admitted.

`launch-failed` means the launcher failed after the initial request was recorded. TAB
releases the source marker only with a matching launch receipt and proof that no provider
spawn remains unresolved, or that the recorded provider process is verified gone. Live or
unverifiable processes and missing, damaged or mismatched records retain the marker. A
failure before the launch receipt is durable therefore retains it. A later `reopen` retries
an interrupted failure fence before checking the marker; observation commands do not repair
it. The original launch error remains in the response.

For `provider-unsupported`, check the platform and provider before retrying. For `reopen-conflict`,
stop the other resume yourself before trying another delivery. Run `doctor SESSION` for
`reopen-verification-failed` or `already-reopened`; it reports other live holders and retained
markers. Do not delete a marker to force a second resume.

TAB checks for other live holders before starting Claude, after registration, before initial
delivery, and before each follow-up. These checks do not reserve the conversation; another Claude
resume can start between them.

After refusing a launch, TAB releases the source marker only when it proves the refused launch
cannot still hold the conversation. Otherwise it keeps the marker. A later `reopen` checks the
recorded refusal again and can release the marker once the provider process is verified gone.
A recorded provider process in a copied target stays unverified on this system.
`doctor` reports this condition but never releases the marker. See [architecture](architecture.md).

## sessions

Run `sessions` to find a session id or list sessions left open by earlier commands.

```text
tabcli sessions [--workspace PATH] [--provider PROVIDER] [--state STATE]
    [--sort id|updated] [--json]
```

The `sessions --workspace` path, the directory it resolves to and the `--state` value must be
Unicode text.

```sh
tabcli sessions --workspace /path/to/project --state ready --json
```

```json
[
  {
    "id": "session-K7m2Qx",
    "provider": "codex",
    "state": "ready",
    "results": 2
  }
]
```

List all recorded sessions by default, including closed ones. Workspace and provider filters are
absent by default. Workspace matching uses a canonical path when resolvable, otherwise an absolute
path. `--state` is an exact string filter, not a validated enumeration. `--sort id` (the default)
sorts ascending by id; `updated` sorts newest first, breaking ties by id.

**The public command is not read-only.** For sessions matching workspace and provider, it attempts
publication of recorded completions, completion of interrupted closes, and repair of sessions whose
owner died before reading their state. A session whose close is settled and cleaned up needs none of
this and is only read. A session whose lifecycle lock another process holds is listed from its
records as they are, without waiting for the lock. The state filter is applied afterward. The
internal read-only listing is not a public flag. Use `status`, `inspect`, `result`, or `search`
when records must not change.
Each row also carries `origin` and `origin_observation`, read the same way as in `status`. That
reading only observes: it runs after the repair above and changes no record. A copied origin can
show a recorded end, but its owner supplies no local liveness verdict.

Human rows show id, state, provider, workspace, terminal, bypass flag, and recorded event count. An
empty list prints `no native TAB sessions`. JSON is an array, not an `ok` envelope. The
`results` count includes recorded events, not only successful published results. See the [JSON field
reference](#json-field-reference).

An empty list exits successfully. If a session you expect is missing, check the workspace, provider,
and state filters, then the selected state root. Unreadable manifests are skipped. Individual repair
errors do not always fail the command; use `inspect SESSION` or `doctor SESSION` to investigate a
session that stays in an unexpected state. Root enumeration and other command-level I/O errors exit
nonzero; check the path named in the error.

## status

Use `status` to list session observations without changing records.

```text
tabcli status [--workspace PATH | --all-workspaces] [--provider PROVIDER] [--all] [--json]
```

The `status --workspace` path must be Unicode text. The workspace it resolves to, or the
current directory when neither `--workspace` nor `--all-workspaces` is given, must be Unicode
text too; TAB refuses it as `ask` does.

```sh
tabcli status --workspace /path/to/project --json
```

```json
{
  "schema_version": 1,
  "ok": true,
  "filters": {
    "workspace": "/path/to/project",
    "all_workspaces": false,
    "provider": null,
    "include_closed": false
  },
  "sessions": [],
  "incomplete": false,
  "incomplete_reasons": [],
  "scanned": {"sessions": 0, "listed": 0}
}
```

The default scope is the canonical current workspace, as in `search`. `--workspace` overrides
it; `--all-workspaces` removes it; they are mutually exclusive. Provider defaults to all
providers. Workspace and provider filters are applied before reading session state or checking
the owner process.
Closed sessions are excluded by default; `--all` includes them. Failed and exited sessions are
included. The closed filter uses the recorded status without changing it.
The default output therefore does not show closed sessions or their residual surfaces.
Unlike `sessions`, this command never repairs, recovers, or writes records.

The ten-second budget is checked between operations, not a hard command deadline. Each busy
session read retries for at most 250 ms or the remaining budget, whichever is shorter.
Slow filesystem and process observations can outlast the budget. Each remaining session gets
an incomplete reason when the budget is exhausted. Session state is read consistently; owner
and terminal records are observed separately. Native owner processes are checked. A copy has unknown
local owner liveness, and the listing probes no terminal surface. At most two result events are decoded per listed session: the latest
published event and the active request's published event when they differ. Result bodies are
not returned.

For Codex and Claude, status also reads at most one optional 64 KiB question record per listed session,
under its existing budget. Attention `question_emitted` means that record has emissions for
the active request, or for the request behind the latest published result when no claim exists.
A claim without a readable receipt has no question focus. The focus object, `active_request`
under a claim and otherwise `latest_result`, carries `question_emitted: true` and
`question_emission_count`, including for a closed session listed with `--all`. When the record
holds a deflected call, the focus object also carries `question_deflected: true` and
`question_deflection_count` ([question deflection](#question-deflection)). Closed sessions
have no `question_emitted` attention. Changing focus does not resolve an older emission.
`question_observation` is present only as `incomplete` or `unreadable`; unreadable evidence
also adds `records_partially_unreadable`. Question content is in `result --request`.

A required-record failure omits that session and adds its id and reason to `incomplete_reasons`.
Unreadable hold, owner or terminal records, reopen history, latest events, or request indexes leave
the session in the list with attention flags. Fields whose evidence could not be read stay
null. Attention does not change session or request state. Owner exit, identity mismatch, and
missing observations are distinct facts; closed sessions have no owner liveness flags. A live
owner whose identity was not observed is not flagged; a failed identity check is reported as
`owner_unverified`. A bound owner whose attestation could not decide is `owner_unverified` only,
never `owner_exited`, even when its process id looked absent. An open copy has `owner_unverified` and unknown local owner liveness. For native sessions an
unbound legacy owner record, or one of another managed session, is flagged by the death dead-owner repair acts on: `owner_exited`
when its recorded process exited, `owner_identity_mismatch` when its process id now belongs to
another process, and `owner_unverified` otherwise.
Each session carries `origin` and `origin_observation`: the managed session recorded as the
source of its initial request, and whether that session's records show it ended (see
[origin observation](#origin-observation)). A session whose recorded state is not `closed` and
whose origin has ended gets attention `origin_ended`; failed and exited sessions are included until
they are closed. The flag does not mean that a surface is open or that anyone abandoned the
session, and it grants no close authority. An origin that could not be observed adds no flag and
fails nothing; the reason is in the object. One status response reads each origin once.
`scanned.sessions` counts session reads attempted after the workspace and provider filters,
including failed reads and sessions excluded by the closed filter. `scanned.listed` counts
returned entries.

Entries with attention sort first, then by updated time descending, then by id ascending.
Human output gives an attention marker, id, provider, state, active request state, latest result
request state, and comma-separated attention flags. Missing request states show `-`. A footer
gives listed/scanned counts and every incomplete reason. An empty list prints `no sessions to show`
and exits 0. Partial observations also exit 0; argument and root-level read errors exit nonzero.
With `--json`, argument errors also produce a structured error on stdout.

`result_command` addresses a readable active receipt with `--request`, a claim without a
readable receipt with `--list`, or otherwise the latest published result with `--event`.
It is null when nothing is addressable. Active elapsed time is receipt-to-result time, as in
`result`; without a published result it is null with `no_published_result`.
See the [JSON field reference](#json-field-reference).

## inspect

Use `inspect` after a timeout or delivery error to read what TAB recorded without changing it.

```text
tabcli inspect SESSION [--timeline [--request REQUEST]] [--json]
```

```sh
tabcli inspect session-K7m2Qx --json
```

```json
{
  "ok": true,
  "session": "session-K7m2Qx",
  "stored_state": "working",
  "turn_claimed": true,
  "recovery_required": false,
  "recorded_events": 1
}
```

Read a session without repair, recovery, delivery, close, or writes, in any recorded state. By
default, show stored state, owner observations, configuration, and request references. `--timeline`
shows recorded evidence. `--request` requires `--timeline` and filters request evidence without
removing session diagnostics.

Human output shows session, provider, workspace, stored state, hold, owner observations, errors, latest
result id, and request ids. In JSON, check `turn_claimed` for an active request and
`recovery_required` for a completion journal that still needs recovery. See the [JSON field
reference](#json-field-reference).

The default inspection also reports `held` as true, false, or null with `hold_error` when unreadable.
Timeline does not include hold history. The default inspection adds `origin` and
`origin_observation` as in `status`; the timeline has no origin entry.

For Codex and Claude, ordinary JSON inspection adds `question_emitted: true` and
`question_emission_count` to a request reference when retained emissions exist, and
`question_deflected: true` with `question_deflection_count` when one of them was deflected. It adds
`question_observation` only as `incomplete` or
`unreadable`. This reads at most one optional 64 KiB record per request. Retrieve content
with `result SESSION --request REQUEST --json`. Timeline output does not include emissions.

Ordinary JSON inspection adds `capabilities` with `schema_version: 1`, `observed_unix_ms` (the time
of this observation, not of any record), `cancel`, `tell` and `questions`. All three are evaluated
under the shared lifecycle lock inspect already retains for the snapshot; none takes another lock,
writes, waits, probes a surface or starts a provider process. A legacy session without a lifecycle
lock reports every capability, including both `questions` entries, as `unknown` with
`lifecycle_lock_absent`.

`capabilities.cancel` reports what `cancel`'s
own admission would decide at the snapshot inspect read. Inspect evaluates it under the shared
lifecycle lock it already retains for that snapshot, without the write; the `cancel` action itself
repeats the admission under its exclusive lock. `state` is `admissible`, `refused`, `unsupported`,
or `unknown`, with a stable `reason`:

| state | reason |
|---|---|
| `admissible` | `admission_passed` |
| `refused` | `state_not_running`, `no_active_claim`, `no_active_receipt`, `result_already_published`, `cancel_already_recorded` |
| `unsupported` | `provider_unsupported` |
| `unknown` | `lifecycle_lock_absent`, `evidence_unreadable` |

`provider_unsupported` means the existing provider adapter refused cancel support for this
admission. For Pi this includes startup readiness that is missing, unusable, or not current for the
active claim; it does not prove that the provider lacks the feature. `unknown` means the shared
admission returned an evidence error (`evidence_unreadable`) or the query read a legacy session
without a lifecycle lock (`lifecycle_lock_absent`); it is not a classification of every unreadable
provider record, since an adapter can report such a record as unsupported.

`request_id` appears only when the admission read the active request's receipt, and `detail`
carries the refusal or read error text. This is an observation, not a reservation: a writer can
change the session right after inspect releases its lock, and `cancel` rechecks every gate. An
admissible cancel records its intent and forwards it, or forwards the intent an interrupted
`cancel` left recorded; it does not prove interruption or completion. Human and timeline
output do not include capabilities.

`capabilities.tell` evaluates only the gates `tell` decides from TAB records, in the command's
order, and stops at the first gate that does not pass: the hold; what interrupted-update recovery
and dead-owner repair would find about the owner's liveness, without performing either; the
recorded terminal handle and any evidence of a copy (`surface_unsupported`); the owner record's side of the
surface ownership check, which `tell`'s probe verifies after it reads that handle; the stored state; an installed claim; and the provider
adapter's own record gate. `state` is
`admissible`, `refused` or `unknown`, never `available`, with a stable `reason` and an optional
`detail`:

| state | reason |
|---|---|
| `admissible` | `record_gates_passed` |
| `refused` | `session_held`, `hold_unreadable`, `owner_ended`, `surface_missing`, `surface_closed`, `surface_unsupported`, `surface_unbound`, `state_not_ready`, `turn_claimed`, `claude_legacy_completion`, `pi_input_ack_unsupported` |
| `unknown` | `lifecycle_lock_absent`, `recovery_required`, `owner_unverified`, `owner_control_unverified`, `owner_unattested`, `evidence_unreadable` |

For `session_held`, `hold_unreadable` and `state_not_ready`, `detail` is the exact error text
`tell` prints for the same records; `state_not_ready` names the stored state. `hold_unreadable` is
the hold gate's own refusal: the hold gate refuses an unreadable hold record, before any other gate.
Unreadable adapter records are reported as `unknown` (`evidence_unreadable`) by the rule for
unreadable evidence, even though `tell` refuses on them too, after claiming a request.
`turn_claimed` carries the text the command's claim step prints before its file-system cause. For
`claude_legacy_completion` and `pi_input_ack_unsupported`, `detail` is the adapter's refusal text.
`tell` reaches these gates only after it has claimed a request, so it records that request as
failed and reports the same text in its delivery error: as the innermost cause for
`claude_legacy_completion`, and at the end of the error, refusal context followed by its reason,
for `pi_input_ack_unsupported`.
`pi_input_ack_unsupported` applies to native Windows only: Pi's startup record is absent, or does
not offer Windows input acknowledgement (schema 2 or 3 with `input_ack_schema: 1`), as with an
older extension.

`owner_ended` means the recorded owner is verified gone, and `tell` refuses. Dead-owner repair skips the local owner check for a copy. For a native session it
attests the recorded process whatever session the owner record names, so this applies to an
unbound legacy record and to one of another managed session as well. Its dead-owner repair
usually closes such a session, but may leave it open for an explicit `close-session`. On macOS this
happens when a close is already pending, or when the terminal can outlive its owner (Terminal.app,
Ghostty, Warp, WezTerm). Windows retains an active managed console for explicit close and settles an exited or failed session from its records, preserving eligibility for `reopen`. For Herdr on every platform, see [Herdr close](terminals.md#closing-a-herdr-session).
On any platform it happens for a launch that was never confirmed, which
launch repair settles instead. `recovery_required` means a completion journal is pending, and
recovery can change every later gate. `owner_unverified` means that dead-owner repair cannot judge the native session's recorded
owner process, whatever session the record names, or, past the terminal handle, that a bound
owner's control identity could not be read. The other two owner reasons are judged only past the
terminal handle, as part of the surface ownership check: a missing or unusable handle refuses
first. `owner_control_unverified` means the owner is live, but the identity `tell`'s surface probe
requires is missing or changed: on macOS its recorded birth, TTY or process groups, and on native
Windows its recorded process identity, without which the Windows probe refuses the owner record.
`owner_unattested` means the owner record is absent, or is a live record of another session or a
legacy record without a binding; the probe requires an owner bound to the session.
`evidence_unreadable` covers an unreadable owner record, terminal handle, adapter record or
provider name, with the read error in `detail`. Every reader of the owner record, repair and the
probe included, refuses a link at its final component, anything other than a regular file, a
record over 128 KiB and one that is not UTF-8.

An admissible `tell` adds `unevaluated`, the gates this observation does not evaluate, in the
command's order: `terminal_surface_probe`; `reopened_conversation_exclusivity` for a reopened
session; `provider_delivery_readiness`; and the adapter gates left to delivery. For Codex,
`tell` decides `codex_native_queue_version` (the recorded launch version against the native queue's
floor) and `codex_thread` (the Codex thread established in recorded events) from records, before
it starts a process; inspect does not evaluate them yet. The others are waits:
`claude_native_readiness` for Claude, `agy_trust_store` and `agy_log_readiness` for Agy, and, on
native Windows, `pi_windows_input_receipt` for the per-turn input receipt Pi publishes after the
paste. `admissible` is an observation, not a reservation or a delivery forecast: `tell` rechecks
every gate under its own locks, and any unevaluated gate can still refuse the follow-up or leave
its delivery uncertain.

`capabilities.questions` has `emission_observation` and `response`, each with `state` and
`reason`. `emission_observation` reports what the session's own launch records say was configured
for observing question emissions:

| provider | state | reason |
|---|---|---|
| Codex | `configured` | `hooks_injected_unverified` (lifecycle hooks were injected at launch) |
| Codex | `unavailable` | `hooks_not_injected` (launch record absent or hooks not injected) |
| Claude | `configured` | `plugin_configured_unverified` (native completion mode with the prepared question plugin) |
| Claude | `unavailable` | `legacy_completion_mode`, or `question_plugin_not_prepared` (native completion mode without the question plugin, as a session launched by 0.4.25 has) |
| Agy, Pi | `unsupported` | `no_question_plugin` |

`configured` does not prove that the provider loaded or trusted the observer, or that any question
will be observed. A Codex session launched by 0.4.17 to 0.4.19 records the hook injection, but its
transcript watcher records no question emissions. A malformed or unsupported launch record is
`unknown` with `evidence_unreadable` and `detail`, never `unavailable`, as is a Claude question
plugin manifest that is empty, is not valid JSON or does not name the plugin TAB prepares.

TAB has no addressed way to answer an open question dialog, and none of these fields grants
one. `response` reports the answer path the session's own launch records configured:

| provider | state | reason |
|---|---|---|
| Claude | `deflected_to_result` | `plugin_configured_unverified`, with `answer_by: "tell"` (native completion mode, launched with [question deflection](#question-deflection) on) |
| Claude | `unsupported` | `no_addressed_answer_path` (deflection off, legacy completion mode, or a session launched before the deflection record existed) |
| Codex | `answer_after_turn` | `hook_configured_unverified`, with `answer_by: "tell"` (launched with the [question notice](#question-notice) hook) |
| Codex | `unsupported` | `no_addressed_answer_path` (notice off, not injected, or a session launched before the notice record existed) |
| Agy, Pi | `unsupported` | `no_addressed_answer_path` |

`deflected_to_result` is configuration, not evidence: it does not prove that Claude loaded the
plugin or that any call was refused. `answer_after_turn` means the question is emitted and
observed, the child is told that no reply can arrive during the turn, and the caller answers with
an ordinary `tell` after the request has ended. It is what was configured, not proof that Codex
trusted or ran the hook or that the child complied. A Claude deflection record or a Codex notice
record that cannot be read is `unknown` with `evidence_unreadable` and `detail`. Each provider's
adapter states its answer path, so when the manifest's provider name is not recognized, both
`emission_observation` and `response` are `unknown` with `evidence_unreadable`.

Timeline output groups request summaries and recorded evidence. Derived request summaries carry
`derived_from: "result"`; session diagnostics remain separate from request entries.

The timeline reads bounded, strict UTF-8 evidence, reports unreadable records, and leaves unknown
times unknown. A record changing during the read causes failure instead of an invented sequence.
Exit 0 means the read succeeded, even if the session has an error or the timeline is incomplete. For
a missing session, check the id and state-root override. If records changed during the read, repeat
the query; it sends nothing. For unreadable records, use `doctor SESSION` and keep the records for
diagnosis. An `incomplete` timeline reports the evidence it could read; it does not fill the gaps
with inferred events.

## screen

Use `screen` when a request stays pending and you need to see what the child's terminal shows,
such as a dialog, an error, an update screen or a quota message, without touching it.

```text
tabcli screen SESSION [--timeout-secs N] [--json]
```

```sh
tabcli screen session-K7m2Qx --json
```

```json
{
  "ok": true,
  "session": "session-K7m2Qx",
  "terminal": "iterm2",
  "observed_unix_ms": 1791285120000,
  "screen": "Do you trust the files in this folder?\n> 1. Yes, proceed\n  2. No, exit\n"
}
```

`screen` reads once the visible text of the terminal surface that the session's own records bind.
It reads the session status and surface records under the shared lifecycle lock that the other
queries use and releases the lock before it addresses the terminal, so a slow terminal holds up no
hook or `tell`. It then makes the surface ownership check that `tell` and the launch's dialog
check make before they address a surface, and reads the screen only if the check passes. After
the read it reads the binding again under a fresh lock and repeats the ownership check, and it
returns the text only if the binding is the same handle and the second check verified the same
owner record as the first. It sends no
input, key, selection or activation request, starts no provider, and repairs, recovers, writes or
closes nothing.

A copy at either binding check prevents screen output. The ownership check requires a handle bound to this
session and a live recorded owner attached to the surface. On macOS the terminal adapter must find exactly the recorded surface (an iTerm2 session
by its unique id, a Terminal.app tab by its window id and TTY, a WezTerm pane of the recorded GUI
process) and report its TTY, and the recorded owner must be alive with its recorded birth, TTY and
process groups on that TTY. On native Windows the recorded owner's process identity must match, and
the console helper verifies the owner and the console root's identity again before it attaches to
read the visible window of the console.

The checks and the read are separate calls: the read addresses the recorded surface again without
the owner. After the read the binding must be the same handle, and the owner record that the
second check verifies must be identical to the one the first check verified. That record names
the owner process and its birth (on macOS its start time, TTY and process groups; on native
Windows its creation time and executable path), and each check found that process alive with
that identity, on macOS also on the surface's TTY; on native Windows the console helper checks
the console root at the read. A record replaced by one for another process of the session, or for
the same pid with another birth, is refused even when that owner passes the check. This shows
that one owner incarnation held the surface at both checks. It does not show that the owner held
it throughout the read, which is atomic with neither check, and a close that starts after the
second check is not seen. When the second check fails or verifies another owner, the session is
closed or being closed, or its handle record changed or is gone, the command fails with `the
terminal surface could not be confirmed as this session's after the read; the text is withheld`
and its cause, and returns no text.

`screen` addresses no terminal application that is not running when it checks. The iTerm2 and
Terminal.app scripts ask whether the application is running before they address it and report a
missing surface otherwise; an application that quits between that question and the next scripting
call can be started again by that call, the same race that the presence and close scripts have.
WezTerm is addressed only through the recorded GUI process's own socket with `--no-auto-start`.
Like every scripted read, the first read from an application that has no macOS Automation consent
for the terminal can show the system's consent prompt; see [macOS permissions](macos-permissions.md).

On native Windows the read runs TAB's console helper, which attaches to the session's console.
The helper is started with the default creation flags, so a caller without a console of its own
can get a console window from it, which can take the foreground. This is not verified; starting
the screen helper detached is a follow-up.

`--timeout-secs` (default 10 seconds) is the deadline of both ownership checks and the read, and
nothing is retried. A read that ends close to the deadline can leave the second check no time,
and its text is then withheld. On macOS a terminal call that times out is followed by a
screen-lock probe of up to 0.5 seconds that explains the timeout, so the command can return up to
that much after the deadline.

Human output is the text alone, so it can be piped; control characters other than line feed and
tab are escaped as in other human output. JSON `screen` is the text exactly as the adapter reported
it, `terminal` is the recorded terminal kind, and `observed_unix_ms` is when TAB received the
text, not when the terminal drew it. At most 512 KiB of UTF-8 is returned: the limit is checked
after the capture, so it bounds what is returned, not what the read holds in memory, and a larger
screen fails instead of being cut.

For a tmux session, `screen` uses tmux `capture-pane -p`: the 50 visible application rows, even while
an attached viewer scrolls in copy mode. See [Linux / tmux](terminals.md#linux--tmux).

The text is what the terminal showed at one moment. TAB does not interpret it, and it is not
evidence of a request's state: read the request with `result`, `wait` or `inspect`. Do not type
into the managed terminal to change what it shows. The text can contain secrets that the provider
printed. TAB does not write it to session records, logs or diagnostics. While a terminal call
runs, its output is staged in a temporary file in the system temporary directory, which is unlinked
as soon as it is created on macOS and, on Windows, held without sharing and deleted when it is
closed; it is gone when the call ends. Anything that keeps the command's output keeps the text.

| Recorded session | `screen` |
|---|---|
| `closed`, or a close tombstone | Refused from the records, before any terminal call |
| Surface closed or being closed | Refused from the records, before any terminal call |
| No active terminal handle, as during `launching` before the surface is bound | Refused from the records |
| Copy, handle bound to another session, or a terminal of another platform | Refused from the records |
| Ghostty or Warp | Refused before any adapter: their scripting exposes no screen text |
| Any other state, including `exited`, `failed` and an unrecognized state | Read when the ownership check passes, returned when the second check passes, refused or withheld otherwise |

A stored `exited` or `failed` state does not prove that the surface or its owner has ended; a
launch that missed its deadline, for example, can leave a provider dialog on a live surface. Once
the recorded owner has ended, or before a launching session's owner has recorded itself, the
ownership check refuses the read.

## result

Use `result` to retrieve a recorded result or wait for one particular request to finish.

```text
tabcli result SESSION [--latest | --list | --event EVENT | --request REQUEST] [--json]
tabcli result SESSION --request REQUEST --wait [--timeout-secs N] [--json]
```

```sh
tabcli result session-K7m2Qx --request request-1791285000000000000-4217-0 --wait --json
```

```json
{
  "ok": true,
  "session": "session-K7m2Qx",
  "request_id": "request-1791285000000000000-4217-0",
  "request_state": "completed",
  "result": "The program starts in src/main.rs.",
  "bridge_observed_elapsed_ms": 12438,
  "bridge_observed_elapsed_reason": null,
  "usage": null,
  "usage_reason": "not_reported",
  "usage_error": null
}
```

Read published results without changing records. Exactly one selector is allowed; `--latest` is the
default. `--list` prints event rows. With `--json`, it also includes a `requests` array, including
requests without an event; neither array includes result bodies. `--event` reads an event directly,
including older events with no receipt. `--request` follows the receipt of that exact request.
`--wait` defaults to off and requires `--request`; waiting for an unspecified latest turn is
refused. `--timeout-secs` requires `--wait` and defaults to 900 seconds.

An ordinary single Codex or Claude result can include `question_emissions` while the request is still
`pending`, and retains them after completion or close. Each item has a provider-scoped `id`
and `questions`, whose `title` and optional `options` preserve the provider's strings.
Free-text questions use `options: null`. For example:

```json
{"question_emissions": [{"id": "call_example", "questions": [
  {"title": "Which report format?", "options": ["Text", "Table"]}
]}]}
```

Codex evidence requires a request bound through injected hooks; a notify-settled unbound
request cannot have it. Claude evidence requires the original turn's native completion binding
and a newly loaded optional TAB plugin that observes completed main-loop model steps.
It reads only the final engine/core trace return with `stopReason: tool_use`; missing trace
evidence is unknown. It includes
only the model's `AskUserQuestion` question text and option labels. Its `step:N/tool:M` id
names the provider step and the call's position, not an addressed answer endpoint. It does
not report questions from subagents, other plugins, or an unbound continuation turn.
A repeated model step, an unfinished/refused question response, or a lower hook's rewrite
marks the observation incomplete. Hooks above TAB can change the response afterward;
an emission does not establish that a dialog appeared or the tool ran. Refusing the optional
question plugin does not remove the separate completion plugin.

These fields report emission, without changing request state, result text, or exit status.
`question_emitted: true` and `question_emission_count` (retained emission items, each with one
or more questions) accompany the content. `question_observation: "incomplete"` means TAB
retained a limited prefix or rejected optional evidence. `"unreadable"` means the retained
record could not be validated.
Absence of these fields is unknown; it does not prove that no question existed.
After the session becomes `ready`, `tell` can carry a known fact as another request. It
does not resolve the earlier emission.

### Question deflection

A TAB-managed Claude session has nobody at its `AskUserQuestion` dialog. A Claude session
launched with `settings claude-question-deflection on` (the default) has its question plugin
refuse a model's own main-loop `AskUserQuestion` call before any dialog, with a fixed reason that
tells the child to end its turn with the question (`QUESTION FOR CALLER: <question> Options:
<option labels>`) and the request's final marker line. That turn completes as an ordinary
Result, the emission record still holds the structured question, and the caller answers with an
ordinary `tell`. TAB waits for nothing, injects no answer and adds no transport.

Claude Code fires a settings `PreToolUse` hook beneath plugin `tool.call` hooks, so a `PreToolUse`
hook of your own for `AskUserQuestion` (one that answers before display, for example) does not
run for a call the plugin refuses. `settings claude-question-deflection off` keeps such a hook and
the dialog for sessions launched afterwards.

When the retained record holds a deflected call, the outputs that report question presence
(waited `ask`, `tell` and `reopen`, `result`, `wait`, the `status` focus object and `inspect`
request references) add `question_deflected: true` and `question_deflection_count`, and each
deflected item in `question_emissions` carries `deflected: true`. Without a recorded deflection
these fields are absent and the output is unchanged; their absence does not prove that no call
was refused. Human output adds
`question calls deflected (refused before their dialog; read the result): N`.

The evidence is that the plugin refused a call, not that the Result is a question or what the
child wrote after the refusal: read the Result and `question_emissions` before treating the
request as finished. TAB neither strips nor parses the `QUESTION FOR CALLER:` prefix. A call
is refused only when the plugin passed its streamed tool chunk in the observed main-loop step;
subagent questions, a plugin's own questions and unobserved calls reach the dialog as before,
and so does every call when the plugin's hook fails or overruns its budget. The flag is set only
on a retained item that holds the refused call's question text and option labels at its position,
which the step evidence must hold too; a refusal that cannot be attributed marks `question_observation: "incomplete"`
instead. A refusal leaves no record at all when both attempts to record it fail, or when it
happens outside the request's bound turn (an unattributed continuation turn, for example).
`wait --questions` can return an emission before its `deflected` flag is recorded, and
its cursor does not return that emission again; read `result --request` for the current flags.
Codex, Agy and Pi sessions never report deflection; Codex has the
[question notice](#question-notice) instead.

### Question notice

Codex's `request_user_input_async` tool is asynchronous: it emits the question and returns at
once, and the turn goes on. A TAB-managed Codex session has nobody at its terminal, and a child
that waits for a reply keeps its turn, and the request, open. The question notice is an opt-in
answer to that wait and is `off` by default. A Codex session launched with
`settings codex-question-notice on`, with lifecycle hooks injected and a recorded
Codex version of 0.166.0 or newer, carries one more `PreToolUse` hook that runs for that tool only.
It lets the tool run and adds this notice for the model:

```text
No person is at this session's terminal, so no reply to this question can arrive during this turn. Do not wait or sleep for one. Finish the work that does not depend on the answer, then end your turn, and end your final message with the one line `QUESTION FOR CALLER: <question> Options: <option labels>`. The caller answers in a follow-up message.
```

The question is still emitted and TAB records it as for any Codex emission. Unlike Claude's
[question deflection](#question-deflection), nothing is refused, because a refusal would cut short
work the child does while its question is open, and no `deflected` flag or deflection field is
reported. Each session keeps the decision recorded at its launch.

How to answer:

- A request that has ended with `question_emitted: true` is answered with `tell`. Its Result
  usually ends with the `QUESTION FOR CALLER:` line and can also hold finished work. TAB
  neither strips nor parses that line.
- A request that is still `pending` with an emission means the child is still working. Read the
  question with `result --request` or `wait --questions`, and wait for the request to end: `tell`
  is refused until then, and a message queued with `codex queue` does not join a running turn.

The notice is advice to the model. A child that ignores it can still wait in its turn, and then
the request stays pending as before. `inspect --json` reports `capabilities.questions.response`
as `answer_after_turn` for such a launch. The hook prints nothing for any other tool, writes no
record, and leaves your own `PreToolUse` hooks in place: Codex runs every matching hook, and one
of yours that denies the tool blocks the question. If the hook cannot read its launch record it
exits with status 1, which Codex reports as a failed hook before running the tool without the
notice. `settings codex-question-notice off`, the default, launches later Codex sessions without
it. Without the notice TAB adds nothing to the question tool, and a child that waits for a reply
keeps its turn, and the request, open.
Not verified: native Windows at runtime, Codex versions other than 0.166.0, more than one question
in a turn, a `PreToolUse` hook of your own beside this one, and subagent questions.

Successful waited `ask`, `tell` and `reopen` read the record once and add only
`question_emitted`, `question_emission_count`, the two deflection fields above when a call was
deflected, and any `question_observation` diagnostic, without question content. `result --wait` and default `wait` do the same for any ended
request. After a failed `ask`/`tell`/`reopen` wait, use `result --request` to inspect the
retained questions. Human output then prints
`question emissions retained: N` and the `result --request` command that shows them. A
count says that emissions were retained; it does not say that a question is pending, was
shown, or was answered. A pending poll without `--questions` reads no question record, and
waiting and exit behavior are unchanged. `result --list` and timeline are unchanged. Full
context attachments are unchanged;
compact context attachments also report `Questions: N emitted` when retained emissions exist. TAB has no
transport that answers a question. Opt-in [`wait --questions`](#wait) can return an emission
before completion; default `wait` and `result --wait` continue waiting.

Human output gives session, request when available, request state, TAB-observed elapsed time,
one usage line when the provider reported usage, the retained emission count, each emitted
question title and its options
with control characters escaped, result text, and error. List rows show event id,
request state, request id or `legacy`, and elapsed time. See the
[JSON field reference](#json-field-reference).

Elapsed time measures receipt creation to the published event, as TAB observed them. It is
neither model nor billing time. An uncomputable value is null with a reason.

Token usage is collected only from a signal the provider itself documents as usage; today that is
Pi (every assistant message carries `usage`), tokens only. `usage` is null or an object with
`source` (`pi_extension_agent_end`), `scope` (`request`), `coverage`, `runs`, `assistant_messages`,
`input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_write_tokens`, optional
`reasoning_tokens` (present only when every assistant message of the request reported it) and
`total_tokens`. The numbers are the sums over the assistant messages of every run of that request
until it settled, as Pi reported them; nested tool usage, compaction summaries and Pi's computed
cost are not included. `coverage` is `complete` when every run ended with an ordinary stop and
`uncertain` otherwise (an aborted, failed or retried run can leave calls unreported). `usage_reason`
is null with usage, else `not_reported` (the event carries no usage fields: legacy events and
providers that report none), `malformed` (the writer recorded a bounded `usage_error` naming the
field), `omitted_size` (the event exceeded the size limit with usage and was recorded without it; an
event that fits only without any usage field is recorded bare and reads `not_reported`) or
`no_published_result`. `usage_error` carries that bounded text and is otherwise null. Usage never
changes the request state. The same three fields appear in `--wait` replies, in both `--list`
arrays and in the timeline's request summaries. No cost is estimated or recorded.

Without `--wait`, a readable `--request` can exit 0 while reporting `pending`, `failed`,
`unresolved`, or `recovery_required`. A recorded failed event can also be read successfully. An
empty latest/event selection fails. With `--wait`, only `completed` succeeds; a terminal failure,
unresolved request, required recovery, dead owner, or timeout ends the wait unsuccessfully. If the
wait times out, query the same request again; do not send its prompt again. The request has not been
cancelled. A timed-out wait's JSON adds `failure_kind: "timed_out"` beside `timed_out: true`; the
wait reads and writes no other record to add it. `--list` can succeed with no entries. A missing receipt means the request cannot be
addressed that way; use event selection for legacy records. `recovery_required` means observation
cannot publish the completion; `sessions` is the public command that can finish those updates. Run
it for the session's workspace, then query the request again.

## wait

Wait for the first observed wait-ending condition among explicit request addresses.

```text
tabcli wait ADDRESS [ADDRESS ...] [--timeout-secs N] [--json]
    [--questions [--after-question SESSION/REQUEST/EMISSION_ID]...]
```

```sh
tabcli wait session-K7m2Qx/request-1791285000000000000-4217-0 session-P9n3Rs/request-1791285000000000000-4218-0 --json
```

Each address must be `SESSION/REQUEST`, with a TAB request id. At least one address is
required. Event names, `latest`, duplicate addresses, and paths are refused. Syntax and session
directories are checked up front; receipts are validated when that session first yields a
consistent observation. A busy session remains unconfirmed and does not block another session's
completion. An invalid address found in a pass fails the command before any successful selection;
later record deletion or damage is an error, not a pending request.

The wait ends on `completed`, `failed`, `cancelled`, `unresolved`, or `recovery_required`, or when a recorded
owner is no longer live or a closed, failed, or exited session leaves the request unresolved.
A copy's pending wait uses its recorded results and state without comparing a local PID.
For a native session an owner is no longer live only when the recorded owner's process exited or its process id now
belongs to another process, whatever session the owner record names, as dead-owner repair attests
it. A live owner with a changed TTY or process group, an attestation that could not decide (an
unbound legacy record whose recorded birth could not be inspected included), and an unreadable
owner record keep the wait going; `result --wait` follows the same rule.
As with `result --wait`, only `completed` exits successfully. If more than one address ends in
the same pass, the original input order wins, even across session groups. Sessions are observed
sequentially: there is **no global ordering guarantee** about actual completion times.

JSON contains `ended` (the selected result plus its `address`), `remaining`, and `timed_out`.
`remaining` means addresses not selected in this answer; they may be busy, unconfirmed, or already
ended. Human output has the same result lines as `result`, followed by one `remaining:` line.
See the [JSON field reference](#wait-1).

The shared timeout defaults to 900 seconds. At timeout, `ok` is false, `timed_out` is true,
`ended` is null, and all addresses remain. The command exits nonzero with
`waiting timed out; no request was cancelled or resent`. The deadline bounds polling and sleep;
it cannot interrupt an ongoing filesystem or owner observation. Each pass reads one consistent
snapshot per distinct session and releases its lock before reading the next session.

This command is read-only. It never cancels, repairs, closes, or resends any request. After a
timeout or uncertain delivery, inspect or wait on the same request; do not repeat its prompt.

With `--questions`, a retained structured question can also return control while its Request
is pending. Codex requests bound through injected hooks and Claude requests bound by the
native completion module can supply that evidence;
the tool, model and retained history must actually provide it. No prose is interpreted as a
question, and absence of evidence does not prove there was no question. Other providers keep
waiting for the ordinary ending conditions.

```sh
tabcli wait session-K7m2Qx/request-1791285000000000000-4217-0 --questions --json
```

A question return exits 0 with `ended: null`, `timed_out: false`, and a `question` object
containing the selected `address`, the unchanged `request_state: "pending"`,
`question_emissions`, and an `after_question` cursor. **Exit 0 here means an emission was
observed, not that the Request completed.** Every address stays in `remaining`, including
the selected Request. The Claim is unchanged; this return does not permit another `tell`
while the Request is pending. TAB does not send an answer or mark the question resolved.

Resume with `--questions --after-question CURSOR`, copying `question.after_question` exactly.
The cursor has the form `SESSION/REQUEST/EMISSION_ID` and applies only to that address.
All retained emissions after it are returned together; the new cursor names the last one.
Omitting the cursor returns the retained prefix again. For several addresses, repeat
`--after-question` at most once per selected address and carry forward the cursors already
observed for other addresses. The command stores no acknowledgement or cursor of its own.

A [deflected](#question-deflection) item can be returned before its `deflected` flag is recorded;
the cursor does not return it again, so read `result --request` for the current flags.

An absent or unreadable question record does not wake the caller. A retained incomplete
prefix can wake it and carries `question_observation: "incomplete"`. A supplied cursor that
cannot be found in the selected Request's readable retained evidence is an error; TAB
does not guess a new position. After a timeout, ordinary `result --request` can expose
question-observation diagnostics. Each poll reads the optional bounded record under the
same lifecycle read lock as its Request. This is polling, with no notification latency guarantee.

Within one Request, an ordinary ending condition takes precedence over an emission visible
in the same observation. The `ended` object then also includes unseen `question_emissions`,
any `question_observation` diagnostic, and `after_question` when there are retained items.
Across addresses, input order still selects the first observed condition, whether it is
an ending or an emission. Every readable address in that pass is validated before selection;
an invalid receipt or cursor is an error even if an earlier address has a question.
`result --wait` and `wait` without `--questions` retain their waiting and exit contracts; an
ended Request adds only the retained-emission and deflection counts described in
[result](#result).

## search

Use `search` when you remember text from a result but not its session or request id.
Cancelled results are excluded, like other failed results.

```text
tabcli search QUERY [--workspace PATH | --all-workspaces] [--provider PROVIDER]
    [--limit N] [--json]
```

The query and the `search --workspace` path must be Unicode text. The workspace it resolves to,
or the current directory when neither `--workspace` nor `--all-workspaces` is given, must be
Unicode text too; TAB refuses it as `ask` does.

```sh
tabcli search "entry point" --workspace /path/to/project --json
```

```json
{
  "ok": true,
  "query": "entry point",
  "limit": 20,
  "hits": [],
  "truncated": false,
  "incomplete": false,
  "incomplete_reasons": [],
  "scanned": {
    "sessions": 2,
    "events": 3
  }
}
```

Search published successful result bodies for a nonempty, case-insensitive substring. Failed events
are excluded; use `result` to read a recorded provider failure. The default scope is the canonical
current workspace. `--workspace` overrides it; `--all-workspaces` removes it; they are mutually
exclusive. Provider defaults to all providers. The limit defaults to 20 and must be from 1 through
200. This query never repairs or writes.

Search allows up to 5,000 event reads and 64 MiB of event data. It checks a ten-second time budget
between operations; that is not a hard command deadline. Human output prints tab-separated session,
provider, timestamp, request/event id, and excerpt, followed by counts and scan diagnostics. JSON
hits also include `result_command`. See the [JSON field reference](#json-field-reference). Excerpts
are limited to 200 displayed characters.

No hits exits 0, as in the example. If `incomplete` is true, read `incomplete_reasons` before
concluding that the text is absent; some evidence was skipped or unreadable. Narrow the workspace or
provider filter if the scan reaches its budget. If the default workspace cannot be resolved, pass
`--workspace PATH` or `--all-workspaces`. Invalid options and command-level read errors exit
nonzero; check the argument or path named in the error.

## doctor

Run `doctor` to investigate a missing executable, failed launch, or unavailable delivery path.

```text
tabcli doctor SESSION [--probe] [--json]
tabcli doctor --provider PROVIDER [--probe] [--json]
```

```sh
tabcli doctor --provider codex --json
```

```json
{
  "ok": true,
  "session": null,
  "provider": "codex",
  "probe": false,
  "checks": [
    {
      "id": "provider_version",
      "availability": "unknown",
      "reason_code": "probe_not_requested"
    }
  ]
}
```

Observe a session or provider, exactly one of the two. `--probe` defaults to off; it enables bounded
local capability/version probes, with a shared five-second probe budget. The Codex hook-trust
exchange has its own additional ten-second maximum. It does not launch a model turn,
deliver a prompt, start a daemon, repair records, or change settings. Historical launch
configuration and current observations are reported separately.

The `state_root` check reports `available` for `state_root_private`, `unavailable` for
`state_root_not_private`, and `unknown` for `state_root_absent` or `state_root_unreadable`.
A selected path that resolves to a non-directory gives `state_root_not_private`. A path
below a non-directory gives `state_root_unreadable`.
A root privacy failure refuses session creation by `ask`, `reopen`, or `self-test`.
Settings setters, `consent revoke`, and `consent reset` also refuse when removing a macOS ACL
or changing a Windows owner would require an existing TAB entry and the directory has none.
For other root privacy failures they warn on stderr and attempt their writes. See
[local records](security-and-data.md#local-records) for the ownership and ACL limits.

The report starts human output with `scope`, describing the inputs used by these checks:

- `session` is the requested session id, or null in provider-only mode; `provider` is the
  recognized provider, or null when absent or unrecognized.
- `executable` is the locally validated absolute executable path, or null. For a copy,
  `executable` and `executable_source` are null and `configured.provider_path` retains the recorded path.
  `executable_source` is `launch_record` for a validated manifest path, `resolved_path` for
  provider-only PATH resolution, or null. Session paths are never replaced through PATH.
- `current_version` is the result of a successful version probe; otherwise it is null.
  `configured.provider_version_at_launch` remains separate historical evidence.
- `model` and `effort` are the manifest's launch overrides, not effective runtime settings;
  both are null in provider-only mode.
- `workspace` is the manifest workspace or the current directory, or null if the scope-only
  current-directory lookup fails or finds a path that is not Unicode text. In provider-only mode
  (`--provider`), doctor refuses a current directory whose path, or the directory it resolves to,
  is not Unicode text, as `ask` does. A session whose manifest cannot be read is still reported,
  with a null `workspace` in that case. The provider's `--version` probe runs in a scratch
  directory, except the one that decides `terminal_selection` inside an hc terminal (below),
  which runs as `ask`'s does, in the directory you run `doctor` from; some provider checks
  run in this workspace. This field does not name every probe's working directory.
- `probe` records whether `--probe` was requested. `probe_budget_ms` is the shared 5000 ms
  budget captured at report start, not a fresh allowance for each probe.
- `consent_state` reuses the `state` from the existing `workspace_consent` observation, or
  is null when that state was not observed, including provider-only mode.

Scope is not proof of an effective runtime configuration or of delivery.

In provider mode the `terminal_selection` check reports, as `evidence.terminal`, the terminal
`ask` would choose without `--terminal`. Inside an hc terminal it also has `evidence.fallback`,
the terminal used where Herdr does not admit the provider. Where the provider's installed
version decides between the two (today Codex on macOS and Linux), the check carries the
outcome of the version check: with `--probe` and a version `ask` accepts, the chosen terminal;
otherwise `terminal` is null, `evidence.herdr_requires` names Herdr's version requirement, and
the reason is that of the `provider_version` check (`probe_not_requested`,
`executable_unavailable`, `version_probe_failed`, `version_unsupported` or
`version_unrecognized`). For that choice alone the version probe runs first, as `ask` runs
it: the same command, in the directory and environment you run `doctor` from, read the same
way, with doctor's output cap and process cleanup. Otherwise the `--version` probe runs in a
scratch directory, with `AGENT_BRIDGE_NATIVE_SESSION_DIR` removed besides the provider's own
removals, after the terminal checks. Doctor never checks that it runs inside the calling Herdr
terminal, which `ask` does before it launches on Herdr.

On Linux, the `platform` check reports a supported platform. When the default selection is tmux, the `tmux` check reports
`tmux_found`, `tmux_too_old`, or `tmux_unavailable`. tmux must be executable on an absolute
`PATH` entry and at least version 3.2. As with provider versions, `tmux -V` runs only with
`--probe`; without it no tmux version is read.

The session `owner` check is `unavailable` / `owner_exited` or `owner_identity_mismatch` only for a
bound owner attested gone or changed; a bound owner whose attestation could not decide is
`unknown` / `owner_unverified`, even when its process id looked absent.
For a copy, owner liveness is unknown and the surface probe cannot confirm a local terminal.
The report omits local installation, provider-adapter and shell diagnostics for that session, including with `--probe`.

Session reports append a `hold` check after the other record checks: `available` / `not_held`,
`unavailable` / `session_held`, or `unknown` / `hold_unreadable`. A held session's next action
names `hold SESSION --release` only when it is known not to be closed; a closed session retains
its hold as a record and cannot release it.

Session reports include a `launch_stage` check that reads the host record (`launch-host.json`)
for the session's launch receipt. On macOS, iTerm2, WezTerm and Herdr record capture stages
(`awaiting_host`, `host_started`, `environment_preparing`, `environment_ready` and
`launch_shell_starting`) and failures such as `capture_timeout`. See
[shell startup files](terminals.md#shell-startup-files-iterm2-and-wezterm).
On Linux and Windows, Herdr can record `input_flush_failed` or `launch_shell_exec_failed`
after the bound host verifies its process birth. The failure-only record uses `awaiting_host`
as its last recorded stage. Use `inspect SESSION --timeline` for the underlying error. With
no such record on these platforms, Herdr reports `unavailable` / `launch_stage_not_applicable`.
The check reports one of the following reason codes:
`launch_stage_observed`, `launch_host_failed`, `launch_host_not_recorded` (no record: a session
from an earlier release, another terminal, or a launch that did not reach surface creation;
absence is not evidence that the host never started), `launch_host_identity_mismatch`,
`launch_host_record_unreadable`, `launch_host_schema_unsupported` and
`launch_stage_not_applicable`. Owner and provider records can show that the launch went further.

For native macOS iTerm2, WezTerm or Herdr sessions and their provider-only probes, the
`shell_environment` check runs shell preparation once with `--probe`, in the caller's current environment,
within the remaining shared probe budget. It reports the outcome (`shell_environment_ready`,
`shell_environment_failed`, `shell_environment_probe_budget_exhausted`), elapsed milliseconds,
the budget in milliseconds that the preparation enforced, the variable count, stopped background processes and a numeric exit status or
signal; never the startup files' output or any environment value. It is not a reconstruction
of the terminal's own environment. Without `--probe` it is `shell_environment_probe_not_requested`;
on another platform or terminal `shell_environment_probe_not_applicable`; when the terminal
cannot be determined `shell_environment_probe_context_unavailable`. The probe runs your
startup files, which can have side effects. A doctor capture timeout reports
`shell_environment_probe_budget_exhausted` because the shared probe budget is shorter than the
ten-second launch limit. Check the launch's `launch_stage` for the outcome and the capture budget
available to that launch.

Session reports add an `origin` check, and `observations` gains `origin` and
`origin_observation` (see [origin observation](#origin-observation)). The check is `available` /
`origin_external` for an initial request from outside TAB, `available` / `origin_live` when the
origin's attested owner is live, `unavailable` / `origin_ended` when the origin ended and this
session is not closed, `available` / `origin_ended_session_closed` when both have ended, and
`unknown` / `origin_unverified` otherwise, including when the session's own records could not be
read consistently. Only `origin_ended` suggests a command: an explicit `close-session` of this
session, if you no longer need it. The origin observation grants no close authority.
`doctor --provider` has no origin check.

`codex_lifecycle` reads only this session's records. Its `evidence.source` is `session_records`;
`launch_mode`, `input_hook_observed`, `stop_candidate_observed`, `observer` and `terminal_outcome`
each have `observation: observed|not_observed|unavailable`. An observed field has `record`;
an unavailable field has `reason`. Missing legacy records say `not_observed`. The row stays
`unknown`: it does not certify effective configuration. Human output prints the same evidence
object that `--json` places in `checks[].evidence`.

- `launch_mode.record` contains `lifecycle_hooks` (`injected|not_injected`), `reason`,
  `codex_version`, `vector_codex_version` and schema. A version mismatch adds `warning`.
- `claim_token` selects the current claim, otherwise the last request's claim.
  `input_hook_observed.record` contains the binding identity and `bound_unix_ms`;
  `stop_candidate_observed.record` includes `observed_unix_ms`, without candidate answer text.
- `observer.record` reports the recorded `armed`, `suspended` or `settled` state, reason,
  offset and observation time when present. `settled` is diagnostic, not publication proof.
- `terminal_outcome.record` comes from the last request's committed event, following the
  ordinary result publication rules. It includes request/event ids, provenance, request state,
  time and kind (`task_complete`, `turn_aborted`, `agent-turn-complete`, or `not_observed`).

Only with `--probe`, `codex_hook_trust` starts the installed Codex with the exact hooks override
this TAB executable would inject, then sends stdio JSON-RPC `initialize`, `initialized`, and
`hooks/list` with this workspace. It ends the process tree after the response or ten seconds.
It creates no TAB scratch files or configuration writes. This is `source: current_probe`,
not evidence about a session's live configuration or hook execution. Each of TAB's two keys
reports `trustStatus`, `currentHash`, `expected_hash`, `hash_matches`, and `diagnostic`:
`normalization drift` when the hashes differ. The override and the report add the
[question notice](#question-notice) hook's key as a third only when a new launch would inject it:
`codex-question-notice` and `codex-lifecycle-hooks` both `on` and a stable Codex 0.166.0 or newer.
All reported keys trusted and matching means `available`;
untrusted/modified/mismatched means `unavailable`. Missing executable/keys, malformed replies,
errors and timeouts report `codex_hook_trust_unavailable` with a reason. Batch-only launchers
that require a disk forwarder are unavailable for this file-free probe.

The notify budget applies whenever a current request may still depend on notify: no binding
has been observed, or launch did not record injected lifecycle hooks. With both injection and
a binding it reports `available` / `codex_notify_payload_not_required`, even if the observer
is suspended; this never restores notify authority.

For Codex, `checks` includes `codex_notify_payload_budget`, an estimate of the pending turn's
`notify` command line against the native Windows limit of 32,767 UTF-16 units (see
[providers](providers.md#codex)). It reads the sizes of the framed prompt that the pending-turn
record keeps for the initial turn and for each `tell` follow-up, computes nothing beyond them, and
sends nothing. It is an estimate, not a measurement: the JSON-escaped framed prompt as sized before
delivery (the Windows console paste can drop a non-BMP character, so the delivered text can be
smaller), plus an allowance of 300 units for the payload's other fields and Codex's argument
quoting, plus the length of the doctor's own executable path, which stands in for the notify
executable fixed at launch because the records do not retain it. The real command line can be
larger or smaller: Codex's argument quoting adds a backslash for every quotation mark in the
payload, so text with many quotation marks is undercounted by that many units. `evidence` carries `prompt_chars`, `escaped_units`,
`envelope_units`, `limit_units`, `answer_budget_units` (the remaining units an answer can take),
`threshold_units` (4,096), `executable_source` (`doctor_executable`), `pending_request` when the
receipt is readable, and `source`: `pending_turn_record` for the retained sizes, or
`initial_prompt_record` when a pending turn installed before this version carries none and the
preserved initial prompt still exists. Off Windows it is `available` /
`codex_notify_payload_no_limit` with the same evidence. On Windows it is `unavailable` /
`codex_notify_payload_over_limit` when the estimate alone reaches the limit (the completion has
probably failed to reach TAB), `unavailable` / `codex_notify_payload_near_limit` when fewer
than 4,096 units remain for the answer, and `available` / `codex_notify_payload_within_limit`
otherwise. It is `unknown` / `session_required` without a session, `unknown` /
`codex_turn_not_pending` when no Codex turn is pending (read under the session's shared
lifecycle lock, a pending-turn record belongs to an ended turn once its Claim is no longer
current, a Close is committed or a completion journal exists, readable or not; doctor repairs
none of these), and `unknown` / `codex_pending_prompt_unavailable` when a writer holds that
lock or its lock file is missing for a turn that looks unfinished, when the pending-turn
record, the Claim or the Close record cannot be read or the completion journal cannot be
inspected, or when a turn installed before this version has lost its initial prompt record.
If the request stays pending while the session is working after a long turn, read the answer
from Codex's rollout record and close the session; never resend. Otherwise keep prompts and
requested answers short on Windows.

For Claude, `checks` includes `claude_completion` and `claude_completion_diagnostic` after
`claude_messaging`. They read only this session's completion records, each with its own bounded
read (16 KiB) and without the session lock, so they are not one snapshot. They repair nothing,
start no helper, read no provider policy or settings, and send nothing. `evidence.source` is
`session_records`; with `doctor --provider claude` it is `no_session_scope`, every field is
`observation: not_read`, and both rows are `unknown` / `session_required`. Each field reports
its `file` and an `observation`: `observed`, `not_observed`, `unrecognized` (a schema, revision or
mode that this binary does not know; the known numbers and `expected_schema` or
`expected_revision` are shown), `malformed` (with `fault`: `invalid_json`, `truncated_json`,
`schema_mismatch` or `invalid_conversation`), or `unreadable` (oversized, not a regular file,
changing or invalid UTF-8, with `reason` and `limit_bytes`). Record text is sanitized and cut
to 1,024 characters (64 for an unknown mode name).

`claude_completion` carries `mode` and `readiness`. An observed mode has `mode`, `reason` and
`claude_version_at_launch`; observed readiness has `revision` and `session_start_conversation`,
the conversation of the latest recorded `session.start`, which `/clear` can change without a new
record. Known rejected records explain a refusal, while valid historical readiness remains
`unknown`. Delivery admission reads its own records and gates for every delivery:

- `unknown` / `claude_completion_readiness_recorded`: native_v1 mode and valid readiness.
  This does not prove that the module is still loaded, that messaging works, or that a request
  will complete.
- `unknown` / `claude_completion_readiness_not_observed`: native_v1 mode without a readiness
  record. The recorded version and settings do not prove that the module ran.
- `unavailable` / `claude_completion_mode_absent`: no mode record. TAB applies legacy
  completion treatment while it is absent, but this does not establish the session's age:
  a launch still preparing or one that failed before completion preparation can also lack
  the record. Inspect the launch state and terminal before choosing recovery.
  `unavailable` / `claude_completion_legacy_stop`: an explicit `legacy_stop` mode. New tells are
  refused in both.
- `unavailable` / `claude_completion_mode_unrecognized`, `claude_completion_mode_malformed`,
  `claude_completion_readiness_unrecognized` or `claude_completion_readiness_malformed`: a record
  that this binary refuses.
- `unknown` / `claude_completion_mode_unreadable` or `claude_completion_readiness_unreadable`:
  doctor's bound refused the read, so the state is not known from it.

`claude_completion_diagnostic` is always `unknown`: the latest rejection never decides
availability. `claude_completion_diagnostic_recorded` shows its `event`, `reason` and `truncated`.
`truncated` describes only doctor's display excerpt of the stored text. The writer already
limits each event and reason to 1,024 characters without recording whether it cut the original;
`truncated: false` therefore does not establish that the original rejection text was preserved
in full. Display sanitization can also expand stored text before doctor applies its own limit.
The record has no request id and no time, so it cannot identify which request was rejected
or show that the rejection is recent. `claude_completion_diagnostic_not_recorded`
does not show that nothing was rejected. The other reasons are
`claude_completion_diagnostic_unrecognized`, `_malformed` and `_unreadable`, whose text is not
shown. Neither row shows a retained unmarked candidate; use [inspect](#inspect) for it.

For Pi, `checks` includes `pi_provider_credentials`. With a session's explicit
`provider/model` and `--probe`, Pi's local, non-refreshing auth check reports
`evidence.status` as `ready`, `not_ready`, or `unknown`, alongside `provider`, `authType`,
`exit_code`, `model`, and `executable`. The last two identify the intended target where
known, even on an early return; their presence does not mean a probe ran. The detail explains
the reason; `ready` means configured, not accepted.
Without a session model (including `doctor --provider pi`) or without `--probe`, the
status is `unknown`. Pi confirms model resolution before the provider check; no default
model or provider is guessed, no credential is printed, and no model call is made.

Human output prints checks, availability, reason codes, detail, evidence, and suggested next
actions. Availability is `available`, `unavailable`, or `unknown`. See the [JSON field
reference](#json-field-reference).

A completed report exits 0 even when checks are unavailable or unknown. `ok` means the report was
produced, not that delivery will work. Parser and report-generation errors fail. A missing
executable, unreadable ownership evidence, or unavailable messaging appears with a `next_action`.
Follow that action, or the suggested `next_command` argument array. In the example, add `--probe` to
read the installed version. A passing version check alone does not prove delivery will work.

## self-test

Run `self-test` to check a real initial request, follow-up, and close with your installed setup.

```text
tabcli self-test PROVIDER [--workspace PATH] [--terminal TERMINAL]
    [--model MODEL] [--effort EFFORT] [--yolo] [--timeout-secs N] [--isolated] [--json]
```

```sh
tabcli self-test codex --workspace /path/to/project --json
```

```json
{
  "provider": "codex",
  "isolated": false,
  "session": "session-T3b8Wq",
  "outcome": "passed"
}
```

This opens a visible surface and makes real model calls through the public commands. It checks the
initial result, a follow-up result, and cleanup. Workspace, terminal, model, effort, bypass, and
JSON options follow `ask`; prompts and titles are generated internally. `--timeout-secs` defaults to
120 per command, not for the entire test. Cleanup calls `close-session` with
`--timeout-secs 10` and a 15-second outer budget so the child can report its timeout before
self-test ends it. These budgets do not guarantee that the close finishes.

Both turns ask: `No tool, command, or file is needed. Reply with exactly this marker and
nothing else: <marker>`. The result must still equal the generated marker exactly.
On an Agy result timeout, self-test reads `doctor SESSION --json` before cleanup. If it
reports a tool confirmation for that request, the step's `reason` includes the tool and
approval observation. Without that evidence, the timeout reason is unchanged. The step
remains `timed_out`; TAB does not answer the approval or resend the request. `result`
and `inspect` retain their existing output; use `doctor` for this Agy log diagnosis. On a
Pi result timeout, self-test calls `doctor SESSION --probe --json` within doctor's five-second
probe budget plus five seconds and appends the same session's credential readiness to the step
reason. The Pi diagnosis requests the full set of applicable doctor probes. On macOS iTerm2,
WezTerm or Herdr, shell preparation can run your zsh startup files if enough probe time remains.
This is a configuration observation, not proof of why the turn timed out; the request stays pending
and claimed until ordinary cleanup closes the session.

`--isolated` defaults to off. Normally the test uses the ordinary state root, including its settings
and consent records. Isolation creates a private directory; ordinary settings and consent do not
apply. The directory remains afterward. In either mode, the test closes only sessions it created,
retains closed records, and never resends uncertain input. The test uses `ask`’s workspace-consent
rules, including reuse of verified existing trust. It does not grant consent for an untrusted
workspace. `--isolated` separates TAB records, not provider trust stores.

Before it creates a private directory or runs any public command, the test resolves the workspace
and applies [`ask`](#ask)'s launch admission. The ordinary mode uses the ordinary state root's
`codex-memory-workspace` setting. The isolated mode copies no setting and always uses the default,
`refuse`, so it refuses the Codex memory workspace and adds `Isolated self-test uses default
settings; use ordinary self-test with the allow setting to permit this workspace.` to the reason. A
refused test runs no `ask`, discovery, or cleanup. Its report has `outcome: "failed"`, null
`session` and `session_state`, one step `{"name": "admission", "outcome": "failed", ...}` with the
reason, and empty `cleanup_sessions`. The report gives the ordinary root when it is Unicode text.
Human output prints `state root: not created` for a refused isolated test and
`state root: not Unicode text` for an ordinary root that cannot be represented.

Human output reports the mode, CLI, terminal, state root, session, each step, cleanup, and overall
outcome. In JSON, read each failed step’s `reason` and `request_address`. See the [JSON field
reference](#json-field-reference).

Exit 0 requires a fully verified round trip and cleanup. Outcomes are `passed`, `failed`,
`timed_out`, `unsupported`, and `not_verified`. Authentication failures, unsupported delivery, trust
dialogs, wrong results, or unverified cleanup prevent success. Read the failed step's `reason`.
A failed command's [`failure_kind`](#failure_kind) hint decides its step outcome when present:
`delivery_uncertain` is `not_verified`; otherwise `timed_out`, or an existing `timed_out: true`, is
`timed_out`; `unsupported` is `unsupported`. Without a recognized hint, including from an older
executable, the step keeps the classification by error wording, request state and `timed_out`.
That wording classification is unchanged, including its known matches that are not capability
refusals: an unsupported record schema or a rejected double quote still counts as `unsupported`.
Cleanup that is not confirmed stays `not_verified` whatever its commands report.
Split `request_address` at `/` and run `tabcli result SESSION --request REQUEST`. Resolve
authentication in the provider CLI or answer a trust dialog yourself. If cleanup failed, inspect the
reported session and use `close-session SESSION --explicit`; do not rerun the model prompt to test
cleanup. An unconfirmed close is `not_verified`, including a close that times out. Its reason
names the session and includes the recorded launch error when a failed launch retained a surface.
A closed session with an unverified residual surface makes cleanup `not_verified` even when
close itself succeeded. If self-test's explicit close confirms that surface is gone, cleanup passes
even though the launch failed.

## consent

Use `consent` to inspect or stop TAB's reuse of workspace trust for a directory. The `PATH`
operand must be Unicode text. TAB names `consent PATH` in the refusal. The directory it resolves
to must be Unicode text too; TAB refuses it as `workspace` before it reads or writes the state
root.

```text
tabcli consent inspect|revoke|reset PATH [--json]
```

```sh
tabcli consent revoke /path/to/project
```

```json
{
  "schema": 1,
  "identity": {
    "path": "/path/to/project",
    "volume": 16777234,
    "file": 2849017,
    "created": 1791284000000000000,
    "owner": "501"
  },
  "source": null,
  "revoked": true
}
```

Inspect or change TAB's workspace consent record for an existing directory. `inspect` reads its
identity and saved record; it does not grant trust. `revoke` blocks TAB's reuse of that consent.
`reset` clears the saved source and revocation, allowing future assessment. Neither operation edits
the provider's trust store or changes its tool permission mode.

There is no default action or path. `--json` is optional and off by default but has no output format
effect: all three actions print JSON. See the [JSON field reference](#json-field-reference) for the
record fields.

Successful reads/writes exit 0. An absent TAB record is not an inspection error. Missing or
non-directory workspaces, unsafe store access, or unreadable records fail. Check the directory and
ownership named in the error; do not make a trust store writable by other accounts to get past the
check. See [security and data](security-and-data.md) for exact-workspace evidence and store
protection.

## settings

Use `settings` to choose where future sessions open their terminal surfaces, and whether a launch in
the Codex memory workspace is admitted.

```text
tabcli settings [--json]
tabcli settings windows-tab-window dedicated|current [--json]
tabcli settings macos-open-mode tab-first|new-window [--json]
tabcli settings codex-memory-workspace refuse|allow [--json]
tabcli settings codex-lifecycle-hooks on|off [--json] # default: on
tabcli settings claude-question-deflection on|off [--json] # default: on
tabcli settings codex-question-notice on|off [--json] # default: off
```

The report names the settings file beneath the state root, so a state root that is not Unicode
text is refused before anything is written.

A change holds `settings.lock` in the state root while it reads and rewrites `settings.json`. TAB
limits each sleep to the time left in a ten-second wait. If the final attempt finds the lock busy,
the change fails without writing settings. A successful attempt proceeds even if the wait ended
late. A change keeps the keys of `settings.json` that this binary does not know; 0.4.56 and earlier
drop them, so a change made with such a binary returns a newer binary's settings to their defaults.
0.4.56 and earlier change `settings.json` without taking the lock and leave `settings.lock` in
place, so a change they make at the same time can still undo one made with the lock.

`codex-lifecycle-hooks` controls hook injection for new Codex launches only. It writes TAB's
setting, never Codex configuration. Existing sessions retain their recorded launch mode and
Windows composer gate. Injection requires stable Codex 0.163.0+ and a supported executable
path; it is not proof of hook execution. See [Codex](providers.md#codex) for trust hashes,
picker recovery, transcript completion and the unbound notify fallback.

`claude-question-deflection` decides, for new Claude launches only, whether the question plugin
refuses a model's `AskUserQuestion` call and returns the question in the Result
([question deflection](#question-deflection)). Choose `off` for sessions a person watches and
answers in the terminal. Each session keeps the decision recorded at its launch
(`claude-question-mode.json`); a settings record that cannot be read at launch keeps the default
and is noted in the session's launch log. The setting is not evidence that a call was refused.

`codex-question-notice` decides, for new Codex launches only, whether the injected hooks include
the `PreToolUse` hook that lets a `request_user_input_async` call run with a notice that no reply
can arrive during the turn ([question notice](#question-notice)). It applies only when lifecycle
hooks are injected and the recorded Codex version is 0.166.0 or newer. It is `off` by default;
choose `on` when nobody watches the sessions and a child's question should end its turn instead of
keeping it open. Each session keeps the decision recorded at its
launch (`codex-question-notice.json`, with the reason when the hook was not injected); a settings
record that cannot be read fails the launch, as for `codex-lifecycle-hooks`. The setting is not
evidence that a child read or followed the notice.

```sh
tabcli settings
```

```json
{
  "settings_file": "/path/to/home/.agent-bridge/native-sessions/settings.json",
  "windows_tab_window": "dedicated",
  "macos_open_mode": "tab-first",
  "codex_memory_workspace": "refuse",
  "codex_lifecycle_hooks": "on",
  "claude_question_deflection": "on",
  "codex_question_notice": "off"
}
```

With no setting, read effective settings. Otherwise persist one setting in `settings.json` under the
selected state root. Defaults are `windows-tab-window dedicated` and `macos-open-mode tab-first`.
The Windows setting chooses the dedicated TAB window or the most recently used Windows
Terminal window; the macOS setting requests a tab first or always a new window. Each affects
creation on its platform. Later changes do not change a surface's recorded close scope. See
[terminals](terminals.md).

`codex-memory-workspace` defaults to `refuse`: `ask`, `reopen`, and ordinary `self-test` refuse a
workspace that is the Codex memory workspace or lies inside it, for every provider (see
[`ask`](#ask)). `allow` admits such launches, including Codex's own background delegations; `refuse`
restores the default. It is a launch admission preference, read at each launch, and grants or
removes no close authority over existing sessions. Isolated `self-test` does not read it.

`--json` is optional and has no format effect: output is always JSON, with `settings_file`,
`windows_tab_window`, `macos_open_mode`, `codex_memory_workspace`, `codex_lifecycle_hooks`,
`claude_question_deflection`, and `codex_question_notice`.

Successful reads/writes exit 0. Unknown setting names or values, duplicate `--json`, an invalid
settings schema, and read/write failures fail. An invalid admission value fails with
`codex-memory-workspace is refuse or allow, not "VALUE"`. Use one setting/value pair from the synopsis. For
record errors, inspect the `settings_file` path or the path in the error before changing it. A
missing record uses defaults.

## prune-sessions

Use `prune-sessions` to delete closed session records you no longer need.

```text
tabcli prune-sessions --closed-before-days N --explicit [--json]
```

```sh
tabcli prune-sessions --closed-before-days 30 --explicit
```

```text
pruned session-B2n6Yh
pruned 1 closed session(s)
```

Permanently remove eligible closed session directories. Both options are required: `N` must be a
positive supported whole day count, and `--explicit` acknowledges deletion. There is no implicit
retention policy or dry-run flag.

Both the close tombstone and status must say `closed` and be at or before the retention cutoff.
Active capabilities prevent pruning. A local owner can block pruning only while the records provide no evidence of a copy. Invalid, unsafe, or ineligible entries are
skipped; pruning never closes a running session to make it eligible.

Human output says `pruned SESSION` per removal and `failed SESSION: REASON` per session it could not
remove, then gives a count, or says `no eligible closed TAB sessions`. JSON has `ok`,
`closed_before_days`, and `pruned`, and `failed` (objects with `session` and `error`) when a
session could not be removed.

No eligible sessions is success. Invalid retention, missing acknowledgement and I/O errors can fail
the command. Correct the retention value or include `--explicit` only when you intend to delete the
records. An unreadable or malformed native owner record or an unverified native owner blocks pruning
of that session without adding it to `failed`. TAB skips a session if it cannot read the manifest
contents, close tombstone or status. Removal is per directory: if TAB cannot determine the type of
an entry named like a session, inspect the manifest's file type, resolve or recheck the session
directory, or remove the directory, it reports the session under `failed`, continues with
remaining entries and exits nonzero with `ok: false`. An error reading the state
root itself ends the run, after reporting any removals made before it. Inspect the named session
before retrying. Preserve any results you need before pruning.

## close-session

Run `close-session` when you have finished with a session or want to stop waiting for it.

```text
tabcli close-session SESSION --explicit [--with-started-from] [--timeout-secs N] [--json]
```

See the command and output in the [opening workflow](#command-reference).

`--explicit` is required because close can end a native session's surface. You can close active,
exited, or failed native sessions. A copy can be settled from its records alone when they
establish that it ended or that consumption completed. Repeating a completed close succeeds
without closing another surface; with `--with-started-from` it can still discover and close another session started from this one
(see below). TAB records the close in a tombstone and keeps the result history.

`--timeout-secs N` sets the maximum time the close may take, in whole seconds from 1 through
3600; the default is 60 seconds. The budget covers observation, ownership checks, lock waits,
process teardown, and terminal automation. It does not guarantee that the close finishes.
A timeout means the close was not confirmed and may have partly happened. A retry checks
the current records and, for a native surface action, establishes authority again.
It may still refuse the close.

TAB creates a private detached tmux server with no desktop window to end manually. Explicit close ends that server, including windows you added.
The socket file stays in the session directory until the session is pruned. It verifies the recorded server birth through a pidfd before SIGTERM;
a repeated close or a server already ended sends no further signal. Pane processes can take
a few seconds to end after close returns. See [Linux / tmux](terminals.md#linux--tmux).

Every open session loads its terminal, including finished sessions that were never closed. When
you delegate many tasks, cap the number of open sessions, count finished but unclosed ones, and
close a session before you open its replacement. If the terminal answers slowly, give the close a
longer `--timeout-secs`.

For an ordinary macOS application surface without a verified owner, explicit close requires proof that the recorded surface is absent. If it is still present, end it and repeat `tabcli close-session SESSION --explicit`.

On Windows, ordinary explicit close of a retained managed console without a verified owner
settles once the recorded console root has ended and cleanup of any recorded tab host succeeds.
While the root runs, close the console window or tab and repeat `tabcli close-session SESSION --explicit`.
A bound owner whose process may still be live and whose ownership cannot be verified prevents settlement.

On macOS, a terminal application can end while the session's processes survive, as observed
after iTerm2 was killed. If the ownership proof fails, TAB checks whether the recorded
surface is absent. Terminal.app requires its incarnation-aware absence proof. Proven absence
and owner attestation let TAB record a teardown intent, attest the owner again, and send
SIGTERM to the process group the owner leads. It sends no SIGKILL and no signal to the shell.
TAB waits up to three seconds for ESRCH to prove the group is gone, then records `closed`
with outcome `Missing`, consumes the handle, and retains the reason in `inspect`.

If disappearance cannot be confirmed, close fails and keeps the intent and handle. Check the
error and the session's processes before repeating `close-session SESSION --explicit`. A
retry with a matching, attested live owner requires fresh close authority. For Herdr, a
valid intent without a verified live owner permits explicit close on the creation record.
If the bound owner has exited, TAB settles an absent terminal, removes a finished one, or
refuses a running one without probing or signalling the saved group. For Terminal.app,
Ghostty, Warp, WezTerm and iTerm2, replay requires the matching owner record. If that
owner has exited, TAB sends no signal and completes only when the recorded group is proven
gone. EPERM, including for a group containing only zombies, is not proof of disappearance.
Observation and signal are not one atomic operation. The group's disappearance does not
prove that processes which left it ended.

For Herdr, only the recorded core's `not_found` for the local address proves absence.
With a live attested owner, explicit close on macOS and Linux can end its foreground process
group. On Windows, explicit close ends the recorded provider and then the wrapper, confirming
each exit. It skips the provider and records why if its record is missing, unreadable, foreign,
invalid, or changed during the close, or if its recorded incarnation is proven gone. If a validly
recorded provider could still be running and cannot be verified, close refuses before ending
either process and keeps the terminal handle.
If wrapper exit cannot be confirmed, the refusal reports any confirmed provider stop and the
handle stays available for a retry. On Windows, ending the wrapper also ends every process that
is then in the session's job (see [Current Windows Surface Boundary](agents/windows.md)); a
wrapper of an earlier release enters no such job.

While a native session is `launching` with no surface handle and a pending launch deadline still in the
future, close refuses without changing the session or its claim:

```text
the launcher is still creating the surface for this session (launch deadline <unix ms>); no handle exists yet and nothing was closed; close again after the deadline or once the session has failed
```

After the deadline, or once launch is no longer pending, a handle-less close proceeds. If the
launcher subsequently reports a retained Ghostty or Warp surface, the session stays closed with no new
handle. Its error names the exact surface and says it may remain and is not closed by TAB.
The warning is appended to any existing error and survives repeated close. Check the surface
in that terminal; another TAB close does not close it.

If the failed-launch handoff happens before close, while the launch still owns its claim and the
session is still `launching`, the launcher saves the proven terminal, tab, and window ids in
`terminal.json` and records `failed`. Explicit close uses that handle through
Ghostty's close script, even if no provider started. It records `closed` only after confirmed
closure; another close failure keeps the handle.

For Warp, a proven tab whose control-binding write and exact cleanup both fail is also saved
in `terminal.json`, with `failed` status and a residual-surface warning naming its ids. A confirmed
cleanup saves no handle. The retained ids do not replace Warp's missing app incarnation/control
binding, and ownerless startup authority still permits absence verification only. Recovery close
for this failure is not implemented (#87); an explicit close refuses and preserves the handle
when absence cannot be proved. Check the named tab in Warp. This failure has not been observed
live, and Warp remains not live-verified (#63).

After a successful close, and only then, TAB looks once for sessions whose initial request
names the closed session as its origin and that are not closed in their records. The scan reads
records only: per session the manifest, the close tombstone and status, and for a session that is
not closed its launch record and the one receipt of its initial request. It reads no request index,
event, owner process or surface, and it closes and repairs nothing. It uses what is left of the
close deadline, at most two seconds, and stops at 4,096 sessions, 64 KiB per record, 16 MiB in
all, or 256 sessions found. The deadline is checked between reads; a slow filesystem call can
outlast it. A scan that stops early or cannot classify a session is reported as incomplete; it
never fails the close. The answer describes the records at the time of the scan: sessions can be
created, closed or changed during and after it, and a session launched from this one but not yet
recorded is not found.

Without `--with-started-from`, human output is `closed SESSION`. When sessions were found it adds
`N session(s) started from SESSION remain unclosed in the observed records: ID ...` and
`Close a session you no longer need with 'tabcli close-session ID --explicit'.`; an incomplete
scan adds `Started-from scan incomplete; the list may omit sessions.`. JSON has `ok`, `session`,
`closed`, and `started_from` (see the [JSON field reference](#close-session-1)).

### Closing the sessions started from it

`--with-started-from` closes, after SESSION, each session that the scan listed, one level
deep: a session started from a listed session is reported, never closed. It requires
`--explicit` like the close itself; without the flag the command and its output are unchanged.
The scan is the one described above, with the same bounds, and runs only after SESSION closed.

Each listed session has the same native close requirements or record-only copy settlement as an explicit `close-session` of it. The
recorded origin grants nothing; a session that its own explicit close would refuse is refused
here with the same error. Immediately before each close, TAB re-reads the session's records
and compares them with what the scan saw. A session that is not what the scan listed is
skipped and not closed. The skip reasons are `closed_since_scan` (its records now say closed),
`source_changed` (its initial request now names another source), `session_gone` (its directory
disappeared or was replaced), `session_changed: <what>` (its status, generation, launch Claim,
initial receipt, source or current Claim changed, or its current Claim could not be read),
`byte_limit`, or one of the scan's own classification reasons such as `close_in_progress`.
A target is closed at most once and never retried.

`--timeout-secs` is the one budget for the close of SESSION, the scan and every target close.
A target reached after the deadline, or whose verification or close outruns it, is `failed`
with `time_budget_exhausted`; the remaining targets get the same verdict, so the report covers
every listed session. The scan's own two-second cap does not reserve time for the closes: a
scan that stopped early still has its listed sessions closed while the deadline permits, and
an exhausted scan with no listed session exits 0 with `incomplete: true`, which does not
establish that every session started from SESSION was closed.

After each target closes, TAB runs the same bounded scan for that target and attaches the
result to its entry, so the sessions started from a closed target are visible without being
closed. Sessions started from SESSION after the scan, or recorded only later, are not found.
Repeating the flagged command can discover and close another session started from SESSION.

Human output is `closed SESSION`, then `started-from candidates: N (scan complete|incomplete)`,
then one line per listed session in id order: `closed ID (started from SESSION); its own
started-from: K open[, incomplete]`, `skipped ID: REASON`, or `failed ID: ERROR`; then
`started-from close: C closed, S skipped, F failed`. The "remain unclosed" lines are not printed.
JSON is one object with `ok`, `session`, `closed`, and `started_from`, which adds `closed`,
`skipped`, and `failed` (see the [JSON field reference](#close-session-1)).

Exit 0 means SESSION closed and no listed session failed; skipped sessions do not fail the
command. When any target failed, the full report is printed first, JSON or human, and the
command then exits non-zero with
`close-session closed SESSION but N of M started-from session(s) failed to close; see the report`
on stderr. In JSON, `closed` is `true` and `ok` is `false` then. A failure of the close of
SESSION itself is reported as without the flag, and no target is closed. For a failed target,
check its error, then close it with its own `close-session ID --explicit` once resolved.

Exit 0 means TAB completed the close. If the id is missing, check it with `sessions`; if the
command asks for acknowledgement, add `--explicit` only when you intend to close that session. For
refused close authority, unreadable records, or terminal errors, run `doctor SESSION` and check the
surface yourself. TAB keeps the handle so you can retry the explicit close after resolving the
error. If close was interrupted, the next close uses its saved records to finish; a dead PID alone
does not establish that the surface closed. See
[ownership and close](terminals.md#ownership-and-close).

## Shared prompt and output options

Use these options only with commands whose synopsis lists them:

| Option | Default and meaning |
| --- | --- |
| `--prompt TEXT` | The value must be Unicode text. Required unless `--prompt-file` is used; the two are mutually exclusive. |
| `--prompt-file PATH` | The path must be Unicode text. TAB reads UTF-8 text, normalizes CRLF to LF, and treats `-` as a literal path. |
| `--timeout-secs N` | Positive whole seconds; defaults below. |
| `--detach` | Off. Return after launch/delivery acceptance, without waiting for a result. |
| `--json` | Off. Select structured output, except commands that always print JSON. |
| `--context-result SESSION/REQUEST` | None; up to eight attachments on `ask` or `tell`. |
| `--context-mode full\|compact` | `full`; `compact` attaches an excerpt of 4,096 + 1,024 Unicode scalar characters with the retrieval command and records `mode`, `attached_chars`, `omitted_chars`. |

`--timeout-secs` defaults to 900 for `ask`, `tell`, `reopen`, and `result --wait`, and to 120 per
`self-test` command. For `close-session`, it defaults to 60 and accepts 1 through 3600.
The value must fit the supported clock range.

Prompts must contain non-whitespace text. Control characters other than newline and tab are
rejected. TAB trims the prompt's outer whitespace. The provider adapter adds its request
correlation marker and any instructions needed to interpret it. The request receipt records
the source. `--detach` still waits for the required launch and delivery steps; it is not a
request to skip those checks. When you see `accepted` and a null `result`, use `result SESSION
--request REQUEST --wait` to wait for the result.

For `ask`, `tell`, and `reopen`, the timeout is one command deadline shared by preparation, launch
or delivery, and result waiting. Before a Session exists, the deadline bounds the automatic
Herdr caller check (also limited to ten seconds), the wait for a reopen reservation, and the
start of each write to workspace consent, the state root, the Session directory and the reopen
marker, except that making the root private and verifying it, including during consent
preparation, can finish after the deadline.
A write already in progress completes. Once TAB has written a reopen marker, finalizing or releasing
it, including publishing a child's launch refusal, can wait past the deadline to bind the child
to its source or make the source reopenable after a failure. A timeout while waiting for a result
does not cancel delivered work. A startup timeout can prevent a provider that has not started from launching. Startup has a
separate ceiling of 30 seconds or the remaining command budget, whichever is shorter, including
the wait for the lifecycle lock after an open error without a retained surface; increasing
`--timeout-secs` does not extend that ceiling. Inspect the recorded request before retrying. TAB
allows one request at a time through a claim, the exclusive right to deliver that turn. If delivery
is uncertain, it keeps the claim: another `tell` is blocked until completion or explicit close. Wait
for that request or close the session; do not resend it.

Address an attachment as `SESSION/REQUEST`, using the ids printed by `ask` or `tell`. For `result`,
pass them separately as `result SESSION --request REQUEST`. Context attachments must resolve to
published successful results before any session is created or any target is changed. Failed,
pending, unreadable, and unpublished results are rejected. Duplicate addresses and results with
unsafe control characters or missing creation times are rejected. A result containing its own
attachment delimiter is also rejected. The combined attached result bodies are limited to 256 KiB;
attach fewer or smaller results if you exceed that limit. TAB does not truncate attachments to
make them fit. Results are appended as delimited reference material and their provenance is saved as
`context_sources`. For older records without a request receipt, `SESSION/EVENT` is accepted instead.
This is reference material, not a resume of the source conversation.

`--context-mode full` is the default and keeps the attachment output unchanged. `compact`
keeps messages of at most 5,120 Unicode scalar characters whole; longer messages retain the
first 4,096 and last 1,024, separated by a visible elision with the omitted count and the exact
`tabcli result SESSION --request REQUEST` retrieval command (`--event EVENT` for legacy events).
Each compact block reports attached/total/omitted characters and completed state, plus the
number of recorded question emissions when available. Compact never changes which Results
are attachable: the whole original message still undergoes the same validation. Its rendered
excerpt, including the elision line, counts toward the 256 KiB attachment budget, allowing
long results that exceed the full-text byte budget. No mode silently shortens text to fit.
Both modes record `mode`, `attached_chars`, and `omitted_chars` on each context source;
`full` records the whole character count and zero omitted. Old receipts omit these fields.
An explicit mode requires at least one `--context-result`; repeated, empty and unknown modes
are rejected before reading sessions. `reopen` accepts neither attachment option.

Successful commands normally exit 0; parsing, execution, and I/O failures exit nonzero and print an
error on stderr. Check the exit behaviour in each command section: a successful observation can
report a failed request or an unavailable capability. After arguments have been parsed successfully,
with `--json`, every failure of `ask`, `tell` and `reopen` prints one JSON error object: with the request
address once a request exists (and the recorded request state when it can be read), and with the fields
the command already knows before one exists (`session` for `tell`, `source_session` and `gate` for `reopen`). Argument-parsing
failures of these three commands still report on stderr without a JSON error object. A JSON error
object can add the optional [`failure_kind`](#failure_kind) hint; its other fields and the stderr
text are unchanged.
Human result text has terminal control characters escaped.
The JSON examples in this reference are trimmed excerpts with invented values, not complete response schemas.

Unknown options, repeated single-value options, missing values, and invalid ids fail before the
command runs. Copy ids from command output rather than constructing them. Session ids begin with
`session-`, contain only ASCII letters, digits, hyphens or underscores, and are at most 96 bytes.
Request ids begin with `request-`, have a nonempty suffix, contain only ASCII letters, digits and
hyphens, and are at most 160 bytes.

## States and observation boundaries

Session states are `launching`, `running`, `awaiting-initial-input`, `ready`, `claimed`, `working`,
`resume-pending`, `exited`, `failed`, and `closed`. Older unknown strings are preserved; queries can
report `unknown` for unreadable state. `tell` accepts only `ready` and not held. `reopen` requires `closed` plus
provider-specific evidence. Queries accept any recorded state; they can still fail on unreadable
required records. `prune-sessions` requires `closed` records with no active capability or blocking
owner.

Hold is orthogonal to session state and refuses only follow-ups whose delivery TAB has not yet
allowed to start.

Request states reported by `result` are `completed`, `failed`, `cancelled`, `pending`, `unresolved`,
`recovery_required`, and `unavailable`; a waiting read can report `busy` when it times out without a
consistent observation. `cancelled` occurs only for a correlated provider interruption (see
[cancel](#cancel)). `accepted` is the detached command acknowledgement, not a published result.
A follow-up or initial prompt that TAB refused before anything was sent (a preparation, budget,
hold or transport refusal, or a trust-dialog failure while the session still awaits a prompt
delivered after launch) is `failed`: TAB records a failure event for the receipt whose
`error` is the refusal text and whose `provenance` is `delivery_not_sent`, with no provider
session or turn id. A failure that a provider adapter's result monitor records when the monitor
itself fails has `provenance: "monitor_failure"`; events that earlier releases recorded for the
same cause have no provenance. `unresolved` is a receipt without any event: a refusal recorded by an earlier
TAB release, a reopened-conversation refusal, or a claim-stage race. TAB never infers a
refusal from `status.error` and never repairs such receipts.
Error fallback output can use `unknown`. Request and session state are different: a session can
remain usable after a request completes, and a closed session can retain results.

`status`, `inspect`, timeline, `result`, `wait`, `search`, `doctor`, and `screen` only observe. They never repair,
recover, resend, close, or write records; `screen` also reads a terminal surface. The public `sessions` command performs repair as documented above;
its origin fields and the started-from report of `close-session` only observe.
No query treats a missing result as an instruction to deliver the prompt again.

## Environment and internal interfaces

Set `AGENT_BRIDGE_NATIVE_STATE_DIR` to choose the root for sessions, settings, and consent. Without
it, TAB uses `.agent-bridge/native-sessions` beneath `HOME`, or `USERPROFILE` if `HOME` is
absent. Provider lookup uses absolute entries in `PATH`; platform helpers also use `PATH` where
their adapters require it.

Provider trust lookup follows these environment settings:

- `CODEX_HOME`: read `config.toml` here; the default is `.codex` under home.
- `CLAUDE_CONFIG_DIR`: read `.claude.json` here; the default directory is home.
- `PI_CODING_AGENT_DIR`: read `trust.json` here; the default is `.pi/agent` under home.

On every OS, a nonempty `HC_TERMINAL_ID` together with `TERM_PROGRAM=ghostty` selects Herdr
for a provider that can run there at its installed version, and otherwise the terminal the OS
would choose with the Herdr marker ignored: Ghostty on macOS, tmux on Linux, the managed
console on Windows (Codex below stable 0.169.0 on macOS and Linux, and Codex on Windows).
Otherwise Linux uses tmux. On macOS,
`TERM_PROGRAM`, `TERM`, `ITERM_SESSION_ID`, and `TERM_SESSION_ID` select the terminal as
described under [terminal selection](terminals.md#selection-and-settings).

Use the state-root override to choose a separate registry; it is not a switch that isolates the
provider's credentials or prevents network requests. TAB runs no hosted service of its own and
stores its records locally; provider CLIs still contact their services.

The `native-*` commands and terminal host commands exist for managed surfaces, provider hooks, and
internal control. Their arguments, session-marker environment variables, and test-aid variables are
not a public interface. Do not invoke them as substitutes for public commands.

## JSON field reference

Use this reference when consuming command output in a script. The examples above omit fields; these
lists describe the success outputs, including nested objects where listed. Error output can be
shorter, as described under [shared output rules](#shared-prompt-and-output-options).

### ask and tell

Fields: `ok`, `schema_version`, `session`, `request_id`, `context_sources`, `request_state`,
`provider`, `terminal`, `terminal_session_id`, `terminal_tab_id`, `terminal_window_id`,
compatibility field `iterm_session_id`, optional `attach_command`, `result`, `provider_session_id`, `turn_id`,
`bridge_observed_elapsed_ms`, and `bridge_observed_elapsed_reason`. A detached success has
`request_state: "accepted"` and a null `result`; a waited success has `request_state: "completed"`.
For Codex and Claude, a waited success can add `question_emitted`, `question_emission_count`,
and `question_observation`, and for Claude `question_deflected` and `question_deflection_count`,
as described in [result](#result); it never adds question content.

`attach_command` is present when the active terminal handle is tmux or Herdr: the shell-quoted
`tmux -S '<socket>' attach` command, or for Herdr the `hc attach` command with the core's
`HC_SOCKET` (a PowerShell line on Windows), for watching or typing in the pane. The same turn output
used by `reopen` carries it when applicable. Text `ask`/`tell` output prints `attach: ...`.

A pre-claim Hold refusal in `tell --json` has `schema_version`, `ok:false`, `session`, and `error`, without
`request_id`; a claim-stage race can leave an unresolved receipt visible through `result --list`.

### failure_kind

An optional top-level field of a JSON error object, and of a timed-out `result --wait`. It is a
diagnostic hint about the failed command, not a delivery record or a request state:

- `delivery_uncertain`: when the command ran, TAB settled this prompt's delivery as
  uncertain: the prompt may have reached the provider. It describes that delivery attempt, not the
  request's current state. Uncertainty alone does not release the claim, but the target may already
  have completed the request. Read the recorded state with `result` or `inspect`, and do not send
  the prompt again.
- `timed_out`: the command observed its own deadline expire. This proves neither delivery nor
  non-delivery.
- `unsupported`: a provider version floor, the Codex native queue version floor, or a terminal
  platform gate refused the operation.

When more than one applies, `delivery_uncertain` wins over `timed_out`, which wins over
`unsupported`; an existing `timed_out: true` likewise takes precedence over `unsupported`.
Absence means unknown or not classified, never not sent. No value permits an automatic retry.
`schema_version` stays 1, and `ok`, `error`, `request_state` and `timed_out` keep their meanings;
command fields override the hint. The field is not persisted, so `result`, `inspect` and the
timeline do not report it for a recorded failure. Text alone supplies no hint: recorded provider,
launch and wrapper failures, helper and terminal-automation output, `close-session` stderr,
argument errors, and other adapter or platform refusals and deadlines. When such text is the
cause of an uncertain delivery, that delivery still supplies its own `delivery_uncertain`.

### hold

Fields: `schema_version`, `ok`, `session`, `held`, `changed`; malformed intent adds
`previous: "malformed"`. Errors have `schema_version`, `ok:false`, `error`, and `session` when
resolved by the command. `changed` means the hold intent changed.

### cancel

Success fields: `schema_version`, `ok`, `session`, `request_id`, `state` (`requested`),
`created_unix_ms`. Refusals return `schema_version`, `ok: false`, `session`, and `error`;
parse errors may omit `session`.

### self-test

Fields: `schema_version`, `bridge_version`, `provider`, `provider_version`, `terminal`,
`state_root`, `isolated`, `marker`, `session`, `session_state`, `outcome`, `elapsed_ms`, `steps`,
and `cleanup_sessions`. Steps contain `name`, `outcome`, `elapsed_ms`, `request_address`,
`event_address`, and `reason`; cleanup entries contain `session`, `session_state`, `outcome`, and
`reason`. An Agy result timeout can append the same request's tool-confirmation observation
from `doctor` to the existing step `reason`; a Pi result timeout can append the session's
provider credential readiness. No field is added. A step's outcome uses a command's
[`failure_kind`](#failure_kind) hint as described in [self-test](#self-test). `state_root` is null
only in an admission refusal for an isolated test or an ordinary root that is not Unicode text.
That report has one step, `admission`.

### settings

Fields: `settings_file`, `windows_tab_window` (`dedicated` or `current`), `macos_open_mode`
(`tab-first` or `new-window`), `codex_memory_workspace` (`refuse` or `allow`),
`codex_lifecycle_hooks` (`on` or `off`), `claude_question_deflection` (`on` or `off`), and
`codex_question_notice` (`on` or `off`). There is no `schema_version`.

### sessions

Each array entry contains `id`, `provider`, `workspace`, `title`, `yolo`, `state`, `terminal`,
`terminal_session_id`, `terminal_tab_id`, `terminal_window_id`, `iterm_session_id`,
`created_unix_ms`, `updated_unix_ms`, `error`, `model`, `effort`, `resumed_from`, `results`,
`origin`, and `origin_observation`. The event count is not a count of successful published
results. The origin fields are described under [origin observation](#origin-observation).

### status

The envelope contains `schema_version`, `ok`, `filters`, `sessions`, `incomplete`,
`incomplete_reasons`, and `scanned`. Filters contain `workspace` (canonical path or null),
`all_workspaces`, `provider` (or null), and `include_closed`. Scan counts contain `sessions`
(observation attempts after scope filtering) and `listed`. Each incomplete reason has
`session` (null for a root-level problem) and `reason`.

Each session contains `id`, `provider`, `workspace`, `title`, `model`, `effort`, `yolo`,
`created_unix_ms`, `state`, `generation`, `updated_unix_ms`, `error`, `turn_claimed`,
`recovery_required`, `unreadable_requests`, `request_index_error`, `active_request`,
`latest_result`, `owner`, `attention`, `derived_from`, `result_command`, `origin`, and
`origin_observation`.
`held` is true for a valid hold, false for an absent record (including legacy sessions), or null
with `hold_error` when the record cannot be read. A true value adds attention `held`; null adds
`records_partially_unreadable`. `residual_surface` follows inspect's optional-field rule below.

`active_request` is null or contains `request_id`, `request_state`,
`bridge_observed_elapsed_ms`, and `bridge_observed_elapsed_reason`.
`latest_result` is null or contains `event_id`, `request_id`, `request_state`, and
`created_unix_ms`; it never includes the body. Legacy results can have a null request id.
The question focus among them can add `question_emitted`, `question_emission_count`,
`question_deflected`, and `question_deflection_count`.
`owner` contains nullable `process_alive`, `identity_matches`, and `error`.
For a copy, `owner` is the object `inspect` reports.
`derived_from: "observation"` marks attention and the request objects as judgments.

Attention flags are `cancel_requested`, `held`, `delivery_unconfirmed`, `launch_timeout`, `launch_failed`,
`launch_uncertain`, `claim_without_receipt`, `recovery_required`, `owner_exited`,
`owner_identity_mismatch`, `owner_unverified`, `records_partially_unreadable`,
`request_index_incomplete`, `residual_surface_unverified`, `session_failed`, `session_exited`,
`origin_ended`, and `question_emitted`. No flag supplies repair or close authority.

### Origin observation

`status` sessions, `sessions` rows, `inspect` and `doctor` `observations` carry the same two
fields. `origin` is the id of the managed origin session, or null. `origin_observation` is:

```json
{
  "kind": "managed",
  "request_id": "request-example",
  "stored_state": "closed",
  "ended": true,
  "reason": "recorded_closed",
  "detail": null,
  "derived_from": "records"
}
```

`kind` is `managed`, `external`, or `unknown`. `request_id` is the initial request whose receipt
named the origin, or null. `stored_state` is the origin's recorded state, or null when it was not
read. `ended` is true, false, or null when it could not be decided. `detail` is a nullable
explanation. `derived_from` is always `records`.

The origin is taken only from the receipt of the claim that the session's launch record names.
No other receipt replaces it: a follow-up from another session, an older timestamp, or a
`resumed_from` source never becomes the origin. A reopened session's origin is the caller of
`reopen`. The recorded source is the caller's environment at the time of the request, not an
authenticated identity.

| `reason` | `kind` | `ended` | Meaning |
| --- | --- | --- | --- |
| `recorded_closed` | managed | true | The origin's close tombstone or status records `closed`. A status that has not caught up with the tombstone is named in `detail`. |
| `recorded_failed`, `recorded_exited` | managed | true | The origin's status records that state. |
| `owner_exited` | managed | true | The origin's bound owner process is attested gone. |
| `owner_reused` | managed | true | The owner's process id now belongs to another process, which grants no authority. |
| `owner_live` | managed | false | The owner is attested live; `detail` notes a process-id-only record. |
| `owner_unverified` | managed | null | A copied origin, no owner record, an unbound or foreign one, an unreadable one (the 128 KiB owner bound included), or an attestation that could not decide. |
| `origin_missing` | managed | null | No session directory with that id in this state root; a pruned, deleted or foreign session looks the same. |
| `origin_unreadable` | managed | null | A linked or damaged directory, manifest, status or tombstone. |
| `origin_unverified` | managed | null | A recorded state this version does not know. |
| `origin_busy` | managed | null | The origin's records changed while they were read. |
| `origin_budget_exhausted` | any | null | The read budget ran out. |
| `origin_external` | external | null | The initial request came from outside TAB. |
| `initial_request_unavailable` | unknown | null | No launch record, an invalid one, or no receipt for its claim, as for sessions launched before 0.0.7. |
| `initial_receipt_unreadable` | unknown | null | The initial request's receipt could not be read. |
| `source_unavailable` | unknown | null | The initial receipt records no source. |
| `invalid_source` | unknown | null | The recorded source is not a session id or names the session itself. |

Only the origin itself is read, in the same state root, through bounded regular-file reads: at
most 100 ms, 64 KiB per record (128 KiB for the owner) and 768 KiB per origin. No lock is taken and no record is written;
origins of origins are not followed.

### close-session

Success fields: `ok`, `session`, `closed`, and `started_from`. There is no `schema_version`.
`started_from` contains `open`, the sorted ids of sessions found (at most 256);
`incomplete`; `incomplete_reasons`, at most 64 objects `{session, reason}` where `session` is null
for a root-level reason; `additional_incomplete_reasons`, the count of reasons beyond 64; and
`scanned` with `sessions` (sessions examined, excluding the closed one) and `listed` (the length of
`open`). A reason starts with a code and may add context after a colon: one of the
[origin observation](#origin-observation) reasons for initial evidence,
`records_unreadable`, `close_in_progress`, `session_changed`, `time_budget_exhausted`,
`entry_limit`, `byte_limit`, `open_limit`, `root_unreadable`, or `entry_unreadable`. `incomplete:
false` does not mean that no session will be launched from the closed one later.

With `--with-started-from`, `started_from` keeps those fields, where `open` is the list of
candidates before any target close, and adds `closed`, `skipped`, and `failed`, each in
candidate order and together covering every id of `open`. `closed` holds objects
`{session, started_from}`, where `started_from` is the same report-only scan object for that
closed target (its `open` sessions are listed, not closed). `skipped` holds `{session, reason}`
with `closed_since_scan`, `source_changed`, `session_gone`, `session_changed: <what>`,
`byte_limit`, or a scan classification reason. `failed` holds `{session, error}`, where `error`
is the target's own close error or `time_budget_exhausted`. `closed` at the top level says that
the named session closed; `ok` is `true` only when `failed` is empty, and the command exits
non-zero after printing the object when it is not. The object is still printed without a
`schema_version`.

### inspect

Fields: `schema_version`, `ok`, `session`, `provider`, `workspace`, `title`, `stored_state`,
`generation`, `created_unix_ms`, `updated_unix_ms`, `error`, `exit_code`, `configured`,
`resumed_from`, `workspace_consent`, `owner_process_alive`, `owner_identity_verified`, `owner`,
`recovery_required`, `turn_claimed`, `unreadable_requests`, `request_index_error`,
`recorded_events`, `latest_result`, `requests`, `capabilities`, `origin`, and `origin_observation`.
For an active tmux or Herdr handle, inspect includes [`attach_command`](#ask-and-tell) when TAB
can format an attach command for the recorded endpoint on this platform, the handle is bound to
this session and the session is not a copy.
A Claude session can add `provider_completion` when the reader lock and the current Claim allow
its completion candidate to be read; see [Claude Code](providers.md#claude-code).
`configured` contains `model`, `effort`, `yolo`,
and `provider_version_at_launch`. `capabilities` contains `schema_version`, `observed_unix_ms`,
`cancel`, `tell` and `questions`, as described under [inspect](#inspect). Request references include `request_id`, `created_unix_ms`,
`source`, `event_id`, `context_sources`, `active`, and the two elapsed-time fields described under
`result`.

Owner inspection separates a known identity mismatch from an attestation that cannot decide. For any
owner record, `owner.identity_matches: true` means every recorded identity field matched;
`false` means a verified mismatch of a recorded field, with `owner.error: null`. This also
applies to intermediate macOS records containing birth and TTY but no process groups; it
does not assert that unrecorded fields were verified. PID-only or otherwise unattested
records keep the match null; an unreadable identity also keeps it null and reports an error.
So does a Windows owner whose live process has the recorded creation time and another
executable path: that contradiction is not a verified mismatch.
For a native session, launch repair can fail an unconfirmed launch on verified PID reuse, and status and doctor report
`owner_identity_mismatch`; a pending public wait ends as unresolved only when the process id was
reused. A verified intermediate
record can therefore report an available owner in doctor; an inspection failure remains
unverified. These effects apply to macOS intermediate records as well as Windows records.
Completed Results still take precedence. These observations alone grant no general Surface
close authority.
Inspect reports native owner attestation whatever session the record names. For a copy,
inspect and its prediction of dead-owner repair leave local owner liveness unknown. An
unbound legacy record, and a record of another managed session, report only that liveness:
`owner.process_alive` (with `owner.identity_matches: false` when the process id now belongs to
another process, and the reason in `owner.error` when the attestation could not decide), never a
verified control identity, and `owner_identity_verified` is false. For a record of another session
`owner.error` is otherwise `owner record belongs to another session`.

`held` is true, false, or null with `hold_error`, using the same rules as `status`.
`cancel` is null when absent, otherwise `{request_id, requested_unix_ms, state}`; `state`
is `requested`, `applied`, `not_applied`, or `unreadable`. Unreadable evidence includes `error`
and may have null identity and time. Status adds `cancel_requested` only for an active Claim
whose cancel is still requested. Timeline retains a `cancel_request` entry and labels its
outcome interpretation with `derived_from: "result"`.
These fields describe current intent; they do not add hold history to timeline.

`residual_surface` is optionally `"unverified"` when a failed launch left a surface whose cleanup
has not been confirmed. It persists independently of `error`, including after a handle-less
close. Only the terminal adapter's confirmed close or absence clears it. Older records with
the residual-surface warning are recognized without being rewritten. Ordinary inspections omit
this field; it grants no additional close authority.

### screen

Fields: `schema_version`, `ok`, `session`, `terminal`, `observed_unix_ms`, and `screen` (see
[screen](#screen)). An error has `schema_version`, `ok: false`, `session` and `error`, and can
carry the optional `failure_kind`: `unsupported` for a copy refused at the binding check,
Ghostty, Warp or a terminal of another platform, `timed_out` for a deadline that TAB observed expire. No error carries screen text.

### result

Single-result fields: `schema_version`, `ok`, `session`, `provider`, `workspace`, `request_id`,
`event_id`, `context_sources`, `request_state`, `session_state`, `result`, `error`, `session_error`,
`provider_session_id`, `turn_id`, `created_unix_ms`, `recovery_required`, `unreadable_requests`,
`request_index_error`, `bridge_observed_elapsed_ms`, `bridge_observed_elapsed_reason`, `usage`,
`usage_reason`, and `usage_error` (see [result](#result)). Waiting can add `owner_process_alive`,
`owner`, and `timed_out`; `owner` is judged and projected as in `inspect`. List JSON has
`schema_version`, `ok`, `session`, `events`, `requests`, `unreadable_requests`, and
`request_index_error`; event/request entries omit the result body and carry the same usage
fields. A record written by this version can carry `usage` or `usage_error`; an older `tabcli`
reading the same session drops them and would treat a still journaled completion as not
published, so do not downgrade `tabcli` while a session it has written is open.

Ordinary single-result JSON can also have `question_emissions`, `question_emitted`,
`question_emission_count`, `question_deflected`, `question_deflection_count`, and
`question_observation`, as described in [result](#result). An ended `result --wait` has all of
these but `question_emissions`; listed results have none. They do not
alter the completion event or journal schema.

### wait

Fields: `schema_version`, `ok`, `ended`, `remaining`, and `timed_out`. `ended` is null on
timeout; otherwise it contains `address` plus the same single-result fields and waited-result
error correction as `result --request --wait --json`. `remaining` is the input-ordered array of
addresses not selected, including any already ended addresses. Timeout adds top-level `error`;
other unsuccessful selected results carry their error in `ended.error`. Argument and read errors
have `ok:false`, `ended:null`, `remaining:[]`, `timed_out:false`, and a top-level `error`.

With `--questions`, a question return adds `question` and keeps `ended:null`; all addresses
remain in `remaining`. `question` contains the selected result observation plus `address`,
`question_emissions`, and `after_question`. `question_observation` is included when known
incomplete. An ending return has no `question` field; its `ended` may carry those optional
question fields, including `question_observation: "unreadable"`. See [wait](#wait) for cursor
validation and precedence. Either form can add `question_emitted`, `question_emission_count`,
`question_deflected`, and `question_deflection_count` for the whole retained record. Without
`--questions`, a pending poll reads no question record; an `ended` object adds only those
fields and any `question_observation`, never `question_emissions` or `after_question`.

### doctor

Fields: `schema_version`, `ok`, `session`, `provider`, `probe`, `scope`, `started_unix_ms`,
`finished_unix_ms`, `configured`, `observations`, and `checks`. Each check has `id`, `availability`,
`reason_code`, `observed_unix_ms`, `detail`, `next_action`, `evidence`, and optionally
`next_command` as an argument array. Availability is `available`, `unavailable`, or `unknown`.
The `tmux` row's evidence `path`, the Agy rows' evidence `store` and `log`, and each entry of
`session_settings.files` are null when that path is not Unicode text.

The session `hold` check has reason `not_held`, `session_held`, or `hold_unreadable`; its
availability is respectively `available`, `unavailable`, or `unknown`.

`scope` has `session`, `provider`, `executable`, `executable_source`, `current_version`,
`model`, `effort`, `workspace`, `probe`, `probe_budget_ms`, and `consent_state`, as described
above. JSON object keys are serialized in sorted order (`scope` follows `schema_version`
and precedes `session`); human output prints scope first. Pi credential evidence retains
`status`, `provider`, `authType`, and `exit_code`, and adds nullable `model` and `executable`.
No command stdout, stderr, or arbitrary error text is copied into that evidence.

The session `cancel` check has reason `cancel_absent`, `cancel_recorded`, or
`cancel_unreadable`; recorded intent does not confirm interruption.

The Claude `claude_completion` and `claude_completion_diagnostic` checks carry
`evidence.source` and, respectively, `mode` and `readiness` or `latest_diagnostic`; each field has
`observation` and, when a session was read, `file`. See [doctor](#doctor) for their reasons.

The session `origin` check has reason `origin_external`, `origin_live`, `origin_ended`,
`origin_ended_session_closed`, or `origin_unverified`. Its `evidence` holds `origin` and
`origin_observation`; only `origin_ended` has a `next_command`, the explicit close of the
diagnosed session.

### inspect --timeline

Fields: `schema_version`, `ok`, `session`, `request_id`, `session_state`, `session_error`,
`recovery_required`, `incomplete`, `unreadable_requests`, `request_index_error`, `requests`,
`entries`, `session_entries`, and `doctor_command`. Entries contain `session`, `request_id`,
`event_id`, `stage`, `observed_unix_ms`, `source`, `record_state`, and `detail`.

`requests[]` contains `result` summaries without the result body, plus `derived_from: "result"`,
`result_command` (the command to query that request as JSON), and `delivery`. `delivery` is
`"completion_recorded"` when a published completion is read, `"refused_not_sent"` when the
recorded event is TAB's delivery refusal (`provenance: "delivery_not_sent"`, nothing was sent),
otherwise `"unknown"`. `delivery: "unknown"` does not mean that nothing was sent. A refusal
event's entry has `stage: "delivery_refusal"`; a provider completion's has `stage: "completion"`.

### Offline diagnostic summary

`scripts/share_diagnostics.py` is a Python 3.9+ standard-library formatter for an existing
`doctor --json`, `status --json`, `inspect --json`, or `inspect --timeline --json` response.
It reads one schema-version-1 JSON object from stdin and writes Markdown by default, or JSON:

```sh
python3 scripts/share_diagnostics.py < saved-doctor.json
python3 scripts/share_diagnostics.py --format json < saved-timeline.json
```

The formatter runs no TAB or provider command, reads no session directory, uploads nothing,
and creates no files. To retain stdout, use your shell's exclusive/no-clobber redirection;
ordinary shell redirection can overwrite an existing file independently of this script.
Successful formatting exits 0; malformed, unsupported, ambiguous or oversized input exits 2
without a partial summary. Supplied error text and filenames are not included in diagnostics.

The summary identifies its source shape and public schema version. It retains validated
public status/reason categories, booleans, scan and array counts, incomplete states, request
elapsed time, question-emission counts with supplied `incomplete`/`unreadable` observation
qualifiers, and numeric CLI versions in supported complete forms. An absent question qualifier
is reported as missing; it is not a claim that observation was complete. A timeline source
such as `requests/<claim>.json` or `events/<event>` becomes the fixed family
`requests/*.json` or `events/*`; no filename or identifier is retained.
Doctor query duration is derived only from valid supplied start/finish timestamps and labeled
`supplied_doctor_timestamps`; missing or inverted timestamps produce no duration.
Numeric versions may be plain `1.2.3`, `codex-cli 1.2.3`, `agy version 1.2.3`, or
`1.2.3 (Claude Code)`; the summary keeps only the numeric portion. Prerelease/build suffixes
and other version forms are omitted. This does not validate an installed CLI or prove readiness.

Fields outside the explicit allowlist are omitted, including all session/request/event IDs,
prompts, results, questions/options, errors, details, next actions/commands, titles, paths,
model/effort strings, arbitrary evidence/environment and unknown extensions. Missing, null,
invalid and unrecognized allowlisted values are distinguished without copying their content.
Unknown future category values require a reviewed allowlist update. List positions refer only
to the supplied input; they are not identifiers and do not correlate separate exports.

Limits are 4 MiB of strict UTF-8 input, 32 nested containers, 100,000 JSON value nodes,
25 items per projected array and 64 KiB of ASCII output. Omitted array items are counted.
Integers must be nonnegative and at most `2^53 - 1`; booleans and numeric strings do not
coerce to integers. Duplicate keys and non-finite numbers are refused. Markdown contains a
fenced JSON projection with no unvalidated text. See the
[privacy limits](security-and-data.md#sharing-diagnostic-summaries) before sharing.

### search

JSON has `schema_version`, `ok`, `query`, `filters`, `limit`, `hits`, `truncated`, `incomplete`,
`incomplete_reasons`, and `scanned`. Filters contain `workspace`, `all_workspaces`, and `provider`;
scan counts contain `sessions` and `events`. Hits contain `session`, `provider`, `workspace`,
`title`, `request_id`, `event_id`, `created_unix_ms`, `excerpt`, and `result_command`. Incomplete
reasons contain `session` and `reason`. Excerpts are limited to 200 displayed characters.

### consent

Inspection has `workspace`, `current_identity`, and `record` (null if absent). A changed record has
`schema`, `identity`, `source`, and `revoked`. Identity contains `path`, `volume`, `file`,
`created`, and `owner`; non-null source evidence has `provider`, `store`, and `key`.
See [workspace trust and consent](security-and-data.md#workspace-trust-and-consent) for inherited records.
