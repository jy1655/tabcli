//! Positive evidence of a copy comes from the bound active handle, strict marker or bound owner.
use super::ownership::OwnerBinding;
use super::{OsTerminals, TerminalKind, TerminalSession};
use crate::native::session::{
    CoreRecord, Reader,
    owner::{self, OwnerRecord, RecordedOwner, session_of},
    record,
};
use anyhow::Result;

#[derive(Clone, Copy, Debug)]
pub(in crate::native) enum CopyEvidence {
    Kind(TerminalKind),
    Origin(&'static str),
}

impl CopyEvidence {
    pub(in crate::native) fn running_refusal(self) -> anyhow::Error {
        let os = OsTerminals::CURRENT.expect("copy evidence requires a terminal platform");
        match self {
            Self::Kind(kind) => os.unavailable(kind),
            Self::Origin(origin) => {
                let here = os.os;
                crate::native::failure_kind::Unsupported::new(format!(
                    "This session was recorded on {origin} and cannot be closed on {here} while its records leave it running."
                )).into()
            }
        }
    }

    pub(in crate::native) fn observation_refusal(self) -> anyhow::Error {
        match self {
            Self::Kind(_) => self.running_refusal(),
            Self::Origin(origin) => crate::native::failure_kind::Unsupported::new(format!(
                "This session was recorded on {origin}. Its processes and terminal cannot be verified on this system."
            )).into(),
        }
    }

    pub(in crate::native) fn cleanup_refusal(self) -> anyhow::Error {
        match self {
            Self::Kind(_) => self.running_refusal(),
            Self::Origin(origin) => crate::native::failure_kind::Unsupported::new(format!(
                "This session was recorded on {origin}. Only an explicit close can settle it from its records."
            )).into(),
        }
    }
}

pub(in crate::native) type StatedHandle = (TerminalSession, Option<TerminalKind>);

pub(in crate::native) fn judge(
    id: &str,
    active: Option<&StatedHandle>,
    marker: Option<TerminalKind>,
    owner: &OwnerRecord,
) -> Option<CopyEvidence> {
    let recorded = match owner {
        OwnerRecord::Recorded(record) => Some(record),
        _ => None,
    };
    judge_records(id, active, marker, recorded)
}

pub(in crate::native) fn judge_records(
    id: &str,
    active: Option<&StatedHandle>,
    marker: Option<TerminalKind>,
    owner: Option<&RecordedOwner>,
) -> Option<CopyEvidence> {
    let os = OsTerminals::CURRENT?;
    if let Some((surface, Some(kind))) = active
        && surface.managed_session_id.as_deref() == Some(id)
        && !surface.id.is_empty()
    {
        if !os.runs(*kind) {
            return Some(CopyEvidence::Kind(*kind));
        }
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if *kind == TerminalKind::Herdr
            && let Some(core) = surface.herdr_core()
        {
            use super::record::HerdrHostBirth;
            let origin = match core.birth {
                HerdrHostBirth::Windows { .. } => OsTerminals::WINDOWS,
                HerdrHostBirth::Linux { .. } => OsTerminals::LINUX,
                HerdrHostBirth::Macos { .. } => OsTerminals::MACOS,
            };
            if origin.os != os.os {
                return Some(CopyEvidence::Origin(origin.os));
            }
        }
    }
    if let Some(kind) = marker
        && !os.runs(kind)
    {
        return Some(CopyEvidence::Kind(kind));
    }
    let record = owner?;
    if record.binding != OwnerBinding::Bound {
        return None;
    }
    let identity = &record.owner;
    let mut origins = [
        (
            OsTerminals::MACOS,
            identity.process_start_seconds.is_some()
                || identity.process_start_microseconds.is_some(),
        ),
        (OsTerminals::LINUX, identity.linux_birth.is_some()),
        (
            OsTerminals::WINDOWS,
            identity.windows_process_identity.is_some(),
        ),
    ]
    .into_iter()
    .filter_map(|(os, present)| present.then_some(os.os));
    let first = origins.next()?;
    if origins.next().is_some() {
        Some(CopyEvidence::Origin("multiple operating systems"))
    } else {
        (first != os.os).then_some(CopyEvidence::Origin(first))
    }
}

pub(in crate::native) struct SurfaceRecords {
    pub(in crate::native) active: Result<Option<StatedHandle>>,
    pub(in crate::native) marker: Result<Option<record::ConsumptionMarker>>,
}

/// One read of a Session's Owner record and of the records that can show a Copy (CONTEXT.md
/// Copy). A Copy has no local owner liveness: no reader attests its recorded process here,
/// whatever the Owner record holds.
pub(in crate::native) struct OwnerEvidence {
    pub(in crate::native) record: OwnerRecord,
    pub(in crate::native) copy: Option<CopyEvidence>,
}

/// What this machine may look up of a Session's recorded owner.
#[allow(clippy::large_enum_variant)] // Hands the decoded record on by value, as `OwnerRecord` keeps it.
pub(in crate::native) enum LocalOwner {
    /// The records show a Copy: its Owner record is not attested here.
    Copy,
    /// The Owner record of a Session whose records show no Copy.
    Native(OwnerRecord),
}

impl OwnerEvidence {
    /// The Copy decision first: a lifecycle caller reaches the record only for a non-Copy.
    pub(in crate::native) fn local(self) -> LocalOwner {
        match self.copy {
            Some(_) => LocalOwner::Copy,
            None => LocalOwner::Native(self.record),
        }
    }

    /// Reads the Owner record, then the active handle and the consumption marker, once each.
    pub(in crate::native) fn read(reader: &Reader) -> Self {
        Self::read_with_surfaces(reader).0
    }

    /// `read`, also returning the surface records it judged, for a caller that renders them.
    pub(in crate::native) fn read_with_surfaces(reader: &Reader) -> (Self, SurfaceRecords) {
        let record = owner::observe(reader);
        let surfaces = SurfaceRecords::read(reader);
        let copy = surfaces.evidence(reader, &record);
        (Self { record, copy }, surfaces)
    }
}

fn read_marker(reader: &Reader) -> Result<Option<record::ConsumptionMarker>> {
    reader
        .record(CoreRecord::TerminalClosed)
        .optional_json_with(record::consumption_marker)
}

fn completed_kind(marker: Option<&record::ConsumptionMarker>) -> Option<TerminalKind> {
    marker?.completed().flatten()
}

/// A required active handle has already been selected by tell.
pub(in crate::native) fn evidence_for_active(
    reader: &Reader,
    active: &StatedHandle,
) -> Option<CopyEvidence> {
    let marker = read_marker(reader).ok().flatten();
    judge(
        session_of(reader),
        Some(active),
        completed_kind(marker.as_ref()),
        &owner::observe(reader),
    )
}

impl SurfaceRecords {
    pub(in crate::native) fn read(reader: &Reader) -> Self {
        Self {
            active: reader
                .record(CoreRecord::Terminal)
                .optional_json_with(TerminalSession::decode_with_stated_kind),
            marker: read_marker(reader),
        }
    }

    pub(in crate::native) fn evidence(
        &self,
        reader: &Reader,
        owner: &OwnerRecord,
    ) -> Option<CopyEvidence> {
        judge(
            session_of(reader),
            self.active.as_ref().ok().and_then(|slot| slot.as_ref()),
            completed_kind(self.marker.as_ref().ok().and_then(Option::as_ref)),
            owner,
        )
    }
}
