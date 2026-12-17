---
name: agent-bridge
description: Delegate work to installed Claude Code, Codex, Agy, or Pi CLI sessions through TAB; retrieve exact results, continue conversations, and close task-owned sessions. Use when the user asks to work with another provider's coding assistant, names TAB, tabcli, or the agent-bridge skill (with or without the hyphen), asks for a separate terminal session they can watch, or has an existing TAB session to read, continue, or close. Not for ordinary work by the current assistant alone. For a new child on the current assistant's own provider, use the assistant's own subagents unless the user named TAB or asked for a watchable terminal session.
---

# TAB

Use TAB as the product name in status updates. Run the installed `tabcli` executable.
The invoking assistant and target provider are separate roles: any supported host can delegate to `codex`, `claude`,
`agy`, or `pi`. Preserve the user's provider, workspace, scope, and permission choices.
If this is itself a delegated task, do not delegate it again unless the task asks for that.

## Choosing the route

Decide this before any launch. These are the defaults; the user's own instructions about
providers, models, terminals, and permissions refine them and win where they differ. The
choice is about starting a new child: read, continue, and close an existing TAB session
through TAB whatever its provider.

- **Another provider than yours** (for example Claude Code delegating to Codex): use TAB.
- **Your own provider** (Codex to Codex, Claude Code to Claude Code): use your own subagent
  tool. The provider already connects you to its subagents, and their results come back to
  you without a terminal. A TAB child is a separate terminal session of its own: you can
  read a question it asks, but you cannot answer until its request has ended. Use TAB for
  a same-provider child only when the user asks for TAB or tabcli (invoking this
  skill by name counts) or for a separate terminal session they can watch.
- A request for subagents, parallel work, or orchestration does not select TAB by itself,
  even when another skill prefers it.
- If you have no subagent tool, or it cannot do what was asked, say so or do the work
  yourself. Do not substitute TAB without telling the user.

## Before launching

- Resolve `tabcli` with the host shell (`Get-Command tabcli` in PowerShell;
  `command -v tabcli` in POSIX shells) and run `tabcli --version`. This workflow requires
  tabcli **0.4.22 or newer** and the commands shown below.
- Discover the command contract once per resolved executable and task with
  `tabcli describe --json`. Adopt it only when the command succeeds with JSON `ok: true`,
  `contract_version: 1`, `scope: "build"`, and public `commands` entries named `ask`, `tell`,
  `result`, `wait`, `inspect`, `doctor`, and `close-session`. Read a feature only from its
  own command entry, such as `features` of `result` or `wait`. If describe fails or returns
  anything else, do not guess: fall back to `tabcli --help` for this executable and
  report that the contract was unavailable or unrecognized. The contract states build
  support only, never runtime readiness, provider availability, or authorization.
- Read [setup and recovery](references/setup.md) if the executable, version, platform,
  provider, shell permission, or workspace trust prevents progress.
- Select the actual project directory explicitly with `--workspace`. Use the user's
  requested worktree when supplied. A child shares that directory: agree on file ownership
  or use a separate Git worktree when concurrent edits would collide. Do not switch another
  session's branch or overwrite its work.
- Only the selected target CLI needs to be installed and authenticated. TAB supports
  macOS, native Windows, and Linux; Windows needs PowerShell 7. With tabcli 0.4.50 or newer
  and no `--terminal`, a caller inside an hc terminal gets Herdr when TAB admits the provider
  and its version there, and otherwise the platform default: `windows-console` on Windows,
  tmux 3.2 or later on Linux, terminal detection on macOS. For an older tabcli, read its
  terminal guide. Pass `--terminal` only for a terminal the user chose: it overrides that
  choice, so `--terminal windows-console` opens the managed console even inside an hc
  terminal. Linux opens no GUI and prints an attach command for the user. A Linux process
  inside WSL is not verified.
- Keep the provider's permission and trust controls. Do not add `--yolo`, answer a trust
  dialog, edit consent stores, or relax the host's shell restrictions as setup defaults.
  Forward bypass/model/effort options only when the user actually requests them.
- On a host where a completed shell command can lose a launched session's owner, keep its native shell
  handle alive through launch, result, follow-up and close. Native Windows Agy 1.4.5 needs
  this in its console-window fallback; read [the verified host procedure](references/setup.md)
  before its first launch. `--detach` does not preserve a host-owned process tree.

## Launch, read, continue

Write a UTF-8 prompt file outside tracked source unless the task calls for a tracked artifact.
Describe the concrete task, permitted edits, workspace, expected deliverable, and verification.
Use an absolute path, quote shell arguments, and keep the file until the command has read it.
Prompt files avoid shell interpolation; they do not remove a provider's transport limits.

```sh
tabcli ask claude --workspace "/absolute/project" --prompt-file "/absolute/task.txt" --detach --json
```

Replace `claude` with the requested provider.
`--detach` returns after launch/delivery processing; it does not mean the task finished.
If the shell tool itself returns a running process handle, poll that same handle for the
command's JSON. Do not launch another copy because the observation tool yielded.

Retain the returned **`session` and `request_id`**, including on an error that supplies them.
Track which sessions this task created in the conversation or its existing task notes.
Read that exact request rather than `--latest`, which can name a later turn:

```sh
tabcli result SESSION --request REQUEST --wait --timeout-secs 60 --json
```

Inspect `ok`, `request_state`, `result`, and `error`. A detached acceptance or successful
read command is not a successful provider result. Consume the completed answer and inspect
any files/tests it claims to have produced. If more work is needed, continue the same ready
session and retain the **new** request id:

