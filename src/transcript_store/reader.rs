#[cfg(unix)]
use super::{private_file, validate_entry, Record, TranscriptEntry, SCHEMA_VERSION};
use super::{TranscriptError, TranscriptRef};
#[cfg(unix)]
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

// At most six JSON escape bytes per content byte, plus bounded IDs and framing.
#[cfg(unix)]
const MAX_LINE_BYTES: u64 = (super::MAX_CONTENT_BYTES * 6 + 1024) as u64;

pub struct TranscriptReader;

impl TranscriptReader {
    /// Check the file structure and one referenced record without exporting text.
    pub fn verify(
        root: impl AsRef<Path>,
        workspace: impl AsRef<Path>,
        expected_session: &str,
        reference: &TranscriptRef,
    ) -> Result<(), TranscriptError> {
        if !super::valid_id(expected_session)
            || expected_session != reference.session_id
            || reference.sequence == 0
        {
            return Err(TranscriptError::InvalidRecord);
        }
        verify_file(root.as_ref(), workspace.as_ref(), reference)
    }
}

#[cfg(not(unix))]
fn verify_file(_: &Path, _: &Path, _: &TranscriptRef) -> Result<(), TranscriptError> {
    Err(TranscriptError::Unsupported)
}

#[cfg(unix)]
fn verify_file(
    root: &Path,
    workspace: &Path,
    reference: &TranscriptRef,
) -> Result<(), TranscriptError> {
    use std::os::unix::fs::MetadataExt;

    let open = || private_file::open_read(root, workspace, &reference.session_id);
    let (file, file_id) = open()?;
    let before = file
        .metadata()
        .map_err(|_| TranscriptError::InvalidRecord)?;
    if reference.file_id != file_id
        || before.len() > super::writer::MAX_FILE_BYTES
        || before.len() == 0
    {
        return Err(TranscriptError::InvalidRecord);
    }
    let mut input = BufReader::new((&file).take(before.len()));
    let mut sequence = 0_u64;
    let mut found = false;
    let mut line = Vec::with_capacity(4096);
    loop {
        line.clear();
        input
            .by_ref()
            .take(MAX_LINE_BYTES)
            .read_until(b'\n', &mut line)
            .map_err(|_| TranscriptError::InvalidRecord)?;
        if line.is_empty() {
            break;
        }
        if line.last() != Some(&b'\n') {
            return Err(TranscriptError::InvalidRecord);
        }
        let record: ObjectOnly<Record<String, ObjectOnly<TranscriptEntry>>> =
            serde_json::from_slice(&line).map_err(|_| TranscriptError::InvalidRecord)?;
        let record = record.0;
        sequence = sequence
            .checked_add(1)
            .ok_or(TranscriptError::InvalidRecord)?;
        if record.schema_version != SCHEMA_VERSION
            || record.session_id != reference.session_id
            || record.sequence != sequence
        {
            return Err(TranscriptError::InvalidRecord);
        }
        let entry = record.entry.0;
        validate_entry(&entry).map_err(|_| TranscriptError::InvalidRecord)?;
        if sequence == reference.sequence {
            let digest: [u8; 32] = Sha256::digest(&line).into();
            if digest != reference.record_sha256
                || entry.message_id != reference.message_id
                || entry.model_call_id != reference.model_call_id
                || entry.kind != reference.kind
            {
                return Err(TranscriptError::InvalidRecord);
            }
            found = true;
        }
    }
    // Recheck the pinned descriptor and also resolve the name afresh to detect replacement.
    let (_, current_id) = open()?;
    let after = file
        .metadata()
        .map_err(|_| TranscriptError::InvalidRecord)?;
    if !found
        || input.get_ref().limit() != 0
        || current_id != file_id
        || after.len() != before.len()
        || after.mtime() != before.mtime()
        || after.mtime_nsec() != before.mtime_nsec()
        || after.ctime() != before.ctime()
        || after.ctime_nsec() != before.ctime_nsec()
        || after.mode() != before.mode()
        || after.nlink() != 1
    {
        return Err(TranscriptError::InvalidRecord);
    }
    Ok(())
}

// Require named fields while retaining duplicate-key checks on both structs.
#[cfg(unix)]
struct ObjectOnly<T>(T);

#[cfg(unix)]
impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for ObjectOnly<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(std::marker::PhantomData<T>);
        impl<'de, T: serde::Deserialize<'de>> serde::de::Visitor<'de> for ObjectVisitor<T> {
            type Value = ObjectOnly<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(ObjectOnly)
            }
        }
        deserializer.deserialize_map(ObjectVisitor(std::marker::PhantomData))
    }
}
