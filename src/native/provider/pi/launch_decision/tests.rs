use super::*;
use std::fs;

#[test]
fn only_the_exact_record_is_evidence_and_nothing_at_its_path_is_an_error() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_unchecked(directory.path());
    let path = directory.path().join(LAUNCH_DECISION_FILE);
    assert!(!extension_installed(&store));
    record(&store).unwrap();
    assert!(extension_installed(&store));
    let written = fs::read(&path).unwrap();
    assert_eq!(
        String::from_utf8(written.clone()).unwrap(),
        "{\n  \"schema\": 1,\n  \"extension_schema\": 3\n}"
    );
    // Recording again changes nothing, not even the file's identity.
    let before = fs::metadata(&path).unwrap().modified().unwrap();
    record(&store).unwrap();
    assert_eq!(fs::read(&path).unwrap(), written);
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), before);

    let same_length_other_bytes = {
        let mut bytes = written.clone();
        let last_digit = bytes.iter().rposition(|byte| *byte == b'3').unwrap();
        bytes[last_digit] = b'2';
        bytes
    };
    for other in [
        Vec::new(),
        b"{}".to_vec(),
        b"{\"schema\":1,\"extension_schema\":3}".to_vec(),
        same_length_other_bytes,
        [written.as_slice(), b"\n"].concat(),
        vec![b' '; 64 * 1024 + 1],
    ] {
        fs::write(&path, &other).unwrap();
        assert!(!extension_installed(&store), "{} bytes", other.len());
    }
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(!extension_installed(&store));
    fs::remove_dir(&path).unwrap();
    #[cfg(unix)]
    {
        let target = directory.path().join("elsewhere");
        fs::write(&target, &written).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(!extension_installed(&store));
    }
}
