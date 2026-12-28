//! vicaya-scanner: Parallel filesystem scanner.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{debug, info, warn};
use vicaya_core::{Config, Result};
use vicaya_index::{FileMeta, FileTable, StringArena, TrigramIndex};

/// Scanned file information.
pub struct ScannedFile {
    pub size: u64,
    pub mtime: i64,
    pub dev: u64,
    pub ino: u64,
    pub linked: bool,
}

/// Coalesced exact paths and subtrees to refresh with the normal walker.
pub struct ScanPaths {
    entries: BTreeMap<PathBuf, bool>,
    ancestors: HashSet<PathBuf>,
}

impl ScanPaths {
    /// Drop redundant requests underneath an already selected subtree.
    pub fn new(paths: BTreeMap<PathBuf, bool>) -> Self {
        let mut entries = BTreeMap::new();
        let mut ancestors = HashSet::new();
        for (path, recursive) in paths {
            if path
                .ancestors()
                .skip(1)
                .any(|parent| entries.get(parent) == Some(&true))
            {
                continue;
            }
            ancestors.extend(path.ancestors().skip(1).map(Path::to_path_buf));
            entries.insert(path, recursive);
        }
        Self { entries, ancestors }
    }

    /// Whether a path is in the result set (ancestor directories may be traversed).
    pub fn includes(&self, path: &Path) -> bool {
        self.entries.contains_key(path)
            || path
                .ancestors()
                .skip(1)
                .any(|ancestor| self.entries.get(ancestor) == Some(&true))
    }

    /// Exact and recursive selections after coalescing.
    pub fn entries(&self) -> &BTreeMap<PathBuf, bool> {
        &self.entries
    }

    fn visits(&self, path: &Path) -> bool {
        self.ancestors.contains(path) || self.includes(path)
    }
}

/// Scanner for building the initial index.
pub struct Scanner {
    config: Config,
}

impl Scanner {
    /// Create a new scanner with the given configuration.
    pub fn new(config: Config) -> Self {
        Self { config }
    }

    /// Scan all configured roots and build an index.
    pub fn scan(&self) -> Result<IndexSnapshot> {
        self.scan_until_cancelled(|| false)
    }

    /// Scan the roots, discarding the partial snapshot if cancellation is requested.
    pub fn scan_until_cancelled(&self, cancelled: impl Fn() -> bool) -> Result<IndexSnapshot> {
        info!("Starting filesystem scan");

        let mut snapshot = IndexSnapshot::empty();
        let roots = &self.config.index_roots;
        let overlapping = roots.iter().enumerate().any(|(i, root)| {
            roots[i + 1..]
                .iter()
                .any(|other| root.starts_with(other) || other.starts_with(root))
        });
        let mut seen = HashSet::new();

        for root in roots {
            info!("Scanning root: {}", root.display());
            self.walk_root(root, None, &cancelled, |path, scanned| {
                if !overlapping || seen.insert(path.to_path_buf()) {
                    Self::add_to_index(path, scanned, &mut snapshot);
                }
            })?;
        }

        if cancelled() {
            return Err(vicaya_core::Error::Scanner("Scan cancelled".into()));
        }
        info!("Scan complete: {} files indexed", snapshot.file_table.len());

        Ok(snapshot)
    }

    /// Visit selected entries using the same traversal and ignore rules as a full scan.
    pub fn visit_paths(
        &self,
        paths: &Arc<ScanPaths>,
        cancelled: impl Fn() -> bool,
        mut visit: impl FnMut(&Path, ScannedFile),
    ) -> Result<()> {
        for root in &self.config.index_roots {
            if paths.visits(root) {
                self.walk_root(root, Some(Arc::clone(paths)), &cancelled, &mut visit)?;
            }
        }
        Ok(())
    }

