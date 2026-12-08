/// Archive writer and reader for `.tar.gz` backup bundles.
///
/// The writer accumulates files in a temporary directory, computes SHA-256
/// checksums, embeds them in the manifest, then packages everything into a
/// single compressed tarball. The reader extracts the tarball, validates the
/// manifest, and provides streaming access to each NDJSON data file.
use crate::checksum;
use crate::manifest::BackupManifest;
use crate::ndjson::{NdjsonReader, NdjsonWriter};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::de::DeserializeOwned;
use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};

/// Builds a backup archive in a temporary directory, then packages it as
/// `tar.gz`.
pub struct ArchiveWriter {
    /// The final output path for the `.tar.gz` file.
    output_path: PathBuf,
    /// Temporary directory where files are staged before tarballing.
    temp_dir: tempfile::TempDir,
    /// Filenames of NDJSON data files created so far (relative to temp_dir).
    data_files: Vec<String>,
}

impl ArchiveWriter {
    /// Create a new writer that will produce the archive at `output_path`.
    pub fn new(output_path: &Path) -> anyhow::Result<Self> {
        let temp_dir = tempfile::tempdir()?;
        Ok(Self {
            output_path: output_path.to_path_buf(),
            temp_dir,
            data_files: Vec::new(),
        })
    }

    /// Write the manifest as `manifest.json` in the staging directory.
    pub fn add_manifest(&mut self, manifest: &BackupManifest) -> anyhow::Result<()> {
        let manifest_path = self.temp_dir.path().join("manifest.json");
        let file = File::create(&manifest_path)?;
        serde_json::to_writer_pretty(BufWriter::new(file), manifest)?;
        Ok(())
    }

    /// Create a new NDJSON data file inside the staging directory and return
    /// a streaming writer for it. The caller writes records and then drops
    /// (or calls `finish()` on) the writer.
    pub fn create_ndjson_writer(&mut self, filename: &str) -> anyhow::Result<NdjsonWriter<File>> {
        let file_path = self.temp_dir.path().join(filename);
        let file = File::create(file_path)?;
        self.data_files.push(filename.to_string());
        Ok(NdjsonWriter::new(file))
    }

    /// Compute checksums for every data file, update the manifest, and
    /// produce the final `.tar.gz` archive. Returns the path to the archive.
    pub fn finalize(self) -> anyhow::Result<PathBuf> {
        self.finalize_inner(None)
    }

    /// [`ArchiveWriter::finalize`], signing the manifest with `key` (see
    /// [`BackupManifest::sign`]) once the checksums are in it.
    ///
    /// # Errors
    /// An empty key, or an I/O failure.
    pub fn finalize_signed(self, key: &[u8]) -> anyhow::Result<PathBuf> {
        self.finalize_inner(Some(key))
    }

    fn finalize_inner(self, key: Option<&[u8]>) -> anyhow::Result<PathBuf> {
        // 1. Compute checksums for all data files.
        let mut checksums = std::collections::HashMap::new();
        for filename in &self.data_files {
            let path = self.temp_dir.path().join(filename);
            if path.exists() {
                let hash = checksum::compute_file_sha256(&path)?;
                checksums.insert(filename.clone(), hash);
            }
        }

        // 2. Write the checksums file.
        let checksums_path = self.temp_dir.path().join("SHA256SUMS");
        checksum::write_checksums_file(&checksums_path, &checksums)?;

        // 3. Re-read the existing manifest, patch in checksums, and re-write.
        let manifest_path = self.temp_dir.path().join("manifest.json");
        anyhow::ensure!(
            key.is_none() || manifest_path.exists(),
            "a signed archive needs a manifest"
        );
        if manifest_path.exists() {
            let raw = std::fs::read_to_string(&manifest_path)?;
            let mut manifest: BackupManifest = serde_json::from_str(&raw)?;
            manifest.file_checksums = checksums;
            if let Some(key) = key {
                manifest.sign(key)?;
            }
            let file = File::create(&manifest_path)?;
            serde_json::to_writer_pretty(BufWriter::new(file), &manifest)?;
        }

        // 4. Package everything into a tar.gz.
        let archive_file = File::create(&self.output_path)?;
        let encoder = GzEncoder::new(BufWriter::new(archive_file), Compression::default());
        let mut tar_builder = tar::Builder::new(encoder);

        // Walk the temp directory and add every file.
        for entry in std::fs::read_dir(self.temp_dir.path())? {
            let entry = entry?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            tar_builder.append_path_with_name(entry.path(), name_str.as_ref())?;
        }

        tar_builder.into_inner()?.finish()?;
        Ok(self.output_path.clone())
    }
}

