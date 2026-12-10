use crate::native::{
    consent::{self, Evidence, Trust},
    session::{RecordStore, record},
    terminal,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

// Claude's home has two defaults. Without `CLAUDE_CONFIG_DIR` the trust store is
// `<home>/.claude.json` and the session registry `<home>/.claude/sessions`; a non-empty
// override holds both, `<override>/.claude.json` and `<override>/sessions`, and is kept
// as spelled, relative or not. An empty override is unset for both (the registry always
// read it so; the trust store read it as the relative `.claude.json` through 0.4.12).
pub(super) fn config_dir_override(env: &consent::Environment) -> Option<PathBuf> {
    env.claude_config_dir
        .as_deref()
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

// The trust store requires the user home even when the override names the store.
pub(super) fn trust_store(env: &consent::Environment) -> Result<PathBuf> {
    let home = consent::user_home(env)?;
    Ok(config_dir_override(env)
        .unwrap_or_else(|| PathBuf::from(home))
        .join(".claude.json"))
}

pub(super) fn workspace_trust(
    workspace: &Path,
    env: &consent::Environment,
    store: Option<&Path>,
) -> Result<Trust> {
    let trust = store_trust(workspace, env, store)?;
    if matches!(trust, Trust::Trusted(_)) {
        require_exact_claude_trust_scope(workspace)?;
    }
    Ok(trust)
}

// Whether TAB's consent can stand for exactly `workspace` with Claude as the target: Claude's own
// store first, then its Git scope for an accepted and an absent entry alike. For a folder whose
// scope a parent repository sets, Claude would approve that repository, not the folder: consent is
// kept out. Scope that cannot be verified is unreadable evidence.
pub(super) fn consent_target(
    workspace: &Path,
    env: &consent::Environment,
) -> Result<consent::ConsentTarget> {
    let trust = store_trust(workspace, env, None)?;
    if workspace_scope(workspace)? == WorkspaceScope::ParentRepository {
        return Ok(consent::ConsentTarget::Excludes(
            PARENT_REPOSITORY_SCOPE.to_owned(),
        ));
    }
    Ok(consent::ConsentTarget::from_store(trust))
}

// What Claude's own store says of exactly `workspace`, from the store alone: unlike
// `workspace_trust`, no probe of `.git` in the path's ancestors and no `git`, so nothing touches
// the path. Consent's worktree screen asks only this.
pub(super) fn store_trust(
    workspace: &Path,
    env: &consent::Environment,
    store: Option<&Path>,
) -> Result<Trust> {
    let store = match store {
        Some(store) => store.to_path_buf(),
        None => trust_store(env)?,
    };
    let Some(text) = consent::read_store(&store)? else {
        return Ok(Trust::Absent);
    };
    let config: serde_json::Value = serde_json::from_str(&text)?;
    let config = config
        .as_object()
        .context("Claude config is not an object")?;
    let Some(projects) = config.get("projects") else {
        return Ok(Trust::Absent);
    };
    let projects = projects
        .as_object()
        .context("Claude projects is not an object")?;
    let native = consent::native_key(workspace)?;
    let key = if cfg!(windows) {
        native.replace('\\', "/")
    } else {
        native.clone()
    };
    let entry = projects.get(&key).or_else(|| projects.get(&native));
    let entry = entry
        .map(|v| {
            v.as_object()
                .context("Claude project trust entry is not an object")
        })
        .transpose()?;
    match entry.and_then(|v| v.get("hasTrustDialogAccepted")) {
        Some(serde_json::Value::Bool(true)) => Ok(Trust::Trusted(Evidence {
            provider: "claude".into(),
            store,
            key,
        })),
        Some(serde_json::Value::Bool(false)) | None => Ok(Trust::Absent),
        _ => bail!("unknown Claude workspace trust value"),
    }
}

pub(super) fn repository_is_trusted(workspace: &Path, env: &consent::Environment) -> bool {
    // Claude Code 2.1.340 on Linux showed the dialog despite a trust entry for a literal-backslash main path.
    let mut listed = |path: &Path| {
        !(cfg!(unix) && path.as_os_str().as_encoded_bytes().contains(&b'\\'))
            && matches!(store_trust(path, env, None), Ok(Trust::Trusted(_)))
    };
    let Ok(Some(repository)) = consent::main_worktree(workspace, &mut listed) else {
        return false;
    };
    listed(&repository)
}

const DIALOG_SCOPE_FILE: &str = "claude-dialog-scope.json";
const DIALOG_SCOPE_LIMIT: u64 = 256 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum WorkspaceScope {
    GitDirectory,
    GitFile,
    ParentRepository,
    NoRepository,
}

#[derive(Deserialize, Serialize)]
struct DialogScope {
    schema: u32,
    workspace: PathBuf,
    scope: Option<WorkspaceScope>,
}

// The wrapper holds the lifecycle lock through this first write and the provider spawn.
fn record_dialog_scope(directory: &Path, workspace: &Path) -> Result<()> {
    let path = directory.join(DIALOG_SCOPE_FILE);
    match path.symlink_metadata() {
        Ok(_) => bail!("Claude's launch dialog scope was already recorded"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    RecordStore::at(&path).write_json(&DialogScope {
        schema: 1,
        workspace: workspace.to_owned(),
        scope: workspace_scope(workspace).ok(),
    })
}

fn read_dialog_scope(directory: &Path) -> Option<DialogScope> {
    let path = directory.join(DIALOG_SCOPE_FILE);
    let metadata = path.symlink_metadata().ok()?;
    if !metadata.is_file() || consent::is_link(&metadata) || metadata.len() > DIALOG_SCOPE_LIMIT {
        return None;
    }
    let mut bytes = Vec::new();
    consent::open_regular_no_follow(&path)
        .ok()?
        .take(DIALOG_SCOPE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > DIALOG_SCOPE_LIMIT {
        return None;
    }
    record::decode(&bytes).ok()
}

// Claude's launch-dialog policy: Claude answers its exact startup workspace dialog.
pub(super) struct ClaudeLaunchDialog;

impl consent::LaunchDialogAnswerer for ClaudeLaunchDialog {
    // The launch workspace and its scope, recorded before Claude can cache a scope of its own;
    // the policy answers only while current scope matches this record.
    fn before_spawn(&self, launch: consent::LaunchFacts<'_>) -> Result<()> {
        record_dialog_scope(launch.directory, launch.workspace)
    }

    fn policy<'a>(
        &'a self,
        launch: consent::LaunchFacts<'a>,
    ) -> Box<dyn consent::LaunchDialogPolicy + 'a> {
        let scope = read_dialog_scope(launch.directory)
            .filter(|record| record.schema == 1 && record.workspace == launch.workspace)
            .and_then(|record| record.scope)
            .filter(|scope| {
                matches!(
                    scope,
                    WorkspaceScope::GitDirectory | WorkspaceScope::NoRepository
                )
            });
        Box::new(ClaudeDialogPolicy {
            launch,
            scope: Cell::new(scope),
        })
    }
}

struct ClaudeDialogPolicy<'a> {
    launch: consent::LaunchFacts<'a>,
    scope: Cell<Option<WorkspaceScope>>,
}

impl consent::LaunchDialogPolicy for ClaudeDialogPolicy<'_> {
    fn dialog_key(&self, screen: &str) -> Option<terminal::DialogKey> {
        let recorded = self.scope.get()?;
        // Claude can cache a scope before drawing the screen. Current filesystem facts
        // may withdraw eligibility during this wait, including at the final key check.
        if workspace_scope(self.launch.workspace).ok() != Some(recorded) {
            self.scope.set(None);
            return None;
        }
        dialog_key(
            screen,
            self.launch.workspace,
            self.launch.bypass == consent::Bypass::On,
        )
    }

    fn repository_is_trusted(&self, env: &consent::Environment) -> bool {
        repository_is_trusted(self.launch.workspace, env)
    }

    // Claude Code 2.1.302 still shows workspace trust under bypass on native Windows (#28),
    // and so does 2.1.321 on macOS (2026-11-10); 2.1.319 on macOS started without it. A
    // version does not say which, so a macOS launch under bypass answers a dialog that is
    // there and stops waiting once the completion module reports the session's start.
    fn bypass_start(&self) -> Option<&dyn consent::BypassStart> {
        if cfg!(windows) { None } else { Some(self) }
    }

    // 2.1.302 guards input for 150 ms and remounts its selector. One second allows margin
    // for an idle renderer; equal pixels do not prove settlement. Replace with an official
    // addressed workspace-approval capability.
    fn settle(&self) -> Duration {
        if cfg!(windows) {
            Duration::from_secs(1)
        } else {
            Duration::ZERO
        }
    }
}

impl consent::BypassStart for ClaudeDialogPolicy<'_> {
    fn started(&self) -> Result<consent::ProviderStart> {
        Ok(
            match super::completion::started_under_bypass(self.launch.directory)? {
                None => consent::ProviderStart::NoSignal,
                Some(false) => consent::ProviderStart::NotStarted,
                Some(true) => consent::ProviderStart::Started,
            },
        )
    }

    fn not_started(&self) -> String {
        super::completion::readiness_timeout(self.launch.directory)
    }
}

