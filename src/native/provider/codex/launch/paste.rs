//! Bounded best-effort Windows console fallback, pinned to Codex 0.163.0.
//! Counts are rendered cardinality, not content receipts. No concurrent input is assumed.
use super::super::correlation::split_marker_line;
use super::lexical::{
    REVIEW_HOOKS, TRUST_ALL_AND_CONTINUE, confirmation_hint, numbered_label, pinned_option,
};
#[cfg(windows)]
use crate::native::clock::{Clock, SystemClock};
#[cfg(windows)]
use crate::native::console_control;
use crate::native::session::Reader;
#[cfg(windows)]
use crate::native::session::RecordStore;
#[cfg(test)]
use crate::native::session::turn;
use crate::native::terminal::{self, TerminalSendFailure as Failure, TerminalSendResult};
use anyhow::{Context, Result, bail};
#[cfg(windows)]
use std::io::Write;
use std::{
    path::Path,
    time::{Duration, Instant},
};

const POST_TEXT_RESERVE: Duration = Duration::from_secs(20);
const PASTE_SPLIT_GAP: Duration = Duration::from_millis(150);
const POLL: Duration = Duration::from_millis(250);
// Codex rust-v0.175.0, while paste-burst detection is active, keeps its 120 ms paste-newline
// window (paste_burst.rs PASTE_ENTER_SUPPRESS_WINDOW) after the idle flush has shown the paste
// (chat_composer/paste_input.rs handle_paste_burst_flush): a Return read inside it is not a
// submit. A draft accepted by its exact marker shows Codex read the last pasted character, so
// a Return written this long after that read returned is outside the window; a draft accepted
// by its placeholder count rests on the count heuristic. The second observation follows.
// Remove this wait when every admitted Codex version ends the window when it applies a
// paste, or when Codex offers an addressed way to submit the initial prompt.
const SUBMIT_SETTLE: Duration = Duration::from_secs(1);
// How long one wait for Codex after text was written may last while the screen gives no
// progress, so that the caller is not left without an answer until the request deadline
// (#500). 345 launches recorded on one Windows PC (2026-10-18 to 2026-12-17) were bound
// within 34 s of the provider's spawn, which includes every step before the Return.
const ANSWER_LIMIT: Duration = Duration::from_secs(60);
// Between two looks at the screen while the binding is overdue, and the longest one look lasts.
const OVERDUE_POLL: Duration = Duration::from_secs(5);
const RECOVERY: &str = "Check tabcli result <session> and the surface. Only if the entire draft remains in the composer with no dialog or running turn, consider pressing Enter once. Otherwise close the session or diagnose with doctor. TAB resends neither text nor Return.";

