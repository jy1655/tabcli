use crate::native::terminal::facts::{
    CloseEvidenceChoice, DirectoryAdmission, OwnerSurvival, PasteEnvelope, Registration,
    SurfaceFacts,
};

pub(in crate::native) const REGISTRATION: Registration = Registration {
    facts: SurfaceFacts {
        owner_survival: OwnerSurvival::SurfaceCanRemain,
        failed_start_identity: true,
        // Ghostty input text already delivers a paste.
        paste_envelope: PasteEnvelope::Raw,
        guards_dialog_input: false,
    },
    host_command: "native-ghostty-host",
    launch_host: None,
    // The host frame carries the directory as UTF-8 text.
    directory_admission: Some(DirectoryAdmission::APPLICATION),
    close_evidence: CloseEvidenceChoice::PresenceOnly,
    screen_read_refusal: Some("Ghostty's scripting dictionary exposes no screen text"),
    // Its screen cannot be read at all.
    background_screen_read: false,
    guarded_input_refusal: Some("managed dialog input unsupported for this terminal"),
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    binding: None,
};