// Claude exposes no documented process-local trust switch. Use only its exact
// startup workspace dialog; no config write, permission dialog, or generic Enter
// fallback. Delete when Claude ships an official trust launch option.
//
// Claude Code 2.1.322 adds a paragraph to the same dialog when the folder's
// `.claude/settings.local.json` pre-approves tool permissions (observed 2026-11-10, macOS).
// "Yes" there also accepts those pre-approvals, so the variant is answered only for a
// session launched under bypass, where Claude asks for no tool permission anyway (owner's
// decision, 2026-11-10). Only the observed form is recognized: two permissions, the plural
// "tool permissions" and that file name.
pub(super) fn dialog_key(
    screen: &str,
    workspace: &Path,
    bypass: bool,
) -> Option<terminal::DialogKey> {
    let lines: Vec<_> = screen
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let start = lines.iter().rposition(|s| *s == "Accessing workspace:")?;
    let lines = &lines[start..];
    let native = consent::native_key(workspace).ok()?;
    let key = if cfg!(windows) {
        native.replace('\\', "/")
    } else {
        native.clone()
    };
    if lines.len() < 8
        || (lines[1] != native && lines[1] != key)
        || *lines.last()? != "Enter to confirm · Esc to cancel"
    {
        return None;
    }
    let guide = lines.iter().position(|s| *s == "Security guide")?;
    let access = lines
        .iter()
        .position(|s| *s == "Claude Code'll be able to read, edit, and execute files here.")?;
    if access < 3 || access >= guide || guide + 4 != lines.len() {
        return None;
    }
    if access + 1 != guide && !(bypass && pre_approval_notice(&lines[access + 1..guide])) {
        return None;
    }
    let safety = lines[2..access].join(" ");
    if safety
        != "Quick safety check: Is this a project you created or one you trust? (Like your own code, a well-known open source project, or work from your team). If not, take a moment to review what's in this folder first."
    {
        return None;
    }
    match (lines[guide + 1], lines[guide + 2]) {
        ("❯ No, exit", "Yes, I trust this folder") => Some(terminal::DialogKey::DownEnter),
        ("No, exit", "❯ Yes, I trust this folder") => Some(terminal::DialogKey::Enter),
        _ => None,
    }
}

