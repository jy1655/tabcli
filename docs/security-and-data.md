# Security and data

You can inspect TAB's saved prompts and results and remove closed sessions without deleting
provider history. Those records are private, unencrypted data under your account.

TAB does not sandbox provider tools. Provider CLIs send prompts and tool data to their
configured services under your existing login. That includes Claude's messenger turn and any
result context attached to a prompt. TAB runs no hosted service and has no credential store.
It cannot attach arbitrary existing CLI sessions.

## Claude inbound messages

**Other Claude sessions on the same account can send work to a TAB-launched Claude session.
If you launch it with `--yolo`, that work runs without Claude's permission checks.** Do not
combine `--yolo` with an account whose other Claude sessions you do not control.

TAB verifies prompts sent by its own messenger, but does not filter incoming work from other
Claude sessions. Its messenger is a separate model turn: the model sees a per-request reference,
and a hook supplies your exact prompt to the official delivery tool. The receiving session
processes that prompt under its own provider settings.

## Permission modes

TAB adds the following flag only when you request `--yolo`, except that Pi's project approval
flag is also used for verified workspace consent:

| Provider | Forwarded flag | What it bypasses |
| --- | --- | --- |
| Codex | `--dangerously-bypass-approvals-and-sandbox` | Provider approvals and sandbox |
| Claude | `--dangerously-skip-permissions` | Provider permission checks |
| Agy | `--dangerously-skip-permissions` | Provider permission checks |
| Pi | `--approve` | Project approval; native tool policy stays in effect |

TAB does not add another sandbox. It does not inherit `--yolo` from the calling session or
copy it from a closed session during `reopen`. It also does not erase the provider's settings or
environment. Check those settings if you need to know the effective permission mode: omitting
`--yolo` on Claude reopen does not prove that bypass is off.

## Workspace trust and consent

Approve a workspace in the provider itself when you decide to trust it. TAB can reuse that
existing decision for the exact directory. It records the canonical path, filesystem identity,
owner, and provider that supplied the decision. Consent does not extend to parent or child
directories, and a symlink alias cannot supply fresh consent. If the original provider removes
its decision, TAB does not silently choose another provider as the source.

TAB reads Claude's trust store first and checks Git scope only for an accepted workspace entry.
Applying another provider's consent to Claude also requires an exact scope.
TAB uses the nearest `.git` entry in the filesystem to decide exact scope without starting Git.
See the [Claude boundary](agents/claude.md) for which launch dialogs qualify for a guarded key.

On Windows, TAB compares Codex project keys ignoring ASCII letter case and refuses ambiguous matches.
TAB compares the folder's path (`C:\…` or `\\server\share\…`) and, where Codex keeps it, its
verbatim form: `\\?\UNC\server\share\…` for every network share, and `\\?\C:\…` for a path
longer than 256 UTF-16 units or one holding a name that Windows reserves for a device or cannot
use as written.
A single untrusted ASCII-case match declines even if its spelling differs.
If no key matches by ASCII case, TAB still honors a decline when the key and folder have
the same Unicode lowercase spelling. A trusted entry cannot grant consent on that basis.
A trusted entry must use an exact folder spelling, and the folder's path must have at least one
ASCII upper-case letter, under a case-sensitive directory or when TAB cannot read a directory's
case-sensitivity flag on the path to the folder's parent. Codex stores keys in ASCII lower case,
so a key without an ASCII upper-case letter does not show which spelling of the folder was
approved. On a network share whose server does not report that flag, a key Codex wrote therefore
gives no TAB consent, while Codex's decline still applies.

Linked git worktrees are the one exception to the directory rule. See the
[consent rule, its limits and registration repair](agents/trust.md).
Anyone who can write the trusted repository's `.git` can register a worktree there, but cloning or fetching cannot register one.
For Agy's session-only setting and dialog eligibility, see the [Agy boundary](agents/agy.md).