#[derive(Debug, PartialEq, Eq)]
enum Segment {
    Placeholder(usize),
    Inline(String),
}
#[derive(Debug)]
struct Ambiguous(&'static str);

#[derive(PartialEq)]
enum Overlay {
    Clear,
    Blocked,
    Ambiguous,
}

// One addressed span is shared by parsing, overlay recognition and classification.
// The exact marker outranks footer-shaped content; menu selections are not starts.
fn composer_span(rows: &[&str], tail: &str, workspace: &Path) -> Option<std::ops::Range<usize>> {
    let start = rows.iter().position(|r| r.starts_with("› "))?;
    if menu_evidence(rows[start]) {
        return None;
    }
    let marker = (start..rows.len()).find(|&i| {
        !tail.is_empty()
            && rows[i]
                .strip_prefix("› ")
                .or_else(|| rows[i].strip_prefix("  "))
                == Some(tail)
    });
    let end = marker
        .map(|i| i + 1)
        .or_else(|| (start + 1..rows.len()).find(|&i| footer(rows[i], workspace)))?;
    Some(start..end)
}
fn menu_evidence(row: &str) -> bool {
    row.strip_prefix("› ")
        .or_else(|| row.strip_prefix("  "))
        .is_some_and(|text| numbered_label(text).is_some_and(pinned_option))
        || confirmation_hint(row.trim())
}
fn overlay(screen: &str, tail: &str, workspace: &Path) -> Overlay {
    let rows: Vec<_> = screen.lines().map(str::trim_end).collect();
    let span = composer_span(&rows, tail, workspace);
    let outside: Vec<_> = rows
        .iter()
        .enumerate()
        .filter(|(i, _)| !span.as_ref().is_some_and(|span| span.contains(i)))
        .map(|(_, row)| row.trim().trim_start_matches("› "))
        .collect();
    let has = |value: &str| outside.contains(&value);
    let picker = has("Hooks need review")
        && has("1. Review hooks")
        && has("2. Trust all and continue")
        && outside
            .iter()
            .any(|r| r.starts_with("3. Continue without trusting"))
        && has("enter confirm · esc skip");
    let trust = outside
        .iter()
        .any(|r| *r == "Trust this folder?" || r.starts_with("Trust this folder? Codex "))
        && has("1. Trust and continue")
        && (has("2. Don't trust") || has("2. Quit"));
    if picker || trust {
        return Overlay::Blocked;
    }
    // Even inside a draft, numbered pinned labels and hints cannot be distinguished
    // from clipped UI. Outside the single span, every prompt glyph is unresolved UI.
    if rows.iter().enumerate().any(|(i, row)| {
        menu_evidence(row)
            || (!span.as_ref().is_some_and(|span| span.contains(&i)) && row.starts_with("› "))
    }) || outside.iter().any(|r| {
        matches!(
            *r,
            "Hooks need review"
                | "Trust this folder?"
                | REVIEW_HOOKS
                | "Trust and continue"
                | TRUST_ALL_AND_CONTINUE
                | "2. Don't trust"
                | "2. Quit"
                | "enter confirm · esc skip"
                | "enter continue · esc quit"
        ) || r.starts_with("Trust this folder? Codex ")
            || r.starts_with("1. Review hooks")
            || r.starts_with("1. Trust and continue")
            || r.starts_with("2. Trust all and continue")
            || r.starts_with("3. Continue without trusting")
    }) {
        Overlay::Ambiguous
    } else {
        Overlay::Clear
    }
}

// rust-v0.163.0 footer.rs: left_side_line, footer_from_props_lines,
// context_window_line. Unknown custom status lines need an inline marker.
fn normalized_workspace(value: &str) -> String {
    let value = value.replace('/', "\\");
    let value = if let Some(rest) = value.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        value.strip_prefix(r"\\?\").unwrap_or(&value).to_owned()
    };
    value.to_lowercase()
}
fn footer(row: &str, workspace: &Path) -> bool {
    let hint = row.trim();
    hint.starts_with("? for shortcuts")
        || hint.contains(" · ? for shortcuts")
        || hint.ends_with("% context left")
        || hint.contains("warning · f2 to view")
        || hint.contains("warnings · f2 to view")
        || hint.starts_with("esc to interrupt")
        || hint.starts_with("tab to queue")
        || matches!(
            hint,
            "esc again to edit previous message"
                | "esc esc to edit previous message"
                | "ctrl+c again to quit"
                | "ctrl+d again to quit"
                | "Plan mode"
                | "Plan mode (shift+tab to cycle)"
        )
        || hint.strip_suffix(" used").is_some_and(|n| {
            !n.is_empty()
                && n.chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'K' | 'M' | 'B' | 'T'))
        })
        || hint.rsplit_once(" · ").is_some_and(|(_, path)| {
            normalized_workspace(path) == normalized_workspace(&workspace.to_string_lossy())
        })
}