    fn walk_root(
        &self,
        root: &Path,
        paths: Option<Arc<ScanPaths>>,
        cancelled: &impl Fn() -> bool,
        mut visit: impl FnMut(&Path, ScannedFile),
    ) -> Result<()> {
        let mut scanned_entries = 0usize;
        let mut entry_errors = 0usize;
        let state_dir = vicaya_core::paths::vicaya_dir();
        let index_dir = self.config.index_path.clone();
        let exclusions = self.config.exclusions.clone();
        let selection = paths.clone();
        let mut walker = ignore::WalkBuilder::new(root);
        walker
            .follow_links(false)
            .hidden(false)
            .ignore(self.config.respect_ignore_files)
            .git_ignore(self.config.respect_ignore_files)
            .git_global(false)
            .git_exclude(self.config.respect_ignore_files)
            .require_git(false)
            .filter_entry(move |entry| {
                let path = entry.path();
                !path.starts_with(&state_dir)
                    && !path.starts_with(&index_dir)
                    && vicaya_core::filter::should_index_path(path, &exclusions)
                    && selection.as_ref().is_none_or(|paths| paths.visits(path))
            });

        for entry in walker.build() {
            if cancelled() {
                return Err(vicaya_core::Error::Scanner("Scan cancelled".into()));
            }
            let entry = match entry {
                Ok(e) => e,
                Err(_) => {
                    entry_errors += 1;
                    continue;
                }
            };

            let Some(file_type) = entry.file_type() else {
                continue;
            };
            if !(file_type.is_file() || file_type.is_dir())
                || paths
                    .as_ref()
                    .is_some_and(|paths| !paths.includes(entry.path()))
            {
                continue;
            }

            scanned_entries += 1;
            if let Some(scanned) = self.scan_file(entry.path()) {
                visit(entry.path(), scanned);
            }
        }

        if entry_errors > 0 {
            warn!(
                "Skipped {} unreadable entries under {} (permissions?)",
                entry_errors,
                root.display()
            );
        }

        debug!("Scanned {} entries in {}", scanned_entries, root.display());

        Ok(())
    }

    /// Check if a path should be indexed.
    #[cfg(test)]
    fn should_index(&self, path: &Path) -> bool {
        vicaya_core::filter::should_index_path(path, &self.config.exclusions)
    }

    /// Scan a single file and extract metadata.
    fn scan_file(&self, path: &Path) -> Option<ScannedFile> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(m) if m.is_file() || m.is_dir() => m,
            Ok(_) => return None,
            Err(e) => {
                warn!("Failed to read metadata for {}: {}", path.display(), e);
                return None;
            }
        };

        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        Some(ScannedFile {
            size: metadata.len(),
            mtime: metadata.mtime(),
            dev: metadata.dev(),
            ino: metadata.ino(),
            linked: metadata.is_file() && metadata.nlink() > 1,
        })
    }

    /// Add a scanned file to the index structures.
    fn add_to_index(path: &Path, file: ScannedFile, snapshot: &mut IndexSnapshot) {
        let path_str = path.to_string_lossy();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        if name.is_empty() {
            return;
        }

        let (path_offset, path_len) = snapshot.string_arena.add(&path_str);
        let (name_offset, name_len) = snapshot.string_arena.add(&name);

        let meta = FileMeta {
            path_offset,
            path_len,
            name_offset,
            name_len,
            size: file.size,
            mtime: file.mtime,
            dev: file.dev,
            ino: file.ino,
        };

        let file_id = snapshot.file_table.insert(meta);
        snapshot.trigram_index.add(file_id, &name);
        if file.linked {
            snapshot.linked_inodes.insert((file.dev, file.ino));
        }
    }
}

/// Snapshot of the index at a point in time.
pub struct IndexSnapshot {
    pub file_table: FileTable,
    pub string_arena: StringArena,
    pub trigram_index: TrigramIndex,
    /// Inodes reported as linked by at least one visit. The disk cache omits this set.
    pub linked_inodes: HashSet<(u64, u64)>,
}

const SNAPSHOT_MAGIC: &[u8; 8] = b"VICAYA\0\0";
const SNAPSHOT_VERSION: u32 = 1;
const SNAPSHOT_HEADER_LEN: u64 = 16;

impl IndexSnapshot {
    /// Empty state while the initial scan builds its replacement.
    pub fn empty() -> Self {
        Self {
            file_table: FileTable::new(),
            string_arena: StringArena::new(),
            trigram_index: TrigramIndex::new(),
            linked_inodes: HashSet::new(),
        }
    }

