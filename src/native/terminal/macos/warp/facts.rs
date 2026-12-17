use crate::native::terminal::facts::{
    CloseEvidenceChoice, DirectoryAdmission, OwnerSurvival, PasteEnvelope, Registration,
    SurfaceFacts,
};

pub(in crate::native) const REGISTRATION: Registration = Registration {
    facts: SurfaceFacts {
        owner_survival: OwnerSurvival::SurfaceCanRemain,
        failed_start_identity: false,
        paste_envelope: PasteEnvelope::Bracketed,
        guards_dialog_input: false,
    },
    host_command: "native-warp-host",
    launch_host: None,
    // The gated host command line carries the directory as text.
    directory_admission: Some(DirectoryAdmission::APPLICATION),
    close_evidence: CloseEvidenceChoice::PresenceOnlyWithOwnerlessContext,
    screen_read_refusal: Some(
        "managed Warp screen reads and guarded input are unsupported; Warp Control input.insert/input.replace do not submit",
    ),
    // Its screen cannot be read at all.
    background_screen_read: false,
    guarded_input_refusal: Some(
        "managed Warp screen reads and guarded input are unsupported; Warp Control input.insert/input.replace do not submit",
    ),
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    binding: None,
};
