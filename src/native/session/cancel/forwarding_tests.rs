//! The two records of a forwarded cancel: the core intent and the adapter's copy. The
//! intent is written first and never taken back, a failed or interrupted forward is
//! completed by repeating `cancel`, and "already recorded" means the copy is published.
//! The Pi adapter forwards (schema 3) or lets its extension read the intent (schema 2);
//! its fixture stages and observes its records.
use super::*;
use crate::native::provider::PiClaimRecordsFixture as PiRecords;
use crate::native::session::primitives::{
    injected_fault, injected_sync_failure, with_fault_budget, with_sync_failure,
};
use crate::native::session::test_support::write_test_manifest;
use crate::native::session::update_status;
use std::fs;

const SESSION: &str = "session-forwarding";

/// A working Pi session with one retained Claim, its pending turn and the startup record
/// of an extension of `schema` for that Claim.
fn pi_session(schema: u32) -> (tempfile::TempDir, Store, String) {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join(SESSION);
    fs::create_dir_all(directory.join("events")).unwrap();
    write_test_manifest(&directory, "pi");
    update_status(&directory, SessionState::Working, None, None).unwrap();
    let store = Store::open_unchecked(&directory);
    let claim = turn::claim(&store, &[]).unwrap();
    let token = claim.token().to_owned();
    claim.retain();
    PiRecords::stage_pending(&directory, &token);
    PiRecords::stage_startup(&directory, schema, &token);
    (root, store, token)
}

fn intent(store: &Store) -> Option<Vec<u8>> {
    store.record(CoreRecord::Cancel).bytes().unwrap()
}

fn refusal(error: &anyhow::Error) -> RefusalReason {
    error
        .downcast_ref::<Refusal>()
        .unwrap_or_else(|| panic!("not a refusal: {error:#}"))
        .reason()
}

#[test]
fn a_forwarded_cancel_records_the_intent_then_the_adapters_copy_and_refuses_a_repeat() {
    let (_root, store, token) = pi_session(3);
    let recorded = request(&store, SESSION).unwrap();
    assert_eq!(recorded.claim_token, token);
    assert!(PiRecords::request_present(store.directory()));
    let before = intent(&store).unwrap();
    assert_eq!(
        refusal(&request(&store, SESSION).unwrap_err()),
        RefusalReason::CancelAlreadyRecorded
    );
    assert_eq!(intent(&store).unwrap(), before);
}

// An extension that reads the core intent itself has its copy the moment the intent is
// recorded: nothing is forwarded and a repeat is refused at once, as before forwarding.
#[test]
fn a_session_whose_extension_reads_the_intent_forwards_nothing() {
    let (_root, store, _) = pi_session(2);
    request(&store, SESSION).unwrap();
    assert!(!PiRecords::request_present(store.directory()));
    assert_eq!(
        refusal(&request(&store, SESSION).unwrap_err()),
        RefusalReason::CancelAlreadyRecorded
    );
    assert!(!PiRecords::request_present(store.directory()));
}

// A process can stop before, between or after the two writes, and a write can fail after
// its record became visible. Whatever is left, the intent is never removed, the copy never
// exists without it, and repeating the command reaches the forwarded state exactly once.
#[test]
fn every_interruption_of_a_forwarded_cancel_is_completed_by_repeating_it() {
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
    enum Left {
        Nothing,
        IntentOnly,
        Both,
    }
    let mut seen = std::collections::BTreeSet::new();
    for budget in 0.. {
        let (_root, store, _) = pi_session(3);
        let outcome = with_fault_budget(budget, || request(&store, SESSION));
        let recorded = intent(&store);
        let forwarded = PiRecords::request_present(store.directory());
        assert!(
            recorded.is_some() || !forwarded,
            "budget {budget}: the adapter's copy exists without the intent"
        );
        let Err(error) = outcome else {
            assert!(recorded.is_some() && forwarded, "budget {budget}");
            break;
        };
        assert!(injected_fault(&error), "budget {budget}: {error:#}");
        let left = match (&recorded, forwarded) {
            (None, _) => Left::Nothing,
            (Some(_), false) => Left::IntentOnly,
            (Some(_), true) => Left::Both,
        };
        let retry = request(&store, SESSION);
        match left {
            Left::Nothing => {
                retry.unwrap();
            }
            Left::IntentOnly => {
                // The recorded intent is forwarded; it is not recorded a second time.
                let forwarded_again = retry.unwrap();
                assert_eq!(
                    serde_json::to_vec_pretty(&forwarded_again).unwrap(),
                    recorded.clone().unwrap(),
                    "budget {budget}"
                );
                assert_eq!(intent(&store), recorded, "budget {budget}");
            }
            Left::Both => {
                // The failed command had already published the copy: nothing is rolled
                // back, and the repeat says so.
                assert_eq!(
                    refusal(&retry.unwrap_err()),
                    RefusalReason::CancelAlreadyRecorded,
                    "budget {budget}"
                );
                assert_eq!(intent(&store), recorded, "budget {budget}");
            }
        }
        assert!(intent(&store).is_some(), "budget {budget}");
        assert!(
            PiRecords::request_present(store.directory()),
            "budget {budget}"
        );
        assert_eq!(
            refusal(&request(&store, SESSION).unwrap_err()),
            RefusalReason::CancelAlreadyRecorded,
            "budget {budget}"
        );
        seen.insert(left);
        assert!(budget < 64, "the cancel never completed");
    }
    assert_eq!(
        seen.into_iter().collect::<Vec<_>>(),
        [Left::Nothing, Left::IntentOnly, Left::Both],
        "the interruptions must leave each partial state at least once"
    );
}

