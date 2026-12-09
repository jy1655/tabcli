use super::{
    codex_spellings, dunce_keeps_verbatim, insensitive_ancestors, windows_entry,
    windows_override_key,
};
use std::io;
use std::path::Path;

fn projects(key: &str, level: &str) -> toml::Table {
    let entry = toml::Table::from_iter([("trust_level".into(), level.into())]);
    toml::Table::from_iter([(key.into(), entry.into())])
}

fn ambiguous(key: &str) -> String {
    format!(
        r"Codex's store holds several entries for {key} that differ only in letter case or in a verbatim \\?\ prefix"
    )
}

// A folder key of TAB's, and the key Codex writes for that folder where it keeps the verbatim
// canonical path: a share, and a drive path that dunce leaves verbatim (here for a DOS device
// name).
const VERBATIM: [(&str, &str); 2] = [
    (r"\\srv\shr\Repo", r"\\?\unc\srv\shr\repo"),
    (r"C:\Repo\CON", r"\\?\c:\repo\con"),
];

#[test]
fn several_ascii_case_matches_are_ambiguous_even_with_an_exact_key() {
    for level in ["trusted", "untrusted"] {
        let mut entries = projects("Repo", level);
        entries.extend(projects("repo", "untrusted"));
        let result = windows_entry(&entries, "Repo", || panic!("unexpected flag read"));
        assert_eq!(result.unwrap_err().to_string(), ambiguous("Repo"));
    }
}

#[test]
fn a_folder_is_also_looked_up_in_the_verbatim_spelling_codex_keeps() {
    assert_eq!(
        codex_spellings(r"\\srv\shr\Repo"),
        [r"\\srv\shr\Repo", r"\\?\UNC\srv\shr\Repo"]
    );
    assert_eq!(
        codex_spellings(r"C:\Repo\CON"),
        [r"C:\Repo\CON", r"\\?\C:\Repo\CON"]
    );
    for key in [r"C:\Repo", r"\\.\pipe\Repo", "Repo", "C:Repo", r"1:\CON"] {
        assert_eq!(codex_spellings(key), [key]);
    }
}

// dunce 1.0.5's `is_safe_to_strip_unc`, applied to `\\?\` followed by the key; a `cut` path is
// one that dunce shortens.
#[test]
fn dunce_s_rule_decides_which_drive_paths_keep_the_verbatim_spelling() {
    // `\\?\C:\` is 7 UTF-16 units, so a name of 253 units makes the verbatim path 260 long. A
    // character outside the Basic Multilingual Plane is 2 units.
    for (within, past) in [
        (
            format!(r"C:\{}", "a".repeat(253)),
            format!(r"C:\{}", "a".repeat(254)),
        ),
        (
            format!(r"C:\{}a", "\u{1f600}".repeat(126)),
            format!(r"C:\{}aa", "\u{1f600}".repeat(126)),
        ),
    ] {
        assert!(!dunce_keeps_verbatim(&within), "{within}");
        assert!(dunce_keeps_verbatim(&past), "{past}");
    }
    for kept in [
        r"C:\Repo\CON",
        r"C:\con\Repo",
        r"C:\Repo\nul.txt",
        r"C:\Repo\COM4 .txt",
        r"C:\Repo\con..txt",
        r"C:\Repo\Lpt9",
        r"C:\Repo\a.",
        r"C:\Repo\a ",
        r"C:\Repo\.",
        r"C:\Repo\..",
        r"C:\Repo\a<b",
        r"C:\Repo\a>b",
        r"C:\Repo\a:b",
        r#"C:\Repo\a"b"#,
        r"C:\Repo\a/b",
        r"C:\Repo\a|b",
        r"C:\Repo\a?b",
        r"C:\Repo\a*b",
    ] {
        assert!(dunce_keeps_verbatim(kept), "{kept}");
    }
    for control in '\0'..='\u{1f}' {
        let kept = format!(r"C:\Repo\a{control}b");
        assert!(dunce_keeps_verbatim(&kept), "{kept:?}");
    }
    for cut in [
        r"C:\",
        r"C:\Repo",
        r"C:\Repo\",
        r"C:\Repo\COM0",
        r"C:\Repo\COM77",
        r"C:\Repo\.CON",
        r"C:\Repo\not.CON",
        r"C:\Repo\@CON",
        r"C:\Repo\ CON",
        "C:\\Repo\\CON\u{3002}",
        r"C:\Repo\console",
        r"C:\Repo\ b",
        r"C:\Repo\a........a",
        "C:\\Repo\\a\u{7f}b",
    ] {
        assert!(!dunce_keeps_verbatim(cut), "{cut}");
    }
}

