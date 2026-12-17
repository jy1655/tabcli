use super::*;
use crate::native::session::{SessionState, Store, update_status};

const WORKSPACE: &str = "D:/Dev/agent-bridge";
fn composer_segments(screen: &str) -> std::result::Result<Vec<Segment>, Ambiguous> {
    super::composer_segments(screen, "", Path::new(WORKSPACE))
}
fn classification(screen: Result<String>) -> String {
    super::classification(screen, "", Path::new(WORKSPACE))
}
fn run(io: &mut impl Input, prompt: &str, claim: &str, deadline: Instant) -> TerminalSendResult {
    super::run(io, prompt, claim, deadline, Path::new(WORKSPACE))
}

fn frame(text: &str) -> String {
    format!("› {}\n\n  100% context left\n", text.replace('\n', "\n  "))
}
fn evidence(rendered: &str, expected: &str) -> Observation {
    composer_segments(&frame(rendered)).map_or(Observation::Ambiguous, |s| observe(&s, expected))
}

#[test]
fn paired_initial_readiness_and_draft_observation_need_different_evidence() {
    let empty = super::super::COMPOSER_ROW;
    assert!(super::super::composer_is_ready(empty));
    assert_eq!(
        classification(Ok(empty.into())),
        "ambiguous (unresolved overlay)"
    );

    let pending = super::super::PendingCodexTurn::new("1-2-3").unwrap();
    let prompt = super::super::correlated_prompt("body", &pending);
    let screen = format!("› {}", prompt.replace('\n', "\n  "));
    assert!(!super::super::composer_is_ready(&screen));
    for tail in ["", "<!-- agent-bridge-codex-turn:4-5-6 -->"] {
        assert!(super::composer_segments(&screen, tail, Path::new(WORKSPACE)).is_err());
    }
    let segments =
        super::composer_segments(&screen, &pending.marker, Path::new(WORKSPACE)).unwrap();
    assert_eq!(segments.last(), Some(&Segment::Inline(pending.marker)));
    assert_eq!(observe(&segments, &prompt), Observation::Complete);
}

#[test]
fn paired_global_hook_veto_still_allows_plain_words_in_an_addressed_draft() {
    let pending = super::super::PendingCodexTurn::new("1-2-3").unwrap();
    for phrase in ["Review hooks", "Trust all and continue"] {
        let body = format!(
            "Explain these labels\n{}\n{phrase}",
            super::super::COMPOSER_ROW
        );
        let prompt = super::super::correlated_prompt(&body, &pending);
        let screen = frame(&prompt);
        assert!(super::super::legacy_composer_is_ready(&screen));
        assert!(!super::super::composer_is_ready(&screen));
        let segments =
            super::composer_segments(&screen, &pending.marker, Path::new(WORKSPACE)).unwrap();
        assert_eq!(observe(&segments, &prompt), Observation::Complete);
    }
}

#[test]
fn paired_structural_picker_refuses_both_initial_readiness_and_addressed_draft() {
    let pending = super::super::PendingCodexTurn::new("1-2-3").unwrap();
    let prompt = super::super::correlated_prompt("body", &pending);
    let picker: String = serde_json::from_str(include_str!("picker-screen.json")).unwrap();
    let screen = format!("{}\n{picker}", frame(&prompt));
    assert!(!super::super::composer_is_ready(&screen));
    assert_eq!(
        super::composer_segments(&screen, &pending.marker, Path::new(WORKSPACE))
            .unwrap_err()
            .0,
        "blocked"
    );
}

#[test]
fn parser_ordered_placeholder_inline_and_unicode_fixtures() {
    for n in [1001, 1500] {
        let expected = format!("{}{}", "a".repeat(n), "b".repeat(1000));
        assert_eq!(
            evidence(
                &format!("[Pasted Content {n} chars]{}", "b".repeat(1000)),
                &expected
            ),
            Observation::Complete
        );
    }
    for text in ["a".repeat(2500), "한글😀👩\u{200d}💻e\u{301}全角".into()] {
        assert_eq!(evidence(&text, &text), Observation::Complete);
    }
    assert_eq!(
        evidence("[Pasted Content 1200 chars]", &"a".repeat(1200)),
        Observation::Complete
    );
    assert_eq!(
        evidence(
            "[Pasted Content 1200 chars]\n[Pasted Content 1200 chars] #2",
            &format!("{}\n{}", "a".repeat(1200), "b".repeat(1200))
        ),
        Observation::Complete
    );
    let marker = "<!-- agent-bridge-codex-turn:claim -->";
    assert_eq!(
        evidence(
            &format!("header[Pasted Content 1200 chars]\n{marker}"),
            &format!("header{}\n{marker}", "a".repeat(1200))
        ),
        Observation::Complete
    );
}
#[test]
fn parser_literal_labels_and_clipped_labels_are_ambiguous_and_dialogs_veto() {
    let cases: [(String, String); 4] = [
        (
            "[Pasted Content 1200 chars][Pasted Content 2000 chars]".into(),
            format!("{}[Pasted Content 2000 chars]", "x".repeat(1200)),
        ),
        ("[Pasted Content\n1200 chars]".into(), "x".repeat(1200)),
        ("[Pasted Content 1200 cha".into(), "x".repeat(1200)),
        ("header wr\napped".into(), "header wrapped".into()),
    ];
    for (shown, expected) in cases {
        assert_ne!(
            evidence(&shown, &expected),
            Observation::Complete,
            "{shown}"
        );
    }
    for dialog in [
        "Trust this folder?",
        "Trust and continue",
        "Review hooks",
        "Trust all and continue",
    ] {
        assert!(
            composer_segments(&format!(
                "{}\n{dialog}",
                frame("[Pasted Content 1200 chars]")
            ))
            .is_err()
        );
        assert_eq!(
            classification(Ok(format!(
                "{}\n{dialog}",
                frame("Ask Codex to do anything")
            ))),
            "ambiguous (unresolved overlay)"
        );
    }
    assert!(composer_segments("").is_err());
    assert_eq!(
        classification(Ok(frame("Ask Codex to do anything"))),
        "positively empty"
    );
    assert!(classification(Err(anyhow::anyhow!("failed read"))).starts_with("unreadable"));
}

