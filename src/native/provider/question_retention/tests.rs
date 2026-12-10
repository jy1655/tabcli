use super::*;
use crate::native::provider::EmittedQuestion;
use anyhow::bail;
use serde::Deserialize;
use std::path::{Path, PathBuf};

const TOKEN: &str = "1-2-3";
const BOUND: usize = RECORD_BYTES as usize;

// A record that implements only what an adapter must: its name, a floor with the bound, and its
// retention state.
#[derive(Deserialize, Serialize)]
struct Record {
    request_id: String,
    items: Vec<QuestionEmission>,
    incomplete: bool,
    full: bool,
}

impl Record {
    fn holding(items: Vec<QuestionEmission>) -> Self {
        Self {
            request_id: receipt().request_id,
            items,
            incomplete: false,
            full: false,
        }
    }
    fn ids(&self) -> Vec<&str> {
        self.items.iter().map(|item| item.id.as_str()).collect()
    }
}

impl RetainedRecord for Record {
    fn name(token: &str) -> String {
        format!("test-questions-{token}.json")
    }
    fn check(&self, receipt: &Receipt) -> Result<()> {
        if self.request_id != receipt.request_id || !fits(self) {
            bail!("invalid test question record");
        }
        Ok(())
    }
    fn into_retained(self) -> (Vec<QuestionEmission>, bool) {
        (self.items, self.incomplete)
    }
}

impl Retaining for Record {
    fn retained(&mut self) -> Retained<'_> {
        Retained {
            items: &mut self.items,
            incomplete: &mut self.incomplete,
            full: &mut self.full,
        }
    }
}

fn item(id: &str, title: &str) -> QuestionEmission {
    QuestionEmission {
        id: id.into(),
        questions: vec![EmittedQuestion {
            title: title.into(),
            options: None,
        }],
        deflected: false,
    }
}

fn receipt() -> Receipt {
    Receipt {
        schema: 1,
        request_id: "request-1".into(),
        claim_token: TOKEN.into(),
        event_file: String::new(),
        created_unix_ms: None,
        source: None,
        context_sources: vec![],
    }
}

fn any(_: &QuestionEmission, _: &QuestionEmission) -> bool {
    true
}

fn tree(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    let mut entries = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let bytes = path.is_file().then(|| std::fs::read(&path).unwrap());
            (path, bytes)
        })
        .collect::<Vec<_>>();
    entries.sort();
    entries
}

#[test]
fn fits_counts_the_bytes_of_the_pretty_encoding() {
    // The escaped, multi-byte unit is three characters and eight encoded bytes.
    for unit in ["x", "😀\n\""] {
        let unit_bytes = serde_json::to_vec(unit).unwrap().len() - 2;
        for (extra, fits_bound) in [(0, true), (1, false)] {
            let capacity = BOUND - 2 + extra;
            let text = format!(
                "{}{}",
                unit.repeat(capacity / unit_bytes),
                "x".repeat(capacity % unit_bytes)
            );
            assert_eq!(
                serde_json::to_vec_pretty(&text).unwrap().len(),
                BOUND + extra
            );
            assert_eq!(fits(&text), fits_bound, "{unit:?} {extra}");
        }
    }
}

#[test]
fn a_retained_id_adds_nothing_and_only_different_questions_mark_the_record_incomplete() {
    let mut record = Record::holding(vec![]);
    retain(&mut record, item("a", "first"), any);
    retain(&mut record, item("a", "first"), any);
    assert_eq!(record.items, [item("a", "first")]);
    assert!(!record.incomplete);
    // A flag recorded about the call is not content, in either direction.
    record.items[0].deflected = true;
    retain(&mut record, item("a", "first"), any);
    let mut flagged = item("a", "first");
    flagged.deflected = true;
    assert_eq!(record.items, [flagged]);
    assert!(!record.incomplete);
    record.items[0].deflected = false;
    let mut flagged = item("a", "first");
    flagged.deflected = true;
    retain(&mut record, flagged, any);
    assert_eq!(record.items, [item("a", "first")]);
    assert!(!record.incomplete);
    retain(&mut record, item("a", "other"), any);
    assert_eq!(record.items, [item("a", "first")]);
    assert!(record.incomplete && !record.full);
}

#[test]
fn an_item_that_does_not_follow_the_last_is_not_retained_and_marks_the_record_incomplete() {
    let mut record = Record::holding(vec![]);
    retain(&mut record, item("b", "first"), |_, _| unreachable!());
    retain(&mut record, item("a", "second"), |last, next| {
        assert_eq!((last.id.as_str(), next.id.as_str()), ("b", "a"));
        false
    });
    assert_eq!(record.ids(), ["b"]);
    assert!(record.incomplete && !record.full);
    retain(&mut record, item("c", "third"), any);
    assert_eq!(record.ids(), ["b", "c"]);
    assert!(record.incomplete);
}