// For a drive path that dunce shortens, TAB does not read a `\\?\c:\…` entry, in either
// direction and next to an ordinary entry: Codex keys the folder as `c:\…`, and reads the
// verbatim spelling there only when it was started in that spelling.
#[test]
fn a_verbatim_key_for_a_drive_path_that_dunce_shortens_is_not_read() {
    let key = r"C:\Repo";
    for (stored, level) in [
        (r"\\?\C:\Repo", "trusted"),
        (r"\\?\c:\repo", "trusted"),
        (r"\\?\c:\repo", "untrusted"),
    ] {
        let entries = projects(stored, level);
        assert_eq!(
            windows_entry(&entries, key, || panic!("unexpected flag read")).unwrap(),
            None,
            "{stored} {level}"
        );
    }
    let declined = projects("\\\\?\\c:\\r\u{e9}po", "untrusted");
    assert_eq!(
        windows_entry(&declined, "C:\\R\u{c9}po", || panic!(
            "unexpected flag read"
        ))
        .unwrap(),
        None
    );
    let mut entries = projects(r"c:\repo", "trusted");
    entries.extend(projects(r"\\?\c:\repo", "untrusted"));
    assert_eq!(
        windows_entry(&entries, key, || true).unwrap(),
        entries.get(r"c:\repo")
    );
}

#[test]
fn codex_s_verbatim_key_declines_and_grants_only_through_the_flag_read() {
    for (key, stored) in VERBATIM {
        let declined = projects(stored, "untrusted");
        assert_eq!(
            windows_entry(&declined, key, || panic!("unexpected flag read")).unwrap(),
            declined.get(stored)
        );
        let granted = projects(stored, "trusted");
        for insensitive in [true, false] {
            let mut read = false;
            let entry = windows_entry(&granted, key, || {
                read = true;
                insensitive
            })
            .unwrap();
            assert!(read, "{stored}");
            assert_eq!(entry, insensitive.then(|| &granted[stored]), "{stored}");
        }
    }
}

// The verbatim spelling decides as the folder's own spelling does: exactly, and with an ASCII
// upper-case letter in the folder's spelling, without the flag read; Codex's lower-case `unc`
// is another spelling.
#[test]
fn an_exact_verbatim_spelling_decides_as_the_folders_own_spelling_does() {
    for (exact, key) in [
        (r"\\?\UNC\srv\shr\Repo", r"\\srv\shr\Repo"),
        (r"\\?\C:\Repo\CON", r"C:\Repo\CON"),
    ] {
        let entries = projects(exact, "trusted");
        assert_eq!(
            windows_entry(&entries, key, || panic!("unexpected flag read")).unwrap(),
            entries.get(exact)
        );
    }
    for (stored, key) in [
        (r"\\?\unc\srv\shr\Repo", r"\\srv\shr\Repo"),
        (r"\\?\UNC\srv\shr\repo", r"\\srv\shr\repo"),
    ] {
        let entries = projects(stored, "trusted");
        assert_eq!(
            windows_entry(&entries, key, || false).unwrap(),
            None,
            "{stored}"
        );
        assert_eq!(
            windows_entry(&entries, key, || true).unwrap(),
            entries.get(stored),
            "{stored}"
        );
    }
}

#[test]
fn one_entry_in_each_spelling_is_ambiguous() {
    for (key, stored) in VERBATIM {
        for level in ["trusted", "untrusted"] {
            let mut entries = projects(&key.to_ascii_lowercase(), level);
            entries.extend(projects(stored, "untrusted"));
            let result = windows_entry(&entries, key, || panic!("unexpected flag read"));
            assert_eq!(result.unwrap_err().to_string(), ambiguous(key));
        }
    }
}

#[test]
fn a_unicode_lowercase_decline_applies_in_the_verbatim_spelling() {
    for (stored, judged) in [
        ("\\\\?\\unc\\srv\\shr\\r\u{e9}po", "\\\\srv\\shr\\R\u{c9}po"),
        ("\\\\?\\c:\\r\u{e9}po\\con", "C:\\R\u{c9}po\\CON"),
    ] {
        for level in ["untrusted", "trusted"] {
            let entries = projects(stored, level);
            let selected =
                windows_entry(&entries, judged, || panic!("unexpected flag read")).unwrap();
            assert_eq!(
                selected,
                (level == "untrusted").then(|| &entries[stored]),
                "{stored} {level}"
            );
        }
    }
}