/// The manifest member of every archive.
pub const MANIFEST_FILE: &str = "manifest.json";
/// The checksum list member of every archive.
pub const CHECKSUMS_FILE: &str = "SHA256SUMS";
/// The data files an archive may carry; any other member is refused.
pub const DATA_FILES: [&str; 7] = [
    "memories.ndjson",
    "knowledge.ndjson",
    "org_units.ndjson",
    "policies.ndjson",
    "role_assignments.ndjson",
    "governance_events.ndjson",
    "vector_memories.ndjson",
];

/// Default of [`ArchiveLimits::max_members`].
pub const DEFAULT_MAX_MEMBERS: usize = 16;
/// Default of [`ArchiveLimits::max_member_bytes`]: 2 GiB.
pub const DEFAULT_MAX_MEMBER_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Default of [`ArchiveLimits::max_total_bytes`]: 4 GiB.
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Caps on what reading an archive may unpack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveLimits {
    /// Most members (`AETERNA_BACKUP_MAX_ARCHIVE_MEMBERS`).
    pub max_members: usize,
    /// Largest uncompressed member (`AETERNA_BACKUP_MAX_MEMBER_BYTES`).
    pub max_member_bytes: u64,
    /// Largest uncompressed total (`AETERNA_BACKUP_MAX_UNCOMPRESSED_BYTES`).
    pub max_total_bytes: u64,
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        Self {
            max_members: DEFAULT_MAX_MEMBERS,
            max_member_bytes: DEFAULT_MAX_MEMBER_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        }
    }
}

impl ArchiveLimits {
    /// The limits from the environment, each falling back to its default
    /// when unset, empty, zero or not a number.
    #[must_use]
    pub fn from_env() -> Self {
        fn var(name: &str) -> Option<u64> {
            std::env::var(name)
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|v| *v > 0)
        }
        let d = Self::default();
        Self {
            max_members: var("AETERNA_BACKUP_MAX_ARCHIVE_MEMBERS")
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(d.max_members),
            max_member_bytes: var("AETERNA_BACKUP_MAX_MEMBER_BYTES").unwrap_or(d.max_member_bytes),
            max_total_bytes: var("AETERNA_BACKUP_MAX_UNCOMPRESSED_BYTES")
                .unwrap_or(d.max_total_bytes),
        }
    }
}

/// Reads and validates a `.tar.gz` backup archive.
///
/// Opening it unpacks only regular-file members named [`MANIFEST_FILE`],
/// [`CHECKSUMS_FILE`] or one of [`DATA_FILES`], each at most once and
/// within [`ArchiveLimits`]; anything else (links, devices, directories,
/// paths with a directory, `..` or a leading `/`) fails the whole archive.
/// Every data file must then be listed in the manifest with a matching
/// SHA-256, so nothing is read from an archive before all of it checked.
#[derive(Debug)]
pub struct ArchiveReader {
    /// Temporary directory holding the extracted archive contents.
    _temp_dir: tempfile::TempDir,
    /// Path to the extracted directory.
    extract_dir: PathBuf,
    /// The parsed manifest from the archive.
    manifest: BackupManifest,
}

impl ArchiveReader {
    /// [`ArchiveReader::open_with`] with the limits of the environment.
    ///
    /// # Errors
    /// See [`ArchiveReader::open_with`].
    pub fn open(archive_path: &Path) -> anyhow::Result<Self> {
        Self::open_with(archive_path, ArchiveLimits::from_env())
    }