// The intent's own write fails after its rename: the record is visible, the command
// reports the failure, and the repeat forwards that same intent.
#[test]
fn an_intent_whose_write_failed_after_it_became_visible_is_forwarded_by_the_repeat() {
    let (_root, store, _) = pi_session(3);
    let error = with_sync_failure(store.directory(), || request(&store, SESSION)).unwrap_err();
    assert!(injected_sync_failure(&error), "{error:#}");
    let recorded = intent(&store).expect("the intent was renamed into place before the sync");
    assert!(!PiRecords::request_present(store.directory()));
    let forwarded = request(&store, SESSION).unwrap();
    assert_eq!(serde_json::to_vec_pretty(&forwarded).unwrap(), recorded);
    assert_eq!(intent(&store).unwrap(), recorded);
    assert!(PiRecords::request_present(store.directory()));
}

// A forward that fails names the recorded request and says to repeat the command; the
// intent it could not forward stays.
#[test]
fn a_failed_forward_keeps_the_intent_and_says_to_repeat_the_command() {
    let (_root, store, _) = pi_session(3);
    let failing = provider::CancelForwarding {
        forwarded: |_, _| Ok(false),
        forward: |_, _| anyhow::bail!("the adapter's record could not be written"),
    };
    let error = request_with_support(&store, SESSION, || {
        Ok(provider::CancelSupport::Supported(failing))
    })
    .unwrap_err();
    assert!(error.downcast_ref::<Refusal>().is_none());
    let recorded: Cancel = serde_json::from_slice(&intent(&store).unwrap()).unwrap();
    assert_eq!(
        format!("{error:#}"),
        format!(
            "the cancel for request {} is recorded, but forwarding it to the provider integration failed and may or may not have taken effect; cancel applies to the request that is active when it runs, so run it again only if no follow-up can be delivered to this session in between: the adapter's record could not be written",
            recorded.request_id
        )
    );
    // The same intent is offered to the forward again, not replaced.
    let before = intent(&store).unwrap();
    request(&store, SESSION).unwrap();
    assert_eq!(intent(&store).unwrap(), before);
    assert!(PiRecords::request_present(store.directory()));
}

// "Already recorded" means the adapter's copy is published. When the adapter no longer
// supports cancel for the session, nothing shows that a recorded intent ever reached the
// provider, so its refusal is the answer, and no second intent is recorded.
#[test]
fn a_recorded_intent_does_not_claim_to_be_recorded_once_support_is_withdrawn() {
    let (_root, store, _) = pi_session(3);
    request(&store, SESSION).unwrap();
    PiRecords::remove_request(store.directory());
    let before = intent(&store).unwrap();
    let error = request_with_support(&store, SESSION, || {
        Ok(provider::CancelSupport::Unsupported(
            "not supported".to_owned(),
        ))
    })
    .unwrap_err();
    assert_eq!(refusal(&error), RefusalReason::ProviderUnsupported);
    assert_eq!(error.to_string(), "not supported");
    assert_eq!(intent(&store).unwrap(), before);
    assert!(!PiRecords::request_present(store.directory()));
}