#[test]
fn retain_measures_the_whole_record_and_an_overflow_fills_it() {
    for extra in [0, 1] {
        let mut record = Record::holding(vec![]);
        retain(&mut record, item("a", "first"), any);
        let probe = Record::holding(vec![item("a", "first"), item("b", "")]);
        let title = "x".repeat(BOUND - serde_json::to_vec_pretty(&probe).unwrap().len() + extra);
        retain(&mut record, item("b", &title), any);
        if extra == 0 {
            assert_eq!(record.ids(), ["a", "b"]);
            assert!(!record.incomplete && !record.full);
            assert_eq!(serde_json::to_vec_pretty(&record).unwrap().len(), BOUND);
            continue;
        }
        assert_eq!(record.ids(), ["a"]);
        assert!(record.incomplete && record.full);
        // A full record retains nothing more; a repeat of a retained id is still compared.
        retain(&mut record, item("c", "small"), any);
        assert_eq!(record.ids(), ["a"]);
        retain(&mut record, item("a", "first"), any);
        assert_eq!(record.items, [item("a", "first")]);
        assert!(record.incomplete && record.full);
    }
}

#[test]
fn no_rule_clears_incompleteness() {
    let mut record = Record::holding(vec![]);
    record.incomplete = true;
    retain(&mut record, item("a", "first"), any);
    retain(&mut record, item("a", "first"), any);
    retain(&mut record, item("b", "second"), any);
    assert_eq!(record.ids(), ["a", "b"]);
    assert!(record.incomplete && !record.full);
}

#[test]
fn fill_sets_both_flags_and_leaves_the_items() {
    let mut record = Record::holding(vec![item("a", "first")]);
    record.retained().fill();
    assert_eq!(record.items, [item("a", "first")]);
    assert!(record.incomplete && record.full);
}

#[test]
fn an_absent_record_is_none_and_not_observed() {
    let root = tempfile::tempdir().unwrap();
    let reader = Reader::open_unchecked(root.path());
    assert!(read::<Record>(&reader, &receipt()).unwrap().is_none());
    assert!(emissions::<Record>(&reader, &receipt()).is_none());
    assert!(tree(root.path()).is_empty());
}

#[test]
fn a_readable_record_is_observed_complete_or_incomplete() {
    for incomplete in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let mut record = Record::holding(vec![item("a", "first"), item("b", "second")]);
        record.incomplete = incomplete;
        std::fs::write(
            root.path().join(Record::name(TOKEN)),
            serde_json::to_vec_pretty(&record).unwrap(),
        )
        .unwrap();
        let reader = Reader::open_unchecked(root.path());
        let before = tree(root.path());
        let read = read::<Record>(&reader, &receipt()).unwrap().unwrap();
        assert_eq!(read.items, record.items);
        let observed = emissions::<Record>(&reader, &receipt()).unwrap();
        assert_eq!(observed.items, record.items);
        assert!(
            observed.observation
                == if incomplete {
                    QuestionObservation::Incomplete
                } else {
                    QuestionObservation::Complete
                }
        );
        assert_eq!(tree(root.path()), before);
    }
}

#[test]
fn an_unreadable_record_keeps_its_error_text_and_is_observed_unreadable() {
    let not_utf8 = vec![b'"', 0xff, b'"'];
    let utf8_error = std::str::from_utf8(&not_utf8).unwrap_err();
    let mut other = Record::holding(vec![item("a", "first")]);
    other.request_id = "request-other".into();
    for (bytes, expected) in [
        (
            vec![b' '; BOUND + 1],
            format!(
                "record is {} bytes, over the {BOUND} byte read limit",
                BOUND + 1
            ),
        ),
        (not_utf8, format!("invalid UTF-8: {utf8_error}")),
        (
            br#""x""#.to_vec(),
            "invalid type: string \"x\", expected struct Record at line 1 column 3".to_owned(),
        ),
        (
            serde_json::to_vec_pretty(&other).unwrap(),
            "invalid test question record".to_owned(),
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(Record::name(TOKEN)), &bytes).unwrap();
        let reader = Reader::open_unchecked(root.path());
        let before = tree(root.path());
        let error = read::<Record>(&reader, &receipt()).map(drop).unwrap_err();
        assert_eq!(format!("{error:#}"), expected);
        let observed = emissions::<Record>(&reader, &receipt()).unwrap();
        assert!(observed.items.is_empty(), "{expected}");
        assert!(observed.observation == QuestionObservation::Unreadable);
        assert_eq!(tree(root.path()), before);
    }
}
