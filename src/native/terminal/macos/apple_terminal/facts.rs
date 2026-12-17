use crate::native::terminal::facts::{
    CloseEvidenceChoice, DirectoryAdmission, OwnerSurvival, PasteEnvelope, Registration,
    SurfaceFacts,
};

#[cfg(target_os = "macos")]
use crate::native::session::launch::{BindingBudget, BindingFacts};

pub(in crate::native) const REGISTRATION: Registration = Registration {
    facts: SurfaceFacts {
        owner_survival: OwnerSurvival::SurfaceCanRemain,
        failed_start_identity: false,
        paste_envelope: PasteEnvelope::Bracketed,
        guards_dialog_input: true,
    },
    host_command: "native-terminal-host",
    launch_host: None,
    // The bootstrap's shell command line carries the directory as text.
    directory_admission: Some(DirectoryAdmission::APPLICATION),
    close_evidence: CloseEvidenceChoice::AppleTerminal,
    screen_read_refusal: None,
    // Its screen is read through Apple events, which can raise the Automation prompt.
    background_screen_read: false,
    guarded_input_refusal: None,
    #[cfg(any(target_os = "linux", windows))]
    binding: None,
    #[cfg(target_os = "macos")]
    binding: Some(BindingFacts {
        host: "Terminal.app",
        cancelled: "Terminal.app launch was cancelled or timed out before its surface was bound",
        budget: BindingBudget::StartTimeout,
    }),
};