// The adapter's copy is the request exactly as the adapter writes it, which is the only form
// the extension accepts. Whatever else stands at its path, even this Claim's request written
// another way, is not that copy: the repeat replaces it instead of calling it forwarded.
#[test]
fn anything_but_the_request_as_written_is_replaced_by_the_repeat() {
    // What stands at the copy's path, made from the Claim's token and the published bytes.
    type Unusable = fn(&str, &[u8]) -> Vec<u8>;
    let cases: [(&str, Unusable); 9] = [
        ("another claim's request", |_, _| {
            PiRecords::request_of("1-2-3")
        }),
        // The published bytes with one digit of the token changed: the same length, so
        // only the comparison of the bytes can tell it from this intent's copy.
        (
            "another claim's request of the same length",
            |token, published| {
                let digit = token.bytes().next().unwrap();
                let other = if digit == b'9' { b'8' } else { b'9' };
                let at = published
                    .windows(token.len())
                    .position(|window| window == token.as_bytes())
                    .unwrap();
                let mut bytes = published.to_vec();
                bytes[at] = other;
                assert_eq!(bytes.len(), published.len());
                assert_ne!(bytes, published);
                bytes
            },
        ),
        ("this claim's request in compact form", |token, _| {
            PiRecords::request_of(token)
        }),
        ("this claim's request as an array", |token, _| {
            format!("[1,\"{token}\"]").into_bytes()
        }),
        // The request with one more member whose string is not UTF-8: a typed reader that
        // skips the member would still find the schema and the token.
        (
            "this claim's request with a member that is not UTF-8",
            |_, published| {
                let end = published.iter().rposition(|byte| *byte == b'}').unwrap();
                let mut bytes = published[..end].to_vec();
                while bytes.last().is_some_and(u8::is_ascii_whitespace) {
                    bytes.pop();
                }
                bytes.extend_from_slice(b",\n  \"extra\": \"");
                bytes.push(0xff);
                bytes.extend_from_slice(b"\"\n}");
                bytes
            },
        ),
        (
            "this claim's request followed by a space",
            |_, published| [published, b" "].concat(),
        ),
        ("not a request", |_, _| b"{".to_vec()),
        ("nothing but padding", |_, _| vec![b' '; 4097]),
        // A link is replaced itself; what it points at, even this intent's own request, is
        // not the copy and stays untouched.
        ("a link", |_, _| Vec::new()),
    ];
    for (case, unusable) in cases {
        if case == "a link" && !cfg!(unix) {
            continue;
        }
        let (_root, store, token) = pi_session(3);
        request(&store, SESSION).unwrap();
        let recorded = intent(&store).unwrap();
        let path = PiRecords::request_path(store.directory());
        let published = fs::read(&path).unwrap();
        let target = store.directory().join("elsewhere");
        if case == "a link" {
            fs::rename(&path, &target).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &path).unwrap();
        } else {
            fs::write(&path, unusable(&token, &published)).unwrap();
        }
        request(&store, SESSION).unwrap_or_else(|error| panic!("{case}: {error:#}"));
        assert_eq!(fs::read(&path).unwrap(), published, "{case}");
        assert!(
            fs::symlink_metadata(&path).unwrap().is_file(),
            "{case}: the copy must be a regular file"
        );
        if case == "a link" {
            assert_eq!(fs::read(&target).unwrap(), published, "{case}");
        }
        assert_eq!(intent(&store).unwrap(), recorded, "{case}");
        assert_eq!(
            refusal(&request(&store, SESSION).unwrap_err()),
            RefusalReason::CancelAlreadyRecorded,
            "{case}"
        );
    }
}

// A directory at the copy's path cannot be replaced: the forward fails naming that path,
// the intent stays, and the failure is not reported as "already recorded".
#[cfg(unix)]
#[test]
fn a_directory_at_the_copys_path_fails_the_forward_and_keeps_the_intent() {
    let (_root, store, _) = pi_session(3);
    request(&store, SESSION).unwrap();
    let recorded = intent(&store).unwrap();
    let path = PiRecords::request_path(store.directory());
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    let error = request(&store, SESSION).unwrap_err();
    assert!(error.downcast_ref::<Refusal>().is_none(), "{error:#}");
    let text = format!("{error:#}");
    assert!(text.contains("is recorded, but forwarding it"), "{text}");
    assert!(text.contains(&path.display().to_string()), "{text}");
    assert_eq!(intent(&store).unwrap(), recorded);
}

// The intent that a repeat forwards is the one `cancel` recorded for the active request. A
// record that pairs the current Claim with another request is not that intent: the repeat
// reports it and forwards nothing in the other request's name.
#[test]
fn an_intent_that_names_another_request_is_reported_and_never_forwarded() {
    let (_root, store, token) = pi_session(3);
    let active = requests::for_claim(&store, &token).unwrap().unwrap();
    let mut other = active.request_id.clone();
    let last = other.pop().unwrap();
    other.push(if last == '9' { '8' } else { '9' });
    assert!(requests::valid_id(&other));
    store
        .record(CoreRecord::Cancel)
        .write_json(&Cancel {
            schema: 1,
            request_id: other.clone(),
            claim_token: token,
            created_unix_ms: 1,
        })
        .unwrap();
    let before = intent(&store).unwrap();
    let error = request(&store, SESSION).unwrap_err();
    assert!(error.downcast_ref::<Refusal>().is_none(), "{error:#}");
    assert_eq!(
        error.to_string(),
        format!(
            "cancel record names request {other} but the active claim's receipt is request {}; nothing was forwarded",
            active.request_id
        )
    );
    assert_eq!(intent(&store).unwrap(), before);
    assert!(!PiRecords::request_present(store.directory()));
}