With verified exact consent, TAB can answer eligible Claude or Agy startup trust dialogs once in
iTerm2, Terminal.app, and the native Windows console; see
[terminal requirements and first-run prompts](terminals.md#requirements-and-first-run-prompts)
for the terminal-specific limits.

Before responding, TAB checks that it owns the surface and checks the captured screen again.
It then checks that the provider saved its decision. Without verified consent, the dialog stays
for you to answer. TAB never writes a provider trust store directly; the provider saves the
decision after the guarded response. Codex instead receives a process-local configuration
override, and Pi receives its one-run approval option.

To see the recorded source for a workspace, run:

```sh
tabcli consent inspect /path/to/project
```

Use `tabcli consent revoke /path/to/project` to stop sharing that decision. This leaves
provider-owned trust unchanged. Use `tabcli consent reset /path/to/project` when you want
a later launch to assess fresh evidence; reset clears TAB's source and revocation decision,
but does not approve the workspace. Shared records live in `workspace-consent/` under the state
root. Each session keeps its own assessment in `workspace-consent.json`; a reopened session
assesses its workspace for itself, like a fresh `ask`, and inherits nothing from the source
session's assessment.

For inherited consent, both records store the main working tree's identity in `repository_root`
and identify its provider trust entry in `source`. In the shared record, `consent revoke` keeps
both and `consent reset` clears both.
The session directory can also contain `workspace-consent.lock` and private
`agy-session-trust-<random>.json` files for individual launch plans.
A complete settings file contains the workspace path in `trustedWorkspaces`.
Files can remain after close or an unsuccessful launch and are removed with the session
directory by `tabcli prune-sessions`.
The `applied` field in `workspace-consent.json` can retain `agy-settings-override` even
after a failed grant, so the marker alone proves neither consent nor launch.

If consent is missing or unreadable, check the store TAB reads. In these paths, home means
`HOME` when set, otherwise `USERPROFILE`:

- Codex: `config.toml` under `CODEX_HOME`, or `<home>/.codex/config.toml` when unset.
- Claude: `.claude.json` under `CLAUDE_CONFIG_DIR`, or `<home>/.claude.json` when it is unset or
  empty (an empty value is unset, as it always was for the session registry; through 0.4.12 the
  trust store read it as the relative `.claude.json`). The session registry that `reopen` reads is
  `sessions/` under the same directory, or `<home>/.claude/sessions` when it is unset or empty.
- Agy: `<home>/.gemini/antigravity-cli/settings.json`.
- Pi: `trust.json` under `PI_CODING_AGENT_DIR`, or `<home>/.pi/agent/trust.json` when unset.

Some initial prompts wait rather than risk typing a submission key onto a trust dialog:

- Codex on native Windows waits for exact trust, verified shared consent, or its empty composer.
  An empty screen or missing dialog text is not enough.
- Agy on native Windows requires the [Agy paste evidence](agents/agy.md) and startup readiness.
  On macOS and Linux, TAB passes the initial prompt as a launch argument. Before 1.5.32 Agy runs
  it behind the trust dialog. From 1.5.32 Agy waits for the answer and exits without running the
  prompt on a decline.
  Follow-ups on every platform wait for the trust and log evidence before input.
- Pi on native Windows waits for the current turn's startup event after the trust procedure.
  That event can follow a decline; it is not shared consent.
- Claude on native Windows delivers the initial prompt through official cross-session messaging
  rather than typing it into the console.

A trust wait stops when the session ends or the deadline expires. After resolving a trust dialog,
retry a withheld Agy follow-up with `tell` only if the session is `ready`. If a Windows
initial request failed, close that session and run a new `ask`; a failed session cannot take
`tell`. The [provider page](providers.md) gives the recovery steps for each CLI.

If delivery is uncertain, TAB keeps the claim and does not resend. It refuses another `tell`
while the earlier request remains claimed. Inspect that request rather than repeating its prompt;
follow the [provider-specific recovery instructions](providers.md).

## Local records

Unless you set `AGENT_BRIDGE_NATIVE_STATE_DIR`, TAB stores records at:

| Platform | State root |
| --- | --- |
| macOS and Linux, with `HOME` set | `$HOME/.agent-bridge/native-sessions` |
| Windows, with `HOME` set | `$env:HOME\.agent-bridge\native-sessions` |
| Windows, with `HOME` unset | `$env:USERPROFILE\.agent-bridge\native-sessions` |

The code uses `HOME` first, then `USERPROFILE`, on every platform. The override replaces the
entire root. `settings.json` in that root holds the values of `tabcli settings`: TAB's
surface-creation preferences, the Codex memory-workspace launch admission and the Codex
lifecycle hooks, Claude question deflection and Codex question notice launch choices.

Inside a session directory, these are the records most useful when checking a request. Some
exist only during a turn or after close; `agy.log` is specific to Agy.

```text
session-example/
├── manifest.json          Provider, workspace, and launch choices
├── initial-prompt.txt     Initial prompt as retained for delivery
├── status.json            Recorded state and error reason
├── launch.json            Launch claim, deadline, and spawn phase
├── launch.log             Launch stages, terminal fallback reason, errors, and exit codes
├── native-session.json    Owner identity used to check the surface
├── terminal.json          The bound surface
├── workspace-consent.json Workspace trust source and application
├── requests/              Receipts connecting requests to results
├── events/                Recorded turn results
├── agy.log                Agy readiness, input receipts, and errors
└── closed.json            Recorded closed status
```

For launch failure details, read `status.json` and `launch.log` alongside `launch.json` and the
claim. The launch receipt has no failed or cancelled phase. `initial-prompt.txt` can be removed
after delivery; its absence does not mean the session had no prompt.

These records contain plain text or JSON. Follow-up payloads, hook settings, correlation data,
and other logs also live in provider-specific records. Prompts and results can contain secrets
from your input or the provider's work; do not publish a session directory without reviewing
it. The [contributor record map](architecture.md#session-records) lists the lifecycle records.

Pi on native Windows also retains `pi-input-accepted-<claim>.json`. It contains the claim,
Pi session id, submitted frame's SHA-256 and UTF-8 byte length, and the `agent_start` signal.
It contains no prompt copy and grants no result, input, or cancellation authority; close
retains it with the session. The pending Pi record holds the expected fingerprint, also
without a prompt copy. An extension of startup schema 3 reads that record as its current
claim, and TAB removes it when the claim is released, if that release reads the session's
`pi-launch-decision.json` exactly as the launch wrote it. A release that does not, because
the record is missing (a session an earlier TAB launched has none), changed or unreadable
then, leaves it: it stays until the next claim replaces it or a refused follow-up's rollback
removes it.

For Codex, `codex-questions-<claim>.json` retains structured question ids, titles, and options,
Request identity, and an incompleteness flag. The complete serialized record is limited to
64 KiB. It uses the same private record writer and remains after completion and close until
the session records are removed. Question strings can contain sensitive data. The record
contains no copied prompt, transcript, transcript path, timestamps, or tool output. Queries
validate it against the selected Receipt without opening provider history or writing records.
A missing record is unknown, and an unreadable record changes no result or delivery authority.

For Claude, `claude-questions-<claim>.json` retains question step and tool positions, titles,
option labels, Request identity, the Claim's binding (correlation id, Claude conversation id and
turn id), and the `incomplete` and `full` flags. A retained item can also carry
`deflected: true` when TAB records a matching refusal. It keeps the same 64 KiB limit, private
writer, retention and query rules as the Codex record.

TAB reads its own JSON records (`manifest.json`, `status.json`, `closed.json`,
`turn.completion.json`, `launch.json` and the receipts under `requests/`) through one decoder
per record, in every command. The decoder takes the bytes as strict UTF-8, so a record with
invalid UTF-8 is unreadable rather than read with replacement characters. A `*_unix_ms` value
above the JSON unsigned integer range, anywhere in the record, also makes it unreadable, so
that a command rendering the record cannot fail while serializing it. `status.json` and
`closed.json` are read as regular files only, as the manifest, the journal, the launch record
and the receipts already were: a symbolic link or a non-file at either path is refused with
`refusing non-regular session file`, not followed. Missing records keep each command's own
meaning (a missing `closed.json` is an open session; a missing `status.json` fails the read
that requires it).

The `events/` directory is held to the same rule. Every command that lists it refuses a
symbolic link (on Windows, also a junction) or a non-directory at `events` with an error
(`events directory is a symlink`, `events is not a directory`) instead of reading the results
behind it: `result`, `inspect` and `wait` fail, `status` reports the session as incomplete with
that reason, and `sessions` shows `"results": 0` for it. A missing `events/` lists no results.

On Unix, TAB sets private directories to mode `0700` and private records to mode `0600`.
On Windows, it installs a protected access list giving the current user full control, with
inheritance for private directories.

TAB makes the directory named by `AGENT_BRIDGE_NATIVE_STATE_DIR` private. Choose a directory
meant for TAB. Session creation requires a verified private state root, including when
workspace consent creates it first. On Unix its owner must match the effective UID and its
mode must read back as `0700`. A mount with a fixed, incompatible mode cannot host new
sessions. Only a privileged Unix process can transfer ownership. Session creation refuses a
root owned by another UID. TAB leaves its owner and mode unchanged, even as UID 0. On Linux,
zero group bits also mask named-user and group entries in a POSIX access ACL. Other Unix
ACLs, including default ACLs, are outside the mode check except for the macOS rule below.
A final link may select the root. If TAB cannot open its Unix target for reading, it cannot
verify a TAB entry there and leaves the target permissions alone.

On macOS the root must report no extended ACL, including an inherited or zero-entry ACL.
For a recognized TAB directory with an extended ACL, TAB identifies the entry when readable.
Clear a user immutable flag with `chflags nouchg` before retrying a permission repair. An
administrator must clear a system immutable flag. When TAB reads an extended ACL on a
recognized root with no immutable flag or failed permission change, it names `chmod -N` for
that directory. If macOS denies the directory open or ACL read with an unexplained permission
error (`EPERM`), TAB advises checking the terminal's privacy access even when it cannot
establish which entries the directory holds.

On Windows the root must have a protected DACL whose only entry grants the token user
inheritable full control. Its owner must match the token user or default owner.
A later run may take ownership from Administrators when that SID is outside its accepted
owners and its existing rights permit the change. For another foreign owner on a recognized
TAB root or a denied open for an owner change, take ownership of the intended TAB directory
before retrying.

TAB limits macOS ACL removal and Windows ownership changes to roots it just created or
directories already containing a durability receipt, settings file, workspace-consent directory,
or Session directory. When an existing directory lacks such an entry and would need either
repair, set `AGENT_BRIDGE_NATIVE_STATE_DIR` to a directory meant for TAB. When reporting a
privacy failure, doctor, Session creators and standalone writers give the same advice if
they cannot determine whether the directory holds a TAB entry, except for the macOS privacy
access advice above. The Windows DACL can still be repaired when the owner is refused.
Doctor's `state_root` row reports a missing root as absent only when its nearest existing
ancestor resolves to a directory, without testing whether permissions, a read-only filesystem
or a quota would prevent creation.
These checks cover the root itself at preparation time. Ancestor security and descendant ACLs
are outside the check. Administrators and the operating system can still access the data.

Before accepting a trust store as evidence, TAB checks its ownership and permissions. On Unix,
the current user must own the store and the group and other write bits must be clear. TAB does
not examine Unix access control list entries that could grant another account write access.
On Windows it reads ownership and the access list from the same handle as the content. The
owner must be the token user or default owner. TAB rejects an allow rule on the store that grants
write, append, change-owner, or change-access-list rights to anyone except the token user, default
owner, SYSTEM, Administrators, or OWNER RIGHTS. TAB ignores every inherit-only rule and every plain deny rule, and
refuses a missing access list or any rule that applies to the store and is neither a plain
allow nor a plain deny.
These checks cannot establish who wrote the content earlier. The check does
not exclude a process that already has the store open for writing. If a store fails this check,
TAB does not use it to approve workspace input.

Provider transcripts, credentials, and settings are separate. Deleting TAB's root does not
delete them or sign you out of the provider.

## List, close, and remove sessions

List sessions before choosing which to close:

```sh
tabcli sessions
tabcli close-session session-example --explicit
```

Replace `session-example` with an id from the list. Close verifies authority before acting
on a native surface. It settles an eligible copy from its records and retains the session history
in both cases. If close refuses because ownership cannot be established,
inspect the session and surface before removing any records. The public `sessions` command also
repairs unfinished lifecycle changes and dead owners; it is not a read-only query.

Use `inspect`, its timeline, `result`, `search`, or `doctor` when you only want to observe. They do
not write, repair, resend, close, or publish pending completions. The internal read-only sessions
query follows the same rule; the public `sessions` command performs repair. See the
[CLI reference](cli.md) for the output and options of each command.

There is no automatic age-based pruning. To delete eligible closed session directories older
than thirty days, run:

```sh
tabcli prune-sessions --closed-before-days 30 --explicit
```

The day count must be positive. Prune requires both closed status and a closed tombstone older
than the cutoff. It skips sessions with active surface handles, pending claims or completions,
or owner records that prevent it from proving removal is safe. Legacy resume records also block
removal. Prune does not close active sessions for you.

Some transient delivery records are removed as turns settle, so retained history does not include
every intermediate delivery artifact.

To remove all TAB records, first close every session in the root you intend to delete. For
the default macOS or Linux root under a nonempty `HOME`, run the following command after those
closes succeed. If `HOME` is unset, use the exact root under `USERPROFILE`.

```sh
rm -rf -- "${HOME:?HOME is unset or empty}/.agent-bridge/native-sessions"
```

For the default Windows root when `HOME` is unset, the PowerShell command is:

```powershell
Remove-Item -LiteralPath "$env:USERPROFILE\.agent-bridge\native-sessions" -Recurse
```

If `HOME` or `AGENT_BRIDGE_NATIVE_STATE_DIR` selects another root, use that exact path instead.
Remove additional roots separately. Inspect `~/.agent-bridge` for any legacy TAB data before
removing that parent directory; current commands do not read or delete legacy data automatically.
Provider history needs the provider's own removal procedure. Removing the executable is separate
from deleting records.

Report a suspected vulnerability using [the security reporting policy](../SECURITY.md).

## Sharing diagnostic summaries

The offline [diagnostic formatter](cli.md#offline-diagnostic-summary) projects saved public
query JSON onto an explicit allowlist. It does not redact arbitrary text with regular
expressions. Strings under numeric, boolean, enum or identifier-looking keys are not trusted:
numeric and boolean fields require their exact JSON types, enums require a known complete
literal, version strings require a bounded complete numeric form, and all identifiers are
omitted. Timeline filenames are projected only to fixed `requests/*.json`/`events/*` families;
unsupported path shapes are omitted. Question-observation qualifiers retain only the exact
`incomplete` and `unreadable` categories, with no question or option text.
Unknown keys are never copied. Terminal controls, bidi text and Markdown instructions
in omitted content therefore do not reach the output. Original JSON and Result bytes are
not rewritten, and the formatter does not open provider-private records.

This is a deliberately lossy support aid, not an anonymization or authenticity guarantee.
Validated categories, counts, booleans and numeric versions still disclose those facts; a
fabricated input can put plausible but false values in those fields. The formatter cannot
establish who produced the JSON, whether records are complete, or whether runtime behavior
matches it. Review the projection for your sharing context. Share only the projected stdout
when appropriate; the original export and session directory can still contain secrets.