// Internal empty rows and physical LF are content; right padding is not.
// The addressed marker is primary: rows after it do not enter the draft.
fn composer_segments(
    screen: &str,
    tail: &str,
    workspace: &Path,
) -> std::result::Result<Vec<Segment>, Ambiguous> {
    match overlay(screen, tail, workspace) {
        Overlay::Blocked => return Err(Ambiguous("blocked")),
        Overlay::Ambiguous => return Err(Ambiguous("unresolved overlay")),
        Overlay::Clear => {}
    }
    let rows: Vec<_> = screen.lines().map(str::trim_end).collect();
    let span = composer_span(&rows, tail, workspace).ok_or(Ambiguous(
        "no composer span: missing prompt, footer or marker",
    ))?;
    let mut contents = vec![rows[span.start]["› ".len()..].to_owned()];
    for row in &rows[span.start + 1..span.end] {
        if row.is_empty() {
            contents.push(String::new());
        } else if let Some(text) = row.strip_prefix("  ") {
            contents.push(text.to_owned());
        } else {
            return Err(Ambiguous("unrecognized continuation row"));
        }
    }
    while contents.last().is_some_and(String::is_empty) {
        contents.pop();
    }
    let text = contents.join("\n");
    let mut rest = text.as_str();
    let mut segments = Vec::new();
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("[Pasted Content ") {
            let Some((digits, suffix)) = after.split_once(" chars]") else {
                return Err(Ambiguous("clipped placeholder"));
            };
            if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
                return Err(Ambiguous("invalid placeholder"));
            }
            let n = digits
                .parse()
                .map_err(|_| Ambiguous("placeholder overflow"))?;
            rest = suffix;
            if let Some(after_hash) = rest.strip_prefix(" #") {
                let len = after_hash.bytes().take_while(u8::is_ascii_digit).count();
                if len == 0 {
                    return Err(Ambiguous("clipped placeholder suffix"));
                }
                rest = &after_hash[len..];
            }
            segments.push(Segment::Placeholder(n));
        } else {
            let end = rest.find("[Pasted Content ").unwrap_or(rest.len());
            let inline = &rest[..end];
            // Keep LF separate so the final inline segment is the claim marker line.
            for (i, line) in inline.split('\n').enumerate() {
                if i > 0 {
                    segments.push(Segment::Inline("\n".into()));
                }
                if !line.is_empty() {
                    segments.push(Segment::Inline(line.into()));
                }
            }
            rest = &rest[end..];
        }
    }
    Ok(segments)
}

// rust-v0.163.0 chat_composer/paste_input.rs:145-176 normalizes CRLF/CR,
// sanitizes controls/CSI (history_cell/messages.rs:25-85), then counts scalars.
// It does NOT collapse triple LF. TAB trims the source before framing,
// explaining the real 25596->25595 / 1094->1093 differences.
// Blockquote expansion at 163-175 depends on insertion target and burst
// boundaries, which captures cannot establish. Refuse that fallback.
fn normalized_count(text: &str) -> usize {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut chars = text.chars().peekable();
    let mut sanitized = String::new();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        } else if !c.is_control() || matches!(c, '\n' | '\t') {
            sanitized.push(c);
        }
    }
    sanitized.chars().count()
}

#[derive(Debug, PartialEq, Eq)]
enum Observation {
    Complete,
    Short,
    Ambiguous,
}
fn observe(segments: &[Segment], expected: &str) -> Observation {
    if expected
        .replace('\r', "\n")
        .lines()
        .any(|line| line.starts_with("> "))
    {
        return Observation::Ambiguous;
    }
    let expected = normalized_count(expected);
    let mut offset: usize = 0;
    for segment in segments {
        let count = match segment {
            Segment::Placeholder(n) => *n,
            Segment::Inline(s) => s.chars().count(),
        };
        let Some(end) = offset.checked_add(count) else {
            return Observation::Ambiguous;
        };
        if end > expected {
            return Observation::Ambiguous;
        }
        offset = end;
    }
    if offset == expected {
        Observation::Complete
    } else {
        Observation::Short
    }
}