    /// Remove abandoned temporary caches after acquiring exclusive index ownership.
    pub fn remove_abandoned_temps(directory: &Path) -> std::io::Result<()> {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            if entry.file_type()?.is_file()
                && entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".vicaya-snapshot-")
            {
                std::fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    /// Publish a complete, checksummed snapshot by atomically replacing the cache file.
    pub fn save(&self, path: &Path) -> Result<()> {
        use std::io::{BufReader, BufWriter, Seek, SeekFrom, Write};

        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut temp = tempfile::Builder::new()
            .prefix(".vicaya-snapshot-")
            .tempfile_in(parent)?;
        let file = temp.as_file_mut();
        {
            let mut writer = BufWriter::new(&mut *file);
            writer.write_all(SNAPSHOT_MAGIC)?;
            writer.write_all(&SNAPSHOT_VERSION.to_le_bytes())?;
            writer.write_all(&0u32.to_le_bytes())?;
            bincode::serialize_into(
                &mut writer,
                &(&self.file_table, &self.string_arena, &self.trigram_index),
            )
            .map_err(|e| vicaya_core::Error::Serialization(e.to_string()))?;
            writer.flush()?;
        }

        file.seek(SeekFrom::Start(SNAPSHOT_HEADER_LEN))?;
        let checksum = snapshot_checksum(BufReader::new(&mut *file))?;
        file.seek(SeekFrom::Start(SNAPSHOT_HEADER_LEN - 4))?;
        file.write_all(&checksum.to_le_bytes())?;
        file.sync_all()?;
        temp.persist(path).map_err(|e| e.error)?;
        std::fs::File::open(parent)?.sync_all()?;

        info!("Index snapshot saved to {}", path.display());
        Ok(())
    }

    /// Validate the format and checksum before decoding the snapshot.
    pub fn load(path: &Path) -> Result<Self> {
        use std::io::{BufReader, Read, Seek, SeekFrom};

        let mut reader = BufReader::new(std::fs::File::open(path)?);
        let mut header = [0; SNAPSHOT_HEADER_LEN as usize];
        reader.read_exact(&mut header)?;
        if &header[..8] != SNAPSHOT_MAGIC {
            return Err(vicaya_core::Error::Serialization(
                "Unrecognized snapshot format; this may be an index from an older version".into(),
            ));
        }
        let version = u32::from_le_bytes(header[8..12].try_into().unwrap());
        if version != SNAPSHOT_VERSION {
            return Err(vicaya_core::Error::Serialization(format!(
                "Unsupported snapshot format version {version} (expected {SNAPSHOT_VERSION})"
            )));
        }
        let expected = u32::from_le_bytes(header[12..16].try_into().unwrap());
        if snapshot_checksum(&mut reader)? != expected {
            return Err(vicaya_core::Error::Serialization(
                "Snapshot checksum mismatch".into(),
            ));
        }
        reader.seek(SeekFrom::Start(SNAPSHOT_HEADER_LEN))?;

        let (file_table, string_arena, trigram_index) = bincode::deserialize_from(&mut reader)
            .map_err(|e| vicaya_core::Error::Serialization(e.to_string()))?;
        if reader.read(&mut [0])? != 0 {
            return Err(vicaya_core::Error::Serialization(
                "Trailing snapshot data".into(),
            ));
        }

        info!("Index snapshot loaded from {}", path.display());
        Ok(Self {
            file_table,
            string_arena,
            trigram_index,
            linked_inodes: HashSet::new(),
        })
    }
}

fn snapshot_checksum(mut reader: impl std::io::Read) -> std::io::Result<u32> {
    let mut checksum = crc32fast::Hasher::new();
    let mut buffer = [0; 32 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            return Ok(checksum.finalize());
        }
        checksum.update(&buffer[..count]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vicaya_core::Config;

    #[test]
    fn files_with_pre_epoch_modification_times_remain_searchable() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("archive.txt");
        let file = std::fs::File::create(&path).unwrap();
        file.set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::UNIX_EPOCH - std::time::Duration::from_secs(1)),
        )
        .unwrap();