#[test]
fn an_exact_trusted_spelling_with_an_upper_case_letter_decides_without_a_flag_read() {
    let entries = projects("Repo", "trusted");
    assert_eq!(
        windows_entry(&entries, "Repo", || panic!("unexpected flag read")).unwrap(),
        entries.get("Repo")
    );
}

// Codex folds ASCII letters only, so a key with no ASCII upper-case letter is the spelling
// Codex writes for every folder that differs from it in ASCII case.
#[test]
fn an_exact_trusted_spelling_without_an_ascii_upper_case_letter_requires_the_flag_read() {
    for key in [r"\\srv\shr\repo", "\\\\srv\\shr\\r\u{c9}po"] {
        let entries = projects(key, "trusted");
        for insensitive in [true, false] {
            let mut read = false;
            let entry = windows_entry(&entries, key, || {
                read = true;
                insensitive
            })
            .unwrap();
            assert!(read, "{key}");
            assert_eq!(entry, insensitive.then(|| &entries[key]), "{key}");
        }
        let declined = projects(key, "untrusted");
        assert_eq!(
            windows_entry(&declined, key, || panic!("unexpected flag read")).unwrap(),
            declined.get(key)
        );
    }
}

#[test]
fn another_trusted_spelling_requires_readable_insensitive_ancestors() {
    let entries = projects("repo", "trusted");
    let root = Path::new(if cfg!(windows) { r"C:\" } else { "/" });
    let upper = root.join("ROOT");
    let branch = upper.join("Branch");
    let folder = branch.join("Repo");
    for (flag, accepted) in [
        (Ok(false), true),
        (Ok(true), false),
        (Err(io::ErrorKind::PermissionDenied), false),
    ] {
        let mut visited = Vec::new();
        let entry = windows_entry(&entries, "Repo", || {
            insensitive_ancestors(&folder, |ancestor| {
                visited.push(ancestor.to_path_buf());
                if ancestor == upper {
                    flag.map_err(io::Error::from)
                } else {
                    Ok(false)
                }
            })
        })
        .unwrap();
        assert_eq!(entry, accepted.then(|| &entries["repo"]));
        let mut expected = vec![root, upper.as_path()];
        if accepted {
            expected.push(branch.as_path());
        }
        assert_eq!(visited, expected);
    }
}

#[test]
fn a_unique_decline_decides_without_a_flag_read() {
    let entries = projects("repo", "untrusted");
    assert_eq!(
        windows_entry(&entries, "Repo", || panic!("unexpected flag read")).unwrap(),
        entries.get("repo")
    );
}

#[test]
fn non_ascii_case_is_part_of_the_store_key() {
    let entries = projects("r\u{c9}po", "trusted");
    assert_eq!(
        windows_entry(&entries, "r\u{e9}po", || panic!("unexpected flag read")).unwrap(),
        None
    );
}

#[test]
fn unicode_lowercase_matches_supply_only_declines() {
    let stored = "C:\\r\u{e9}po";
    let judged = "C:\\R\u{c9}po";
    for level in ["untrusted", "trusted"] {
        let entries = projects(stored, level);
        let selected = windows_entry(&entries, judged, || panic!("unexpected flag read")).unwrap();
        assert_eq!(
            selected,
            (level == "untrusted").then(|| &entries[stored]),
            "{level}"
        );
    }
}

#[test]
fn any_unicode_lowercase_decline_applies_only_without_an_ascii_match() {
    let judged = "C:\\R\u{c9}po";
    let declined = "c:\\r\u{e9}po";
    let mut entries = projects("C:\\r\u{e9}po", "trusted");
    entries.extend(projects(declined, "untrusted"));
    assert_eq!(
        windows_entry(&entries, judged, || panic!("unexpected flag read")).unwrap(),
        entries.get(declined)
    );
    entries.extend(projects(judged, "trusted"));
    assert_eq!(
        windows_entry(&entries, judged, || panic!("unexpected flag read")).unwrap(),
        entries.get(judged)
    );
}

#[test]
fn windows_override_folds_ascii_letters_only() {
    assert_eq!(windows_override_key(r"C:\Repo"), r"c:\repo");
    assert_eq!(windows_override_key("C:\\R\u{c9}PO"), "c:\\r\u{c9}po");
}

#[cfg(windows)]
mod windows;
