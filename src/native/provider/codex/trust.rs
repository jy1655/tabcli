use super::Home;
use crate::native::consent::{self, Environment, Evidence, Trust};
use anyhow::{Context, Result, bail};
use std::path::Path;

pub(super) enum Lookup {
    StoreOnly,
    Workspace,
}

impl Lookup {
    pub(super) fn read(
        self,
        workspace: &Path,
        env: &Environment,
        store: Option<&Path>,
    ) -> Result<Trust> {
        let store = match store {
            Some(store) => store.to_path_buf(),
            None => Home::resolve(env)?.config,
        };
        let Some(text) = consent::read_store(&store)? else {
            return Ok(Trust::Absent);
        };
        let config: toml::Value = text.parse().context("invalid Codex trust config")?;
        let key = consent::native_key(workspace)?;
        let Some(projects) = config.get("projects") else {
            return Ok(Trust::Absent);
        };
        let projects = projects
            .as_table()
            .context("Codex projects is not a table")?;
        #[cfg(not(windows))]
        let entry = projects.get(&key);
        #[cfg(windows)]
        let entry = windows_entry(projects, &key, || match self {
            Self::StoreOnly => true,
            Self::Workspace => insensitive_ancestors(workspace, directory_case_sensitive),
        })?;
        let entry = entry
            .map(|v| {
                v.as_table()
                    .context("Codex project trust entry is not a table")
            })
            .transpose()?;
        match entry.and_then(|v| v.get("trust_level")) {
            None => Ok(Trust::Absent),
            Some(v) if v.as_str() == Some("trusted") => Ok(Trust::Trusted(Evidence {
                provider: "codex".into(),
                store,
                // Pins retain the evidence spelling written by 0.4.50.
                #[cfg(windows)]
                key: key.to_lowercase(),
                #[cfg(not(windows))]
                key,
            })),
            Some(v) if v.as_str() == Some("untrusted") => Ok(Trust::Declined),
            _ => bail!("unknown Codex trust level"),
        }
    }
}

