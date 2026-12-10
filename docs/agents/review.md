# Review Standard

A review session reads this before it tags a finding.

## Description sentences

The pull request description becomes the squash commit message. Tag a description sentence
`important` only when it misstates stored data, compatibility, rollback or verification
scope. Tag any other description wording `nit`.

The description names the defect and points to the document that states the rule. Review
whether each sentence in it is true; behavior it leaves to the documents is not a finding.

## Regression tests

A regression test proves itself with one test sequence run on both implementations: the same
setup, actions and assertions, in the same order, fail on the code before the fix at the
assertion that exposes the defect, and pass on the code after it. Read both runs as the
author ran them.

For a timing mechanism (a wait, a timeout, a retry, a delay) the proof adds a table of
variants. The author lists single changes that would defeat the mechanism, such as the wait
removed, the bound set to zero, the result ignored or the argument dropped before the native
call, applies each listed variant alone and records its result: the test that fails, or that
the variant has no effect today. Check the table against the code. A single-line variant
outside the table that the tests miss is `nit`, unless it is the behavior before the fix.

## Windows process tests

A test ends only a process it holds by a handle that comes from that process's creator, for
example the handle the creating call returned or a duplicate of the creator's handle.
Otherwise it ends nothing. A PID names whatever process has it now, so a handle opened from a
PID gives the test no process of its own to end. A scenario that needs the test process
itself to stall beyond its own timeouts is `nit`.

## One rule, one document

Each rule has one owning document that states it in full: `AGENTS.md` for universal rules and
required checks, the boundary file in `docs/agents/` for an area's behavior. Another document
that needs the rule carries one sentence and a link to its owner. Documents hold rules and
dated measurements. Review whether each sentence that is present is true; a document that
leaves the restatement, the cases or the exceptions to the owner gives no finding.