trait Input {
    fn now(&mut self) -> Instant;
    fn sleep(&mut self, duration: Duration);
    fn current(&mut self) -> Result<()>;
    fn screen(&mut self, until: Instant) -> Result<String>;
    fn text(&mut self, text: &str) -> std::result::Result<usize, Failure>;
    fn submit(&mut self, screen: &str) -> Result<bool>;
    fn bound(&mut self) -> Result<bool>;
}
fn check(io: &mut impl Input, deadline: Instant) -> Result<()> {
    io.current()?;
    if io.now() >= deadline {
        bail!("request deadline expired");
    }
    Ok(())
}
fn wait(io: &mut impl Input, deadline: Instant) {
    let remaining = deadline.saturating_duration_since(io.now());
    io.sleep(POLL.min(remaining));
}
// This long from now, but never past the request deadline.
fn until(io: &mut impl Input, limit: Duration, deadline: Instant) -> Instant {
    io.now()
        .checked_add(limit)
        .map_or(deadline, |at| at.min(deadline))
}
// What a parse shows without its content: the class `classification` reports.
fn composer_class(parsed: &std::result::Result<Vec<Segment>, Ambiguous>) -> String {
    match parsed {
        Ok(segments) if *segments == [Segment::Inline("Ask Codex to do anything".into())] => {
            "positively empty".into()
        }
        Ok(segments) if !segments.is_empty() => "populated".into(),
        Ok(_) => "ambiguous".into(),
        Err(error) => format!("ambiguous ({})", error.0),
    }
}
// A parse for diagnostics, without the draft's text: its class and, for a draft that parsed,
// how many inline text segments and which placeholder sizes it holds and whether it ends with
// the claim marker.
fn draft_summary(parsed: &std::result::Result<Vec<Segment>, Ambiguous>, tail: &str) -> String {
    let Ok(segments) = parsed else {
        return composer_class(parsed);
    };
    let inline = segments
        .iter()
        .filter(|segment| matches!(segment, Segment::Inline(text) if text != "\n"))
        .count();
    let placeholders: Vec<_> = segments
        .iter()
        .filter_map(|segment| match segment {
            Segment::Placeholder(n) => Some(*n),
            Segment::Inline(_) => None,
        })
        .collect();
    let marker = matches!(segments.last(), Some(Segment::Inline(last)) if last == tail);
    format!(
        "{}: inline text segments {inline}, placeholders {placeholders:?}, {} with the claim marker",
        composer_class(parsed),
        if marker { "ends" } else { "does not end" }
    )
}
// FIFO processing makes the final rendered marker the completion
// evidence. A merged tail has only cardinality evidence, not identity.
fn complete(segments: &[Segment], expected: &str, tail: &str) -> bool {
    match segments.last() {
        Some(Segment::Inline(last)) => last == tail,
        Some(Segment::Placeholder(_)) => observe(segments, expected) == Observation::Complete,
        None => false,
    }
}
// A read that showed the complete draft, and when that read returned.
struct Accepted {
    screen: String,
    read_at: Instant,
}
fn incomplete_draft(observed: &str) -> String {
    format!(
        "the complete draft was not observed within {} seconds; no Return was sent; paste observation: {observed}",
        ANSWER_LIMIT.as_secs()
    )
}
fn applied(
    io: &mut impl Input,
    deadline: Instant,
    expected: &str,
    tail: &str,
    workspace: &Path,
) -> Result<Accepted> {
    let mut observed = "unreadable: no screen observed".to_owned();
    let limit = until(io, ANSWER_LIMIT, deadline);
    loop {
        check(io, deadline).with_context(|| format!("paste observation: {observed}"))?;
        // The limit ends the observation at a read it refused or cut short, and after one that
        // outlasted it, whatever that one shows.
        let screen = io.screen(limit);
        let read_at = io.now();
        // A blocking read cannot extend the request budget or authorize a stale claim.
        let screen = match screen {
            Ok(s) => s,
            Err(_) if read_at >= limit && read_at < deadline => {
                bail!("{}", incomplete_draft(&observed));
            }
            Err(e) => {
                bail!("unreadable composer: {e}");
            }
        };
        if overlay(&screen, tail, workspace) == Overlay::Blocked {
            bail!("blocked composer: dialog or hook-review picker; no further input");
        }
        let parsed = composer_segments(&screen, tail, workspace);
        observed = draft_summary(&parsed, tail);
        check(io, deadline).with_context(|| format!("paste observation: {observed}"))?;
        if read_at >= limit {
            bail!("{}", incomplete_draft(&observed));
        }
        if parsed.is_ok_and(|segments| complete(&segments, expected, tail)) {
            return Ok(Accepted { screen, read_at });
        }
        wait(io, limit);
    }
}
// Wait until SUBMIT_SETTLE after the first complete read returned, checking the claim, the
// session and the request deadline as every other wait does.
fn settle(io: &mut impl Input, deadline: Instant, first: &Accepted) -> Result<()> {
    let settled = first.read_at.checked_add(SUBMIT_SETTLE).unwrap_or(deadline);
    loop {
        check(io, deadline)?;
        let now = io.now();
        let remaining = settled.saturating_duration_since(now);
        if remaining.is_zero() {
            return Ok(());
        }
        io.sleep(remaining.min(deadline.saturating_duration_since(now)));
    }
}
// The screen from its last column-zero `› ` row on. After a Return, Codex can draw the framed
// prompt in the history too, above the composer (a refused turn puts it back there), so the first
// such row is not always the composer.
fn last_prompt_row(screen: &str) -> &str {
    let start = screen
        .rmatch_indices("› ")
        .map(|(at, _)| at)
        .find(|&at| at == 0 || screen.as_bytes()[at - 1] == b'\n');
    &screen[start.unwrap_or(0)..]
}
// Whether the rows below the claim marker are the composer's own: its status row, which holds
// the workspace among other ` · ` fields or is a known footer, and at most one row of hints or
// notices under it, all indented. Below the framed prompt in the history Codex draws a
// column-zero row (its working indicator, a message, the composer) or a form, whose title,
// question, input and hints are more rows than that.
fn composer_rows_below(screen: &str, tail: &str, workspace: &Path) -> bool {
    let below: Vec<_> = screen
        .lines()
        .map(str::trim_end)
        .skip_while(|row| row.trim_start_matches("› ").trim_start() != tail)
        .skip(1)
        .filter(|row| !row.is_empty())
        .collect();
    let workspace_field = |row: &str| {
        row.contains(" · ")
            && row.trim().split(" · ").any(|field| {
                normalized_workspace(field) == normalized_workspace(&workspace.to_string_lossy())
            })
    };
    below.len() <= 2
        && below.iter().all(|row| row.starts_with("  "))
        && below
            .first()
            .is_some_and(|row| footer(row, workspace) || workspace_field(row))
}
// Whether a screen read after the Return shows that no turn runs: the composer holds the
// complete draft, or a dialog covers it. Anything else, a failed read included, proves nothing:
// a running turn draws the framed prompt in the history, above the composer or above a form that
// took its place. A draft whose marker is inside a placeholder gives no such evidence either.
fn return_not_taken(screen: &Result<String>, expected: &str, tail: &str, workspace: &Path) -> bool {
    screen.as_ref().is_ok_and(|screen| {
        let composer = last_prompt_row(screen);
        overlay(screen, tail, workspace) == Overlay::Blocked
            || (composer_rows_below(composer, tail, workspace)
                && composer_segments(composer, tail, workspace)
                    .is_ok_and(|segments| complete(&segments, expected, tail)))
    })
}
fn classification(screen: Result<String>, tail: &str, workspace: &Path) -> String {
    match screen {
        Err(error) => format!("unreadable ({error})"),
        Ok(screen) if overlay(&screen, tail, workspace) == Overlay::Blocked => "blocked".into(),
        Ok(screen) => composer_class(&composer_segments(
            last_prompt_row(&screen),
            tail,
            workspace,
        )),
    }
}
fn run(
    io: &mut impl Input,
    prompt: &str,
    claim: &str,
    deadline: Instant,
    workspace: &Path,
) -> TerminalSendResult {
    // Windows currently writes raw UTF-8 unchanged. The grammar owner tolerates at most one
    // terminal LF; the frame observed on screen is body, LF and marker line without it.
    let (body, tail) = split_marker_line(prompt, claim).map_err(Failure::not_sent)?;
    let prompt = &prompt[..body.len() + 1 + tail.len()];
    check(io, deadline).map_err(Failure::not_sent)?;
    if deadline.saturating_duration_since(io.now()) < POST_TEXT_RESERVE {
        return Err(Failure::not_sent(anyhow::anyhow!(
            "not enough time left to observe the paste"
        )));
    }
    // The first helper owns its explicit pre-write failure classification. Once it
    // succeeds, every subsequent failure is sticky Uncertain, including helper setup.
    let count = io.text(body)?;
    let result = (|| -> Result<()> {
        check(io, deadline)?;
        if count != body.chars().count() {
            bail!("body scalar count mismatch");
        }
        // Heuristic only: usually closes the 60 ms Windows idle burst.
        // Scheduling can still merge the tail; retain cardinality fallback.
        let gap = PASTE_SPLIT_GAP.min(deadline.saturating_duration_since(io.now()));
        io.sleep(gap);
        check(io, deadline)?;
        let count = io.text(&format!("\n{tail}")).map_err(Failure::into_error)?;
        check(io, deadline)?;
        if count != tail.chars().count() + 1 {
            bail!("tail scalar count mismatch");
        }
        // Wait out SUBMIT_SETTLE after the first complete read, then observe again as before
        // and guard the screen that observation accepts; one drawn during the wait is part of it.
        let first = applied(io, deadline, prompt, tail, workspace)?;
        settle(io, deadline, &first)?;
        let fresh = applied(io, deadline, prompt, tail, workspace)?;
        check(io, deadline)?;
        if !io.submit(&fresh.screen)? {
            bail!("composer changed before guarded submission");
        }
        // The class of the screen that showed the Return was not taken.
        let mut not_taken = None;
        let binding_result = (|| -> Result<()> {
            check(io, deadline)?;
            let mut look = until(io, ANSWER_LIMIT, deadline);
            loop {
                let bound = io.bound()?;
                check(io, deadline)?;
                if bound {
                    return Ok(());
                }
                // The binding was read again after the screen that decides this.
                if not_taken.is_some() {
                    bail!(
                        "Codex started no turn within {} seconds of the Return",
                        ANSWER_LIMIT.as_secs()
                    );
                }
                if io.now() >= look {
                    look = until(io, OVERDUE_POLL, deadline);
                    let screen = io.screen(look);
                    not_taken = return_not_taken(&screen, prompt, tail, workspace)
                        .then(|| classification(screen, tail, workspace));
                    check(io, deadline)?;
                    continue;
                }
                wait(io, deadline);
                check(io, deadline)?;
            }
        })();
        binding_result.map_err(|error| {
            // Diagnostic only. The screen that decided is not read again: a binding could
            // arrive meanwhile. Otherwise the bounded reader may refuse an expired deadline;
            // report unreadable rather than pretending the last draft is still there.
            let state = not_taken.unwrap_or_else(|| {
                let until = until(io, OVERDUE_POLL, deadline);
                classification(io.screen(until), tail, workspace)
            });
            anyhow::anyhow!("no claim binding observed: {error:#}; final composer: {state}")
        })
    })();
    result.map_err(|error| Failure::delivery_uncertain(anyhow::anyhow!("{error:#}. {RECOVERY}")))
}