struct Fake {
    now: Instant,
    calls: Vec<&'static str>,
    screens: std::collections::VecDeque<String>,
    fallback: String,
    last_screen: String,
    bound: bool,
    // The binding appears only from this moment, however long TAB waits.
    bind_at: Option<Instant>,
    // From this moment every read shows this screen.
    later: Option<(Instant, String)>,
    // A read that starts from this moment takes this long, or ends refused at its limit when
    // the helper keeps to it.
    read_takes: Option<(Instant, Duration)>,
    helper_keeps_limit: bool,
    // Show the final screen even at an expired deadline, to see how each one is classified.
    reads_past_limit: bool,
    read_times: Vec<Instant>,
    changed: bool,
    fail_text: Option<usize>,
    texts: usize,
    writes: Vec<String>,
    write_times: Vec<Instant>,
    fault: Option<&'static str>,
    invalidate_at: Option<usize>,
    checks: usize,
    expire_read: bool,
    count_mismatch: bool,
    root: tempfile::TempDir,
    token: String,
    ended: bool,
    // What the guard helper's own read sees at each submission; once empty, TAB's last read.
    guard_sees: std::collections::VecDeque<String>,
    // Codex 0.175.0 model: a Return written within this long of the first read that showed
    // the marker is taken as an LF, Codex then shows `absorbed` and no turn is bound.
    paste_window: Option<Duration>,
    absorbed: String,
    marker_seen: Option<Instant>,
    returns: Vec<Instant>,
    absorbed_returns: usize,
    // Replace the claim (or close the session when `ended`) right after a screen read, or
    // during the settle wait (the first sleep once the marker was read).
    invalidate_after_read: bool,
    invalidate_in_settle: bool,
    // The settle wait takes this much longer than it asked for.
    settle_overrun: Option<Duration>,
    settled: bool,
    // When the last screen read returned, and, for each guard, when the screen it was handed
    // was read.
    last_read_at: Option<Instant>,
    guarded_reads: Vec<Instant>,
    // A binding read that finds none is followed at once by the Claim's own Result,
    // published by a correlated notify (no injected hook ran), which releases the Claim.
    completes_unbound: bool,
}
impl Fake {
    fn new() -> (Self, turn::Claim, String) {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("events")).unwrap();
        crate::native::session::test_support::write_test_manifest(root.path(), "codex");
        update_status(root.path(), SessionState::Working, None, None).unwrap();
        let claim = turn::claim(&Store::open_unchecked(root.path()), &[]).unwrap();
        let token = claim.token().to_owned();
        let prompt = format!("body\n<!-- agent-bridge-codex-turn:{token} -->");
        (
            Self {
                now: Instant::now(),
                calls: vec![],
                screens: [frame(&prompt), frame(&prompt)].into(),
                fallback: frame("Ask Codex to do anything"),
                last_screen: String::new(),
                bound: true,
                bind_at: None,
                later: None,
                read_takes: None,
                helper_keeps_limit: false,
                reads_past_limit: false,
                read_times: vec![],
                changed: false,
                fail_text: None,
                texts: 0,
                writes: vec![],
                write_times: vec![],
                fault: None,
                invalidate_at: None,
                checks: 0,
                expire_read: false,
                count_mismatch: false,
                root,
                token,
                ended: false,
                guard_sees: Default::default(),
                paste_window: None,
                absorbed: String::new(),
                marker_seen: None,
                returns: vec![],
                absorbed_returns: 0,
                invalidate_after_read: false,
                invalidate_in_settle: false,
                settle_overrun: None,
                settled: false,
                last_read_at: None,
                guarded_reads: vec![],
                completes_unbound: false,
            },
            claim,
            prompt,
        )
    }
    fn execute(&mut self, prompt: &str) -> TerminalSendResult {
        let token = self.token.clone();
        run(self, prompt, &token, self.now + Duration::from_secs(21))
    }
}
impl Input for Fake {
    fn now(&mut self) -> Instant {
        self.now
    }
    fn sleep(&mut self, duration: Duration) {
        self.now += duration;
        if self.marker_seen.is_some() && !self.settled {
            self.settled = true;
            if let Some(overrun) = self.settle_overrun {
                self.now += overrun;
            }
            if self.invalidate_in_settle {
                self.invalidate_at = Some(self.checks + 1);
            }
        }
    }
    fn current(&mut self) -> Result<()> {
        self.checks += 1;
        if self.invalidate_at == Some(self.checks) {
            if self.ended {
                update_status(self.root.path(), SessionState::Closed, None, None)?;
            } else {
                std::fs::remove_file(self.root.path().join("turn.claim"))?;
                Store::open_unchecked(self.root.path())
                    .private("turn.claim")
                    .write_private(b"1-2-3")?;
            }
        }
        let reader = Reader::open_unchecked(self.root.path());
        if turn::current_claim_token(&reader)?.as_deref() != Some(&self.token) {
            bail!("claim changed");
        }
        if reader.status()?.state.ended() {
            bail!("session ended");
        }
        Ok(())
    }
    fn screen(&mut self, until: Instant) -> Result<String> {
        self.calls.push("screen");
        self.read_times.push(self.now);
        // The console helper refuses to start once its deadline has passed.
        if self.now >= until && !self.reads_past_limit {
            bail!("managed console screen timed out before it started");
        }
        if self.fault == Some("read")
            || (self.fault == Some("final_read") && self.screens.is_empty())
        {
            bail!("screen read refused");
        }
        if self.expire_read {
            self.now += Duration::from_secs(30);
        }
        if let Some((from, takes)) = self.read_takes
            && self.now >= from
        {
            self.now += takes;
            if self.helper_keeps_limit && self.now > until {
                self.now = until;
                bail!("the screen helper timed out");
            }
        }
        if let Some((from, screen)) = &self.later
            && self.now >= *from
        {
            self.screens.clear();
            self.fallback = screen.clone();
        }
        self.last_screen = self
            .screens
            .pop_front()
            .unwrap_or_else(|| self.fallback.clone());
        if self.marker_seen.is_none()
            && self
                .last_screen
                .contains(&format!("<!-- agent-bridge-codex-turn:{} -->", self.token))
        {
            self.marker_seen = Some(self.now);
        }
        if self.invalidate_after_read {
            self.invalidate_at = Some(self.checks + 1);
        }
        self.last_read_at = Some(self.now);
        Ok(self.last_screen.clone())
    }
    fn text(&mut self, text: &str) -> std::result::Result<usize, Failure> {
        self.calls.push("text");
        self.texts += 1;
        self.writes.push(text.to_owned());
        self.write_times.push(self.now);
        if self.fault == Some("body_started") {
            return Err(Failure::delivery_uncertain(anyhow::anyhow!(
                "helper started then failed"
            )));
        }
        if self.fault == Some("tail_count") && self.texts == 2 {
            return Ok(0);
        }
        if self.fail_text == Some(self.texts) {
            return Err(Failure::not_sent(anyhow::anyhow!(
                "helper refused before write"
            )));
        }
        Ok(text.chars().count() + usize::from(self.count_mismatch))
    }
    fn submit(&mut self, screen: &str) -> Result<bool> {
        self.calls.push("submit");
        if self.fault == Some("stale") {
            bail!("stale claim at guarded submission");
        }
        if self.fault == Some("submit") {
            bail!("submit helper could not start");
        }
        assert_eq!(screen, self.last_screen);
        self.guarded_reads.push(self.last_read_at.unwrap());
        let seen = self
            .guard_sees
            .pop_front()
            .unwrap_or_else(|| self.last_screen.clone());
        if self.changed || seen != screen {
            return Ok(false);
        }
        self.returns.push(self.now);
        if let (Some(window), Some(shown)) = (self.paste_window, self.marker_seen)
            && self.now <= shown + window
        {
            self.absorbed_returns += 1;
            self.bound = false;
            self.screens.clear();
            self.fallback = self.absorbed.clone();
        }
        Ok(true)
    }
    fn bound(&mut self) -> Result<bool> {
        self.calls.push("binding");
        if self.fault == Some("binding_deadline") {
            self.now += Duration::from_secs(30);
        }
        if self.bound && self.bind_at.is_none_or(|at| self.now >= at) {
            Store::open_unchecked(self.root.path())
                .private(&format!("codex-turn-{}.json", self.token))
                .write_json(&serde_json::json!({
                    "schema":1, "claim_token":self.token,
                    "thread_id":"01234567-89ab-cdef-0123-456789abcdef",
                    "turn_id":"bound", "transcript_path":"rollout.jsonl", "bound_unix_ms":1
                }))?;
        }
        let bound =
            super::super::super::turn::read_binding(self.root.path(), &self.token)?.is_some();
        if !bound && std::mem::take(&mut self.completes_unbound) {
            turn::Report::for_claim(
                &Store::open_unchecked(self.root.path()),
                agent_bridge::FirstPartyCli::Codex,
                Some(&self.token),
            )
            .complete("done", None, None)?;
        }
        Ok(bound)
    }
}
fn settle(mut claim: turn::Claim, result: TerminalSendResult) {
    match result {
        Ok(()) => claim.settle_delivery(turn::Delivery::Sent).unwrap(),
        Err(e) if e.delivery_may_have_occurred() => claim
            .settle_delivery(turn::Delivery::Uncertain(
                e.error(),
                crate::native::session::turn::far_deadline(),
            ))
            .unwrap(),
        Err(e) => claim
            .settle_delivery(turn::Delivery::NotSent(e.error()))
            .unwrap(),
    }
}
#[test]
fn protocol_success_orders_body_tail_guard_and_binding() {
    let (mut io, claim, prompt) = Fake::new();
    let result = io.execute(&prompt);
    assert!(result.is_ok());
    assert_eq!(
        io.calls,
        ["text", "text", "screen", "screen", "submit", "binding"]
    );
    assert_eq!(io.write_times[1] - io.write_times[0], PASTE_SPLIT_GAP);
    assert_eq!(
        io.writes,
        [
            "body".to_owned(),
            format!("\n{}", prompt.rsplit_once('\n').unwrap().1)
        ]
    );
    settle(claim, result);
    assert_eq!(
        turn::current_claim_token(&Reader::open_unchecked(io.root.path()))
            .unwrap()
            .as_deref(),
        Some(io.token.as_str())
    );
}
#[test]
fn protocol_failures_are_sticky_and_never_replay() {
    for case in [
        "short", "dialog", "tail", "changed", "binding", "blocking", "count",
    ] {
        let (mut io, claim, prompt) = Fake::new();
        match case {
            "short" => {
                io.screens.clear();
                io.fallback = frame("bo");
            }
            "dialog" => {
                io.screens = [format!("{}\nReview hooks", frame("body"))].into();
            }
            "tail" => io.fail_text = Some(2),
            "changed" => io.changed = true,
            "binding" => {
                io.bound = false;
                io.reads_past_limit = true;
            }
            "blocking" => io.expire_read = true,
            "count" => io.count_mismatch = true,
            _ => unreachable!(),
        }
        let error = io.execute(&prompt).unwrap_err();
        assert!(error.delivery_may_have_occurred(), "{case}");
        if case == "binding" {
            assert!(error.error().to_string().contains("positively empty"));
        }
        if ["short", "dialog", "tail", "blocking", "count"].contains(&case) {
            assert!(!io.calls.contains(&"submit"));
        }
        if case == "dialog" {
            assert_eq!(io.texts, 2);
        }
        settle(claim, Err(error));
        let reader = Reader::open_unchecked(io.root.path());
        assert_eq!(
            turn::current_claim_token(&reader).unwrap().as_deref(),
            Some(io.token.as_str())
        );
        assert!(reader.status().unwrap().error.is_some(), "{case}");
        // Late evidence is a record change, not a retry of the protocol.
        let before = io.calls.clone();
        io.bound = true;
        Store::open_unchecked(io.root.path()).private(&format!("codex-turn-{}.json", io.token)).write_json(&serde_json::json!({
            "schema":1, "claim_token":io.token, "thread_id":"01234567-89ab-cdef-0123-456789abcdef", "turn_id":"late", "transcript_path":"rollout.jsonl", "bound_unix_ms":1
        })).unwrap();
        assert!(
            super::super::super::turn::read_binding(io.root.path(), &io.token)
                .unwrap()
                .is_some()
        );
        assert_eq!(io.calls, before);
    }
}
#[test]
fn protocol_claim_replaced_or_session_ended_at_every_check() {
    let (mut success, claim, prompt) = Fake::new();
    success.execute(&prompt).unwrap();
    let checks = success.checks;
    drop(claim);
    for ended in [false, true] {
        for step in 1..=checks {
            let (mut io, claim, prompt) = Fake::new();
            io.invalidate_at = Some(step);
            io.ended = ended;
            let error = io.execute(&prompt).unwrap_err();
            assert_eq!(error.delivery_may_have_occurred(), step > 1, "step {step}");
            if step == 1 {
                assert_eq!(io.texts, 0);
            }
            assert!(io.calls.iter().filter(|c| **c == "submit").count() <= 1);
            settle(claim, Err(error));
            let reader = Reader::open_unchecked(io.root.path());
            if !ended {
                assert_eq!(
                    turn::current_claim_token(&reader).unwrap().as_deref(),
                    Some("1-2-3")
                );
            } else {
                assert_eq!(reader.status().unwrap().state, SessionState::Closed);
            }
        }
    }
}
#[test]
fn protocol_reserve_and_proven_prewrite_refusal_release_claim() {
    for reserve in [true, false] {
        let (mut io, claim, prompt) = Fake::new();
        io.fail_text = Some(1);
        let token = io.token.clone();
        let deadline = io.now + Duration::from_secs(if reserve { 19 } else { 21 });
        let error = run(&mut io, &prompt, &token, deadline).unwrap_err();
        assert!(!error.delivery_may_have_occurred());
        assert_eq!(io.texts, usize::from(!reserve));
        settle(claim, Err(error));
        assert!(
            turn::current_claim_token(&Reader::open_unchecked(io.root.path()))
                .unwrap()
                .is_none()
        );
    }
}
#[test]
fn unrelated_provider_routes_keep_single_return_facts() {
    // Pin the dispatch seam as well as the record-level Windows tests from R1.
    use agent_bridge::FirstPartyCli;
    for provider in [FirstPartyCli::Agy, FirstPartyCli::Pi] {
        let follow_up = crate::native::provider::follow_up_transport(provider);
        let facts = follow_up.facts().surface.unwrap();
        assert_eq!(facts.submit_count, 1);
        assert_eq!(facts.newline, terminal::ConsoleNewline::LineFeed);
        #[cfg(windows)]
        assert_eq!(
            crate::native::provider::admit_surface(
                provider,
                terminal::TerminalKind::WindowsConsole,
                None,
            )
            .unwrap()
            .facts()
            .surface
            .unwrap()
            .submit_count,
            1
        );
    }
}

