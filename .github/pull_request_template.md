## Defect

One sentence, in English or Korean: what failed or was missing.

Link the issue, or say there is none:

## Rule

Name the document and section that state the resulting behavior, or write "no documented
behavior changes". The document states the rule; this description points to it.

## Tests

Name each behavior test added or updated, or explain why none are needed. Complete the
applicable items; mark the others "not applicable".

- For a lifecycle or concurrency fix, name the deterministic test that reproduced it before
  the fix.
- For a provider change, name its adapter tests and explain why other adapters need no changes.

## Before and after

Give the test sequence as run on the code before the change and on the code after it: the
command, the commit of each run and each result. For a timing mechanism, add the variant
table that the
[Review Standard](https://github.com/jy1655/tabcli/blob/main/docs/agents/review.md#regression-tests)
describes. If the change has no regression test, write "not applicable" and why.

## Checks

For each item, state what ran and the result, or why it was not run. See
[Contributing](https://github.com/jy1655/tabcli/blob/main/CONTRIBUTING.md) and
[Testing](https://github.com/jy1655/tabcli/blob/main/docs/testing.md).

- [ ] `cargo test --all-targets --all-features -- --test-threads=1`
- [ ] `cargo clippy --all-targets -- -D warnings`
- [ ] `cargo fmt -- --check`
- [ ] `git diff --check`
- [ ] Linux cross-target Clippy below
- [ ] Windows cross-target Clippy below
- [ ] FreeBSD cross-target check below (CI runs it on Rust 1.97.1)

```sh
cargo clippy --all-targets --all-features --target x86_64-unknown-linux-gnu -- -D warnings
cargo clippy --all-targets --all-features --target x86_64-pc-windows-msvc -- -D warnings
cargo check --locked --target x86_64-unknown-freebsd --all-targets --all-features
```

For a release workflow or packaging change, link the rehearsal and give its result.

## Not run

Link the live-verification record and name the tested provider, terminal, platform and versions.
State which checks, relevant combinations and failure paths remain unverified, or write "not run".