#[cfg(windows)]
struct Console<'a, H> {
    client: &'a mut console_control::Client<H>,
    session: &'a terminal::TerminalSession,
    claim: crate::native::delivery::InputClaim<'a>,
    deadline: Instant,
}
#[cfg(windows)]
impl<H: console_control::HelperProcess> Input for Console<'_, H> {
    fn now(&mut self) -> Instant {
        Instant::now()
    }
    fn sleep(&mut self, duration: Duration) {
        SystemClock.sleep(duration);
    }
    fn current(&mut self) -> Result<()> {
        super::check_input_claim(self.claim)
    }

    fn screen(&mut self, until: Instant) -> Result<String> {
        self.client
            .read_screen(self.session, until.min(self.deadline))
    }
    fn text(&mut self, text: &str) -> std::result::Result<usize, Failure> {
        let file = (|| -> Result<_> {
            let mut file = tempfile::Builder::new()
                .prefix("pending-prompt-")
                .suffix(".txt")
                .tempfile_in(self.claim.directory)?;
            RecordStore::set_file_private(file.as_file())?;
            file.write_all(text.as_bytes())?;
            file.flush()?;
            self.current()?;
            Ok(file)
        })()
        .map_err(Failure::not_sent)?;
        // A test installs a successor Claim here, after the last Claim check.
        #[cfg(test)]
        crate::native::console_control::run_after_paste_claim_check();
        self.client
            .send_file_text_only(self.session, file.path(), self.claim.token, self.deadline)
    }
    fn submit(&mut self, screen: &str) -> Result<bool> {
        // As in `text`: after the caller's last Claim check, before the helper.
        #[cfg(test)]
        crate::native::console_control::run_after_paste_claim_check();
        self.client.submit_if_unchanged(
            self.claim.directory,
            self.session,
            screen,
            Some(self.claim.token),
            self.deadline,
        )
    }
    fn bound(&mut self) -> Result<bool> {
        Ok(super::super::turn::read_binding(self.claim.directory, self.claim.token)?.is_some())
    }
}

#[cfg(windows)]
pub(super) fn send<H: console_control::HelperProcess>(
    session: &terminal::TerminalSession,
    claim: crate::native::delivery::InputClaim<'_>,
    prompt_path: &Path,
    deadline: Instant,
    client: &mut console_control::Client<H>,
) -> TerminalSendResult {
    let workspace = Reader::open_unchecked(claim.directory)
        .manifest()
        .map_err(Failure::not_sent)?
        .workspace;
    let prompt = std::fs::read_to_string(prompt_path).map_err(|e| Failure::not_sent(e.into()))?;
    run(
        &mut Console {
            client,
            session,
            claim,
            deadline,
        },
        &prompt,
        claim.token,
        deadline,
        &workspace,
    )
}

#[cfg(test)]
mod tests;
