use super::*;
use crate::native::consent::{self, Environment, Trust};
use crate::native::provider::{NativeProviderAdapter, codex::ADAPTER};
use crate::native::session::primitives::write_private;
use std::os::windows::ffi::OsStrExt;
use std::path::{Component, PathBuf, Prefix};
use std::{fmt::Display, fs, io::Write, process::Command};

// A line that libtest does not capture: direct stderr remains visible when libtest captures a
// passing test's output. It starts on a line of its own, after libtest's `test <name> ... `, so
// that a `::warning::` at its start is a workflow command.
fn report(line: impl Display) {
    writeln!(
        std::io::stderr().lock(),
        "\n{line} ({})",
        std::thread::current().name().unwrap_or("unnamed test")
    )
    .unwrap();
}

fn case_sensitive_root() -> Option<tempfile::TempDir> {
    let temp = tempfile::Builder::new()
        .prefix("CaseScope-")
        .tempdir()
        .unwrap();
    let output = Command::new("fsutil.exe")
        .args(["file", "setCaseSensitiveInfo"])
        .arg(temp.path())
        .arg("enable")
        .output();
    if !matches!(&output, Ok(result) if result.status.success()) {
        report(format_args!("::warning::SKIP {output:?}"));
        return None;
    }
    assert!(super::super::directory_case_sensitive(temp.path()).unwrap());
    Some(temp)
}