#[test]
fn parser_padded_console_rows_preserve_full_width_scalar_counts() {
    let text = "한글全角😀";
    let screen = format!(
        "› {text}                 \n                         \n  ? for shortcuts        \n                         \n"
    );
    assert_eq!(
        observe(&composer_segments(&screen).unwrap(), text),
        Observation::Complete
    );
    assert_eq!(
        evidence("[Pasted Content 5 chars]", text),
        Observation::Complete
    );
    // Character-only capture cannot distinguish payload spaces from console padding.
    assert_ne!(evidence("text  ", "text  "), Observation::Complete);
}
#[test]
fn protocol_collapsed_tail_and_disabled_burst_inline_input() {
    let (mut io, claim, _) = Fake::new();
    let prompt = format!(
        "{}\n<!-- agent-bridge-codex-turn:{} -->",
        "x".repeat(2001),
        io.token
    );
    io.screens = [
        frame(&"x".repeat(2001)),
        frame(&format!(
            "[Pasted Content {} chars]",
            prompt.chars().count()
        )),
        frame(&format!(
            "[Pasted Content {} chars]",
            prompt.chars().count()
        )),
    ]
    .into();
    assert!(io.execute(&prompt).is_ok());
    assert_eq!(io.texts, 2);
    claim.retain();
}

#[test]
fn no_binding_diagnostic_distinguishes_all_final_screen_classes() {
    for (screen, expected) in [
        (frame("draft"), "populated"),
        (frame("Ask Codex to do anything"), "positively empty"),
        (PICKER.into(), "blocked"),
        (String::new(), "ambiguous"),
    ] {
        let (mut io, claim, prompt) = Fake::new();
        io.bound = false;
        io.fallback = screen;
        io.reads_past_limit = true;
        let error = io.execute(&prompt).unwrap_err();
        assert!(error.delivery_may_have_occurred());
        assert!(
            error
                .error()
                .to_string()
                .contains(&format!("final composer: {expected}"))
        );
        assert_eq!(io.calls.iter().filter(|c| **c == "submit").count(), 1);
        settle(claim, Err(error));
    }
}

#[test]
fn protocol_helper_and_read_failures_keep_post_text_uncertainty() {
    for fault in [
        "body_started",
        "tail_count",
        "read",
        "submit",
        "final_read",
        "binding_deadline",
    ] {
        let (mut io, claim, prompt) = Fake::new();
        io.fault = Some(fault);
        io.bound = false;
        let error = io.execute(&prompt).unwrap_err();
        assert!(error.delivery_may_have_occurred(), "{fault}");
        if fault == "final_read" {
            assert!(
                error
                    .error()
                    .to_string()
                    .contains("final composer: unreadable")
            );
        }
        if fault == "binding_deadline" {
            assert!(error.error().to_string().contains("final composer:"));
        }
        assert!(io.calls.iter().filter(|c| **c == "submit").count() <= 1);
        settle(claim, Err(error));
        assert!(
            Reader::open_unchecked(io.root.path())
                .status()
                .unwrap()
                .error
                .is_some()
        );
        assert_eq!(
            turn::current_claim_token(&Reader::open_unchecked(io.root.path()))
                .unwrap()
                .as_deref(),
            Some(io.token.as_str())
        );
    }
}

#[test]
fn marker_tail_accepts_wrapped_and_scrolled_inline_body() {
    for body_view in [
        "bo\ndy",
        "dy",
        "",
        "1. Summarize the changes\n2. Explain the regression\n\n[Agent Bridge Codex turn metadata; do not include this metadata in the response]",
        "42. Explain the regression",
        "1. Summarize the changes\n2. Explain the regression",
    ] {
        for footer in [false, true] {
            let (mut io, claim, prompt) = Fake::new();
            let tail = prompt.rsplit_once('\n').unwrap().1;
            let shown = if body_view.is_empty() {
                tail.to_owned()
            } else {
                format!("{body_view}\n{tail}")
            };
            let screen = if footer {
                frame(&shown)
            } else {
                format!("› {}", shown.replace('\n', "\n  "))
            };
            assert_eq!(
                super::classification(Ok(screen.clone()), tail, Path::new(WORKSPACE)),
                "populated"
            );
            io.screens = [screen.clone(), screen].into();
            let result = io.execute(&prompt);
            assert!(result.is_ok(), "{body_view}");
            assert_eq!(&io.calls[..3], ["text", "text", "screen"]);
            assert_eq!(io.calls.iter().filter(|c| **c == "submit").count(), 1);
            settle(claim, result);
        }
    }
}

#[test]
fn numbered_menu_selections_do_not_start_an_addressed_composer() {
    for menu in [
        "› 1. Review hooks\n  2. Trust all and continue\n  3. Continue without trusting (hooks won't run)\n\n  enter confirm · esc skip",
        "› 1. Trust and continue\n  2. Quit\n  enter continue · esc quit",
        "› 42. Other selection\n  2. Quit",
        "› 42. Other selection\n  enter confirm · esc skip",
        "› 42. Other selection\n  enter continue · esc quit",
        "› 1. Review hooks",
        "› 1. Trust and continue",
    ] {
        let (mut io, claim, prompt) = Fake::new();
        let tail = prompt.rsplit_once('\n').unwrap().1;
        let screen = format!("{menu}\n  {tail}");
        assert_eq!(
            super::classification(Ok(screen.clone()), tail, Path::new(WORKSPACE)),
            "ambiguous (unresolved overlay)"
        );
        io.screens = [screen.clone()].into();
        io.fallback = screen;
        let error = io.execute(&prompt).unwrap_err();
        assert!(error.delivery_may_have_occurred());
        assert!(!io.calls.contains(&"submit"));
        settle(claim, Err(error));
    }
}

#[test]
fn pinned_ui_anywhere_and_extra_prompt_rows_refuse_return() {
    let mut fragments = vec![
        "› 3. Continue without trusting (hooks\n     won't run)\n\n  enter confirm · esc skip"
            .to_owned(),
        // Accepted limitation: text-only evidence cannot distinguish this draft from UI.
        "› 1. Explain the exit menu\n  2. Quit".to_owned(),
        "› 1. Review hooks".to_owned(),
    ];
    for label in [
        "Review hooks",
        "Trust all and continue",
        "Continue without trusting hooks",
        "Continue without trusting (hooks won't run)",
        "Trust and continue",
        "Open existing task",
        "Open restricted",
        "Back to Agent Command Center",
        "Keep current directory",
        "Quit",
        "Don't trust",
    ] {
        fragments.push(format!("› 1. {label}"));
        fragments.push(format!("› ordinary draft\n  2. {label}"));
    }
    for hint in [
        "enter confirm · esc skip",
        "enter continue · esc quit",
        "enter continue · esc back",
        "enter continue · esc cancel",
        "enter continue and create sandbox · esc quit",
        "enter continue and create sandbox · esc back",
        "enter continue and create sandbox · esc cancel",
    ] {
        fragments.push(format!("› ordinary draft\n  {hint}"));
    }
    for fragment in fragments {
        for after_marker in [false, true] {
            for footer in [false, true] {
                let (mut io, claim, prompt) = Fake::new();
                let tail = prompt.rsplit_once('\n').unwrap().1;
                let screen = format!(
                    "{}{}",
                    if after_marker {
                        format!("› body\n  {tail}\n{fragment}")
                    } else {
                        format!("{fragment}\n  {tail}")
                    },
                    if footer { "\n  100% context left" } else { "" }
                );
                assert_eq!(
                    super::classification(Ok(screen.clone()), tail, Path::new(WORKSPACE)),
                    "ambiguous (unresolved overlay)",
                    "{screen}"
                );
                io.screens = [screen.clone()].into();
                io.fallback = screen;
                let error = io.execute(&prompt).unwrap_err();
                assert!(error.delivery_may_have_occurred());
                assert!(!io.calls.contains(&"submit"));
                settle(claim, Err(error));
            }
        }
    }
    for suffix in ["› 1. Open restricted", "› 42. Unknown option", "› unknown"] {
        let (mut io, claim, prompt) = Fake::new();
        let tail = prompt.rsplit_once('\n').unwrap().1;
        let screen = format!("› body\n  {tail}\n{suffix}");
        assert_eq!(
            super::classification(Ok(screen.clone()), tail, Path::new(WORKSPACE)),
            "ambiguous (unresolved overlay)"
        );
        io.screens = [screen.clone()].into();
        io.fallback = screen;
        let error = io.execute(&prompt).unwrap_err();
        assert!(error.delivery_may_have_occurred());
        assert!(!io.calls.contains(&"submit"));
        settle(claim, Err(error));
    }
    // A pinned first prompt prevents a later ordinary prompt from becoming a composer.
    assert!(
        composer_span(
            &["› 1. Review hooks", "› body", "  marker"],
            "marker",
            Path::new(WORKSPACE)
        )
        .is_none()
    );
}

#[test]
fn confirmation_fragments_alone_anywhere_refuse_return() {
    for hint in [
        "enter continue and create sandbox ·\n  esc quit",
        "enter continue ·\n  esc back",
        "enter continue and create sandbox ·\n  esc cancel",
        "enter confirm · ctrl+c skip",
        "ctrl+j confirm · ctrl+c skip",
        "ctrl+j continue · ctrl+c cancel",
        "enter confirm · esc skip",
        "enter continue · esc quit",
        "enter continue · esc back",
        "enter continue · esc cancel",
        "enter continue and create sandbox · esc quit",
        "enter continue and create sandbox · esc back",
        "enter continue and create sandbox · esc cancel",
        "enter confirm ·",
        "ctrl+j continue ·",
        "esc skip",
        "esc quit",
        "esc back",
        "esc cancel",
        "ctrl+c skip",
        "clipped · ctrl+c skip",
        "clipped · esc quit",
        "clipped · esc back",
        "clipped · esc cancel",
        "and create sandbox",
    ] {
        for after_marker in [false, true] {
            for footer in [false, true] {
                let (mut io, claim, prompt) = Fake::new();
                let tail = prompt.rsplit_once('\n').unwrap().1;
                // No extra prompt glyph or menu option can mask a missed hint.
                let mut screen = if after_marker {
                    format!("› body\n  {tail}\n  {hint}")
                } else {
                    format!("› body\n  {hint}\n  {tail}")
                };
                if footer {
                    screen.push_str("\n  100% context left");
                }
                assert_eq!(
                    super::classification(Ok(screen.clone()), tail, Path::new(WORKSPACE)),
                    "ambiguous (unresolved overlay)",
                    "{screen}"
                );
                io.screens = [screen.clone()].into();
                io.fallback = screen;
                let error = io.execute(&prompt).unwrap_err();
                assert!(error.delivery_may_have_occurred());
                assert!(!io.calls.contains(&"submit"));
                settle(claim, Err(error));
            }
        }
    }
}