// The paragraph between the access sentence and the guide link, joined across wrapped rows:
// the count, then exactly that many permissions joined by " and ", then the closing
// sentence. A permission is `Tool` or `Tool(rule)` without whitespace, so further prose, a
// second notice or a permission wrapped across rows does not match. Only two permissions
// were observed; the separators of a longer list are unknown and not guessed.
fn pre_approval_notice(lines: &[&str]) -> bool {
    let notice = lines.join(" ");
    let Some(rest) = notice.strip_prefix("⚠ This folder pre-approves ") else {
        return false;
    };
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    let Ok(count) = rest[..digits].parse::<usize>() else {
        return false;
    };
    let Some(listed) = rest[digits..]
        .strip_prefix(" tool permissions in .claude/settings.local.json: ")
        .and_then(|rest| {
            rest.strip_suffix(
                " These will apply without asking. Only proceed if you trust this configuration.",
            )
        })
    else {
        return false;
    };
    let permissions: Vec<_> = listed.split(" and ").collect();
    count == 2 && permissions.len() == count && permissions.iter().all(|p| permission(p))
}

fn permission(text: &str) -> bool {
    let name = text.split('(').next().unwrap_or_default();
    let rule = &text[name.len()..];
    !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !text.chars().any(char::is_whitespace)
        && (rule.is_empty() || (rule.len() > 2 && rule.ends_with(')')))
}

const PARENT_REPOSITORY_SCOPE: &str = "Claude would approve the parent Git repository, not this exact workspace; use its own trust dialog";

fn require_exact_claude_trust_scope(workspace: &Path) -> Result<()> {
    if workspace_scope(workspace)? == WorkspaceScope::ParentRepository {
        bail!(PARENT_REPOSITORY_SCOPE);
    }
    Ok(())
}

fn workspace_scope(workspace: &Path) -> Result<WorkspaceScope> {
    const UNVERIFIED_SCOPE: &str =
        "cannot verify Claude's Git workspace trust scope; use its own trust dialog";
    // The nearest .git entry determines scope without loading repository configuration.
    // A local gitfile still supplies exact store evidence and never authorizes a dialog key.
    match std::fs::symlink_metadata(workspace.join(".git")) {
        Ok(entry) if consent::is_link(&entry) => bail!(UNVERIFIED_SCOPE),
        Ok(entry) if entry.is_file() => return Ok(WorkspaceScope::GitFile),
        Ok(entry) if entry.is_dir() => return Ok(WorkspaceScope::GitDirectory),
        Ok(_) => bail!(UNVERIFIED_SCOPE),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    for parent in workspace.ancestors().skip(1) {
        match std::fs::symlink_metadata(parent.join(".git")) {
            Ok(_) => return Ok(WorkspaceScope::ParentRepository),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(WorkspaceScope::NoRepository)
}

#[cfg(test)]
mod tests;
