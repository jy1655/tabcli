use crate::native::terminal::facts::{
    CloseEvidenceChoice, OwnerSurvival, PasteEnvelope, Registration, SurfaceFacts,
};

pub(in crate::native) const REGISTRATION: Registration = Registration {
    facts: SurfaceFacts {
        // Windows retains active consoles by state. POSIX has no console adapter
        // to close a retained claim, so the shared survival fact stays NoRetention.
        owner_survival: OwnerSurvival::NoRetention,
        failed_start_identity: true,
        // Console key events would expose bracketed-paste escapes as literal text.
        paste_envelope: PasteEnvelope::Raw,
        guards_dialog_input: true,
    },
    host_command: "native-console-host",
    launch_host: None,
    // The console host is no bound host: it checks only that the path is a directory.
    directory_admission: None,
    close_evidence: CloseEvidenceChoice::PresenceOnly,
    screen_read_refusal: None,
    // The console helper reads the buffer; nothing is shown and nothing asked.
    background_screen_read: true,
    guarded_input_refusal: None,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    binding: None,
};