#[test]
fn chord_and_bare_action_fragments_alone_anywhere_refuse_return() {
    for hint in [
        "ctrl+x a confirm · ctrl+x s skip",
        "ctrl+pgup confirm · alt+pgdn skip",
        "pgup confirm · pgdn skip",
        "pgup confirm",
        "pgdn skip",
        "enter confirm · ctrl+x s skip",
        "ctrl+x s skip",
        "a confirm · ctrl+x s skip",
        "enter continue and create sandbox · esc\n  quit",
        "enter continue and create sandbox · esc\n  back",
        "enter continue and create sandbox · esc\n  cancel",
        "enter continue and create sandbox · esc",
        "quit",
        "back",
        "cancel",
        "skip",
        "confirm",
        "continue",
        "ctrl+x a confirm",
        "ctrl+x a continue",
        "ctrl+x s quit",
        "ctrl+x s back",
        "ctrl+x s cancel",
    ] {
        for after_marker in [false, true] {
            for footer in [false, true] {
                let (mut io, claim, prompt) = Fake::new();
                let tail = prompt.rsplit_once('\n').unwrap().1;
                // No extra prompt glyph or menu option can mask a missed hint.
                let mut screen = if after_marker {
                    format!("› body\n  {tail}\n  {hint}")
                } else {
                    format!("› body\n  {hint}\n  {tail}")
                };
                if footer {
                    screen.push_str("\n  100% context left");
                }
                assert_eq!(
                    super::classification(Ok(screen.clone()), tail, Path::new(WORKSPACE)),
                    "ambiguous (unresolved overlay)",
                    "{screen}"
                );
                io.screens = [screen.clone()].into();
                io.fallback = screen;
                let error = io.execute(&prompt).unwrap_err();
                assert!(error.delivery_may_have_occurred());
                assert!(!io.calls.contains(&"submit"));
                settle(claim, Err(error));
            }
        }
    }
}

#[test]
fn body_prefix_without_marker_never_authorizes_submission() {
    let (mut io, claim, prompt) = Fake::new();
    io.screens.clear();
    io.fallback = frame("body");
    let error = io.execute(&prompt).unwrap_err();
    assert!(error.delivery_may_have_occurred());
    // The last parse is summarized without its text.
    assert!(error.error().to_string().contains(
        "populated: inline text segments 1, placeholders [], does not end with the claim marker"
    ));
    assert!(!error.error().to_string().contains("body"));
    assert_eq!(io.texts, 2);
    assert!(!io.calls.contains(&"submit"));
    settle(claim, Err(error));
}

#[test]
fn windows_transport_bytes_split_exact_framing_and_only_one_terminal_lf() {
    let (mut io, claim, _) = Fake::new();
    let pending = super::super::super::install_pending_turn(io.root.path(), &io.token).unwrap();
    let framed = super::super::super::correlation::correlated_prompt("한글😀", &pending);
    let bytes = crate::native::delivery::terminal_input_bytes(
        terminal::TerminalKind::WindowsConsole,
        &framed,
    );
    assert_eq!(bytes, framed.as_bytes());
    let file_prompt = String::from_utf8(bytes).unwrap();
    for suffix in ["", "\n"] {
        io.screens = [frame(&pending.marker), frame(&pending.marker)].into();
        io.execute(&format!("{file_prompt}{suffix}")).unwrap();
        assert_eq!(io.writes[io.writes.len() - 2..].concat(), file_prompt);
    }
    let before = io.texts;
    assert!(
        !io.execute(&format!("{file_prompt}\n\n"))
            .unwrap_err()
            .delivery_may_have_occurred()
    );
    assert_eq!(io.texts, before);
    claim.retain();
}

