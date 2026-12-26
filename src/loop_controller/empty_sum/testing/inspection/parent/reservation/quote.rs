use crate::model_economics::reservation::CallReservation;
use crate::recovery_input::decode_strict;
use crate::workspace_read::read_single_link_regular_bounded;
use std::path::Path;

// The caller checks the decoded quote against the remaining budget.
pub(super) fn read(path: &Path) -> Option<CallReservation> {
    if !path.is_absolute() {
        return None;
    }
    let bytes = read_single_link_regular_bounded(path, 4 * 1024).ok()?;
    decode_strict(&bytes).ok()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};
    use tempfile::NamedTempFile;

    const QUOTE: &str = r#"{
        "identity":{"provider_id":"relay","endpoint_id":"foreground:fixture","model_id":"fixture"},
        "price_revision":"quote-1","max_input_tokens":400,"max_output_tokens":100,
        "input_nusd_per_token":2,"output_nusd_per_token":4,
        "cache_read_nusd_per_token":1,"cache_write_nusd_per_token":3,"max_cost_nusd":1600
    }"#;

    #[test]
    fn reads_the_complete_quote_through_four_kib_only() {
        let file = NamedTempFile::new().unwrap();
        let expected: CallReservation = serde_json::from_str(QUOTE).unwrap();
        let mut bytes = QUOTE.as_bytes().to_vec();
        bytes.resize(4096, b' ');
        fs::write(file.path(), &bytes).unwrap();
        assert_eq!(read(file.path()), Some(expected));
        bytes.push(b' ');
        fs::write(file.path(), &bytes).unwrap();
        assert!(read(file.path()).is_none());
        assert_eq!(fs::read(file.path()).unwrap(), bytes);
    }

    #[test]
    fn rejects_duplicate_unknown_and_malformed_data() {
        let file = NamedTempFile::new().unwrap();
        fs::write(file.path(), QUOTE).unwrap();
        assert!(read(file.path()).is_some());
        let prefix = QUOTE.strip_suffix('}').unwrap();
        for invalid in [
            format!(r#"{prefix},"max_cost_nusd":1600}}"#),
            format!(r#"{prefix},"extra":true}}"#),
            format!("{QUOTE} {{}}"),
            prefix.to_owned(),
        ] {
            fs::write(file.path(), invalid).unwrap();
            assert!(read(file.path()).is_none());
        }
    }

    #[test]
    fn rejects_relative_missing_directory_and_linked_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = NamedTempFile::new_in(root).unwrap();
        fs::write(file.path(), QUOTE).unwrap();
        assert!(read(file.path()).is_some());
        assert!(read(file.path().file_name().unwrap().as_ref()).is_none());
        let missing = root.join("missing");
        assert!(read(&missing).is_none());
        assert!(!missing.exists());
        assert!(read(root).is_none());

        let link = root.join("link");
        symlink(file.path(), &link).unwrap();
        assert!(read(&link).is_none());
        let alias = root.join("alias");
        symlink(root, &alias).unwrap();
        assert!(read(&alias.join(file.path().file_name().unwrap())).is_none());
        let hard = root.join("hard");
        fs::hard_link(file.path(), &hard).unwrap();
        assert!(read(&hard).is_none());
        assert!(read(file.path()).is_none());
        assert_eq!(fs::read_to_string(file.path()).unwrap(), QUOTE);
    }
}