```sh
tabcli tell SESSION --prompt-file "/absolute/follow-up.txt" --detach --json
tabcli result SESSION --request NEW_REQUEST --wait --timeout-secs 60 --json
```

Keep follow-ups concise; use paths to long material that the child can read. In particular,
Windows Codex's queue still passes its message as a command-line argument even with
`--prompt-file`. For multiple tasks, `tabcli wait SESSION/REQUEST ... --timeout-secs 60 --json`
observes exact addresses together. Continue useful independent work between bounded waits.

## When a child emits a question

Codex and Claude children can emit structured questions. TAB reports that a question was
emitted, never that it is pending, was shown, or was answered, and it sends no answers.
Absent question fields do not prove that no question was asked.

- A result with `question_emission_count` retained emissions: read them with
  `tabcli result SESSION --request REQUEST --json` (`question_emissions`) before accepting the
  answer as final. The child may have continued on an assumption.
- If the adopted contract's `wait` features include `questions` and `after_question` (with the
  help fallback: only if `tabcli --help` lists `wait ... --questions`), add `--questions` to a
  bounded `wait` to return on an emission while the request is pending. `ended: null` with a `question` object
  is not completion; pass its `after_question` as `--after-question` on the next wait.
- Supply a missing fact only with an ordinary `tell` once the request has ended and the
  session is `ready`. It is a new request and does not resolve the earlier emission. Never
  send it while the request is pending or type into the managed terminal.
- If the adopted contract's `result` features include `question_deflection`, a result with
  `question_deflected: true` means TAB refused a Claude child's question dialog and told the
  child to end its turn with the question instead of finishing. Read the result and its
  `question_emissions` (`tabcli result SESSION --request REQUEST --json`); relay the question to
  the user with your own question tool, or answer it from your own context, then continue the
  same session with `tell`. Never treat that result as a finished answer without reading it.
- A Claude request still pending after an emission may be held by its question dialog. Check
  the actual terminal surface (with `tabcli screen` where available; see below), or ask the user
  to: if the dialog is shown, report the request address and ask the user to answer it there;
  otherwise keep waiting or inspect the request. Do not infer an open dialog from the emission
  alone.
- Codex does not refuse its question tool. A Codex request that has ended with
  `question_emitted: true` is answered with `tell`; read the whole result first, since it can
  also hold finished work. While a Codex request is `pending`, `tell` is refused and a queued
  message does not join the running turn: read the question with `result --request` or
  `wait --questions`. What the wait means depends on the session:
  - When the adopted contract's `inspect` features include `question_notice` and the session
    reports `capabilities.questions.response.state` `answer_after_turn`, TAB told the child
    that no reply can arrive during its turn and to end the turn with a `QUESTION FOR CALLER:`
    line. Wait for the request to end. The notice is advice: a child that ignores it can keep
    its turn, and the request, open.
  - Without that state, which is the default (the user turns the notice on with
    `settings codex-question-notice on`), TAB told the child nothing: it may be working, or
    waiting in its turn for a reply TAB cannot deliver. If the request stays pending, report
    the question and the request address to the user.

## When an operation does not finish

A result timeout is only an observation deadline. It neither cancels the request nor proves
that the prompt was not sent. Poll the same request or inspect it:

```sh
tabcli inspect SESSION --json
tabcli inspect SESSION --timeline --request REQUEST --json
tabcli doctor SESSION --json
```

If the adopted contract lists a `screen` command (with the help fallback: only if
`tabcli --help` lists `screen <session>`), look at the child's terminal without touching it when
a request stays pending:

```sh
tabcli screen SESSION --json
```

`screen` is the visible text of the child's own terminal at one moment, not the request's state;
keep reading the request for that. It addresses no terminal application that is not running when
it checks, but one that quits just before the read can be started again; on native Windows, a
caller without a console can get a console window. Never type into the managed terminal to act
on what it shows.
When it shows something a person has to act on, such as a trust or permission dialog, a sign-in,
an update or a quota message, report the session, the request address and what the screen shows
to the user. The text can contain secrets the provider printed: relay only what the user needs.

When a new session's first request fails before delivery (the error says no message was sent),
read that session's screen before starting another session: a provider that stopped at a dialog
or changed after an update stops the next `ask` in that workspace the same way. Report the
session, the provider version from `tabcli inspect` and what the screen shows to the user instead
of launching again.

Never automatically resend an uncertain delivery or restart a request merely because a
wait expired. A failed or unresolved request needs its recorded reason assessed; do not
rewrite TAB records, synthesize a completion, or type directly into the managed terminal.
Use [setup and recovery](references/setup.md) for missing programs, trust/permission gates,
incompatible versions, or unavailable provider capabilities. Report a genuine blocker with
the request address and required user action, preserving the pending work.

## Finish and close

Complete the necessary follow-ups and retrieve their results. Then close each session created
for this task, including after a failure when no further work in that session is needed:

```sh
tabcli close-session SESSION --explicit --json
```

Check `closed` and `ok`; report any cleanup that could not be confirmed. Preserve sessions
that predated this task or belong to another task. If close reports sessions started from
this one, verify they belong to this task, then close those ids as well; use
`--with-started-from` only when all listed children are task-owned. It covers one level,
so inspect its report for further descendants or incomplete scans. Keep sessions open only
when the user requests continuing them, and hand off their exact addresses.

Summarize the result, verification, and remaining blockers. A skill guides cleanup while
the host is running; it cannot guarantee cleanup after the host crashes or exits.