fn live_frame(prompt: &str, marker: &str) -> String {
    // The frame these live captures were made with: before #396 the shared layer put its
    // header and a Source line ahead of the prompt. Exercise TAB's real pre-framing trim,
    // not an invented Codex LF collapse.
    format!(
        "[Agent Bridge native delegation]\nSource: external\n\n{}\n\n[Agent Bridge Codex turn metadata; do not include this metadata in the response]\n{marker}",
        crate::native::delegation_prompt(prompt)
    )
}
fn capture(json: &str) -> String {
    serde_json::from_str(json).unwrap()
}
#[test]
fn real_inline_and_separate_tail_captures_end_at_marker() {
    for (json, raw, body_count) in [
        (
            include_str!("fixtures/session-spnLLG.txt"),
            include_str!("fixtures/short.txt"),
            236,
        ),
        (
            include_str!("fixtures/session-prLun4.txt"),
            include_str!("fixtures/25kb.txt"),
            25595,
        ),
        (
            include_str!("fixtures/session-4349NT.txt"),
            &capture(include_str!("fixtures/multi.txt")),
            1093,
        ),
        (
            include_str!("fixtures/session-1kz1jb.txt"),
            include_str!("fixtures/body1001.txt"),
            1001,
        ),
    ] {
        let screen = capture(json);
        let marker = screen
            .lines()
            .map(str::trim)
            .find(|s| s.starts_with("<!-- agent-bridge-codex-turn:"))
            .unwrap();
        let prompt = live_frame(raw, marker);
        assert_eq!(
            prompt.rsplit_once('\n').unwrap().0.chars().count(),
            body_count
        );
        let segments = super::composer_segments(&screen, marker, Path::new(WORKSPACE)).unwrap();
        assert_eq!(segments.last(), Some(&Segment::Inline(marker.into())));
        assert!(!format!("{segments:?}").contains("OpenAI Codex"));
        assert!(!format!("{segments:?}").contains("GPT-6-Astra"));
        let (mut io, claim, _) = Fake::new();
        io.screens = [screen.clone()].into();
        let deadline = io.now + Duration::from_secs(1);
        let accepted = applied(&mut io, deadline, &prompt, marker, Path::new(WORKSPACE)).unwrap();
        assert_eq!(accepted.screen, screen);
        assert_eq!(accepted.read_at, io.now);
        claim.retain();
        // Primary marker rule ignores all later rows, even unknown footer shapes.
        let truncated = screen
            .lines()
            .take_while(|row| !row.contains("GPT-6-Astra"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            super::composer_segments(&truncated, marker, Path::new(WORKSPACE)).unwrap(),
            segments
        );
    }
}
#[test]
fn real_merged_tail_captures_use_normalized_total() {
    for (json, raw, token) in [
        (
            include_str!("fixtures/session-FXoq6U.txt"),
            include_str!("fixtures/body1000.txt"),
            "2136-1792315332023997000-0",
        ),
        (
            include_str!("fixtures/session-s5RIn4.txt"),
            include_str!("fixtures/body999.txt"),
            "18476-1792314931932060800-0",
        ),
    ] {
        // Tokens recovered read-only from each session's codex-pending-turn.json.
        let marker = format!("<!-- agent-bridge-codex-turn:{token} -->");
        let prompt = live_frame(raw, &marker);
        assert_eq!(normalized_count(&prompt), 1060);
        let screen = capture(json);
        let segments = super::composer_segments(&screen, &marker, Path::new(WORKSPACE)).unwrap();
        assert_eq!(segments, [Segment::Placeholder(1060)]);
        assert_eq!(observe(&segments, &prompt), Observation::Complete);
        let (mut io, claim, _) = Fake::new();
        io.screens = [screen.clone()].into();
        let deadline = io.now + Duration::from_secs(1);
        assert_eq!(
            applied(&mut io, deadline, &prompt, &marker, Path::new(WORKSPACE))
                .unwrap()
                .screen,
            screen
        );
        claim.retain();
    }
}
#[test]
fn real_trailing_lf_counts_come_from_bridge_framing_not_codex_collapse() {
    for (raw, untrimmed, actual) in [
        (include_str!("fixtures/25kb.txt"), 25596, 25595),
        (&capture(include_str!("fixtures/multi.txt")), 1094, 1093),
    ] {
        assert!(raw.ends_with('\n'));
        let naive = format!(
            "[Agent Bridge native delegation]\nSource: external\n\n{raw}\n\n[Agent Bridge Codex turn metadata; do not include this metadata in the response]"
        );
        assert!(naive.contains("\n\n\n"));
        assert_eq!(normalized_count(&naive), untrimmed);
        let prompt = live_frame(raw, "marker");
        let body = prompt.rsplit_once('\n').unwrap().0;
        assert_eq!(normalized_count(body), actual);
    }
    assert_eq!(normalized_count("a\r\nb\rc\n\n\nd\t\x01\x1b[31me"), 11);
    assert_eq!(
        observe(&[Segment::Placeholder(10)], "body\n> quoted\n"),
        Observation::Ambiguous
    );
}
#[test]
fn pinned_footer_variants_and_ambiguous_boundaries() {
    for hint in [
        "? for shortcuts",
        "ctrl+g for agents · ? for shortcuts",
        "100% context left",
        "12.3K used",
        "1T used",
        "⚠ 1 warning · f2 to view",
        "⚠ 2 warnings · f2 to view",
        "GPT-6-Astra xhigh · d:/dev/AGENT-BRIDGE",
        "esc to interrupt",
        "tab to queue message",
        "tab to queue",
        "ctrl+c again to quit",
        "ctrl+d again to quit",
        "Plan mode",
        "Plan mode (shift+tab to cycle)",
        "esc again to edit previous message",
        "esc esc to edit previous message",
    ] {
        assert!(footer(hint, Path::new(WORKSPACE)), "{hint}");
        let screen = format!("banner\n› first\n  \n  second\n\n\n  {hint}\n");
        assert_eq!(
            composer_segments(&screen).unwrap(),
            [
                Segment::Inline("first".into()),
                Segment::Inline("\n".into()),
                Segment::Inline("\n".into()),
                Segment::Inline("second".into())
            ],
            "{hint}"
        );
    }
    assert!(!footer("GPT-6-Astra · D:/Dev/other", Path::new(WORKSPACE)));
    assert_eq!(
        normalized_workspace(r"\\?\D:\Dev\agent-bridge"),
        normalized_workspace(WORKSPACE)
    );
    assert_eq!(
        normalized_workspace(r"\\?\UNC\server\share"),
        normalized_workspace(r"\\server\share")
    );
    assert!(
        super::composer_segments(
            "› marker\n› unresolved UI after marker",
            "marker",
            Path::new(WORKSPACE)
        )
        .is_err()
    );
    assert!(super::composer_segments("› draft\n› marker", "marker", Path::new(WORKSPACE)).is_err());
    assert!(composer_segments("› draft\n").is_err());
    assert!(composer_segments("› draft\nunrecognized\n  ? for shortcuts").is_err());
    assert!(
        super::composer_segments(
            "› draft\nunrecognized\n  marker",
            "marker",
            Path::new(WORKSPACE)
        )
        .is_err()
    );
    assert!(
        super::composer_segments("› marker\nReview hooks", "marker", Path::new(WORKSPACE)).is_err()
    );
}

// Synthetic pinned shapes supplement the raw a7-screen.txt capture below.
const PICKER: &str = "  Hooks need review\n\n› 1. Review hooks\n  2. Trust all and continue\n  3. Continue without trusting hooks\n\n  enter confirm · esc skip";
const TRUST: &str = "  Folder access\n  C:\\work\\project\n  Trust this folder? Codex can read, edit, and run files here, subject to your permission settings. Folder settings\n  can run code automatically, even without a model request. Continue only if you trust these files. Your trust\n  decision will be saved.\n› 1. Trust and continue\n  2. Quit\n  enter continue · esc quit";

#[test]
fn dialog_words_in_inline_and_placeholder_drafts_submit() {
    for phrase in [
        "Review hooks",
        "Trust this folder?",
        "Trust and continue",
        "Trust all and continue",
    ] {
        for placeholder in [false, true] {
            let (mut io, claim, _) = Fake::new();
            let tail = format!("<!-- agent-bridge-codex-turn:{} -->", io.token);
            let body = if placeholder {
                "x".repeat(1001)
            } else {
                "Explain this:".into()
            };
            let prompt = format!("{body}\n{phrase}\n{tail}");
            let shown = frame(&if placeholder {
                format!("[Pasted Content 1001 chars]\n{phrase}\n{tail}")
            } else {
                prompt.clone()
            });
            io.screens = [shown.clone(), shown].into();
            assert!(io.execute(&prompt).is_ok(), "{phrase}");
            assert_eq!(io.calls.iter().filter(|c| **c == "submit").count(), 1);
            claim.retain();
        }
    }
}

#[test]
fn structural_overlays_veto_mixed_frames_and_partial_overlays_wait() {
    let real_picker: String = serde_json::from_str(include_str!("picker-screen.json")).unwrap();
    for overlay in [
        PICKER,
        TRUST,
        &real_picker,
        "  Hooks need review\n  1. Review hooks",
    ] {
        for mixed in [false, true] {
            let (mut io, claim, prompt) = Fake::new();
            let screen = if mixed {
                format!("{}\n{overlay}", frame(&prompt))
            } else {
                overlay.into()
            };
            io.screens = [screen.clone()].into();
            io.fallback = screen.clone();
            let error = io.execute(&prompt).unwrap_err();
            assert!(error.delivery_may_have_occurred());
            assert!(!io.calls.contains(&"submit"));
            assert_eq!(
                classification(Ok(screen)).starts_with("blocked"),
                overlay != "  Hooks need review\n  1. Review hooks"
            );
            claim.retain();
        }
    }
    let (mut io, claim, prompt) = Fake::new();
    io.fault = Some("stale");
    let error = io.execute(&prompt).unwrap_err();
    assert!(error.delivery_may_have_occurred());
    assert!(error.error().to_string().contains("stale"));
    assert_eq!(io.calls.iter().filter(|c| **c == "submit").count(), 1);
    claim.retain();
}

#[cfg(windows)]
#[test]
fn real_console_payload_to_helper_seam_fences_late_retirement() {
    const CHILD: &str = "AB_R3_CONSOLE_SEAM";
    const TEST: &str = "native::provider::codex::launch::paste::tests::real_console_payload_to_helper_seam_fences_late_retirement";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--test-threads=1", "--nocapture"])
            .env(CHILD, "1")
            .env("AGENT_BRIDGE_NATIVE_STATE_DIR", root.path())
            .output()
            .unwrap();
        crate::native::tests::assert_child_ran_this_test(&result);
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("AGENT_BRIDGE_NATIVE_STATE_DIR").unwrap());
    for phase in [1, 2, 3] {
        for change in ["retired", "replaced", "closed", "expired"] {
            let directory = root.join(format!("session-{phase}-{change}"));
            std::fs::create_dir_all(directory.join("events")).unwrap();
            update_status(&directory, SessionState::Working, None, None).unwrap();
            let claim = turn::claim(&Store::open_unchecked(&directory), &[]).unwrap();
            let token = claim.token().to_owned();
            let prompt = format!("body\n<!-- agent-bridge-codex-turn:{token} -->");
            let session = serde_json::from_value(serde_json::json!({"terminal":"windows-console", "session_id":"1", "managed_session_id":directory.file_name().unwrap().to_str().unwrap()})).unwrap();
            crate::native::session::test_support::write_test_manifest(&directory, "codex");
            let path = directory.join("framed-prompt.txt");
            std::fs::write(&path, &prompt).unwrap();
            let deadline = Instant::now() + Duration::from_secs(25);
            crate::native::console_control::with_in_process_helper(
                crate::native::delivery::InputClaim {
                    directory: &directory,
                    token: &token,
                },
                &session,
                agent_bridge::FirstPartyCli::Codex,
                deadline,
                (phase, change),
                &frame(&prompt),
                |client| {
                    let error = send(
                        &session,
                        crate::native::delivery::InputClaim {
                            directory: &directory,
                            token: &token,
                        },
                        &path,
                        deadline,
                        client,
                    )
                    .unwrap_err();
                    assert_eq!(error.delivery_may_have_occurred(), phase != 1);
                    assert!(error.error().to_string().contains("stale"), "{error:?}");
                },
            );
            claim.retain();
        }
    }
}

#[test]
fn addressed_span_keeps_footer_shaped_content_and_exposes_menu_suffixes() {
    let real_picker: String = serde_json::from_str(include_str!("picker-screen.json")).unwrap();
    for phrase in [
        "Review hooks",
        "Trust this folder?",
        "Trust and continue",
        "Trust all and continue",
    ] {
        for hint in ["Plan mode", "100% context left"] {
            for placeholder in [false, true] {
                for picker in [false, true] {
                    let (mut io, claim, _) = Fake::new();
                    let tail = format!("<!-- agent-bridge-codex-turn:{} -->", io.token);
                    let body = if placeholder {
                        "x".repeat(1001)
                    } else {
                        "Explain these UI labels:".into()
                    };
                    let prompt = format!("{body}\n{hint}\n{phrase}\n{tail}");
                    let shown = if placeholder {
                        prompt.replacen(&body, "[Pasted Content 1001 chars]", 1)
                    } else {
                        prompt.clone()
                    };
                    let screen = format!(
                        "{}{}",
                        frame(&shown),
                        if picker { &real_picker } else { "" }
                    );
                    io.screens = [screen.clone()].into();
                    io.fallback = screen.clone();
                    assert_eq!(io.execute(&prompt).is_ok(), !picker);
                    assert_eq!(io.calls.contains(&"submit"), !picker);
                    assert_eq!(
                        super::classification(Ok(screen), &tail, Path::new(WORKSPACE)),
                        if picker { "blocked" } else { "populated" }
                    );
                    claim.retain();
                }
            }
        }
    }
    for suffix in [
        "› 1. Review hooks\n  2. Trust all and continue\n  3. Continue without trusting (hooks won't run)\n\n  enter confirm · esc skip",
        "› 1. Trust and continue\n  2. Quit\n  enter continue · esc quit",
    ] {
        for footer in [false, true] {
            for placeholder in [false, true] {
                let (mut io, claim, prompt) = Fake::new();
                let tail = prompt.rsplit_once('\n').unwrap().1;
                let shown = if placeholder {
                    format!("[Pasted Content {} chars]", normalized_count(&prompt))
                } else {
                    prompt.clone()
                };
                let screen = format!(
                    "› {}\n{}{}",
                    shown.replace('\n', "\n  "),
                    if footer { "  100% context left\n" } else { "" },
                    suffix
                );
                io.screens = [screen.clone()].into();
                io.fallback = screen.clone();
                assert!(io.execute(&prompt).is_err());
                assert!(!io.calls.contains(&"submit"));
                assert!(
                    super::classification(Ok(screen), tail, Path::new(WORKSPACE))
                        .starts_with("ambiguous")
                );
                claim.retain();
            }
        }
    }
    let tail = "<!-- agent-bridge-codex-turn:claim -->";
    assert_eq!(
        super::classification(
            Ok(include_str!("r4-picker-suffix.txt").into()),
            tail,
            Path::new(WORKSPACE)
        ),
        "ambiguous (unresolved overlay)"
    );
    assert_eq!(
        super::classification(
            Ok(include_str!("r4-footer-content.txt").into()),
            tail,
            Path::new(WORKSPACE)
        ),
        "populated"
    );
}