// `folder`, canonical on a local drive, reached through its drive's administrative share on this
// computer, canonical there (`\\?\UNC\localhost\C$\…`). None, after a SKIP line, where that share
// cannot be reached.
fn through_share(folder: &Path) -> Option<PathBuf> {
    let Some((drive, rest)) = folder
        .to_str()
        .and_then(|text| text.strip_prefix(r"\\?\"))
        .and_then(|local| local.split_once(r":\"))
    else {
        report(format_args!(
            "::warning::SKIP {} is not on a drive",
            folder.display()
        ));
        return None;
    };
    let share = PathBuf::from(format!(r"\\localhost\{drive}$\{rest}"));
    match share.canonicalize() {
        Ok(path) => Some(path),
        Err(error) => {
            report(format_args!("::warning::SKIP {}: {error}", share.display()));
            None
        }
    }
}

fn codex_key(workspace: &Path) -> String {
    consent::native_key(&workspace.canonicalize().unwrap())
        .unwrap()
        .to_ascii_lowercase()
}

fn store_entries(home: &Path, entries: &[(&str, &str)]) {
    let store = home.join(".codex/config.toml");
    fs::create_dir_all(store.parent().unwrap()).unwrap();
    let text: String = entries
        .iter()
        .map(|(key, level)| {
            format!(
                "[projects.{}]\ntrust_level = '{level}'\n",
                serde_json::to_string(key).unwrap()
            )
        })
        .collect();
    write_private(&store, text.as_bytes()).unwrap();
}

fn store_entry(home: &Path, key: &str, level: &str) {
    store_entries(home, &[(key, level)]);
}

#[test]
fn a_folded_grant_requires_insensitive_parents_and_a_decline_applies_to_both_spellings() {
    let Some(temp) = case_sensitive_root() else {
        return;
    };
    let upper = temp.path().join("A");
    let lower = temp.path().join("a");
    fs::create_dir(&upper).unwrap();
    fs::create_dir(&lower).unwrap();
    let key = codex_key(&lower);
    assert_eq!(codex_key(&upper), key);
    let grants = projects(&key, "trusted");
    let home = temp.path().join("home");
    store_entry(&home, &key, "untrusted");
    let env = Environment::at_home(&home);
    for folder in [upper, lower] {
        let folder = folder.canonicalize().unwrap();
        let native = consent::native_key(&folder).unwrap();
        assert_ne!(native, key);
        let grant = windows_entry(&grants, &native, || {
            insensitive_ancestors(&folder, super::super::directory_case_sensitive)
        })
        .unwrap();
        assert_eq!(grant, None);
        assert_eq!(
            ADAPTER.workspace_trust(&folder, &env, None).unwrap(),
            Trust::Declined
        );
    }
}

#[test]
fn a_folded_main_tree_entry_under_a_case_sensitive_directory_supplies_no_inherited_pin() {
    let Some(temp) = case_sensitive_root() else {
        return;
    };
    let root = temp.path().canonicalize().unwrap();
    let git = consent::registered(&root);
    let home = root.join("home");
    let key = codex_key(&git.repository);
    assert_ne!(consent::native_key(&git.repository).unwrap(), key);
    store_entry(&home, &key, "trusted");
    let env = Environment::at_home(&home);
    assert!(
        ADAPTER
            .store_lists_trusted(&git.repository, &env, None)
            .unwrap()
    );
    assert_eq!(
        ADAPTER
            .workspace_trust(&git.repository, &env, None)
            .unwrap(),
        Trust::Absent
    );
    let directory = root.join("session-test");
    fs::create_dir(&directory).unwrap();
    let inspected = std::rc::Rc::new(std::cell::Cell::new(false));
    let observed = inspected.clone();
    let main = git.repository.clone();
    consent::after_main_identified(move |path| {
        assert_eq!(path, main);
        observed.set(true);
    });
    let assessment = consent::prepare_at_home(&directory, &git.worktree, &home).unwrap();
    assert!(inspected.get());
    assert_eq!(assessment.state, "unverified");
    assert_eq!(assessment.source, None);
    assert_eq!(assessment.repository_root, None);
    // A start records the worktree assessment; no shared record may pin a source.
    for entry in fs::read_dir(root.join("workspace-consent")).unwrap() {
        let path = entry.unwrap().path();
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            let record: serde_json::Value =
                serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert!(record["source"].is_null());
            assert!(record.get("repository_root").is_none());
        }
    }
}

#[test]
fn the_store_screen_accepts_a_folded_key_after_its_parent_disappears() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let parent = home.join("Parent");
    let folder = parent.join("Missing");
    fs::create_dir_all(&folder).unwrap();
    let workspace = folder.canonicalize().unwrap();
    store_entry(&home, &codex_key(&workspace), "trusted");
    fs::remove_dir(&folder).unwrap();
    fs::remove_dir(&parent).unwrap();
    let env = Environment::at_home(&home);
    assert!(ADAPTER.store_lists_trusted(&workspace, &env, None).unwrap());
    assert_eq!(
        ADAPTER.workspace_trust(&workspace, &env, None).unwrap(),
        Trust::Absent
    );
}

// Codex writes the key of a share folder from its verbatim canonical path in ASCII lower case.
#[test]
fn codex_s_key_for_a_share_folder_declines_and_grants_only_through_the_flag_read() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let local = base.join("Repo");
    fs::create_dir(&local).unwrap();
    let Some(folder) = through_share(&local) else {
        return;
    };
    assert!(folder.to_str().unwrap().starts_with(r"\\?\UNC\"));
    let grants = insensitive_ancestors(&folder, super::super::directory_case_sensitive);
    verbatim_key_applies(&folder, &base, grants);
}

// dunce shortens a canonical drive path of at most 260 UTF-16 units whose names are all valid
// and none a DOS device name, and TAB then does not read a `\\?\c:\…` entry; one unit more and
// dunce keeps the verbatim path, which Codex writes in ASCII lower case.
#[test]
fn codex_s_verbatim_key_for_a_drive_path_applies_only_past_dunce_s_length_limit() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    // The folders below are made in `base`, so they inherit its case-insensitive names.
    if !insensitive_ancestors(&base.join("Repo"), super::super::directory_case_sensitive) {
        report(format_args!(
            "::warning::SKIP {} has a case-sensitive or unreadable directory",
            base.display()
        ));
        return;
    }
    let units = base.as_os_str().encode_wide().count() + r"\".len();
    // The folder in `base` whose canonical path is `length` units long, if a name fits.
    let folder = |length: usize| {
        let name = length.checked_sub(units).filter(|&name| name > 0)?;
        let folder = base.join(format!("R{}", "e".repeat(name - 1)));
        fs::create_dir(&folder).unwrap();
        let folder = folder.canonicalize().unwrap();
        assert_eq!(folder.as_os_str().encode_wide().count(), length);
        Some(folder)
    };
    // The pair tests the length limit alone, so `base` must be a drive path (dunce's first
    // condition) that TAB looks up in one spelling, which is one dunce shortens. Below such a
    // base, a name that is valid and no device name leaves the length as the one input that
    // differs between the two folders.
    let on_a_drive = matches!(
        base.components().next(),
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::VerbatimDisk(_))
    );
    let shortened = on_a_drive && codex_spellings(&consent::native_key(&base).unwrap()).len() == 1;
    match shortened.then(|| folder(260)).flatten() {
        Some(within) => {
            let key = within.to_str().unwrap().to_ascii_lowercase();
            for level in ["untrusted", "trusted"] {
                let home = base.join(level);
                store_entry(&home, &key, level);
                let env = Environment::at_home(&home);
                assert!(!ADAPTER.store_lists_trusted(&within, &env, None).unwrap());
                assert_eq!(
                    ADAPTER.workspace_trust(&within, &env, None).unwrap(),
                    Trust::Absent
                );
            }
            let past = folder(261).unwrap();
            verbatim_key_applies(&past, &base.join("past"), true);
        }
        None => report(format_args!(
            "::warning::SKIP the 260- and 261-unit folders: {} is not a drive path that dunce shortens, or leaves no room for a name",
            base.display()
        )),
    }
    // Below a parent that is itself past the limit, the flag read of the parent opens a path
    // longer than the limit.
    let mut deep = base.join("Repo");
    while deep.as_os_str().encode_wide().count() <= 300 {
        deep.push("Long-Folder-Name");
    }
    fs::create_dir_all(&deep).unwrap();
    verbatim_key_applies(&deep.canonicalize().unwrap(), &base.join("deep"), true);
}

// Codex's key for `folder`, its verbatim canonical path in ASCII lower case: a decline applies,
// the store-only screen lists a trusted entry, and the full lookup grants from it exactly where
// every directory down to the folder's parent reports case-insensitive names; `grants` says
// which way the full lookup must go. The stores are made under `homes`.
fn verbatim_key_applies(folder: &Path, homes: &Path, grants: bool) {
    let key = folder.to_str().unwrap().to_ascii_lowercase();
    let declined = homes.join("declined");
    store_entry(&declined, &key, "untrusted");
    assert_eq!(
        ADAPTER
            .workspace_trust(folder, &Environment::at_home(&declined), None)
            .unwrap(),
        Trust::Declined
    );
    let granted = homes.join("granted");
    store_entry(&granted, &key, "trusted");
    let env = Environment::at_home(&granted);
    assert!(ADAPTER.store_lists_trusted(folder, &env, None).unwrap());
    let root = folder.ancestors().last().unwrap();
    let parent = folder.parent().unwrap();
    let trust = ADAPTER.workspace_trust(folder, &env, None).unwrap();
    report(format_args!(
        "the case-sensitivity flags of {} and {} read {:?} and {:?}; the trusted entry gives {}",
        root.display(),
        parent.display(),
        super::super::directory_case_sensitive(root),
        super::super::directory_case_sensitive(parent),
        if matches!(trust, Trust::Trusted(_)) {
            "a grant"
        } else {
            "no grant"
        }
    ));
    if grants {
        let Trust::Trusted(evidence) = trust else {
            panic!("{trust:?}")
        };
        assert_eq!(
            evidence.key,
            consent::native_key(folder).unwrap().to_lowercase()
        );
    } else {
        assert_eq!(trust, Trust::Absent);
    }
}

// Codex's decline of a linked worktree on a share, in the verbatim spelling Codex writes, stops
// the inheritance of the consent that Codex's exact entry gives its main working tree.
#[test]
fn codex_s_decline_of_a_linked_worktree_on_a_share_stops_inheritance() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let local = base.join("Share");
    fs::create_dir(&local).unwrap();
    let git = consent::registered(&local);
    // Relative pointers, as `git worktree add --relative-paths` writes them, name the same
    // files when the trees are reached through the share.
    fs::write(
        git.worktree.join(".git"),
        "gitdir: ../repository/.git/worktrees/worktree\n",
    )
    .unwrap();
    fs::write(
        git.repository.join(".git/worktrees/worktree/gitdir"),
        "../../../../worktree/.git\n",
    )
    .unwrap();
    let Some(root) = through_share(&local) else {
        return;
    };
    let repository = root.join("repository");
    let worktree = root.join("worktree");
    // TAB's exact spelling of the main working tree has an upper-case letter, so its entry
    // grants without the flag read.
    let main = consent::native_key(&repository).unwrap();
    assert!(main.bytes().any(|b| b.is_ascii_uppercase()), "{main}");
    let declined = worktree.to_str().unwrap().to_ascii_lowercase();
    for decline in [false, true] {
        let state = base.join(if decline { "declines" } else { "inherits" });
        let home = state.join("home");
        let mut entries = vec![(main.as_str(), "trusted")];
        if decline {
            entries.push((declined.as_str(), "untrusted"));
        }
        store_entries(&home, &entries);
        let directory = state.join("session-test");
        fs::create_dir(&directory).unwrap();
        let assessment = consent::prepare_at_home(&directory, &worktree, &home).unwrap();
        if decline {
            assert_eq!(assessment.state, "unverified");
            assert_eq!(assessment.source, None);
            assert_eq!(assessment.repository_root, None);
        } else {
            assert_eq!(assessment.state, "verified");
            assert_eq!(
                assessment.source.map(|source| source.provider),
                Some("codex".into())
            );
            assert_eq!(
                assessment.repository_root,
                Some(consent::identity(&repository).unwrap())
            );
        }
    }
}