    /// Unpack and verify the archive at `archive_path` (blocking I/O: call
    /// it off the async runtime).
    ///
    /// # Errors
    /// A member that is not an expected regular file, a limit exceeded, a
    /// missing or unparseable manifest, or a data file whose checksum is
    /// missing from the manifest or does not match.
    pub fn open_with(archive_path: &Path, limits: ArchiveLimits) -> anyhow::Result<Self> {
        let temp_dir = tempfile::tempdir()?;
        let extract_dir = temp_dir.path().to_path_buf();
        let present = unpack_checked(archive_path, &extract_dir, limits)?;

        let manifest_path = extract_dir.join(MANIFEST_FILE);
        if !present.contains(MANIFEST_FILE) {
            anyhow::bail!("Archive does not contain {MANIFEST_FILE}");
        }
        let manifest_raw = std::fs::read_to_string(&manifest_path)?;
        let manifest: BackupManifest = serde_json::from_str(&manifest_raw)?;

        // Every data file is covered by a checksum and every checksum names
        // a data file that is present and matches.
        for name in &present {
            if name != MANIFEST_FILE
                && name != CHECKSUMS_FILE
                && !manifest.file_checksums.contains_key(name)
            {
                anyhow::bail!("data file {name} has no checksum in the manifest");
            }
        }
        for name in manifest.file_checksums.keys() {
            anyhow::ensure!(
                DATA_FILES.contains(&name.as_str()),
                "the manifest lists an unexpected file {name:?}"
            );
        }
        let mismatches = checksum::verify_checksums(&extract_dir, &manifest.file_checksums)?;
        if let Some(m) = mismatches.first() {
            anyhow::bail!(
                "checksum mismatch for {}: expected={} actual={} ({} file(s) differ)",
                m.filename,
                m.expected,
                m.actual,
                mismatches.len()
            );
        }

        Ok(Self {
            _temp_dir: temp_dir,
            extract_dir,
            manifest,
        })
    }

    /// Return a reference to the parsed manifest.
    pub fn manifest(&self) -> &BackupManifest {
        &self.manifest
    }

    /// Verify all file checksums declared in the manifest against the
    /// extracted files on disk ([`ArchiveReader::open`] already did, and
    /// failed on any mismatch).
    pub fn validate_checksums(&self) -> anyhow::Result<Vec<checksum::ChecksumMismatch>> {
        checksum::verify_checksums(&self.extract_dir, &self.manifest.file_checksums)
    }

    /// The extracted path of data file `filename`, if the archive has it.
    #[must_use]
    pub fn data_file(&self, filename: &str) -> Option<PathBuf> {
        if !DATA_FILES.contains(&filename) {
            return None;
        }
        let path = self.extract_dir.join(filename);
        path.is_file().then_some(path)
    }

    /// Open one of the NDJSON data files inside the archive for streaming
    /// typed deserialization.
    pub fn open_ndjson<T: DeserializeOwned>(
        &self,
        filename: &str,
    ) -> anyhow::Result<NdjsonReader<BufReader<File>>> {
        let Some(path) = self.data_file(filename) else {
            anyhow::bail!("Data file not found in archive: {filename}");
        };
        let file = File::open(path)?;
        Ok(NdjsonReader::new(BufReader::new(file)))
    }
}