// The spellings of the folder whose key is `key` that Codex's keys are compared with: `key`
// itself, and the verbatim form of the canonical path where Codex keeps it. Codex keys a folder
// by its canonical path as dunce 1.0.5 returns it, which is `\\?\UNC\server\share\…` for every
// share (`\\server\share\…`) and `\\?\C:\…` for a drive path that `dunce_keeps_verbatim` names.
#[cfg(any(test, windows))]
fn codex_spellings(key: &str) -> Vec<String> {
    let verbatim = if let Some(share) = key
        .strip_prefix(r"\\")
        .filter(|rest| !rest.starts_with(r"?\") && !rest.starts_with(r".\"))
    {
        Some(format!(r"\\?\UNC\{share}"))
    } else if matches!(key.as_bytes(), [letter, b':', b'\\', ..] if letter.is_ascii_alphabetic())
        && dunce_keeps_verbatim(key)
    {
        Some(format!(r"\\?\{key}"))
    } else {
        None
    };
    std::iter::once(key.to_owned()).chain(verbatim).collect()
}

// Whether dunce 1.0.5 leaves `\\?\{key}`, the canonical path of the drive path `key`, verbatim
// (`is_safe_to_strip_unc` is false for it): the verbatim path is longer than 260 UTF-16 units,
// or a name in it is longer than 255 UTF-16 units, holds a character from U+0000 through U+001F
// or one of `<>:"/|?*`, ends in a space or a dot, or is a DOS device name (`CON`, `COM1`, …)
// once its extension and then trailing spaces and dots are removed, ignoring ASCII case. It
// reads the string only, so the store-only screen stays free of file reads.
#[cfg(any(test, windows))]
fn dunce_keeps_verbatim(key: &str) -> bool {
    const DEVICES: [&str; 22] = [
        "AUX", "NUL", "PRN", "CON", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let invalid = |name: &str| {
        name.encode_utf16().count() > 255
            || name.bytes().any(|b| {
                matches!(
                    b,
                    0..=31 | b'<' | b'>' | b':' | b'"' | b'/' | b'|' | b'?' | b'*'
                )
            })
            || name.ends_with([' ', '.'])
    };
    let device = |name: &str| {
        Path::new(name)
            .file_stem()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|stem| {
                let stem = stem.trim_end_matches([' ', '.']);
                stem.len() <= 4
                    && DEVICES
                        .iter()
                        .any(|device| stem.eq_ignore_ascii_case(device))
            })
    };
    // Std drops empty names from a verbatim path and dunce never sees them.
    r"\\?\".len() + key.encode_utf16().count() > 260
        || key
            .get(r"C:\".len()..)
            .unwrap_or_default()
            .split('\\')
            .filter(|name| !name.is_empty())
            .any(|name| invalid(name) || device(name))
}

// `insensitive` answers whether letter case can name no other folder on the path to `key`.
#[cfg(any(test, windows))]
fn windows_entry<'a>(
    projects: &'a toml::Table,
    key: &str,
    insensitive: impl FnOnce() -> bool,
) -> Result<Option<&'a toml::Value>> {
    let spellings = codex_spellings(key);
    let mut matches = projects.iter().filter(|(stored, _)| {
        spellings
            .iter()
            .any(|spelling| stored.eq_ignore_ascii_case(spelling))
    });
    let Some((stored, entry)) = matches.next() else {
        let folded: Vec<_> = spellings.iter().map(|s| s.to_lowercase()).collect();
        let decline = projects.iter().find_map(|(stored, entry)| {
            let untrusted =
                entry.get("trust_level").and_then(toml::Value::as_str) == Some("untrusted");
            (untrusted && folded.contains(&stored.to_lowercase())).then_some(entry)
        });
        return Ok(decline);
    };
    if matches.next().is_some() {
        bail!(
            r"Codex's store holds several entries for {key} that differ only in letter case or in a verbatim \\?\ prefix"
        );
    }
    // Codex writes keys in ASCII lower case, so a key without an ASCII upper-case letter does
    // not show which spelling of the folder was approved, even when it equals this one. The
    // `UNC` of the verbatim spelling is no letter of the folder's own spelling.
    let names_this_spelling =
        spellings.contains(stored) && key.bytes().any(|b| b.is_ascii_uppercase());
    if !names_this_spelling
        && entry.get("trust_level").and_then(toml::Value::as_str) == Some("trusted")
        && !insensitive()
    {
        return Ok(None);
    }
    Ok(Some(entry))
}

#[cfg(any(test, windows))]
fn insensitive_ancestors(
    workspace: &Path,
    mut case_sensitive: impl FnMut(&Path) -> std::io::Result<bool>,
) -> bool {
    if !workspace.is_absolute() {
        return false;
    }
    let parent = workspace.parent().unwrap_or(workspace);
    let ancestors: Vec<_> = parent.ancestors().collect();
    ancestors
        .into_iter()
        .rev()
        .all(|directory| matches!(case_sensitive(directory), Ok(false)))
}

#[cfg(windows)]
fn directory_case_sensitive(directory: &Path) -> std::io::Result<bool> {
    use std::fs::OpenOptions;
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_CASE_SENSITIVE_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
        FileCaseSensitiveInfo, GetFileInformationByHandleEx,
    };

    let handle = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(directory)?;
    let mut info = FILE_CASE_SENSITIVE_INFO::default();
    if unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle(),
            FileCaseSensitiveInfo,
            (&raw mut info).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    // FILE_CS_FLAG_CASE_SENSITIVE_DIR in the Windows SDK (ntifs.h).
    Ok(info.Flags & 1 != 0)
}

#[cfg(any(test, windows))]
pub(super) fn windows_override_key(key: &str) -> String {
    key.to_ascii_lowercase()
}

#[cfg(test)]
mod tests;