// The #484 screens (codex-cli 0.175.0, 120 columns) with the caller's prompt, the workspace
// and the claim replaced by neutral content; every other row is as Codex drew it. Each shows
// a draft after a Return that Codex took as an LF: two blank rows between the marker and the
// status line where Codex draws one padding row under a draft, and the warning notice alone
// on the row below the status line. Two of the four saved screens are identical in this form.
const UNSENT: [&str; 3] = [
    include_str!("fixtures/codex-0.175.0/unsent-1.txt"),
    include_str!("fixtures/codex-0.175.0/unsent-2.txt"),
    include_str!("fixtures/codex-0.175.0/unsent-3.txt"),
];
const UNSENT_WORKSPACE: &str = r"C:\work\project";
const NOTICE: &str = "⚠ 1 warning · f2 to view";
fn console_row(text: &str) -> String {
    format!("{text:<120}")
}
fn replace_row(screen: &str, from: &str, to: &str) -> String {
    screen
        .split('\n')
        .map(|row| {
            if row.trim() == from {
                console_row(to)
            } else {
                row.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}
struct Unsent {
    // As saved: after the Return was taken as an LF.
    absorbed: String,
    // The same draft before that Return: one blank row fewer after the marker.
    before: String,
}
fn unsent(json: &str, token: &str) -> Unsent {
    let marker = format!("<!-- agent-bridge-codex-turn:{token} -->");
    let rows: Vec<_> = capture(json)
        .split('\n')
        .map(|row| {
            if row.contains("turn:CLAIM") {
                console_row(&row.trim_end().replace("CLAIM", token))
            } else {
                row.to_owned()
            }
        })
        .collect();
    let at = rows.iter().position(|row| row.trim() == marker).unwrap();
    assert!(rows[at + 1].trim().is_empty() && rows[at + 2].trim().is_empty());
    assert!(rows[at + 3].trim().ends_with(UNSENT_WORKSPACE));
    assert_eq!(rows[at + 4].trim(), NOTICE);
    let mut before = rows.clone();
    before.remove(at + 1);
    before.insert(0, console_row(""));
    Unsent {
        absorbed: rows.join("\n"),
        before: before.join("\n"),
    }
}
fn run_unsent(io: &mut Fake, prompt: &str) -> TerminalSendResult {
    let token = io.token.clone();
    let deadline = io.now + Duration::from_secs(21);
    super::run(io, prompt, &token, deadline, Path::new(UNSENT_WORKSPACE))
}

#[test]
fn saved_unsent_drafts_are_complete_with_the_notice_alone_below_the_status_line() {
    let workspace = Path::new(UNSENT_WORKSPACE);
    assert!(footer(NOTICE, workspace));
    for json in UNSENT {
        let (io, claim, _) = Fake::new();
        let marker = format!("<!-- agent-bridge-codex-turn:{} -->", io.token);
        let screens = unsent(json, &io.token);
        for screen in [
            &screens.absorbed,
            &replace_row(&screens.absorbed, NOTICE, ""),
            &screens.before,
            &replace_row(&screens.before, NOTICE, ""),
        ] {
            let segments = super::composer_segments(screen, &marker, workspace).unwrap();
            assert_eq!(segments.last(), Some(&Segment::Inline(marker.clone())));
            assert!(!format!("{segments:?}").contains("warning"));
            assert_eq!(
                super::classification(Ok(screen.clone()), &marker, workspace),
                "populated"
            );
        }
        claim.retain();
    }
}

#[test]
fn guarded_return_waits_out_codex_paste_newline_window() {
    for json in UNSENT {
        let (mut io, claim, prompt) = Fake::new();
        let screens = unsent(json, &io.token);
        io.screens = [screens.before.clone()].into();
        io.fallback = screens.before.clone();
        // Codex 0.175.0 draws the paste at its 60 ms idle flush at the earliest and takes
        // Enter as an LF until 120 ms after the last character: 60 ms after the first read
        // that can show the marker. A Return in that time leaves the saved screen.
        io.paste_window = Some(Duration::from_millis(60));
        io.absorbed = screens.absorbed.clone();
        let result = run_unsent(&mut io, &prompt);
        assert!(result.is_ok(), "{}", result.as_ref().unwrap_err().error());
        assert_eq!(io.absorbed_returns, 0);
        assert_eq!(io.returns.len(), 1);
        // The screen handed to the guard was read at least one second (the documented wait,
        // written out so that a shorter SUBMIT_SETTLE fails here) after the first complete
        // read returned.
        assert!(io.guarded_reads[0] - io.marker_seen.unwrap() >= Duration::from_secs(1));
        settle(claim, result);
    }
}

#[test]
fn notice_drawn_during_the_settle_second_is_submitted_with_one_return() {
    for json in UNSENT {
        let (mut io, claim, prompt) = Fake::new();
        let screens = unsent(json, &io.token);
        // The first complete read has no notice; Codex draws it during the settle second, so
        // the fresh read and the guard helper's own read both show it.
        io.screens = [replace_row(&screens.before, NOTICE, "")].into();
        io.fallback = screens.before.clone();
        io.guard_sees = [screens.before.clone()].into();
        let result = run_unsent(&mut io, &prompt);
        assert!(result.is_ok(), "{}", result.as_ref().unwrap_err().error());
        assert_eq!(io.calls.iter().filter(|c| **c == "submit").count(), 1);
        assert_eq!(io.returns.len(), 1);
        assert_eq!(io.last_screen, screens.before);
        // The guarded screen, the one with the notice, was read a second after the first.
        assert!(io.guarded_reads[0] - io.marker_seen.unwrap() >= Duration::from_secs(1));
        settle(claim, result);
    }
}

#[test]
fn notice_at_the_end_of_the_hint_line_is_a_footer_of_empty_and_draft_composers() {
    let workspace = Path::new(UNSENT_WORKSPACE);
    let hint = format!("{:<95}{NOTICE} ", "  ← for agents · ? for shortcuts");
    assert!(footer(&hint, workspace));
    let delivered = [
        "  >_ OpenAI Codex (v0.175.0)".to_owned(),
        String::new(),
        "› Ask Codex to do anything".into(),
        String::new(),
        format!("  GPT-6.2-Astra high · {UNSENT_WORKSPACE}"),
        hint.clone(),
    ]
    .map(|row| console_row(&row))
    .join("\n");
    assert!(super::super::composer_is_ready(&delivered));
    assert_eq!(
        super::classification(Ok(delivered), "", workspace),
        "positively empty"
    );
    for json in UNSENT {
        let (mut io, claim, prompt) = Fake::new();
        let screen = replace_row(&unsent(json, &io.token).before, NOTICE, &hint);
        io.screens = [screen.clone()].into();
        io.fallback = screen;
        let result = run_unsent(&mut io, &prompt);
        assert!(result.is_ok());
        assert_eq!(io.returns.len(), 1);
        settle(claim, result);
    }
}

#[test]
fn ui_or_a_changed_marker_drawn_during_the_settle_second_withholds_the_return() {
    let workspace = Path::new(UNSENT_WORKSPACE);
    let real_picker: String = serde_json::from_str(include_str!("picker-screen.json")).unwrap();
    for json in UNSENT {
        let token = Fake::new().0.token;
        let before = unsent(json, &token).before;
        let marker = format!("<!-- agent-bridge-codex-turn:{token} -->");
        for (near_miss, class) in [
            (format!("{before}\n{real_picker}"), "blocked"),
            (format!("{before}\n{PICKER}"), "blocked"),
            (
                replace_row(&before, NOTICE, "⚠ 1 warning · enter confirm · esc skip"),
                "ambiguous (unresolved overlay)",
            ),
            (
                replace_row(&before, NOTICE, "enter continue · esc quit"),
                "ambiguous (unresolved overlay)",
            ),
            (
                format!("{before}\n› 1. Review hooks"),
                "ambiguous (unresolved overlay)",
            ),
            (
                format!("{before}\n  2. Quit"),
                "ambiguous (unresolved overlay)",
            ),
            (
                format!("{before}\n› unknown"),
                "ambiguous (unresolved overlay)",
            ),
            // The draft no longer ends with the claim marker.
            (
                replace_row(&before, &marker, &format!("  {marker} typed")),
                "populated",
            ),
        ] {
            assert_eq!(
                super::classification(Ok(near_miss.clone()), &marker, workspace),
                class
            );
            let (mut io, claim, prompt) = Fake::new();
            let before = unsent(json, &io.token).before;
            let near_miss = near_miss.replace(&token, &io.token);
            io.screens = [before].into();
            io.fallback = near_miss.clone();
            io.guard_sees = [near_miss].into();
            let error = run_unsent(&mut io, &prompt).unwrap_err();
            assert!(error.delivery_may_have_occurred());
            assert!(io.returns.is_empty(), "{class}");
            // The fresh read is refused by the acceptance itself, before any guard.
            assert!(!io.calls.contains(&"submit"), "{class}");
            settle(claim, Err(error));
        }
    }
}

#[test]
fn guard_that_answers_changed_ends_the_delivery_without_a_return() {
    let (mut io, claim, prompt) = Fake::new();
    let before = unsent(UNSENT[0], &io.token).before;
    io.screens = [before.clone()].into();
    io.fallback = before.clone();
    io.guard_sees = [replace_row(&before, NOTICE, "")].into();
    let error = run_unsent(&mut io, &prompt).unwrap_err();
    assert!(error.delivery_may_have_occurred());
    let message = error.error().to_string();
    assert!(
        message.starts_with("composer changed before guarded submission. "),
        "{message}"
    );
    assert!(io.returns.is_empty());
    assert_eq!(io.calls.iter().filter(|c| **c == "submit").count(), 1);
    settle(claim, Err(error));
}

#[test]
fn settle_wait_ends_on_the_deadline_a_replaced_claim_or_a_closed_session() {
    for (case, reason) in [
        ("deadline", "request deadline expired"),
        ("claim replaced", "claim changed"),
        ("session closed", "session ended"),
    ] {
        let (mut io, claim, prompt) = Fake::new();
        let before = unsent(UNSENT[0], &io.token).before;
        io.screens = [before.clone()].into();
        io.fallback = before;
        match case {
            "deadline" => io.settle_overrun = Some(Duration::from_secs(25)),
            _ => {
                io.invalidate_in_settle = true;
                io.ended = case == "session closed";
            }
        }
        let error = run_unsent(&mut io, &prompt).unwrap_err();
        assert!(error.delivery_may_have_occurred(), "{case}");
        assert!(
            error.error().to_string().contains(reason),
            "{case}: {}",
            error.error()
        );
        assert!(io.returns.is_empty(), "{case}");
        assert!(!io.calls.contains(&"submit"), "{case}");
        settle(claim, Err(error));
    }
}

#[test]
fn draft_observation_diagnostics_carry_no_draft_text() {
    // While TAB waits for the complete draft: the deadline on a partial draft, a read that
    // returns the complete draft after the deadline, and a claim replaced or a session closed
    // right after a read.
    for case in ["partial", "late read", "claim replaced", "session ended"] {
        let (mut io, claim, prompt) = Fake::new();
        let before = unsent(UNSENT[0], &io.token).before;
        let partial = before
            .split('\n')
            .map(|row| {
                if row.contains("agent-bridge-codex-turn") {
                    console_row("")
                } else {
                    row.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(partial.contains("neutral fixture prose"));
        io.screens.clear();
        io.fallback = if case == "late read" { before } else { partial };
        io.expire_read = case == "late read";
        io.invalidate_after_read = case == "claim replaced" || case == "session ended";
        io.ended = case == "session ended";
        let error = run_unsent(&mut io, &prompt).unwrap_err();
        assert!(error.delivery_may_have_occurred());
        assert!(!io.calls.contains(&"submit"));
        let returned = error.error().to_string();
        settle(claim, Err(error));
        let stored = Reader::open_unchecked(io.root.path())
            .status()
            .unwrap()
            .error
            .unwrap_or_default();
        assert!(
            returned.contains("paste observation: populated"),
            "{case}: {returned}"
        );
        // A replaced claim or a closed session settles nothing into the status.
        if !io.invalidate_after_read {
            assert!(
                stored.contains("paste observation: populated"),
                "{case}: {stored}"
            );
        }
        for text in [returned, stored] {
            assert!(!text.contains("neutral fixture prose"), "{case}: {text}");
            assert!(!text.contains("agent-bridge-codex-turn"), "{case}: {text}");
        }
    }
}

#[test]
#[cfg(windows)]
fn round_two_codex_console_observes_the_original_claim_and_its_binding() {
    let (fake, claim, _) = Fake::new();
    let directory = fake.root.path();
    let store = Store::open_unchecked(directory);
    let token = claim.token();
    let session =
        serde_json::from_value(serde_json::json!({"terminal":"windows-console", "session_id":"1"}))
            .unwrap();
    let mut client = console_control::installed();
    let mut io = Console {
        client: &mut client,
        session: &session,
        claim: super::super::InputClaim { directory, token },
        deadline: Instant::now() + Duration::from_secs(5),
    };
    store
        .private(&format!("codex-turn-{token}.json"))
        .write_json(&serde_json::json!({
            "schema":1, "claim_token":token, "thread_id":"018fa6ae-a440-7dc2-8a6d-69f50148324d",
            "turn_id":"one", "transcript_path":"rollout.jsonl", "bound_unix_ms":1
        }))
        .unwrap();
    assert!(io.bound().unwrap(), "ignored the original Claim's binding");
    store
        .record(crate::native::session::CoreRecord::TurnClaim)
        .remove()
        .unwrap();
    assert!(
        io.current().is_err(),
        "console observation accepted a retired Claim"
    );
}

// The console adapter hands each read its own limit, and never more than the request deadline.
#[cfg(windows)]
#[test]
fn a_console_screen_read_is_bounded_by_its_limit_and_the_request_deadline() {
    struct Deadlines(std::rc::Rc<std::cell::RefCell<Vec<Instant>>>);
    impl console_control::HelperProcess for Deadlines {
        fn output(
            &mut self,
            _: &mut std::process::Command,
            deadline: Instant,
            _: &str,
        ) -> std::result::Result<
            std::process::Output,
            crate::native::process_env::CommandOutputFailure,
        > {
            self.0.borrow_mut().push(deadline);
            Ok(std::process::Output {
                status: Default::default(),
                stdout: b"\"screen\"".to_vec(),
                stderr: vec![],
            })
        }
    }
    let (fake, claim, _) = Fake::new();
    let session =
        serde_json::from_value(serde_json::json!({"terminal":"windows-console", "session_id":"1", "managed_session_id":"session-read"}))
            .unwrap();
    let seen = std::rc::Rc::default();
    let mut client = console_control::Client::new(Deadlines(std::rc::Rc::clone(&seen)));
    let now = Instant::now();
    let deadline = now + Duration::from_secs(900);
    let mut io = Console {
        client: &mut client,
        session: &session,
        claim: super::super::InputClaim {
            directory: fake.root.path(),
            token: claim.token(),
        },
        deadline,
    };
    let limit = now + Duration::from_secs(60);
    for until in [limit, deadline + Duration::from_secs(1)] {
        assert_eq!(io.screen(until).unwrap(), "screen");
    }
    assert_eq!(*seen.borrow(), [limit, deadline]);
    claim.retain();
}

#[cfg(windows)]
#[test]
fn round_three_codex_paste_protocol_uses_the_original_deadline() {
    let Some(root) = crate::native::console_control::isolated_root(
        "native::provider::codex::launch::paste::tests::round_three_codex_paste_protocol_uses_the_original_deadline",
        "AB_CODEX_PASTE_BUDGET",
    ) else {
        return;
    };
    let directory = root.join("session-paste-budget");
    std::fs::create_dir_all(directory.join("events")).unwrap();
    update_status(&directory, SessionState::Working, None, None).unwrap();
    let claim = turn::claim(&Store::open_unchecked(&directory), &[]).unwrap();
    let path = directory.join("prompt.txt");
    std::fs::write(
        &path,
        format!("body\n<!-- agent-bridge-codex-turn:{} -->", claim.token()),
    )
    .unwrap();
    let session = serde_json::from_value(serde_json::json!({"terminal":"windows-console", "session_id":"1", "managed_session_id":"session-paste-budget"})).unwrap();
    let original = crate::native::delivery::InputClaim {
        directory: &directory,
        token: claim.token(),
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    crate::native::console_control::with_in_process_helper(
        original,
        &session,
        agent_bridge::FirstPartyCli::Codex,
        deadline,
        (0, ""),
        "",
        |client| {
            let error = send(&session, original, &path, deadline, client).unwrap_err();
            assert_eq!(
                error.error().to_string(),
                "not enough time left to observe the paste"
            );
        },
    );
}

// The default request deadline, far past every limit under test.
const REQUEST: Duration = Duration::from_secs(900);
fn run_long(io: &mut Fake, prompt: &str, workspace: &str) -> (TerminalSendResult, Duration) {
    let token = io.token.clone();
    let start = io.now;
    let result = super::run(io, prompt, &token, start + REQUEST, Path::new(workspace));
    (result, io.now - start)
}
// Read with `tabcli screen` from codex-cli 0.178.0 on 2026-12-17 (120 columns), the workspace and
// the claim replaced. REFUSED: ten minutes after the Return, with `daybreak = true` and a model
// that does not support it; Codex put the draft back below its own copy in the history. RUNNING:
// a turn in its first second, with its hooks still running.
const REFUSED: &str = include_str!("fixtures/codex-0.178.0/refused-turn.txt");
const RUNNING: &str = include_str!("fixtures/codex-0.178.0/running-turn.txt");
fn saved_screen(json: &str, token: &str) -> String {
    capture(json)
        .split('\n')
        .map(|row| {
            if row.contains("turn:CLAIM") {
                console_row(row.replace("CLAIM", token).trim_end())
            } else {
                row.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_return_that_started_no_turn_is_reported_before_the_request_deadline() {
    let saved = |json: &str| {
        let json = json.to_owned();
        move |token: &str, _: &str| unsent(&json, token).absorbed
    };
    type Screen = Box<dyn Fn(&str, &str) -> String>;
    let cases: [(Screen, &str, &str); 6] = [
        (Box::new(saved(UNSENT[0])), UNSENT_WORKSPACE, "populated"),
        (Box::new(saved(UNSENT[1])), UNSENT_WORKSPACE, "populated"),
        (
            Box::new(|token, _| saved_screen(REFUSED, token)),
            UNSENT_WORKSPACE,
            "populated",
        ),
        // Without the notice, the status row that names the workspace is the evidence.
        (
            Box::new(|token, _| saved_screen(REFUSED, token).replace(NOTICE, "")),
            UNSENT_WORKSPACE,
            "populated",
        ),
        (Box::new(|_, prompt| frame(prompt)), WORKSPACE, "populated"),
        (Box::new(|_, _| PICKER.into()), WORKSPACE, "blocked"),
    ];
    for (screen, workspace, class) in cases {
        let (mut io, claim, prompt) = Fake::new();
        io.bound = false;
        io.fallback = screen(&io.token, &prompt);
        let (result, elapsed) = run_long(&mut io, &prompt, workspace);
        let error = result.unwrap_err();
        assert!(error.delivery_may_have_occurred());
        let text = error.error().to_string();
        assert!(
            text.contains("Codex started no turn within 60 seconds of the Return"),
            "{text}"
        );
        assert!(text.contains(&format!("final composer: {class}")), "{text}");
        assert!(text.contains("TAB resends neither text nor Return"));
        // The documented 60 seconds, written out, after the split gap and the settle second.
        assert!(elapsed >= Duration::from_secs(61), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(63), "{elapsed:?}");
        assert_eq!((io.texts, io.returns.len()), (2, 1));
        // The screen that decided is the last one read, and the binding was read after it: no
        // later read can hide a binding that arrives meanwhile.
        assert_eq!(io.calls[io.calls.len() - 2..], ["screen", "binding"]);
        assert_eq!(io.read_times.len(), 3);
        settle(claim, Err(error));
        // The claim stays, so a turn that starts later still settles this request.
        assert_eq!(
            turn::current_claim_token(&Reader::open_unchecked(io.root.path()))
                .unwrap()
                .as_deref(),
            Some(io.token.as_str())
        );
    }
}

#[test]
fn only_a_status_row_and_one_row_under_it_belong_to_the_composer() {
    let status = format!("  GPT-6.3-Astra medium · {WORKSPACE} · Full Access");
    for (below, composer) in [
        (status.clone(), true),
        (format!("{status}\n  ⚠ 1 warning · f2 to view"), true),
        ("  100% context left".into(), true),
        (String::new(), false),
        (format!("{status}\n  one\n  two"), false),
        (
            format!("{status}\n• Working (3s • esc to interrupt)"),
            false,
        ),
        (status.trim_start().to_owned(), false),
        (format!("  Which folder?\n{status}"), false),
        (format!("  {WORKSPACE}"), false),
    ] {
        let screen = format!("› body\n  marker\n\n{below}\n\n");
        assert_eq!(
            composer_rows_below(&screen, "marker", Path::new(WORKSPACE)),
            composer,
            "{below}"
        );
    }
}

#[test]
fn an_overdue_binding_is_awaited_while_the_screen_shows_no_unsent_draft() {
    for case in [
        "running",
        "form",
        "bare form",
        "workspace form",
        "no composer",
        "empty",
        "blank",
        "unreadable",
        "stalled",
    ] {
        for arrives in [false, true] {
            let (mut io, claim, prompt) = Fake::new();
            match case {
                "running" => io.fallback = saved_screen(RUNNING, &io.token),
                // A form in place of the composer, with and without the working indicator: the
                // last column-zero prompt row is then the one in the history.
                "form" | "bare form" | "workspace form" => {
                    let question = match case {
                        "workspace form" => format!("  Folder · {WORKSPACE} · ?\n  {WORKSPACE}"),
                        _ => "  Which region?".to_owned(),
                    };
                    let running = saved_screen(RUNNING, &io.token);
                    let composer = running.rfind("› Ask Codex").unwrap();
                    let mut above = running[..composer].to_owned();
                    if case != "form" {
                        above.truncate(above.find("• Working").unwrap());
                    }
                    io.fallback = format!(
                        "{above}  Field 1/1\n{question}\n\n  › Type your answer\n\n  enter to submit | esc to cancel\n"
                    );
                }
                // The history and the status rows, with no composer between them.
                "no composer" => {
                    let running = saved_screen(RUNNING, &io.token);
                    assert!(running.contains("› Ask Codex to do anything"));
                    io.fallback = running.replace("› Ask Codex to do anything", "");
                }
                "stalled" => {
                    let overdue = PASTE_SPLIT_GAP + SUBMIT_SETTLE + Duration::from_secs(60);
                    io.read_takes = Some((io.now + overdue, REQUEST));
                    io.helper_keeps_limit = true;
                }
                "empty" => {}
                "blank" => io.fallback = String::new(),
                "unreadable" => io.fault = Some("final_read"),
                _ => unreachable!(),
            }
            io.bound = arrives;
            io.bind_at = Some(io.now + Duration::from_secs(300));
            let (result, elapsed) = run_long(&mut io, &prompt, WORKSPACE);
            if arrives {
                assert!(result.is_ok(), "{case}");
                // A stalled look holds back the next binding read for up to its five seconds.
                let lag = Duration::from_secs(if case == "stalled" { 5 } else { 1 });
                let arrival = Duration::from_secs(300);
                assert!(elapsed >= arrival && elapsed < arrival + lag, "{case}");
                // One look at the screen every five seconds, not at every binding poll, and
                // a stalled look gives the binding its turn after five.
                let looks = &io.read_times[2..];
                assert_eq!(looks.len(), 48, "{case}");
                let poll = Duration::from_secs(5);
                assert!(
                    looks.windows(2).all(|two| two[1] - two[0] == poll),
                    "{case}"
                );
            } else {
                let error = result.as_ref().unwrap_err();
                assert!(error.delivery_may_have_occurred());
                assert!(
                    error.error().to_string().contains("deadline expired"),
                    "{case}"
                );
                assert_eq!(elapsed, REQUEST, "{case}");
            }
            assert_eq!(io.returns.len(), 1);
            settle(claim, result);
        }
    }
}

#[test]
fn a_binding_that_arrives_with_the_overdue_screen_read_is_sent() {
    let (mut io, claim, prompt) = Fake::new();
    // The overdue read still shows the draft; the binding is there when TAB reads it again.
    io.fallback = frame(&prompt);
    let overdue = io.now + PASTE_SPLIT_GAP + SUBMIT_SETTLE + Duration::from_secs(60);
    io.bind_at = Some(overdue + Duration::from_nanos(1));
    io.read_takes = Some((overdue, Duration::from_millis(5)));
    let (result, _) = run_long(&mut io, &prompt, WORKSPACE);
    assert!(result.is_ok(), "{}", result.as_ref().unwrap_err().error());
    assert_eq!(io.calls.last(), Some(&"binding"));
    assert_eq!(io.calls[io.calls.len() - 2], "screen");
    settle(claim, result);
}

#[test]
fn a_draft_that_never_completes_is_reported_before_the_request_deadline() {
    for during_settle in [false, true] {
        let (mut io, claim, prompt) = Fake::new();
        let unresolved = format!("{}\nReview hooks", frame(&prompt));
        io.screens = if during_settle {
            [frame(&prompt)].into()
        } else {
            Default::default()
        };
        io.fallback = unresolved;
        let (result, elapsed) = run_long(&mut io, &prompt, WORKSPACE);
        let error = result.unwrap_err();
        assert!(error.delivery_may_have_occurred());
        let text = error.error().to_string();
        assert!(
            text.contains(
                "the complete draft was not observed within 60 seconds; no Return was sent"
            ),
            "{text}"
        );
        assert!(text.contains("unresolved overlay"), "{text}");
        let settled = Duration::from_secs(if during_settle { 61 } else { 60 });
        assert!(elapsed >= settled, "{elapsed:?}");
        assert!(elapsed < settled + Duration::from_secs(1), "{elapsed:?}");
        assert!(!io.calls.contains(&"submit"));
        settle(claim, Err(error));
    }
}

#[test]
fn a_screen_read_that_outlasts_the_draft_limit_authorizes_no_return() {
    for during_settle in [false, true] {
        for helper_keeps_limit in [false, true] {
            let (mut io, claim, prompt) = Fake::new();
            let observed = io.now
                + PASTE_SPLIT_GAP
                + if during_settle {
                    SUBMIT_SETTLE
                } else {
                    Duration::ZERO
                };
            io.screens = if during_settle {
                [frame(&prompt)].into()
            } else {
                Default::default()
            };
            io.fallback = frame("bo");
            // The read that starts in the 59th second shows the complete draft, too late.
            let late = observed + Duration::from_secs(59);
            io.later = Some((late, frame(&prompt)));
            io.read_takes = Some((late, Duration::from_secs(3)));
            io.helper_keeps_limit = helper_keeps_limit;
            let (result, elapsed) = run_long(&mut io, &prompt, WORKSPACE);
            let error = result.unwrap_err();
            assert!(error.delivery_may_have_occurred());
            let limit = observed + Duration::from_secs(60) - (io.now - elapsed);
            assert!(elapsed <= limit + Duration::from_secs(if helper_keeps_limit { 0 } else { 2 }));
            assert!(!io.calls.contains(&"submit"));
            let text = error.error().to_string();
            assert!(
                text.contains("the complete draft was not observed within 60 seconds"),
                "{text}"
            );
            settle(claim, Err(error));
        }
    }
}

#[test]
fn a_draft_that_completes_late_within_the_limit_is_submitted_once() {
    let (mut io, claim, prompt) = Fake::new();
    io.screens.clear();
    io.fallback = frame("bo");
    io.later = Some((io.now + Duration::from_secs(59), frame(&prompt)));
    let (result, _) = run_long(&mut io, &prompt, WORKSPACE);
    assert!(result.is_ok(), "{}", result.as_ref().unwrap_err().error());
    assert_eq!(io.returns.len(), 1);
    settle(claim, result);
}

// The Codex paste as Delivery's Transport, so a test runs it as `ask` and `tell` do.
struct PasteTransport<'a> {
    io: std::cell::RefCell<&'a mut Fake>,
    prompt: String,
}
impl crate::native::delivery::Transport for PasteTransport<'_> {
    fn facts(&self) -> crate::native::delivery::TransportFacts {
        crate::native::delivery::TransportFacts {
            name: "codex-paste",
            readiness: crate::native::delivery::Readiness::AfterLaunch {
                ready_delay: Duration::ZERO,
            },
            surface: None,
        }
    }
    fn prepare(
        &self,
        _: &crate::native::delivery::TurnContext<'_>,
    ) -> Result<crate::native::delivery::Prepared> {
        Ok(crate::native::delivery::Prepared {
            prompt: self.prompt.clone(),
            correlation_id: None,
        })
    }
    fn send(
        &self,
        _: &crate::native::delivery::TurnContext<'_>,
        _: &crate::native::delivery::Prepared,
        _: Option<&Path>,
    ) -> crate::native::delivery::Outcome {
        self.io.borrow_mut().execute(&self.prompt).into()
    }
    fn discard_prepared(
        &self,
        _: &crate::native::delivery::TurnContext<'_>,
        _: Option<&crate::native::delivery::Prepared>,
    ) {
    }
}

// #534 review: after the Return the binding read finds none, and before the next read the
// turn completes and a correlated notify publishes its Result, which releases the Claim. The
// paste then ends uncertain on the changed Claim, and `ask` used to answer with a delivery
// failure although the request had its Result. The run now waits for and prints that Result.
#[test]
fn a_result_published_between_two_binding_reads_answers_the_request() {
    let (mut io, claim, prompt) = Fake::new();
    io.bound = false;
    io.completes_unbound = true;
    let directory = io.root.path().to_owned();
    let surface: terminal::TerminalSession = serde_json::from_value(
        serde_json::json!({"terminal":"windows-console", "session_id":"surface"}),
    )
    .unwrap();
    let transport = PasteTransport {
        io: std::cell::RefCell::new(&mut io),
        prompt: prompt.clone(),
    };
    let checks = crate::native::delivery::test_support::Check {
        initial_wait: Default::default(),
        calls: Default::default(),
        fail: "",
        before_begin: std::cell::RefCell::new(None),
    };
    let extra = crate::native::session_start::ResultExtra::new();
    let run = crate::native::turn_run::TurnRun {
        facts: crate::native::turn_run::SessionFacts {
            id: "session-test",
            directory: &directory,
            provider: agent_bridge::FirstPartyCli::Codex,
            provider_path: Path::new("codex"),
            surface: &surface,
        },
        timing: crate::native::turn_run::Timing {
            deadline: Instant::now() + Duration::from_secs(30),
            requested: Duration::from_secs(30),
        },
        output: crate::native::turn_run::Output {
            detach: false,
            json: true,
        },
        extra: &extra,
        baseline: 0,
    };
    let hooked = std::cell::RefCell::new(Vec::new());
    let outcome = crate::native::turn_run::run_with(
        &mut crate::native::turn_report::TurnReport::new(true, serde_json::Map::new()),
        claim,
        crate::native::delivery::Turn::FollowUp { prompt: &prompt },
        &run,
        |undelivered| {
            hooked.borrow_mut().push(format!("{:#}", undelivered.error));
            undelivered.error
        },
        &transport,
        &checks,
    );
    assert_eq!(hooked.into_inner(), Vec::<String>::new());
    outcome.unwrap();
    // The paste itself is unchanged: it read no binding, then found the Claim gone.
    let io = transport.io.into_inner();
    assert_eq!(
        io.calls,
        [
            "text", "text", "screen", "screen", "submit", "binding", "screen"
        ]
    );
    assert!(
        turn::current_claim_token(&Reader::open_unchecked(&directory))
            .unwrap()
            .is_none()
    );
}