/// Unpack the expected members of `archive_path` into `dir` (see
/// [`ArchiveReader`]); returns their names.
fn unpack_checked(
    archive_path: &Path,
    dir: &Path,
    limits: ArchiveLimits,
) -> anyhow::Result<std::collections::BTreeSet<String>> {
    use std::io::{Read, Write};
    let file = File::open(archive_path)?;
    let decoder = GzDecoder::new(BufReader::new(file));
    let mut archive = tar::Archive::new(decoder);
    let mut names = std::collections::BTreeSet::new();
    let mut total = 0u64;
    for entry in archive.entries()? {
        let mut entry = entry?;
        anyhow::ensure!(
            names.len() < limits.max_members,
            "the archive has more than {} members",
            limits.max_members
        );
        let kind = entry.header().entry_type();
        let raw = entry.path_bytes().into_owned();
        let name = String::from_utf8(raw)
            .map_err(|_| anyhow::anyhow!("an archive member name is not UTF-8"))?;
        anyhow::ensure!(
            kind == tar::EntryType::Regular || kind == tar::EntryType::Continuous,
            "archive member {name:?} is not a regular file ({kind:?})"
        );
        anyhow::ensure!(
            name == MANIFEST_FILE || name == CHECKSUMS_FILE || DATA_FILES.contains(&name.as_str()),
            "unexpected archive member {name:?}"
        );
        anyhow::ensure!(
            names.insert(name.clone()),
            "archive member {name:?} appears twice"
        );
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(&name))?;
        let mut limited = (&mut entry).take(limits.max_member_bytes.saturating_add(1));
        let mut buf = [0u8; 64 * 1024];
        let mut written = 0u64;
        loop {
            let n = limited.read(&mut buf)?;
            if n == 0 {
                break;
            }
            written += n as u64;
            total += n as u64;
            anyhow::ensure!(
                written <= limits.max_member_bytes,
                "archive member {name:?} exceeds {} bytes",
                limits.max_member_bytes
            );
            anyhow::ensure!(
                total <= limits.max_total_bytes,
                "the archive exceeds {} uncompressed bytes",
                limits.max_total_bytes
            );
            out.write_all(&buf[..n])?;
        }
        out.flush()?;
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{EntityCounts, ExportScope};
    use serde::{Deserialize, Serialize};

    #[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
    struct Row {
        id: u64,
        text: String,
    }

    fn make_manifest() -> BackupManifest {
        BackupManifest::new("test-node".into(), ExportScope::FullInstance)
    }

    #[test]
    fn full_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("backup.tar.gz");

        // ---- Write ----
        let mut writer = ArchiveWriter::new(&archive_path).unwrap();

        let mut manifest = make_manifest();
        manifest.entity_counts = EntityCounts {
            memories: 3,
            ..Default::default()
        };

        // Write data file first
        {
            let mut ndjson = writer.create_ndjson_writer("memories.ndjson").unwrap();
            for i in 0..3 {
                ndjson
                    .write_record(&Row {
                        id: i,
                        text: format!("mem-{i}"),
                    })
                    .unwrap();
            }
            ndjson.finish().unwrap();
        }

        writer.add_manifest(&manifest).unwrap();
        let result_path = writer.finalize().unwrap();
        assert!(result_path.exists());

        // ---- Read ----
        let reader = ArchiveReader::open(&result_path).unwrap();
        let m = reader.manifest();
        assert_eq!(m.schema_version, "1.0.0");
        assert_eq!(m.entity_counts.memories, 3);

        // Checksum verification
        let mismatches = reader.validate_checksums().unwrap();
        assert!(
            mismatches.is_empty(),
            "unexpected mismatches: {mismatches:?}"
        );

        // Read back NDJSON data
        let ndjson_reader = reader.open_ndjson::<Row>("memories.ndjson").unwrap();
        let rows: Vec<Row> = ndjson_reader
            .map(|r| {
                let val = r.unwrap();
                serde_json::from_value(val).unwrap()
            })
            .collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].id, 0);
        assert_eq!(rows[2].text, "mem-2");
    }

    #[test]
    fn missing_manifest_fails() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("bad.tar.gz");

        // Create an empty tar.gz
        let file = File::create(&archive_path).unwrap();
        let encoder = GzEncoder::new(BufWriter::new(file), Compression::default());
        let builder = tar::Builder::new(encoder);
        builder.into_inner().unwrap().finish().unwrap();

        let result = ArchiveReader::open(&archive_path);
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("manifest.json"), "got: {err_msg}");
    }

    #[test]
    fn open_missing_ndjson_fails() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("backup.tar.gz");

        let mut writer = ArchiveWriter::new(&archive_path).unwrap();
        writer.add_manifest(&make_manifest()).unwrap();
        writer.finalize().unwrap();

        let reader = ArchiveReader::open(&archive_path).unwrap();
        let result = reader.open_ndjson::<serde_json::Value>("nonexistent.ndjson");
        assert!(result.is_err());
    }

    #[test]
    fn checksums_embedded_in_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("backup.tar.gz");

        let mut writer = ArchiveWriter::new(&archive_path).unwrap();
        {
            let mut ndjson = writer.create_ndjson_writer("knowledge.ndjson").unwrap();
            ndjson.write_record(&serde_json::json!({"x": 1})).unwrap();
            ndjson.finish().unwrap();
        }
        writer.add_manifest(&make_manifest()).unwrap();
        writer.finalize().unwrap();

        let reader = ArchiveReader::open(&archive_path).unwrap();
        assert!(
            reader
                .manifest()
                .file_checksums
                .contains_key("knowledge.ndjson"),
            "checksums should include knowledge.ndjson"
        );
    }

    #[test]
    fn multiple_data_files() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("backup.tar.gz");

        let mut writer = ArchiveWriter::new(&archive_path).unwrap();

        for name in &["memories.ndjson", "knowledge.ndjson", "policies.ndjson"] {
            let mut ndjson = writer.create_ndjson_writer(name).unwrap();
            ndjson
                .write_record(&serde_json::json!({"file": name}))
                .unwrap();
            ndjson.finish().unwrap();
        }

        writer.add_manifest(&make_manifest()).unwrap();
        writer.finalize().unwrap();

        let reader = ArchiveReader::open(&archive_path).unwrap();
        assert_eq!(reader.manifest().file_checksums.len(), 3);
        let mismatches = reader.validate_checksums().unwrap();
        assert!(mismatches.is_empty());
    }

    /// A hand-made `.tar.gz` with the given members.
    fn hostile(
        dir: &Path,
        build: impl FnOnce(&mut tar::Builder<GzEncoder<BufWriter<File>>>),
    ) -> PathBuf {
        let path = dir.join("hostile.tar.gz");
        let file = File::create(&path).unwrap();
        let mut builder =
            tar::Builder::new(GzEncoder::new(BufWriter::new(file), Compression::default()));
        build(&mut builder);
        builder.into_inner().unwrap().finish().unwrap();
        path
    }

    fn regular(builder: &mut tar::Builder<GzEncoder<BufWriter<File>>>, name: &str, data: &[u8]) {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(0o644);
        // `append_data` refuses unsafe names; write the raw name instead.
        let bytes = name.as_bytes();
        header.as_old_mut().name[..bytes.len()].copy_from_slice(bytes);
        header.set_cksum();
        builder.append(&header, data).unwrap();
    }

    fn manifest_with(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut m = make_manifest();
        for (name, data) in files {
            m.file_checksums.insert(
                (*name).to_string(),
                checksum::compute_sha256(std::io::Cursor::new(data)).unwrap(),
            );
        }
        serde_json::to_vec(&m).unwrap()
    }

    fn open_err(path: &Path, limits: ArchiveLimits) -> String {
        ArchiveReader::open_with(path, limits)
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn links_devices_and_directories_are_refused() {
        for kind in [
            tar::EntryType::Symlink,
            tar::EntryType::Link,
            tar::EntryType::Char,
            tar::EntryType::Block,
            tar::EntryType::Fifo,
            tar::EntryType::Directory,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = hostile(dir.path(), |b| {
                regular(b, MANIFEST_FILE, &manifest_with(&[]));
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(kind);
                header.set_size(0);
                header.set_mode(0o644);
                b.append_link(&mut header, "knowledge.ndjson", "/etc/passwd")
                    .unwrap();
            });
            let err = open_err(&path, ArchiveLimits::default());
            assert!(err.contains("not a regular file"), "{kind:?}: {err}");
        }
    }

    #[test]
    fn only_the_expected_names_are_accepted() {
        for name in [
            "/memories.ndjson",
            "../memories.ndjson",
            "sub/memories.ndjson",
            "./memories.ndjson",
            "notes.txt",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = hostile(dir.path(), |b| {
                regular(b, MANIFEST_FILE, &manifest_with(&[]));
                regular(b, name, b"{}\n");
            });
            let err = open_err(&path, ArchiveLimits::default());
            assert!(err.contains("unexpected archive member"), "{name}: {err}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = hostile(dir.path(), |b| {
            regular(b, MANIFEST_FILE, &manifest_with(&[]));
            regular(b, MANIFEST_FILE, &manifest_with(&[]));
        });
        assert!(open_err(&path, ArchiveLimits::default()).contains("twice"));
    }

    #[test]
    fn member_size_total_size_and_count_are_capped() {
        let data = vec![b'x'; 1000];
        let dir = tempfile::tempdir().unwrap();
        let path = hostile(dir.path(), |b| {
            regular(
                b,
                MANIFEST_FILE,
                &manifest_with(&[("memories.ndjson", &data)]),
            );
            regular(b, "memories.ndjson", &data);
        });
        let small_member = ArchiveLimits {
            max_member_bytes: 999,
            ..ArchiveLimits::default()
        };
        assert!(open_err(&path, small_member).contains("exceeds 999 bytes"));
        let small_total = ArchiveLimits {
            max_total_bytes: 1000,
            ..ArchiveLimits::default()
        };
        assert!(open_err(&path, small_total).contains("uncompressed bytes"));
        let few = ArchiveLimits {
            max_members: 1,
            ..ArchiveLimits::default()
        };
        assert!(open_err(&path, few).contains("more than 1 members"));
        assert!(ArchiveReader::open_with(&path, ArchiveLimits::default()).is_ok());
    }

    #[test]
    fn every_data_file_needs_a_matching_checksum() {
        let dir = tempfile::tempdir().unwrap();
        let unlisted = hostile(dir.path(), |b| {
            regular(b, MANIFEST_FILE, &manifest_with(&[]));
            regular(b, "memories.ndjson", b"{}\n");
        });
        assert!(open_err(&unlisted, ArchiveLimits::default()).contains("has no checksum"));

        let dir = tempfile::tempdir().unwrap();
        let wrong = hostile(dir.path(), |b| {
            regular(
                b,
                MANIFEST_FILE,
                &manifest_with(&[("memories.ndjson", b"{}\n")]),
            );
            regular(b, "memories.ndjson", b"{\"other\":1}\n");
        });
        assert!(open_err(&wrong, ArchiveLimits::default()).contains("checksum mismatch"));

        let dir = tempfile::tempdir().unwrap();
        let missing = hostile(dir.path(), |b| {
            regular(
                b,
                MANIFEST_FILE,
                &manifest_with(&[("memories.ndjson", b"{}\n")]),
            );
        });
        assert!(open_err(&missing, ArchiveLimits::default()).contains("checksum mismatch"));
    }

    #[test]
    fn garbage_is_not_an_archive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("garbage.tar.gz");
        std::fs::write(&path, [7u8; 1000]).unwrap();
        assert!(ArchiveReader::open_with(&path, ArchiveLimits::default()).is_err());
    }

    #[test]
    fn a_signed_archive_verifies_with_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("backup.tar.gz");
        let mut writer = ArchiveWriter::new(&archive_path).unwrap();
        {
            let mut ndjson = writer.create_ndjson_writer("memories.ndjson").unwrap();
            ndjson.write_record(&serde_json::json!({"x": 1})).unwrap();
            ndjson.finish().unwrap();
        }
        writer.add_manifest(&make_manifest()).unwrap();
        writer.finalize_signed(b"k").unwrap();
        let reader = ArchiveReader::open(&archive_path).unwrap();
        assert!(reader.manifest().signature_is_valid(b"k"));
        assert!(!reader.manifest().signature_is_valid(b"other"));
    }
}
