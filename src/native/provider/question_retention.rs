//! The retention rules that every adapter's record of retained Question emissions keeps,
//! whatever the record's name and identity fields: the bound on its encoding, the per-item
//! retention step, the bounded read and the query projection. Each adapter keeps its record's
//! name, schema and floor, its detection and id order, the lock it checks before a write, and
//! how reports merge into the record.
use super::{QuestionEmission, QuestionEmissions, QuestionObservation};
use crate::native::session::{Reader, requests::Receipt};
use anyhow::Result;
use serde::{Serialize, de::DeserializeOwned};

/// The bound of a retained record: its whole pretty encoding, the bytes the Store writes,
/// Request identity included.
pub(super) const RECORD_BYTES: u64 = 64 * 1024;

/// Whether `value`'s pretty encoding stays within [`RECORD_BYTES`], counted without allocating it.
pub(super) fn fits(value: &impl Serialize) -> bool {
    struct Limit(u64);
    impl std::io::Write for Limit {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len() as u64)
                .ok_or_else(|| std::io::Error::other("question record limit"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer_pretty(Limit(RECORD_BYTES), value).is_ok()
}

/// An adapter's record of the emissions retained for one Request. The adapter owns its name,
/// schema and floor; no method has a default.
pub(super) trait RetainedRecord: DeserializeOwned {
    /// The record's file name in the Session directory for the Claim `token`.
    fn name(token: &str) -> String;
    /// The adapter's floor for a record read for `receipt`, the bound included (`fits(self)`):
    /// schema, Request identity, item validity and order. Its error is the adapter's text.
    fn check(&self, receipt: &Receipt) -> Result<()>;
    /// The retained items in order, and whether the observation is incomplete.
    fn into_retained(self) -> (Vec<QuestionEmission>, bool);
}

/// The record retained for `receipt`: `Ok(None)` when absent; otherwise read within
/// [`RECORD_BYTES`] of strict UTF-8, decoded and held to `R::check`. Errors keep the reader's,
/// the decoder's and the floor's own texts.
pub(super) fn read<R: RetainedRecord>(reader: &Reader, receipt: &Receipt) -> Result<Option<R>> {
    let Some(bytes) = reader
        .private(&R::name(&receipt.claim_token))
        .timeline(RECORD_BYTES)?
    else {
        return Ok(None);
    };
    let record: R = serde_json::from_slice(&bytes)?;
    record.check(receipt)?;
    Ok(Some(record))
}

/// What a query sees of a Request's retained emissions: `None` when no record exists (absence
/// is unknown), the items with Complete or Incomplete when it reads, and no items with
/// Unreadable when it does not.
pub(super) fn emissions<R: RetainedRecord>(
    reader: &Reader,
    receipt: &Receipt,
) -> Option<QuestionEmissions> {
    match read::<R>(reader, receipt) {
        Ok(None) => None,
        Ok(Some(record)) => {
            let (items, incomplete) = record.into_retained();
            Some(QuestionEmissions {
                items,
                observation: if incomplete {
                    QuestionObservation::Incomplete
                } else {
                    QuestionObservation::Complete
                },
            })
        }
        Err(_) => Some(QuestionEmissions {
            items: Vec::new(),
            observation: QuestionObservation::Unreadable,
        }),
    }
}

/// The retention state of a record, or of an adapter's in-memory view of one.
pub(super) struct Retained<'a> {
    pub(super) items: &'a mut Vec<QuestionEmission>,
    pub(super) incomplete: &'a mut bool,
    pub(super) full: &'a mut bool,
}

impl Retained<'_> {
    /// The bound left an emission out: the record retains nothing more and is incomplete.
    /// Every overflow path calls this; the adapter keeps when it measures and what it undoes.
    pub(super) fn fill(self) {
        *self.incomplete = true;
        *self.full = true;
    }
}

/// A value that [`retain`] changes and measures against [`RECORD_BYTES`]: the record the adapter
/// will write, or a view whose encoding is no longer than that record's.
pub(super) trait Retaining: Serialize {
    fn retained(&mut self) -> Retained<'_>;
}

/// Retains `item`, an emission that already meets the adapter's floor, after the retained items,
/// in this order of rules: an id already retained adds nothing, and different `questions` under
/// it mark the record incomplete (a flag an adapter records about the call, such as `deflected`,
/// is not content); a full record retains nothing more; an item that does not `follow` the last
/// retained one is not retained and marks the record incomplete; an item whose addition would
/// exceed [`RECORD_BYTES`] is not retained, and the record becomes incomplete and full. No rule
/// clears incompleteness or changes a retained item.
pub(super) fn retain(
    record: &mut impl Retaining,
    item: QuestionEmission,
    follows: impl FnOnce(&QuestionEmission, &QuestionEmission) -> bool,
) {
    let retained = record.retained();
    if let Some(first) = retained.items.iter().find(|first| first.id == item.id) {
        *retained.incomplete |= first.questions != item.questions;
        return;
    }
    if *retained.full {
        return;
    }
    if retained
        .items
        .last()
        .is_some_and(|last| !follows(last, &item))
    {
        *retained.incomplete = true;
        return;
    }
    retained.items.push(item);
    if !fits(&*record) {
        let retained = record.retained();
        retained.items.pop();
        retained.fill();
    }
}

#[cfg(test)]
mod tests;
