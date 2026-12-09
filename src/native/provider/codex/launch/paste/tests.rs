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
    // (start, duration): a read or a guard's wait for the lifecycle lock that begins this long
    // after the marker was first read takes this long. A helper ends at the bound it was given:
    // a read with an error, a guard with the stale refusal of its locked write check.
    slow_read: Option<(Duration, Duration)>,
    slow_guard: Option<(Duration, Duration)>,
    read_bounds: Vec<Instant>,
    guard_bounds: Vec<Instant>,
    // Replace the claim (or close the session when `ended`) right after a guard finds the
    // screen changed, or right after a screen read.
    invalidate_on_changed: bool,
    invalidate_after_read: bool,
    // The first claim check after the marker was read takes this long.
    slow_check: Option<Duration>,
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
                screens: [frame(&prompt)].into(),
                fallback: frame("Ask Codex to do anything"),
                last_screen: String::new(),
                bound: true,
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
                slow_read: None,
                slow_guard: None,
                read_bounds: vec![],
                guard_bounds: vec![],
                invalidate_on_changed: false,
                invalidate_after_read: false,
                slow_check: None,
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
    }
    fn current(&mut self) -> Result<()> {
        self.checks += 1;
        if self.marker_seen.is_some()
            && let Some(length) = self.slow_check.take()
        {
            self.now += length;
        }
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
        self.read_bounds.push(until);
        if self.fault == Some("read")
            || (self.fault == Some("final_read") && self.screens.is_empty())
        {
            bail!("screen read refused");
        }
        if self.expire_read {
            self.now += Duration::from_secs(30);
        }
        if let (Some((start, length)), Some(shown)) = (self.slow_read, self.marker_seen)
            && self.now >= shown + start
        {
            self.now += length;
            if self.now >= until {
                self.now = until;
                bail!("screen read timed out");
            }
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
    fn submit(&mut self, screen: &str, until: Instant) -> Result<bool> {
        self.calls.push("submit");
        self.guard_bounds.push(until);
        if self.fault == Some("stale") {
            bail!("stale claim at guarded submission");
        }
        if self.fault == Some("submit") {
            bail!("submit helper could not start");
        }
        assert_eq!(screen, self.last_screen);
        let seen = self
            .guard_sees
            .pop_front()
            .unwrap_or_else(|| self.last_screen.clone());
        if self.changed || seen != screen {
            if self.invalidate_on_changed {
                self.invalidate_at = Some(self.checks + 1);
            }
            return Ok(false);
        }
        if let (Some((start, length)), Some(shown)) = (self.slow_guard, self.marker_seen)
            && self.now >= shown + start
        {
            self.now += length;
        }
        if self.now >= until {
            bail!("stale claim at guarded submission");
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
        if self.bound {
            Store::open_unchecked(self.root.path())
                .private(&format!("codex-turn-{}.json", self.token))
                .write_json(&serde_json::json!({
                    "schema":1, "claim_token":self.token,
                    "thread_id":"01234567-89ab-cdef-0123-456789abcdef",
                    "turn_id":"bound", "transcript_path":"rollout.jsonl", "bound_unix_ms":1
                }))?;
        }
        Ok(super::super::super::turn::read_binding(self.root.path(), &self.token)?.is_some())
    }
}
fn settle(mut claim: turn::Claim, result: TerminalSendResult) {
    match result {
        Ok(()) => claim.settle_delivery(turn::Delivery::Sent).unwrap(),
        Err(e) if e.delivery_may_have_occurred() => claim
            .settle_delivery(turn::Delivery::Uncertain(e.error()))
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
    assert_eq!(io.calls, ["text", "text", "screen", "submit", "binding"]);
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
            "binding" => io.bound = false,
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
fn unrelated_provider_routes_keep_send_file_and_single_return_facts() {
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
    for (source, console_source, dispatch) in [
        (
            include_str!("../../../agy/mod.rs"),
            include_str!("../../../agy/delivery.rs"),
            "terminal::send_file(session, prompt, deadline)",
        ),
        (
            include_str!("../../../pi/mod.rs"),
            include_str!("../../../pi/input.rs"),
            "terminal::send_file(turn.surface, path, turn.deadline)",
        ),
    ] {
        assert!(console_source.contains(dispatch));
        assert!(source.contains("submit_count: 1"));
        assert!(!source.contains("send_file_text_only"));
        assert!(!console_source.contains("send_file_text_only"));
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
    let agy_delivery = include_str!("../../../agy/delivery.rs");
    let console_io = agy_delivery
        .split_once("impl Io for ConsoleIo {")
        .unwrap()
        .1
        .split_once("// Only preparation")
        .unwrap()
        .0;
    assert!(console_io.contains("terminal::send_file(session, prompt, deadline)"));
    assert!(
        agy_delivery.contains("|runtime| runtime.split().1.send(session, prompt_path, deadline)")
    );
    assert!(!agy_delivery.contains("send_file_text_only"));
    let agy_transport = include_str!("../../../agy/mod.rs");
    assert!(agy_transport.contains("&mut *self.runtime.borrow_mut()"));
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
            io.screens = [screen].into();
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
        "populated: 1 inline text segments, placeholders [], does not end with the claim marker"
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
        io.screens = [frame(&pending.marker)].into();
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
            io.screens = [frame(&if placeholder {
                format!("[Pasted Content 1001 chars]\n{phrase}\n{tail}")
            } else {
                prompt.clone()
            })]
            .into();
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
            let deadline = Instant::now() + Duration::from_secs(25);
            crate::native::console_control::with_in_process_helper(
                &directory,
                &session,
                agent_bridge::FirstPartyCli::Codex,
                phase,
                change,
                &frame(&prompt),
                |client| {
                    let mut io = Console {
                        client,
                        session: &session,
                        directory: &directory,
                        claim: &token,
                        deadline,
                    };
                    let error = run(&mut io, &prompt, &token, deadline).unwrap_err();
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
        assert!(io.returns[0] - io.marker_seen.unwrap() >= SUBMIT_SETTLE);
        settle(claim, result);
    }
}

#[test]
fn notice_drawn_before_the_guarded_return_is_read_again_and_submitted() {
    for json in UNSENT {
        let (mut io, claim, prompt) = Fake::new();
        let screens = unsent(json, &io.token);
        io.screens = [replace_row(&screens.before, NOTICE, "")].into();
        io.fallback = screens.before.clone();
        io.guard_sees = [screens.before.clone()].into();
        let result = run_unsent(&mut io, &prompt);
        assert!(result.is_ok(), "{}", result.as_ref().unwrap_err().error());
        assert_eq!(io.calls.iter().filter(|c| **c == "submit").count(), 2);
        assert_eq!(io.returns.len(), 1);
        assert_eq!(io.last_screen, screens.before);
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
fn ui_drawn_before_the_guarded_return_still_withholds_it() {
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
            assert_eq!(io.calls.iter().filter(|c| **c == "submit").count(), 1);
            settle(claim, Err(error));
        }
    }
}

#[test]
fn guards_that_keep_finding_a_changed_screen_end_within_the_submit_window() {
    let (mut io, claim, prompt) = Fake::new();
    let before = unsent(UNSENT[0], &io.token).before;
    io.screens = [before.clone()].into();
    io.fallback = before;
    io.changed = true;
    let result = run_unsent(&mut io, &prompt);
    assert!(io.returns.is_empty());
    let error = result.unwrap_err();
    assert!(error.delivery_may_have_occurred());
    assert!(io.calls.iter().filter(|c| **c == "submit").count() > 1);
    let limit = io.marker_seen.unwrap() + SUBMIT_WINDOW;
    assert!(io.now <= limit);
    assert!(io.read_bounds[1..].iter().all(|bound| *bound == limit));
    assert!(io.guard_bounds.iter().all(|bound| *bound == limit));
    settle(claim, Err(error));
}

#[test]
fn window_expiry_names_a_screen_change_only_after_a_guard_answered_changed() {
    let window =
        "the 10 s window after the first complete draft was read expired before the Return";
    let change = "a guarded submission had found the screen changed";
    for guard_changed in [false, true] {
        let (mut io, claim, prompt) = Fake::new();
        let before = unsent(UNSENT[0], &io.token).before;
        io.screens = [before.clone()].into();
        io.fallback = before;
        if guard_changed {
            io.changed = true;
        } else {
            // The window ends during the settle, before any guard.
            io.slow_check = Some(Duration::from_secs(11));
        }
        let error = run_unsent(&mut io, &prompt).unwrap_err();
        let message = error.error().to_string();
        assert!(message.contains(window), "{message}");
        assert_eq!(message.contains(change), guard_changed, "{message}");
        assert_eq!(io.calls.contains(&"submit"), guard_changed, "{message}");
        settle(claim, Err(error));
    }
}

#[test]
fn window_starts_when_the_first_complete_read_returns() {
    let (mut io, claim, prompt) = Fake::new();
    let before = unsent(UNSENT[0], &io.token).before;
    io.screens = [before.clone()].into();
    io.fallback = before;
    // The claim check after the first complete read takes eleven seconds; the request still
    // has time, but the ten seconds after that read have passed.
    io.slow_check = Some(Duration::from_secs(11));
    let result = run_unsent(&mut io, &prompt);
    assert!(io.returns.is_empty(), "Return written at {:?}", io.returns);
    assert!(!io.calls.contains(&"submit"));
    let error = result.unwrap_err();
    assert!(error.delivery_may_have_occurred());
    settle(claim, Err(error));
}

#[test]
fn changed_guard_diagnostics_carry_no_draft_text() {
    let (mut io, claim, prompt) = Fake::new();
    let before = unsent(UNSENT[0], &io.token).before;
    assert!(before.contains("neutral fixture prose"));
    io.screens = [before.clone()].into();
    io.fallback = before;
    io.changed = true;
    let error = run_unsent(&mut io, &prompt).unwrap_err();
    let returned = error.error().to_string();
    settle(claim, Err(error));
    let stored = Reader::open_unchecked(io.root.path())
        .status()
        .unwrap()
        .error
        .unwrap();
    for text in [returned, stored] {
        assert!(text.contains("changed"), "{text}");
        assert!(!text.contains("neutral fixture prose"), "{text}");
        assert!(!text.contains("agent-bridge-codex-turn"), "{text}");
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

// Thirty-five guards find the screen changed; the 35th re-read starts 9.75 s after the first
// complete read. That read, or the next guard's wait for the lifecycle lock, takes 500 ms and
// so ends past the ten-second window.
fn run_with_a_slow_step(slow_read: bool) -> (Fake, turn::Claim, TerminalSendResult) {
    let (mut io, claim, prompt) = Fake::new();
    let before = unsent(UNSENT[0], &io.token).before;
    io.guard_sees = std::iter::repeat_n(replace_row(&before, NOTICE, ""), 35).collect();
    io.screens = [before.clone()].into();
    io.fallback = before;
    let slow = Some((Duration::from_millis(9700), Duration::from_millis(500)));
    if slow_read {
        io.slow_read = slow;
    } else {
        io.slow_guard = slow;
    }
    let result = run_unsent(&mut io, &prompt);
    (io, claim, result)
}

#[test]
fn submit_window_bounds_a_slow_read() {
    let (io, claim, result) = run_with_a_slow_step(true);
    let limit = io.marker_seen.unwrap() + SUBMIT_WINDOW;
    assert!(io.returns.is_empty(), "Return written at {:?}", io.returns);
    assert!(io.read_bounds[1..].iter().all(|bound| *bound == limit));
    assert_eq!(io.calls.iter().filter(|c| **c == "submit").count(), 35);
    let error = result.unwrap_err();
    assert!(error.delivery_may_have_occurred());
    let message = error.error().to_string();
    assert!(message.contains("window"), "{message}");
    assert!(message.contains("expired before the Return"), "{message}");
    assert!(message.contains("unreadable composer"), "{message}");
    settle(claim, Err(error));
}

#[test]
fn submit_window_bounds_a_delayed_guard() {
    let (io, claim, result) = run_with_a_slow_step(false);
    let limit = io.marker_seen.unwrap() + SUBMIT_WINDOW;
    assert!(io.returns.is_empty(), "Return written at {:?}", io.returns);
    assert!(io.guard_bounds.iter().all(|bound| *bound == limit));
    assert_eq!(io.calls.iter().filter(|c| **c == "submit").count(), 36);
    let error = result.unwrap_err();
    assert!(error.delivery_may_have_occurred());
    let message = error.error().to_string();
    assert!(message.contains("window"), "{message}");
    assert!(
        message.contains("expired during the guarded Return"),
        "{message}"
    );
    assert!(message.contains("stale"), "{message}");
    settle(claim, Err(error));
}

#[test]
fn retry_after_a_changed_guard_submits_only_the_same_draft() {
    for json in UNSENT {
        let (mut io, claim, prompt) = Fake::new();
        let before = unsent(json, &io.token).before;
        // The marker stays in place; one body line differs.
        let edited = before.replacen("neutral fixture prose", "edited fixture prose!", 1);
        assert_ne!(edited, before);
        io.screens = [before].into();
        io.fallback = edited.clone();
        io.guard_sees = [edited].into();
        let error = run_unsent(&mut io, &prompt).unwrap_err();
        assert!(error.delivery_may_have_occurred());
        assert!(
            error
                .error()
                .to_string()
                .contains("composer changed before guarded submission")
        );
        assert!(io.returns.is_empty());
        assert_eq!(io.calls.iter().filter(|c| **c == "submit").count(), 1);
        settle(claim, Err(error));
    }
}

#[test]
fn retry_guards_only_a_screen_that_differs_in_footer_rows() {
    // (accepted screen, screen after the refused guard, prompt, Return expected)
    let cases = |token: &str| {
        let marker = format!("<!-- agent-bridge-codex-turn:{token} -->");
        let before = unsent(UNSENT[0], token).before;
        let notice_drawn = before.clone();
        let no_notice = replace_row(&before, NOTICE, "");
        // An ordinary line directly below the marker, where Codex draws the padding row.
        let mut rows: Vec<_> = before.split('\n').map(str::to_owned).collect();
        let at = rows.iter().position(|row| row.trim() == marker).unwrap();
        assert!(rows[at + 1].trim().is_empty());
        rows[at + 1] = console_row("  an ordinary line below the marker");
        let line_below = rows.join("\n");
        let fixture_prompt = format!("body\n{marker}");
        let placeholders = |suffix: &str| {
            frame(&format!(
                "[Pasted Content 1200 chars]\n[Pasted Content 1200 chars] {suffix}\n{marker}"
            ))
        };
        let placeholder_prompt = format!("{}\n{}\n{marker}", "a".repeat(1200), "b".repeat(1200));
        [
            (
                "notice drawn",
                no_notice,
                notice_drawn,
                fixture_prompt.clone(),
                true,
            ),
            (
                "line below the marker",
                before,
                line_below,
                fixture_prompt,
                false,
            ),
            (
                "placeholder suffix",
                placeholders("#2"),
                placeholders("#3"),
                placeholder_prompt,
                false,
            ),
        ]
    };
    // Every case runs before the comparison, so a failure shows all three outcomes.
    let mut outcomes = Vec::new();
    let mut expected = Vec::new();
    for index in 0..3 {
        let (mut io, claim, _) = Fake::new();
        let (case, accepted, changed, prompt, submitted) =
            cases(&io.token).into_iter().nth(index).unwrap();
        io.screens = [accepted].into();
        io.fallback = changed.clone();
        io.guard_sees = [changed].into();
        let result = run_unsent(&mut io, &prompt);
        let refused = result.as_ref().is_err_and(|error| {
            error
                .error()
                .to_string()
                .contains("composer changed before guarded submission")
        });
        let guards = io.calls.iter().filter(|c| **c == "submit").count();
        outcomes.push((case, io.returns.len(), refused, guards));
        expected.push((
            case,
            usize::from(submitted),
            !submitted,
            1 + usize::from(submitted),
        ));
        settle(claim, result);
    }
    assert_eq!(outcomes, expected);
}

#[test]
fn reread_after_a_changed_guard_ends_on_a_replaced_claim_or_ended_session() {
    for ended in [false, true] {
        let (mut io, claim, prompt) = Fake::new();
        let before = unsent(UNSENT[0], &io.token).before;
        io.screens = [before.clone()].into();
        io.fallback = before.clone();
        io.guard_sees = [replace_row(&before, NOTICE, "")].into();
        io.invalidate_on_changed = true;
        io.ended = ended;
        let error = run_unsent(&mut io, &prompt).unwrap_err();
        assert!(error.delivery_may_have_occurred());
        assert!(
            error.error().to_string().contains(if ended {
                "session ended"
            } else {
                "claim changed"
            }),
            "{}",
            error.error()
        );
        assert!(io.returns.is_empty());
        assert_eq!(io.calls.iter().filter(|c| **c == "submit").count(), 1);
        settle(claim, Err(error));
        let reader = Reader::open_unchecked(io.root.path());
        if ended {
            assert_eq!(reader.status().unwrap().state, SessionState::Closed);
        } else {
            assert_eq!(
                turn::current_claim_token(&reader).unwrap().as_deref(),
                Some("1-2-3")
            );
        }
    }
}