        let snapshot = Scanner::new(test_config(root.path(), true)).scan().unwrap();
        assert!(indexed_names(&snapshot).contains(&"archive.txt".to_string()));
    }

    fn make_scanner(exclusions: Vec<String>) -> Scanner {
        let config = Config {
            exclusions,
            ..Default::default()
        };
        Scanner::new(config)
    }

    fn test_config(root: &Path, respect_ignore_files: bool) -> Config {
        Config {
            index_roots: vec![root.to_path_buf()],
            exclusions: Vec::new(),
            respect_ignore_files,
            index_path: root.join(".vicaya-index"),
            max_memory_mb: 128,
            performance: vicaya_core::config::PerformanceConfig {
                scanner_threads: 2,
                reconcile_hour: 3,
            },
            smriti: vicaya_core::config::SmritiConfig::default(),
            content_search: vicaya_core::config::ContentSearchConfig::default(),
        }
    }

    fn indexed_names(snapshot: &IndexSnapshot) -> Vec<String> {
        snapshot
            .file_table
            .iter()
            .filter_map(|(_, meta)| {
                snapshot
                    .string_arena
                    .get(meta.name_offset, meta.name_len)
                    .map(str::to_string)
            })
            .collect()
    }

    #[test]
    fn snapshot_rejects_legacy_short_corrupt_and_incompatible_files() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let path = cache.path().join("index.bin");
        std::fs::write(root.path().join("needle"), "").unwrap();
        let snapshot = Scanner::new(test_config(root.path(), true)).scan().unwrap();
        snapshot.save(&path).unwrap();
        let valid = std::fs::read(&path).unwrap();

        // A writer that died before the rename can leave bytes beside the active cache.
        std::fs::write(
            cache.path().join(".vicaya-snapshot-abandoned"),
            &valid[..20],
        )
        .unwrap();
        let loaded = IndexSnapshot::load(&path).unwrap();
        assert_eq!(indexed_names(&loaded), indexed_names(&snapshot));

        std::fs::write(&path, &valid[SNAPSHOT_HEADER_LEN as usize..]).unwrap();
        assert!(IndexSnapshot::load(&path)
            .err()
            .unwrap()
            .to_string()
            .contains("format"));
        std::fs::write(&path, &valid[..20]).unwrap();
        assert!(IndexSnapshot::load(&path)
            .err()
            .unwrap()
            .to_string()
            .contains("checksum"));
        let mut corrupted = valid;
        *corrupted.last_mut().unwrap() ^= 1;
        std::fs::write(&path, &corrupted).unwrap();
        assert!(IndexSnapshot::load(&path)
            .err()
            .unwrap()
            .to_string()
            .contains("checksum"));
        corrupted[8..12].copy_from_slice(&99u32.to_le_bytes());
        std::fs::write(&path, &corrupted).unwrap();
        assert!(IndexSnapshot::load(&path)
            .err()
            .unwrap()
            .to_string()
            .contains("version 99"));
    }

    #[test]
    fn cancelled_scan_discards_partial_index() {
        use std::cell::Cell;

        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("entry.txt"), "").unwrap();
        let checked = Cell::new(0);
        let scan = Scanner::new(test_config(root.path(), true)).scan_until_cancelled(|| {
            checked.set(checked.get() + 1);
            checked.get() == 2
        });
        assert!(
            matches!(scan, Err(vicaya_core::Error::Scanner(message)) if message == "Scan cancelled")
        );
    }

    #[test]
    fn scan_respects_gitignore_files_by_default() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join(".gitignore"),
            "ignored/\n*.log\n!important.log\n",
        )
        .unwrap();
        std::fs::create_dir(root.path().join("ignored")).unwrap();
        std::fs::write(root.path().join("ignored/skip.rs"), "").unwrap();
        std::fs::write(root.path().join("app.log"), "").unwrap();
        std::fs::write(root.path().join("important.log"), "").unwrap();
        std::fs::write(root.path().join("keep.rs"), "").unwrap();

        let snapshot = Scanner::new(test_config(root.path(), true)).scan().unwrap();
        let names = indexed_names(&snapshot);

        assert!(names.contains(&"keep.rs".to_string()));
        assert!(names.contains(&"important.log".to_string()));
        assert!(!names.contains(&"skip.rs".to_string()));
        assert!(!names.contains(&"app.log".to_string()));
    }

    #[test]
    fn gitignore_support_can_be_disabled() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".gitignore"), "ignored/\n*.log\n").unwrap();
        std::fs::create_dir(root.path().join("ignored")).unwrap();
        std::fs::write(root.path().join("ignored/skip.rs"), "").unwrap();
        std::fs::write(root.path().join("app.log"), "").unwrap();

        let snapshot = Scanner::new(test_config(root.path(), false))
            .scan()
            .unwrap();
        let names = indexed_names(&snapshot);

        assert!(names.contains(&"skip.rs".to_string()));
        assert!(names.contains(&"app.log".to_string()));
    }

    #[test]
    fn watcher_filter_uses_gitignore_rules_for_incremental_paths() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".gitignore"), "generated/\n").unwrap();
        std::fs::create_dir(root.path().join("generated")).unwrap();
        let ignored = root.path().join("generated/schema.rs");
        std::fs::write(&ignored, "").unwrap();

        let scanner = Scanner::new(test_config(root.path(), true));
        let paths = Arc::new(ScanPaths::new(BTreeMap::from([(ignored, false)])));
        scanner
            .visit_paths(&paths, || false, |path, _| panic!("Unexpected {path:?}"))
            .unwrap();
    }

    #[test]
    fn test_should_index_substring_not_excluded() {
        // REGRESSION TEST: "bin" should NOT match a username containing it as a substring.
        let scanner = make_scanner(vec!["bin".to_string()]);

        assert!(scanner.should_index(Path::new("/Users/examplebinuser/Documents/file.txt")));
        assert!(scanner.should_index(Path::new("/home/examplebinuser/test.txt")));
        assert!(scanner.should_index(Path::new("/combined/path/file.txt")));
    }

    #[test]
    fn test_should_index_exact_component_excluded() {
        // "bin" SHOULD match an exact component named "bin"
        let scanner = make_scanner(vec!["bin".to_string()]);

        assert!(!scanner.should_index(Path::new("/usr/bin/ls")));
        assert!(!scanner.should_index(Path::new("/home/user/bin/script.sh")));
        assert!(!scanner.should_index(Path::new("/bin/bash")));
    }

    #[test]
    fn test_should_index_hidden_files() {
        let scanner = make_scanner(vec![".git".to_string(), ".DS_Store".to_string()]);

        // Should exclude exact matches
        assert!(!scanner.should_index(Path::new("/home/user/project/.git/config")));
        assert!(!scanner.should_index(Path::new("/Users/test/.DS_Store")));

        // Should NOT exclude when it's just a substring
        assert!(scanner.should_index(Path::new("/home/user/.github/workflows/ci.yml")));
        assert!(scanner.should_index(Path::new("/Users/test/my.DS_Store.bak")));
    }

    #[test]
    fn test_should_index_glob_extension_patterns() {
        let scanner = make_scanner(vec!["*.pyc".to_string(), "*.log".to_string()]);

        // Should exclude files with matching extensions
        assert!(!scanner.should_index(Path::new("/home/user/script.pyc")));
        assert!(!scanner.should_index(Path::new("/var/log/app.log")));
        assert!(!scanner.should_index(Path::new("/path/to/file.pyc")));

        // Should NOT exclude files with different extensions
        assert!(scanner.should_index(Path::new("/home/user/script.py")));
        assert!(scanner.should_index(Path::new("/home/user/mylog.txt")));
        assert!(scanner.should_index(Path::new("/path/to/file.py")));
    }

    #[test]
    fn test_should_index_glob_prefix_patterns() {
        let scanner = make_scanner(vec!["._*".to_string()]);

        // Should exclude files starting with "._"
        assert!(!scanner.should_index(Path::new("/Users/test/._secret")));
        assert!(!scanner.should_index(Path::new("/path/._metadata")));

        // Should NOT exclude files that just contain "._" elsewhere
        assert!(scanner.should_index(Path::new("/Users/test/my._file")));
        assert!(scanner.should_index(Path::new("/Users/test/normal_file")));
    }

    #[test]
    fn test_should_index_nested_exclusions() {
        let scanner = make_scanner(vec!["node_modules".to_string()]);

        // Should exclude anything inside node_modules
        assert!(!scanner.should_index(Path::new(
            "/home/user/project/node_modules/package/index.js"
        )));
        assert!(!scanner.should_index(Path::new("/project/node_modules/deep/nested/file.txt")));

        // Should NOT exclude paths that just contain the substring
        assert!(scanner.should_index(Path::new("/home/user/my_node_modules_backup/file.txt")));
    }

    #[test]
    fn test_should_index_leading_slash_exclusions() {
        let scanner = make_scanner(vec!["/target".to_string(), "/node_modules".to_string()]);

        assert!(!scanner.should_index(Path::new("/rust/project/target/debug/app")));
        assert!(!scanner.should_index(Path::new(
            "/home/user/project/node_modules/package/index.js"
        )));
        assert!(scanner.should_index(Path::new("/home/user/project/src/main.rs")));
    }

    #[test]
    fn test_should_index_leading_slash_globs() {
        let scanner = make_scanner(vec!["/*.log".to_string(), "/._*".to_string()]);

        assert!(!scanner.should_index(Path::new("/var/log/app.log")));
        assert!(!scanner.should_index(Path::new("/Users/test/._secret")));
        assert!(scanner.should_index(Path::new("/Users/test/app.rs")));
    }

    #[test]
    fn test_should_index_multiple_exclusions() {
        let scanner = make_scanner(vec![
            ".git".to_string(),
            "target".to_string(),
            "*.tmp".to_string(),
        ]);

        // Test each exclusion
        assert!(!scanner.should_index(Path::new("/project/.git/HEAD")));
        assert!(!scanner.should_index(Path::new("/rust/project/target/debug/app")));
        assert!(!scanner.should_index(Path::new("/temp/file.tmp")));

        // Should index everything else
        assert!(scanner.should_index(Path::new("/project/src/main.rs")));
        assert!(scanner.should_index(Path::new("/home/user/document.txt")));
    }

    #[test]
    fn test_should_index_case_sensitive() {
        let scanner = make_scanner(vec!["Build".to_string()]);

        // Should exclude exact case match
        assert!(!scanner.should_index(Path::new("/project/Build/output")));

        // Should NOT exclude different case
        assert!(scanner.should_index(Path::new("/project/build/output")));
        assert!(scanner.should_index(Path::new("/project/BUILD/output")));
    }

    #[test]
    fn test_should_index_common_directories() {
        let scanner = make_scanner(vec![
            ".cache".to_string(),
            ".venv".to_string(),
            "__pycache__".to_string(),
        ]);

        // Should exclude these common directories
        assert!(!scanner.should_index(Path::new("/home/user/.cache/pip/file")));
        assert!(!scanner.should_index(Path::new("/project/.venv/lib/python")));
        assert!(!scanner.should_index(Path::new("/project/__pycache__/module.pyc")));

        // Should NOT exclude similar names
        assert!(scanner.should_index(Path::new("/home/user/my_cache/file")));
        assert!(scanner.should_index(Path::new("/project/venv/lib/python")));
        assert!(scanner.should_index(Path::new("/project/pycache/file")));
    }

    #[test]
    fn test_should_index_edge_cases() {
        let scanner = make_scanner(vec!["*".to_string()]); // Invalid but shouldn't crash

        // Should handle gracefully (doesn't match prefix* or *.ext pattern)
        assert!(scanner.should_index(Path::new("/any/path/file.txt")));
    }

    #[test]
    fn test_should_index_empty_exclusions() {
        let scanner = make_scanner(vec![]);

        // Should index everything when no exclusions
        assert!(scanner.should_index(Path::new("/any/path")));
        assert!(scanner.should_index(Path::new("/.git/config")));
        assert!(scanner.should_index(Path::new("/file.pyc")));
    }

    #[test]
    fn test_should_index_root_components() {
        let scanner = make_scanner(vec!["Users".to_string()]);

        // Should exclude if "Users" is a component
        assert!(!scanner.should_index(Path::new("/Users/test/file.txt")));

        // But root "/" itself should be indexable
        let scanner = make_scanner(vec!["/".to_string()]);
        assert!(scanner.should_index(Path::new("/home/user/file.txt")));
    }
}
