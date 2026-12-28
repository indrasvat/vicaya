//! IPC server for daemon communication.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufReader, Write};
use std::ops::Bound::{Included, Unbounded};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::sync::{Arc, RwLock};
use tracing::{debug, error, info, warn};
use vicaya_core::ipc::{Request, Response};
use vicaya_core::smriti::SmritiStore;
use vicaya_core::{Config, Result};
use vicaya_index::{FileId, FileMeta, Query, QueryEngine};
use vicaya_scanner::{IndexSnapshot, ScanPaths, ScannedFile, Scanner};
use vicaya_watcher::IndexUpdate;

pub type SharedState = Arc<RwLock<DaemonState>>;
const RECENT_UPDATE_LIMIT: usize = 4096;
type HardLinkGroups = HashMap<(u64, u64), HashSet<FileId>>;

/// Shared daemon state.
pub struct DaemonState {
    pub config: Config,
    pub index_file: PathBuf,
    pub snapshot: IndexSnapshot,
    pub paths: BTreeMap<String, FileId>,
    path_heap_bytes: usize,
    hard_links: HardLinkGroups,
    pub name_to_ids: std::collections::HashMap<String, Vec<FileId>>,
    pub recent_order: Vec<FileId>,
    pub recent_updates: Vec<FileId>,
    pub smriti_file: PathBuf,
    pub smriti: SmritiStore,
    pub last_updated: i64,
    pub reconciling: bool,
    pub initializing: bool,
    pub startup_notice: Option<String>,
    #[cfg(test)]
    retirement_probe: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

pub(crate) enum PreparedIndexUpdate {
    Upsert(PreparedFileMeta),
    Delete(String),
    RegisterLinks((u64, u64), HashSet<FileId>),
    SyncLink(FileId, (u64, u64), u64, i64),
    PruneLinks((u64, u64)),
}

pub(crate) struct PreparedFileMeta {
    path: String,
    name: String,
    size: u64,
    mtime: i64,
    dev: u64,
    ino: u64,
    linked: bool,
}

pub(crate) struct PreparedRefresh {
    paths: Arc<ScanPaths>,
    files: HashMap<String, PreparedFileMeta>,
}

impl PreparedRefresh {
    pub(crate) fn into_updates(mut self, state: &DaemonState) -> Vec<PreparedIndexUpdate> {
        let link_metadata: HashMap<_, _> = self
            .files
            .values()
            .filter(|file| file.linked)
            .map(|file| ((file.dev, file.ino), (file.size, file.mtime)))
            .collect();
        let missing: HashSet<_> = link_metadata
            .keys()
            .filter(|&key| !state.hard_links.contains_key(key))
            .copied()
            .collect();
        let discovered = discover_link_peers(&state.snapshot, &missing);
        for file in self.files.values_mut() {
            file.linked = link_metadata.contains_key(&(file.dev, file.ino));
        }
        let mut metadata_updates = Vec::new();
        for (&key, &(size, mtime)) in &link_metadata {
            if let Some(ids) = state.hard_links.get(&key).or_else(|| discovered.get(&key)) {
                metadata_updates.extend(
                    ids.iter()
                        .map(|&id| PreparedIndexUpdate::SyncLink(id, key, size, mtime)),
                );
            }
        }

        let mut removes = Vec::new();
        for (path, recursive) in self.paths.entries() {
            let scope = path.to_string_lossy();
            if *recursive {
                let prefix = child_prefix(&scope);
                removes.extend(
                    state
                        .paths_in_scope(&scope, &prefix)
                        .filter(|(path, _)| !self.files.contains_key(path.as_str()))
                        .map(|(path, _)| path.clone()),
                );
            } else if !self.files.contains_key(scope.as_ref()) {
                removes.push(scope.into_owned());
            }
        }

        // Keep surviving peers through every rename's delete and insert pair, then
        // discard groups that lost all but one indexed path.
        let affected_groups = removes
            .iter()
            .filter_map(|path| state.inode_for_path(path))
            .chain(self.files.values().filter_map(|file| {
                state
                    .inode_for_path(&file.path)
                    .filter(|&key| key != (file.dev, file.ino))
            }))
            .filter(|key| state.hard_links.contains_key(key) || discovered.contains_key(key))
            .collect::<HashSet<_>>();
        let mut updates: Vec<_> = discovered
            .into_iter()
            .map(|(key, peers)| PreparedIndexUpdate::RegisterLinks(key, peers))
            .collect();
        updates.extend(removes.into_iter().map(PreparedIndexUpdate::Delete));
        updates.extend(self.files.into_values().map(PreparedIndexUpdate::Upsert));
        updates.extend(metadata_updates);
        updates.extend(
            affected_groups
                .into_iter()
                .map(PreparedIndexUpdate::PruneLinks),
        );
        updates
    }
}

pub(crate) fn prepare_refresh(
    config: &Config,
    updates: impl IntoIterator<Item = IndexUpdate>,
    shutdown: &AtomicBool,
) -> Result<PreparedRefresh> {
    let paths = Arc::new(refresh_paths(updates));
    let mut files = HashMap::new();
    Scanner::new(config.clone()).visit_paths(
        &paths,
        || shutdown.load(Ordering::Relaxed),
        |path, file: ScannedFile| {
            if let Some(name) = path.file_name() {
                let path = path.to_string_lossy().into_owned();
                files.insert(
                    path.clone(),
                    PreparedFileMeta {
                        path,
                        name: name.to_string_lossy().into_owned(),
                        size: file.size,
                        mtime: file.mtime,
                        dev: file.dev,
                        ino: file.ino,
                        linked: file.linked,
                    },
                );
            }
        },
    )?;
    Ok(PreparedRefresh { paths, files })
}

fn refresh_paths(updates: impl IntoIterator<Item = IndexUpdate>) -> ScanPaths {
    let mut paths = BTreeMap::new();
    for IndexUpdate { path, recursive } in updates {
        paths
            .entry(path)
            .and_modify(|current| *current |= recursive)
            .or_insert(recursive);
    }
    ScanPaths::new(paths)
}

fn prepare_live_overlay(state: &SharedState, scopes: BTreeMap<PathBuf, bool>) -> PreparedRefresh {
    let paths = Arc::new(ScanPaths::new(scopes));
    let state = state.read().unwrap();
    let mut files = HashMap::new();
    let mut copy_entry = |(path, &id): (&String, &FileId)| {
        let meta = state.snapshot.file_table.get(id).unwrap();
        let name = state
            .snapshot
            .string_arena
            .get(meta.name_offset, meta.name_len)
            .unwrap();
        let linked = state
            .hard_links
            .get(&(meta.dev, meta.ino))
            .is_some_and(|ids| ids.contains(&id));
        files.insert(
            path.clone(),
            PreparedFileMeta {
                path: path.clone(),
                name: name.to_owned(),
                size: meta.size,
                mtime: meta.mtime,
                dev: meta.dev,
                ino: meta.ino,
                linked,
            },
        );
    };
    for (path, recursive) in paths.entries() {
        let scope = path.to_string_lossy();
        if *recursive {
            let prefix = child_prefix(&scope);
            state
                .paths_in_scope(&scope, &prefix)
                .for_each(&mut copy_entry);
        } else if let Some(entry) = state.paths.get_key_value(scope.as_ref()) {
            copy_entry(entry);
        }
    }
    PreparedRefresh { paths, files }
}

impl DaemonState {
    pub fn new(config: Config, index_file: PathBuf, mut snapshot: IndexSnapshot) -> Self {
        let paths: BTreeMap<String, FileId> = snapshot
            .file_table
            .iter()
            .filter(|(_, meta)| meta.path_len > 0)
            .filter_map(|(id, _)| Some((snapshot_path_for_id(&snapshot, id)?.to_owned(), id)))
            .collect();
        let path_heap_bytes = paths.keys().map(String::capacity).sum();
        let linked_inodes = std::mem::take(&mut snapshot.linked_inodes);
        let hard_links = discover_link_peers(&snapshot, &linked_inodes);
        let name_to_ids = build_name_map(&snapshot);
        let recent_order = build_recent_order(&snapshot);
        let smriti_file = smriti_file_for_index(&index_file);
        let smriti = if config.smriti_enabled() {
            match SmritiStore::load(&smriti_file) {
                Ok(store) => store,
                Err(err) => {
                    warn!(
                        "Failed to load Smriti usage memory from {}: {}",
                        smriti_file.display(),
                        err
                    );
                    SmritiStore::default()
                }
            }
        } else {
            SmritiStore::default()
        };
        let last_updated = index_file
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        Self {
            config,
            index_file,
            snapshot,
            paths,
            path_heap_bytes,
            hard_links,
            name_to_ids,
            recent_order,
            recent_updates: Vec::new(),
            smriti_file,
            smriti,
            last_updated,
            reconciling: false,
            initializing: false,
            startup_notice: None,
            #[cfg(test)]
            retirement_probe: None,
        }
    }

    #[cfg(test)]
    fn apply_update(&mut self, update: IndexUpdate) {
        self.apply_updates([update]);
    }

    #[cfg(test)]
    fn apply_updates(&mut self, updates: impl IntoIterator<Item = IndexUpdate>) {
        let refresh = prepare_refresh(&self.config, updates, &AtomicBool::new(false)).unwrap();
        for update in refresh.into_updates(self) {
            self.apply_prepared_update(update);
        }
    }

    pub(crate) fn apply_prepared_update(&mut self, update: PreparedIndexUpdate) {
        match update {
            PreparedIndexUpdate::Upsert(file) => self.upsert_prepared(file),
            PreparedIndexUpdate::Delete(path) => self.remove_path(&path),
            PreparedIndexUpdate::RegisterLinks(key, peers) => {
                self.hard_links.entry(key).or_insert(peers);
            }
            PreparedIndexUpdate::SyncLink(id, key, size, mtime) => {
                self.sync_link_metadata(id, key, size, mtime);
            }
            PreparedIndexUpdate::PruneLinks(key) => {
                if self.hard_links.get(&key).is_some_and(|ids| ids.len() < 2) {
                    self.hard_links.remove(&key);
                }
            }
        }
    }

    fn indexed_file_count(&self) -> usize {
        self.paths.len()
    }

    fn estimated_index_allocated_bytes(&self) -> u64 {
        (self.snapshot.file_table.allocated_bytes()
            + self.snapshot.string_arena.allocated_bytes()
            + self.snapshot.trigram_index.allocated_bytes()) as u64
    }

    fn estimated_state_allocated_bytes(&self) -> u64 {
        (self.estimated_index_allocated_bytes() as usize
            + self.path_heap_bytes
            + estimated_path_tree_bytes(self.paths.len())
            + hash_map_allocated_bytes(&self.hard_links)
            + self
                .hard_links
                .values()
                .map(|ids| ids.capacity() * (std::mem::size_of::<FileId>() + 1))
                .sum::<usize>()
            + hash_map_allocated_bytes(&self.name_to_ids)
            + self
                .name_to_ids
                .values()
                .map(|ids| ids.capacity() * std::mem::size_of::<FileId>())
                .sum::<usize>()
            + self.recent_order.capacity() * std::mem::size_of::<FileId>()
            + self.recent_updates.capacity() * std::mem::size_of::<FileId>()) as u64
    }

    fn get_file_id_for_path(&self, path: &str) -> Option<FileId> {
        self.paths.get(path).copied()
    }

    fn paths_in_scope<'a>(
        &'a self,
        scope: &str,
        prefix: &'a str,
    ) -> impl Iterator<Item = (&'a String, &'a FileId)> {
        let exact_in_range = scope == prefix;
        self.paths.get_key_value(scope).into_iter().chain(
            self.paths
                .range::<str, _>((Included(prefix), Unbounded))
                .take_while(move |(path, _)| path.starts_with(prefix))
                .filter(move |(path, _)| !exact_in_range || path.as_str() != prefix),
        )
    }

    fn scoped_file_ids_up_to(&self, scope: &Path, max_ids: usize) -> Option<(Vec<FileId>, bool)> {
        let (scope, prefix) = normalized_scope_parts(scope)?;
        let ids: Vec<_> = self
            .paths_in_scope(&scope, &prefix)
            .take(max_ids.saturating_add(1))
            .map(|(_, &id)| id)
            .collect();
        let complete = ids.len() <= max_ids;
        Some((ids, complete))
    }

    fn recent_file_ids(&self, limit: usize, scope: Option<&Path>) -> Option<Vec<FileId>> {
        let scope = scope.and_then(normalized_scope_parts);
        let mut seen = std::collections::HashSet::new();
        let mut ids = Vec::new();

        for file_id in self
            .recent_updates
            .iter()
            .rev()
            .chain(self.recent_order.iter())
            .copied()
        {
            if ids.len() == limit {
                break;
            }
            let Some(meta) = self.snapshot.file_table.get(file_id) else {
                continue;
            };
            if meta.path_len == 0 || meta.name_len == 0 {
                continue;
            }
            let Some(path) = snapshot_path_for_id(&self.snapshot, file_id) else {
                continue;
            };
            if let Some((scope, scope_child_prefix)) = scope.as_ref() {
                if !path_is_in_normalized_scope(path, scope, scope_child_prefix) {
                    continue;
                }
            }

            if seen.insert(file_id) {
                ids.push(file_id);
            }
        }

        Some(ids)
    }

    fn filter_file_ids_in_scope(&self, file_ids: &[FileId], scope: &Path) -> Option<Vec<FileId>> {
        let (scope, scope_child_prefix) = normalized_scope_parts(scope)?;
        Some(
            file_ids
                .iter()
                .copied()
                .filter(|&file_id| {
                    snapshot_path_for_id(&self.snapshot, file_id).is_some_and(|path| {
                        path_is_in_normalized_scope(path, &scope, &scope_child_prefix)
                    })
                })
                .collect(),
        )
    }

    fn exact_name_file_ids(&self, query: &str) -> Option<Vec<FileId>> {
        if !is_exact_basename_query(query) {
            return None;
        }
        let key = query.to_lowercase();
        self.name_to_ids.get(&key).cloned()
    }

    fn insert_name_mapping(&mut self, file_id: FileId) {
        let Some(meta) = self.snapshot.file_table.get(file_id) else {
            return;
        };
        let Some(name) = self
            .snapshot
            .string_arena
            .get(meta.name_offset, meta.name_len)
        else {
            return;
        };
        if name.is_empty() {
            return;
        }
        self.name_to_ids
            .entry(name.to_lowercase())
            .or_default()
            .push(file_id);
    }

    fn remove_name_mapping(&mut self, file_id: FileId, name: &str) {
        let key = name.to_lowercase();
        let Some(ids) = self.name_to_ids.get_mut(&key) else {
            return;
        };
        if let Ok(position) = ids.binary_search(&file_id) {
            ids.remove(position);
        }
        if ids.is_empty() {
            self.name_to_ids.remove(&key);
        }
    }

    fn mark_recent_update(&mut self, file_id: FileId) {
        let Some(meta) = self.snapshot.file_table.get(file_id) else {
            return;
        };
        if meta.path_len == 0 || meta.name_len == 0 {
            return;
        }
        self.recent_updates.retain(|&id| id != file_id);
        self.recent_updates.push(file_id);
        if self.recent_updates.len() > RECENT_UPDATE_LIMIT {
            let excess = self.recent_updates.len() - RECENT_UPDATE_LIMIT;
            self.recent_updates.drain(0..excess);
        }
    }

    fn remove_recent_update(&mut self, file_id: FileId) {
        self.recent_updates.retain(|&id| id != file_id);
    }

    fn inode_for_path(&self, path: &str) -> Option<(u64, u64)> {
        let meta = self
            .snapshot
            .file_table
            .get(self.get_file_id_for_path(path)?)?;
        Some((meta.dev, meta.ino))
    }

    fn upsert_prepared(&mut self, file: PreparedFileMeta) {
        let path = file.path.as_str();
        let name = file.name.as_str();
        let key = (file.dev, file.ino);
        let file_id;

        if let Some(existing) = self.get_file_id_for_path(path) {
            file_id = existing;
            let Some(meta) = self.snapshot.file_table.get_mut(file_id) else {
                return;
            };
            let old_key = (meta.dev, meta.ino);
            if (meta.size, meta.mtime, meta.dev, meta.ino)
                == (file.size, file.mtime, file.dev, file.ino)
            {
                self.track_link(file_id, key, file.linked);
                return;
            }
            meta.size = file.size;
            meta.mtime = file.mtime;
            meta.dev = file.dev;
            meta.ino = file.ino;
            if old_key != key {
                self.remove_hard_link(old_key, file_id);
            }
            self.mark_recent_update(file_id);
        } else {
            let (path_offset, path_len) = self.snapshot.string_arena.add(path);
            let (name_offset, name_len) = self.snapshot.string_arena.add(name);
            file_id = self.snapshot.file_table.insert(FileMeta {
                path_offset,
                path_len,
                name_offset,
                name_len,
                size: file.size,
                mtime: file.mtime,
                dev: file.dev,
                ino: file.ino,
            });
            self.snapshot.trigram_index.add(file_id, name);
            let path = path.to_owned();
            self.path_heap_bytes += path.capacity();
            self.paths.insert(path, file_id);
            self.insert_name_mapping(file_id);
            self.mark_recent_update(file_id);
        }
        self.track_link(file_id, key, file.linked);
        self.last_updated = now_epoch_seconds();
    }

    fn track_link(&mut self, file_id: FileId, key: (u64, u64), linked: bool) {
        if linked {
            self.hard_links.entry(key).or_default().insert(file_id);
        }
    }

    fn sync_link_metadata(&mut self, file_id: FileId, key: (u64, u64), size: u64, mtime: i64) {
        if !self
            .hard_links
            .get(&key)
            .is_some_and(|ids| ids.contains(&file_id))
        {
            return;
        }
        let Some(meta) = self.snapshot.file_table.get_mut(file_id) else {
            return;
        };
        if meta.path_len > 0
            && (meta.dev, meta.ino) == key
            && (meta.size, meta.mtime) != (size, mtime)
        {
            meta.size = size;
            meta.mtime = mtime;
            self.mark_recent_update(file_id);
            self.last_updated = now_epoch_seconds();
        }
    }

    fn remove_hard_link(&mut self, key: (u64, u64), file_id: FileId) {
        if let Some(ids) = self.hard_links.get_mut(&key) {
            ids.remove(&file_id);
            if ids.is_empty() {
                self.hard_links.remove(&key);
            }
        }
    }

    fn remove_path(&mut self, path: &str) {
        let Some((path, file_id)) = self.paths.remove_entry(path) else {
            return;
        };
        let Some(meta) = self.snapshot.file_table.get_mut(file_id) else {
            return;
        };
        let old_name = self
            .snapshot
            .string_arena
            .get(meta.name_offset, meta.name_len)
            .unwrap_or("")
            .to_owned();
        let key = (meta.dev, meta.ino);
        meta.path_len = 0;
        meta.name_len = 0;
        meta.size = 0;
        meta.mtime = 0;
        self.remove_hard_link(key, file_id);
        self.path_heap_bytes -= path.capacity();
        self.remove_recent_update(file_id);
        self.snapshot.trigram_index.remove_text(file_id, &old_name);
        self.remove_name_mapping(file_id, &old_name);
        self.last_updated = now_epoch_seconds();
    }
}

fn normalized_scope_parts(scope: &Path) -> Option<(String, String)> {
    let scope = scope.to_str()?.trim_end_matches('/');
    let scope = if scope.is_empty() {
        "/".to_string()
    } else {
        scope.to_string()
    };
    let scope_child_prefix = child_prefix(&scope);
    Some((scope, scope_child_prefix))
}

fn child_prefix(scope: &str) -> String {
    format!("{}/", scope.trim_end_matches('/'))
}

fn path_is_in_normalized_scope(path: &str, scope: &str, scope_child_prefix: &str) -> bool {
    path == scope || path.starts_with(scope_child_prefix)
}

fn is_exact_basename_query(query: &str) -> bool {
    !query.is_empty()
        && query.bytes().any(|b| matches!(b, b'.' | b'-' | b'_'))
        && !query.bytes().any(|b| matches!(b, b'/' | b'\\'))
}

fn now_epoch_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn smriti_file_for_index(index_file: &Path) -> PathBuf {
    let Some(parent) = index_file.parent() else {
        return vicaya_core::paths::smriti_path();
    };
    if parent.file_name().is_some_and(|name| name == "index") {
        return parent
            .parent()
            .map(|state_dir| state_dir.join("smriti.json"))
            .unwrap_or_else(|| parent.join("smriti.json"));
    }
    parent.join("smriti.json")
}

fn apply_smriti_boosts(
    state: &DaemonState,
    results: &mut Vec<vicaya_index::SearchResult>,
    limit: usize,
) {
    if !state.config.smriti_enabled() || results.is_empty() || state.smriti.entries.is_empty() {
        results.truncate(limit);
        return;
    }

    let now = now_epoch_seconds();
    let max_boost = state.config.smriti.max_boost;

    let boosts: Vec<f32> = results
        .iter()
        .map(|result| state.smriti.boost_for_path(&result.path, now, max_boost))
        .collect();
    if boosts.iter().all(|boost| *boost <= 0.0) {
        results.truncate(limit);
        return;
    }

    let mut ranked: Vec<(usize, f32, vicaya_index::SearchResult)> = results
        .drain(..)
        .enumerate()
        .map(|(idx, result)| {
            let boosted_score = result.score + boosts[idx];
            (idx, boosted_score, result)
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });

    results.extend(
        ranked
            .into_iter()
            .take(limit)
            .map(|(_, score, mut result)| {
                result.score = score.min(1.0);
                result
            }),
    );
    if results.len() > limit {
        results.truncate(limit);
    }
}

fn estimated_path_tree_bytes(paths: usize) -> usize {
    // BTreeMap does not expose its allocation sizes. Approximate the standard
    // library's 11-slot nodes as half full, with headers and child pointers.
    let nodes = paths.div_ceil(6);
    let node_bytes = 11 * (std::mem::size_of::<String>() + std::mem::size_of::<FileId>())
        + 4 * std::mem::size_of::<usize>();
    nodes * node_bytes
}

fn hash_map_allocated_bytes<K, V>(map: &std::collections::HashMap<K, V>) -> usize {
    // `HashMap` allocates a contiguous bucket array plus a control byte array.
    // We approximate control bytes as 1 byte per bucket (hashbrown SwissTable style).
    map.capacity() * std::mem::size_of::<(K, V)>() + map.capacity()
}

fn snapshot_path_for_id(snapshot: &IndexSnapshot, file_id: FileId) -> Option<&str> {
    let meta = snapshot.file_table.get(file_id)?;
    snapshot.string_arena.get(meta.path_offset, meta.path_len)
}

fn discover_link_peers(snapshot: &IndexSnapshot, missing: &HashSet<(u64, u64)>) -> HardLinkGroups {
    let mut groups = HardLinkGroups::new();
    if missing.is_empty() {
        return groups;
    }
    // Notifications can name a new alias without naming its formerly single-link
    // peer. Find all missing keys in one read-side pass. Never do this in an upsert.
    #[cfg(test)]
    assert!(
        !crate::WATCHER_STATE_WRITE_HELD.get(),
        "full file-table walk during a live index write"
    );
    for (id, meta) in snapshot.file_table.iter() {
        let key = (meta.dev, meta.ino);
        if meta.path_len > 0 && missing.contains(&key) {
            groups.entry(key).or_default().insert(id);
        }
    }
    groups
}

fn build_name_map(snapshot: &IndexSnapshot) -> std::collections::HashMap<String, Vec<FileId>> {
    let mut map = std::collections::HashMap::<String, Vec<FileId>>::new();
    for (file_id, meta) in snapshot.file_table.iter() {
        if meta.name_len == 0 || meta.path_len == 0 {
            continue;
        }
        let Some(name) = snapshot.string_arena.get(meta.name_offset, meta.name_len) else {
            continue;
        };
        map.entry(name.to_lowercase()).or_default().push(file_id);
    }
    map
}

fn build_recent_order(snapshot: &IndexSnapshot) -> Vec<FileId> {
    let mut ids: Vec<FileId> = snapshot
        .file_table
        .iter()
        .filter_map(|(file_id, meta)| (meta.path_len > 0 && meta.name_len > 0).then_some(file_id))
        .collect();
    ids.sort_unstable_by(|&a, &b| {
        let a_meta = snapshot.file_table.get(a);
        let b_meta = snapshot.file_table.get(b);
        let a_mtime = a_meta.map(|m| m.mtime).unwrap_or_default();
        let b_mtime = b_meta.map(|m| m.mtime).unwrap_or_default();
        b_mtime.cmp(&a_mtime).then_with(|| a.cmp(&b))
    });
    ids
}

fn replace_state(state: &SharedState, mut rebuilt: DaemonState) {
    let old_state = {
        let mut current = state.write().unwrap();
        let acquired = std::time::Instant::now();
        rebuilt.smriti = std::mem::take(&mut current.smriti);
        rebuilt.startup_notice = current.startup_notice.take();
        let old = std::mem::replace(&mut *current, rebuilt);
        drop(current);
        tracing::trace!(
            target: "vicaya_watcher_timing",
            hold_us = acquired.elapsed().as_micros() as u64,
            "snapshot state write lock"
        );
        old
    };

    // Dropping a multi-GB old state can monopolize allocator locks and stall
    // foreground IPC threads. Retire it outside the shared-state lock so
    // status/search stay responsive while the allocator reclaims memory.
    retire_state(old_state);
}

fn retire_state(old_state: DaemonState) {
    let spawn_result = std::thread::Builder::new()
        .name("vicaya-retired-state-drop".to_string())
        .spawn(move || {
            #[cfg(test)]
            let retirement_probe = old_state.retirement_probe.clone();
            drop(old_state);
            let released = relieve_malloc_pressure();
            if released > 0 {
                debug!(
                    "Released {} bytes from malloc after state retirement",
                    released
                );
            }
            #[cfg(test)]
            if let Some(probe) = retirement_probe {
                probe.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });

    if let Err(err) = spawn_result {
        // If thread creation fails, Rust drops the closure and its captured
        // state before returning. The daemon can continue; the only lost
        // behavior is asynchronous retirement.
        warn!("Failed to retire old daemon state asynchronously: {}", err);
    }
}

#[cfg(target_os = "macos")]
fn relieve_malloc_pressure() -> usize {
    extern "C" {
        fn malloc_zone_pressure_relief(
            zone: *mut libc::malloc_zone_t,
            goal: libc::size_t,
        ) -> libc::size_t;
    }

    // Passing a null zone asks malloc to inspect all zones; a zero goal requests
    // maximal relief. This is best-effort and may legitimately release 0 bytes.
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) as usize }
}

#[cfg(not(target_os = "macos"))]
fn relieve_malloc_pressure() -> usize {
    0
}

const REBUILD_EVENT_CAPACITY: usize = 8192;
const REBUILD_CATCH_UP_PASSES: usize = 3;
const STARTUP_SCOPE_BUDGET: usize = 64_000_000;

/// Live refreshes and the rebuild's final state swap share this barrier.
#[derive(Default)]
pub(crate) struct RebuildEvents {
    pending: Option<RebuildChanges>,
    reconcile_requested: bool,
    immediate_reconcile: bool,
    startup_catch_up: bool,
    generation: u64,
    #[cfg(test)]
    startup_budget_override: Option<usize>,
}

#[derive(Default)]
struct RebuildChanges {
    paths: BTreeMap<PathBuf, bool>,
    overflowed: bool,
    startup_budget_remaining: Option<usize>,
}

fn startup_scope_bytes(path: &Path) -> usize {
    // Include the B-tree's spare slots and both allocation headers.
    96 + path.as_os_str().len().next_multiple_of(16)
}

impl RebuildEvents {
    fn begin(&mut self, initializing: bool) {
        let budget = STARTUP_SCOPE_BUDGET;
        #[cfg(test)]
        let budget = self.startup_budget_override.unwrap_or(budget);
        self.pending = Some(RebuildChanges {
            startup_budget_remaining: initializing.then_some(budget),
            ..RebuildChanges::default()
        });
    }

    pub(crate) fn remember(&mut self, batch: &[IndexUpdate]) {
        let Some(pending) = self.pending.as_mut().filter(|pending| !pending.overflowed) else {
            return;
        };
        for IndexUpdate { path, recursive } in batch {
            if let Some(current) = pending.paths.get_mut(path) {
                *current |= *recursive;
                continue;
            }
            let accepted = if let Some(remaining) = &mut pending.startup_budget_remaining {
                let bytes = startup_scope_bytes(path);
                if bytes > *remaining {
                    false
                } else {
                    *remaining -= bytes;
                    true
                }
            } else {
                pending.paths.len() < REBUILD_EVENT_CAPACITY
            };
            if !accepted {
                pending.overflowed = true;
                self.reconcile_requested = true;
                break;
            }
            pending.paths.insert(path.clone(), *recursive);
        }
    }

    pub(crate) fn request_reconcile(&mut self) {
        self.reconcile_requested = true;
    }

    pub(crate) fn take_reconcile_request(&mut self) -> bool {
        std::mem::take(&mut self.reconcile_requested)
    }

    pub(crate) fn take_immediate_reconcile(&mut self) -> bool {
        std::mem::take(&mut self.immediate_reconcile)
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
}

pub fn full_rebuild_from_disk(
    state: &SharedState,
    events: &Mutex<RebuildEvents>,
    rebuild_lock: &Mutex<()>,
    shutdown: &AtomicBool,
) -> Result<Option<usize>> {
    rebuild_with(
        state,
        events,
        rebuild_lock,
        shutdown,
        |config| {
            Scanner::new(config.clone()).scan_until_cancelled(|| shutdown.load(Ordering::Relaxed))
        },
        refresh_rebuilt,
    )
}

fn rebuild_with(
    state: &SharedState,
    events: &Mutex<RebuildEvents>,
    rebuild_lock: &Mutex<()>,
    shutdown: &AtomicBool,
    scan: impl FnOnce(&Config) -> Result<IndexSnapshot>,
    mut replay: impl FnMut(&mut DaemonState, Vec<IndexUpdate>, &AtomicBool) -> Result<()>,
) -> Result<Option<usize>> {
    let _rebuild_guard = rebuild_lock.lock().unwrap();
    let (config, index_file, initializing) = {
        let mut events = events.lock().unwrap();
        let mut current = state.write().unwrap();
        events.begin(current.initializing);
        current.reconciling = true;
        (
            current.config.clone(),
            current.index_file.clone(),
            current.initializing,
        )
    };

    let result = (|| {
        info!("Starting full index rebuild from disk...");
        let snapshot = scan(&config)?;
        snapshot.save(&index_file)?;
        let mut rebuilt = DaemonState::new(config, index_file, snapshot);

        // Replay off-lock, then copy any remaining dirty scopes from the live
        // state before publishing. Continuous edits need no empty-queue instant.
        for pass in 0..=REBUILD_CATCH_UP_PASSES {
            let barrier_started = std::time::Instant::now();
            let mut events = events.lock().unwrap();
            let acquired = std::time::Instant::now();
            let pending = events.pending.as_mut().unwrap();
            if pending.overflowed && !initializing {
                // Preserve the searchable state if we dropped changes needed
                // to publish this replacement. The overflow queues a retry.
                return Ok(None);
            }
            let overflowed = pending.overflowed;
            let scopes = std::mem::take(&mut pending.paths);
            if scopes.is_empty() || pass == REBUILD_CATCH_UP_PASSES {
                apply_live_overlay(state, &mut rebuilt, scopes);
                if initializing && overflowed {
                    warn!("Startup change retention reached its memory ceiling. Publishing the index and reconciling immediately.");
                    events.immediate_reconcile = true;
                    events.startup_catch_up = true;
                    rebuilt.reconciling = true;
                } else {
                    events.startup_catch_up = false;
                }
                let count = rebuilt.indexed_file_count();
                replace_state(state, rebuilt);
                events.generation = events.generation.wrapping_add(1);
                events.pending = None;
                drop(events);
                tracing::trace!(
                    target: "vicaya_watcher_timing",
                    hold_us = acquired.elapsed().as_micros() as u64,
                    wait_us = acquired.duration_since(barrier_started).as_micros() as u64,
                    "snapshot publication event barrier"
                );
                info!("Full rebuild complete: {} files indexed", count);
                return Ok(Some(count));
            }
            drop(events);
            if initializing {
                apply_live_overlay(state, &mut rebuilt, scopes);
            } else {
                let updates = scopes
                    .into_iter()
                    .map(|(path, recursive)| IndexUpdate { path, recursive })
                    .collect();
                replay(&mut rebuilt, updates, shutdown)?;
            }
        }
        unreachable!("the last catch-up pass always returns")
    })();

    if !matches!(&result, Ok(Some(_))) {
        let mut events = events.lock().unwrap();
        events.pending = None;
        if !shutdown.load(Ordering::Relaxed) {
            events.request_reconcile();
        }
        state.write().unwrap().reconciling = events.startup_catch_up;
    }

    result
}

fn apply_live_overlay(
    state: &SharedState,
    rebuilt: &mut DaemonState,
    scopes: BTreeMap<PathBuf, bool>,
) {
    if !scopes.is_empty() {
        let overlay = prepare_live_overlay(state, scopes);
        for update in overlay.into_updates(rebuilt) {
            rebuilt.apply_prepared_update(update);
        }
    }
}

fn refresh_rebuilt(
    rebuilt: &mut DaemonState,
    pending: Vec<IndexUpdate>,
    shutdown: &AtomicBool,
) -> Result<()> {
    if !pending.is_empty() {
        let refresh = prepare_refresh(&rebuilt.config, pending, shutdown)?;
        for update in refresh.into_updates(rebuilt) {
            rebuilt.apply_prepared_update(update);
        }
    }
    Ok(())
}

/// IPC server that handles client connections.
pub struct IpcServer {
    listener: UnixListener,
    handler: IpcHandler,
    socket_path: PathBuf,
}

#[derive(Clone)]
struct IpcHandler {
    state: SharedState,
    shutdown: Arc<AtomicBool>,
    rebuild_events: Arc<Mutex<RebuildEvents>>,
    rebuild_lock: Arc<Mutex<()>>,
    smriti_persist_lock: Arc<Mutex<()>>,
}

impl IpcServer {
    /// Create a new IPC server.
    pub fn new(
        socket_path: &Path,
        state: SharedState,
        shutdown: Arc<AtomicBool>,
        rebuild_events: Arc<Mutex<RebuildEvents>>,
        rebuild_lock: Arc<Mutex<()>>,
    ) -> Result<Self> {
        // If a socket exists and is connectable, assume another daemon is already running.
        if socket_path.exists() {
            match UnixStream::connect(socket_path) {
                Ok(_) => {
                    return Err(vicaya_core::Error::Ipc(format!(
                        "Daemon already running (socket active at {})",
                        socket_path.display()
                    )));
                }
                Err(_) => {
                    // Stale socket, remove it.
                    let _ = std::fs::remove_file(socket_path);
                }
            }
        }

        // Ensure parent directory exists
        if let Some(parent) = socket_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let listener = UnixListener::bind(socket_path)
            .map_err(|e| vicaya_core::Error::Ipc(format!("Failed to bind socket: {}", e)))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| vicaya_core::Error::Ipc(format!("Failed to set nonblocking: {}", e)))?;
        info!("IPC server listening on {}", socket_path.display());

        Ok(Self {
            listener,
            socket_path: socket_path.to_path_buf(),
            handler: IpcHandler {
                state,
                shutdown,
                rebuild_events,
                rebuild_lock,
                smriti_persist_lock: Arc::new(Mutex::new(())),
            },
        })
    }

    /// Run the server loop.
    pub fn run(&self) -> Result<()> {
        let mut socket = libc::pollfd {
            fd: self.listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        while !self.handler.shutdown.load(Ordering::Relaxed) {
            match self.listener.accept() {
                Ok((stream, _addr)) => {
                    if let Err(e) = stream.set_nonblocking(false) {
                        error!("Failed to set client stream blocking mode: {}", e);
                    }
                    let handler = self.handler.clone();
                    std::thread::spawn(move || handler.handle_client(stream));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    // The listener owns the descriptor for the duration of poll.
                    // The timeout lets us notice shutdown from a client thread.
                    if unsafe { libc::poll(&mut socket, 1, 50) } < 0 {
                        let error = std::io::Error::last_os_error();
                        if error.kind() != std::io::ErrorKind::Interrupted {
                            return Err(error.into());
                        }
                    }
                }
                Err(e) => {
                    error!("Failed to accept connection: {}", e);
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        }

        Ok(())
    }
}

impl IpcHandler {
    /// Handle a single client connection.
    fn handle_client(&self, mut stream: UnixStream) {
        let peer_addr = stream.peer_addr().ok();
        debug!("Client connected: {:?}", peer_addr);

        let mut reader = BufReader::new(stream.try_clone().unwrap());

        loop {
            match vicaya_core::ipc::read_message(&mut reader) {
                Ok(None) => {
                    debug!("Client disconnected");
                    return;
                }
                Ok(Some(line)) => {
                    let request = match Request::from_json(&line) {
                        Ok(req) => req,
                        Err(e) => {
                            error!("Failed to parse request: {}", e);
                            let response = Response::Error {
                                message: format!("Invalid request: {}", e),
                            };
                            self.send_response(&mut stream, &response);
                            return;
                        }
                    };

                    debug!("Received request: {:?}", request);
                    let shutdown_requested = matches!(request, Request::Shutdown);
                    let response = self.handle_request(request);
                    self.send_response(&mut stream, &response);

                    if shutdown_requested {
                        info!("Shutdown requested");
                        self.shutdown.store(true, Ordering::Relaxed);
                    }
                    if self.shutdown.load(Ordering::Relaxed) {
                        return;
                    }
                }
                Err(e) => {
                    error!("Failed to read from client: {}", e);
                    let response = Response::Error {
                        message: e.to_string(),
                    };
                    self.send_response(&mut stream, &response);
                    return;
                }
            }
        }
    }

    /// Handle a request and generate a response.
    fn handle_request(&self, request: Request) -> Response {
        match request {
            Request::Search {
                query,
                limit,
                scope,
                filter_scope,
                recent_if_empty,
            } => {
                let state = self.state.read().unwrap();
                if state.initializing {
                    return Response::Error {
                        message: state
                            .startup_notice
                            .clone()
                            .unwrap_or_else(|| "Building the initial index".into()),
                    };
                }
                let engine = QueryEngine::new(
                    &state.snapshot.file_table,
                    &state.snapshot.string_arena,
                    &state.snapshot.trigram_index,
                );

                let scope_path = scope
                    .filter(|s| !s.trim().is_empty())
                    .map(std::path::PathBuf::from);
                let filter_scope_path = filter_scope
                    .filter(|s| !s.trim().is_empty())
                    .map(std::path::PathBuf::from);
                const SCOPED_LINEAR_SEARCH_LIMIT: usize = 100_000;
                let scoped_file_ids = filter_scope_path.as_deref().and_then(|scope| {
                    state.scoped_file_ids_up_to(scope, SCOPED_LINEAR_SEARCH_LIMIT)
                });
                let exact_name_file_ids = state.exact_name_file_ids(&query).map(|ids| {
                    if let Some(scope) = filter_scope_path.as_deref() {
                        state
                            .filter_file_ids_in_scope(&ids, scope)
                            .unwrap_or_default()
                    } else {
                        ids
                    }
                });
                let trimmed_query_is_empty = query.trim().is_empty();
                let search_limit = if state.config.smriti_enabled()
                    && !state.smriti.entries.is_empty()
                    && !trimmed_query_is_empty
                {
                    limit
                        .saturating_mul(4)
                        .max(limit)
                        .min(limit.saturating_add(300))
                } else {
                    limit
                };

                // If query is empty and recent_if_empty is true, return recent files
                let mut results = if trimmed_query_is_empty && recent_if_empty {
                    if let Some((file_ids, true)) = scoped_file_ids.as_ref() {
                        engine.recent_file_ids(limit, file_ids)
                    } else {
                        let file_ids = state
                            .recent_file_ids(limit, filter_scope_path.as_deref())
                            .unwrap_or_default();
                        engine.recent_file_ids(limit, &file_ids)
                    }
                } else if let Some(file_ids) = exact_name_file_ids.as_deref() {
                    engine.exact_name_file_ids(search_limit, file_ids)
                } else if let Some((file_ids, true)) = scoped_file_ids.as_ref() {
                    let query_obj = Query {
                        term: query,
                        limit: search_limit,
                        scope: scope_path,
                        filter_scope: filter_scope_path,
                    };
                    engine.search_file_ids(&query_obj, file_ids)
                } else {
                    let query_obj = Query {
                        term: query,
                        limit: search_limit,
                        scope: scope_path,
                        filter_scope: filter_scope_path,
                    };
                    engine.search(&query_obj)
                };
                if !trimmed_query_is_empty {
                    apply_smriti_boosts(&state, &mut results, limit);
                }

                let ipc_results = results
                    .into_iter()
                    .map(|r| vicaya_core::ipc::SearchResult {
                        path: r.path,
                        name: r.name,
                        score: r.score,
                        size: r.size,
                        mtime: r.mtime,
                    })
                    .collect();

                Response::SearchResults {
                    results: ipc_results,
                }
            }
            Request::Status => {
                let state = self.state.read().unwrap();
                Response::Status {
                    pid: std::process::id() as i32,
                    build: vicaya_core::ipc::BuildInfo {
                        version: vicaya_core::build_info::BUILD_INFO.version.to_string(),
                        git_sha: vicaya_core::build_info::BUILD_INFO.git_sha.to_string(),
                        timestamp: vicaya_core::build_info::BUILD_INFO.timestamp.to_string(),
                        target: vicaya_core::build_info::BUILD_INFO.target.to_string(),
                    },
                    indexed_files: state.indexed_file_count(),
                    trigram_count: state.snapshot.trigram_index.trigram_count(),
                    arena_size: state.snapshot.string_arena.size(),
                    index_allocated_bytes: state.estimated_index_allocated_bytes(),
                    state_allocated_bytes: state.estimated_state_allocated_bytes(),
                    last_updated: state.last_updated,
                    reconciling: state.reconciling,
                    initializing: state.initializing,
                    startup_notice: state.startup_notice.clone(),
                }
            }
            Request::Rebuild { dry_run } => {
                if dry_run {
                    let config = { self.state.read().unwrap().config.clone() };
                    let scanner = Scanner::new(config);
                    let snapshot = match scanner.scan() {
                        Ok(s) => s,
                        Err(e) => {
                            error!("Rebuild failed: {}", e);
                            return Response::Error {
                                message: format!("Rebuild failed: {}", e),
                            };
                        }
                    };

                    let files_indexed = snapshot.file_table.len();
                    return Response::RebuildComplete { files_indexed };
                }

                match full_rebuild_from_disk(
                    &self.state,
                    &self.rebuild_events,
                    &self.rebuild_lock,
                    &self.shutdown,
                ) {
                    Ok(Some(files_indexed)) => Response::RebuildComplete { files_indexed },
                    Ok(None) => Response::Error { message: "Filesystem changes outpaced the rebuild. The daemon queued another reconciliation.".into() },
                    Err(e) => Response::Error {
                        message: format!("Rebuild failed: {}", e),
                    },
                }
            }
            Request::SmritiRecord {
                path,
                query,
                action,
            } => {
                let _persist_guard = self.smriti_persist_lock.lock().unwrap();
                let Some((store, smriti_file)) = ({
                    let mut state = self.state.write().unwrap();
                    if !state.config.smriti_enabled() {
                        None
                    } else {
                        let now = now_epoch_seconds();
                        state.smriti.record(path, query, action, now);
                        let max_entries = state.config.smriti.max_entries;
                        state.smriti.prune_to_limit(max_entries);
                        Some((state.smriti.clone(), state.smriti_file.clone()))
                    }
                }) else {
                    return Response::Ok;
                };
                match store.save_atomic(&smriti_file) {
                    Ok(()) => Response::Ok,
                    Err(e) => Response::Error {
                        message: format!("Failed to save Smriti usage memory: {}", e),
                    },
                }
            }
            Request::SmritiList {
                query,
                limit,
                filter_scope,
            } => {
                let state = self.state.read().unwrap();
                if !state.config.smriti_enabled() {
                    return Response::SmritiEntries {
                        entries: Vec::new(),
                    };
                }
                let scope = filter_scope
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(Path::new);
                let entries =
                    state
                        .smriti
                        .list(query.as_deref(), limit, scope, now_epoch_seconds());
                Response::SmritiEntries { entries }
            }
            Request::SmritiForget { path } => {
                let _persist_guard = self.smriti_persist_lock.lock().unwrap();
                let Some((removed, store, smriti_file)) = ({
                    let mut state = self.state.write().unwrap();
                    if !state.config.smriti_enabled() {
                        None
                    } else {
                        let removed = state.smriti.forget(&path);
                        Some((removed, state.smriti.clone(), state.smriti_file.clone()))
                    }
                }) else {
                    return Response::SmritiForgot { removed: false };
                };
                if !removed {
                    return Response::SmritiForgot { removed };
                }
                match store.save_atomic(&smriti_file) {
                    Ok(()) => Response::SmritiForgot { removed },
                    Err(e) => Response::Error {
                        message: format!("Failed to save Smriti usage memory: {}", e),
                    },
                }
            }
            Request::SmritiClear => {
                let _persist_guard = self.smriti_persist_lock.lock().unwrap();
                let Some((store, smriti_file)) = ({
                    let mut state = self.state.write().unwrap();
                    if !state.config.smriti_enabled() {
                        None
                    } else {
                        state.smriti.clear();
                        Some((state.smriti.clone(), state.smriti_file.clone()))
                    }
                }) else {
                    return Response::Ok;
                };
                match store.save_atomic(&smriti_file) {
                    Ok(()) => Response::Ok,
                    Err(e) => Response::Error {
                        message: format!("Failed to save Smriti usage memory: {}", e),
                    },
                }
            }
            Request::Shutdown => Response::Ok,
        }
    }

    /// Send a response to the client.
    fn send_response(&self, stream: &mut UnixStream, response: &Response) {
        match response.to_json() {
            Ok(json) => {
                let mut data = json;
                data.push('\n');
                if let Err(e) = stream.write_all(data.as_bytes()) {
                    error!("Failed to send response: {}", e);
                }
            }
            Err(e) => {
                error!("Failed to serialize response: {}", e);
            }
        }
    }
}

impl IpcServer {
    #[cfg(test)]
    fn handle_request(&self, request: Request) -> Response {
        self.handler.handle_request(request)
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use vicaya_core::config::{ContentSearchConfig, PerformanceConfig, SmritiConfig};
    use vicaya_scanner::Scanner;

    fn test_config(root: &Path, vicaya_dir: &Path) -> Config {
        Config {
            index_roots: vec![root.to_path_buf()],
            exclusions: vec![],
            respect_ignore_files: true,
            index_path: vicaya_dir.join("index"),
            max_memory_mb: 128,
            performance: PerformanceConfig {
                scanner_threads: 2,
                reconcile_hour: 3,
            },
            smriti: SmritiConfig::default(),
            content_search: ContentSearchConfig::default(),
        }
    }

    fn build_state(root: &Path, vicaya_dir: &Path) -> DaemonState {
        let config = test_config(root, vicaya_dir);
        std::fs::create_dir_all(&config.index_path).unwrap();
        let snapshot = Scanner::new(config.clone()).scan().unwrap();
        DaemonState::new(config, vicaya_dir.join("index.bin"), snapshot)
    }

    fn retirement_probe() -> Arc<std::sync::atomic::AtomicUsize> {
        Arc::new(std::sync::atomic::AtomicUsize::new(0))
    }

    fn wait_for_retired_state_drop(probe: &std::sync::atomic::AtomicUsize, after: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if probe.load(std::sync::atomic::Ordering::SeqCst) > after {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        panic!("retired daemon state was not dropped");
    }

    #[test]
    fn smriti_boosts_preserve_engine_order_without_memory() {
        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        std::fs::write(root.path().join("server.go"), "package main\n").unwrap();
        let state = build_state(root.path(), vicaya_dir.path());
        let mut results = vec![
            vicaya_index::SearchResult {
                path: "/tmp/project/src/server.go".to_string(),
                name: "server.go".to_string(),
                score: 0.9,
                size: 1,
                mtime: 10,
            },
            vicaya_index::SearchResult {
                path: "/tmp/project/node_modules/server.go".to_string(),
                name: "server.go".to_string(),
                score: 0.9,
                size: 1,
                mtime: 20,
            },
        ];

        apply_smriti_boosts(&state, &mut results, 2);

        assert_eq!(results[0].path, "/tmp/project/src/server.go");
        assert_eq!(results[1].path, "/tmp/project/node_modules/server.go");
    }

    #[test]
    fn replace_state_preserves_live_smriti_store() {
        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        std::fs::write(root.path().join("Cargo.toml"), "[package]\n").unwrap();

        let mut old = build_state(root.path(), vicaya_dir.path());
        old.smriti.record(
            "/tmp/live/Cargo.toml".to_string(),
            "cargo".to_string(),
            vicaya_core::smriti::SmritiAction::Open,
            123,
        );
        let rebuilt = build_state(root.path(), vicaya_dir.path());
        assert!(rebuilt.smriti.entries.is_empty());

        let state = Arc::new(RwLock::new(old));
        replace_state(&state, rebuilt);

        assert!(state
            .read()
            .unwrap()
            .smriti
            .entries
            .contains_key("/tmp/live/Cargo.toml"));
    }

    #[test]
    fn move_path_updates_maps_for_plain_rename() {
        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();

        let from = root.path().join("from.txt");
        let to = root.path().join("renamed.txt");
        std::fs::write(&from, "from").unwrap();

        let mut state = build_state(root.path(), vicaya_dir.path());
        let file_id = state.get_file_id_for_path(&from.to_string_lossy()).unwrap();

        std::fs::rename(&from, &to).unwrap();
        state.apply_updates([
            IndexUpdate {
                path: from.clone(),
                recursive: true,
            },
            IndexUpdate {
                path: to.clone(),
                recursive: true,
            },
        ]);

        assert!(state
            .get_file_id_for_path(&from.to_string_lossy())
            .is_none());
        assert!(state.get_file_id_for_path(&to.to_string_lossy()).is_some());
        assert_eq!(state.snapshot.file_table.get(file_id).unwrap().path_len, 0);
    }

    #[test]
    fn move_path_refreshes_overwritten_destination_and_tombstones_source() {
        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();

        let from = root.path().join("from.txt");
        let to = root.path().join("to.txt");
        std::fs::write(&from, "from source").unwrap();
        std::fs::write(&to, "to").unwrap();

        let mut state = build_state(root.path(), vicaya_dir.path());
        let from_id = state.get_file_id_for_path(&from.to_string_lossy()).unwrap();
        let overwritten_id = state.get_file_id_for_path(&to.to_string_lossy()).unwrap();

        std::fs::rename(&from, &to).unwrap();
        state.apply_updates([
            IndexUpdate {
                path: from.clone(),
                recursive: true,
            },
            IndexUpdate {
                path: to.clone(),
                recursive: true,
            },
        ]);

        assert!(state
            .get_file_id_for_path(&from.to_string_lossy())
            .is_none());
        assert_eq!(
            state.get_file_id_for_path(&to.to_string_lossy()),
            Some(overwritten_id)
        );
        assert_eq!(
            state.snapshot.file_table.get(overwritten_id).unwrap().size,
            11
        );
        let tombstoned = state.snapshot.file_table.get(from_id).unwrap();
        assert_eq!(tombstoned.path_len, 0);
        assert_eq!(tombstoned.name_len, 0);
    }

    #[test]
    fn a_reused_device_and_inode_never_replaces_an_indexed_path() {
        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        let mut state = build_state(root.path(), vicaya_dir.path());
        let seed = 0x55CAFEu64;
        println!("inode reuse fixture seed {seed:#x}");
        let inode = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let prepared = |name: &str, linked| {
            PreparedIndexUpdate::Upsert(PreparedFileMeta {
                path: root.path().join(name).to_string_lossy().into_owned(),
                name: name.into(),
                size: 16,
                mtime: 1,
                dev: 2,
                ino: inode,
                linked,
            })
        };
        state.apply_prepared_update(prepared("former", true));
        state.apply_prepared_update(prepared("former-alias", true));
        state.apply_prepared_update(prepared("reused", false));
        for name in ["former", "former-alias", "reused"] {
            assert!(state
                .paths
                .contains_key(root.path().join(name).to_string_lossy().as_ref()));
        }

        for name in ["former", "former-alias"] {
            state.apply_prepared_update(PreparedIndexUpdate::Delete(
                root.path().join(name).to_string_lossy().into_owned(),
            ));
        }
        assert!(state
            .paths
            .contains_key(root.path().join("reused").to_string_lossy().as_ref()));
        assert_eq!(state.paths.len(), 2, "root and the new path");
    }

    #[test]
    fn apply_update_create_modify_delete_and_exclusions_keep_maps_consistent() {
        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        let mut state = build_state(root.path(), vicaya_dir.path());

        let file = root.path().join("note.txt");
        std::fs::write(&file, "one").unwrap();
        state.apply_update(IndexUpdate {
            path: file.clone(),
            recursive: false,
        });
        let file_id = state.get_file_id_for_path(&file.to_string_lossy()).unwrap();
        assert!(state.indexed_file_count() >= 1);

        std::fs::write(&file, "updated").unwrap();
        state.apply_update(IndexUpdate {
            path: file.clone(),
            recursive: false,
        });
        let meta = state.snapshot.file_table.get(file_id).unwrap();
        assert_eq!(meta.size, 7);

        state.config.exclusions.push("target".to_string());
        let excluded = root.path().join("target").join("ignored.txt");
        std::fs::create_dir_all(excluded.parent().unwrap()).unwrap();
        std::fs::write(&excluded, "ignored").unwrap();
        state.apply_update(IndexUpdate {
            path: excluded.clone(),
            recursive: false,
        });
        assert!(state
            .get_file_id_for_path(&excluded.to_string_lossy())
            .is_none());

        std::fs::remove_file(&file).unwrap();
        state.apply_update(IndexUpdate {
            path: file.clone(),
            recursive: false,
        });
        assert!(state
            .get_file_id_for_path(&file.to_string_lossy())
            .is_none());
        assert_eq!(state.snapshot.file_table.get(file_id).unwrap().path_len, 0);
    }

    #[test]
    fn move_unknown_source_upserts_destination_and_excluded_move_tombstones() {
        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        let mut state = build_state(root.path(), vicaya_dir.path());

        let unknown = root.path().join("missing.txt");
        let created = root.path().join("created.txt");
        std::fs::write(&created, "created").unwrap();
        state.apply_updates([
            IndexUpdate {
                path: unknown.clone(),
                recursive: true,
            },
            IndexUpdate {
                path: created.clone(),
                recursive: true,
            },
        ]);
        let created_id = state
            .get_file_id_for_path(&created.to_string_lossy())
            .unwrap();

        state.config.exclusions.push("target".to_string());
        let excluded = root.path().join("target").join("created.txt");
        std::fs::create_dir_all(excluded.parent().unwrap()).unwrap();
        std::fs::rename(&created, &excluded).unwrap();
        state.apply_updates([
            IndexUpdate {
                path: created.clone(),
                recursive: true,
            },
            IndexUpdate {
                path: excluded.clone(),
                recursive: true,
            },
        ]);

        assert!(state
            .get_file_id_for_path(&created.to_string_lossy())
            .is_none());
        assert!(state
            .get_file_id_for_path(&excluded.to_string_lossy())
            .is_none());
        assert_eq!(
            state.snapshot.file_table.get(created_id).unwrap().path_len,
            0
        );
    }

    #[test]
    fn seeded_overflow_retains_live_changes_on_both_sides_of_the_swap() {
        let dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        let seed = 0x55cafe;
        println!("reconcile fixture seed {seed:#x}");
        let project = root.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let original = project.join("original");
        std::fs::write(&original, "old").unwrap();
        let state = Arc::new(RwLock::new(build_state(root.path(), dir.path())));
        let events = Mutex::new(RebuildEvents::default());
        let shutdown = AtomicBool::new(false);
        let new_project = root.path().join(format!("renamed-{seed:x}"));

        let indexed = rebuild_with(
            &state,
            &events,
            &Mutex::new(()),
            &shutdown,
            |config| {
                let snapshot = Scanner::new(config.clone()).scan()?;
                assert!(state.read().unwrap().reconciling);
                // Several overflow notices during the scan retain one next request.
                for _ in 0..7 {
                    events.lock().unwrap().request_reconcile();
                }
                let probe_started = std::time::Instant::now();
                std::fs::rename(&project, &new_project)?;
                std::fs::write(new_project.join("original"), "new content")?;
                std::fs::hard_link(new_project.join("original"), new_project.join("alias"))?;
                std::fs::write(new_project.join(".ignore"), "hidden\n")?;
                std::fs::write(new_project.join("hidden"), "excluded")?;
                crate::apply_watcher_updates(
                    &state,
                    vec![
                        IndexUpdate {
                            path: project,
                            recursive: true,
                        },
                        IndexUpdate {
                            path: new_project.clone(),
                            recursive: true,
                        },
                    ],
                    &shutdown,
                    &events,
                )?;
                let live = state.read().unwrap();
                let engine = QueryEngine::new(
                    &live.snapshot.file_table,
                    &live.snapshot.string_arena,
                    &live.snapshot.trigram_index,
                );
                let matches = engine.search(&Query {
                    term: "original".into(),
                    limit: 10,
                    scope: None,
                    filter_scope: None,
                });
                assert!(matches
                    .iter()
                    .any(|hit| hit.path == new_project.join("original").to_string_lossy()));
                assert!(probe_started.elapsed() < std::time::Duration::from_secs(2));
                Ok(snapshot)
            },
            refresh_rebuilt,
        )
        .unwrap();
        assert!(indexed.is_some());
        assert!(!state
            .read()
            .unwrap()
            .paths
            .contains_key(original.to_string_lossy().as_ref()));

        let after_swap = new_project.join(format!("after-{seed:x}"));
        std::fs::write(&after_swap, "after the swap").unwrap();
        // One event is missed in the overflow, while the subsequent edit is observed.
        std::fs::write(new_project.join("missed"), "picked up by follow-up scan").unwrap();
        crate::apply_watcher_updates(
            &state,
            vec![IndexUpdate {
                path: after_swap.clone(),
                recursive: false,
            }],
            &shutdown,
            &events,
        )
        .unwrap();
        assert!(state
            .read()
            .unwrap()
            .paths
            .contains_key(after_swap.to_string_lossy().as_ref()));
        assert!(events.lock().unwrap().take_reconcile_request());
        assert!(!events.lock().unwrap().take_reconcile_request());
        assert!(
            full_rebuild_from_disk(&state, &events, &Mutex::new(()), &shutdown)
                .unwrap()
                .is_some()
        );

        let current = state.read().unwrap();
        let fresh = Scanner::new(current.config.clone()).scan().unwrap();
        let expected: std::collections::BTreeMap<_, _> = fresh
            .file_table
            .iter()
            .filter_map(|(id, meta)| {
                Some((snapshot_path_for_id(&fresh, id)?, (meta.size, meta.mtime)))
            })
            .collect();
        let actual: std::collections::BTreeMap<_, _> = current
            .paths
            .iter()
            .map(|(path, &id)| {
                let meta = current.snapshot.file_table.get(id).unwrap();
                (path.as_str(), (meta.size, meta.mtime))
            })
            .collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn link_created_between_scanner_visits_updates_all_matching_paths() {
        let seed = 0x55cafe;
        println!("mid-scan hard-link fixture seed {seed:#x}");
        let state_dir = tempdir().unwrap();
        let left = tempdir().unwrap();
        let right = tempdir().unwrap();
        let source = left.path().join(format!("source-{seed:x}"));
        let alias = right.path().join(format!("alias-{seed:x}"));
        std::fs::write(&source, "single-link source").unwrap();
        std::fs::write(&alias, "placeholder").unwrap();

        let mut config = test_config(left.path(), state_dir.path());
        config.index_roots.push(right.path().to_path_buf());
        let visits = std::cell::Cell::new(0);
        let snapshot = Scanner::new(config.clone())
            .scan_until_cancelled(|| {
                // The first root and its only file have been visited before the
                // scanner starts on the second root and its pre-existing entry.
                if visits.replace(visits.get() + 1) == 2 {
                    std::fs::remove_file(&alias).unwrap();
                    std::fs::hard_link(&source, &alias).unwrap();
                }
                false
            })
            .unwrap();
        let state = Arc::new(RwLock::new(DaemonState::new(
            config,
            state_dir.path().join("index.bin"),
            snapshot,
        )));

        std::fs::write(
            &alias,
            "size changed through an alias created during the scan",
        )
        .unwrap();
        crate::apply_watcher_updates(
            &state,
            vec![IndexUpdate {
                path: alias.clone(),
                recursive: false,
            }],
            &AtomicBool::new(false),
            &Mutex::new(RebuildEvents::default()),
        )
        .unwrap();

        let current = state.read().unwrap();
        let fresh = Scanner::new(current.config.clone()).scan().unwrap();
        for (id, meta) in fresh.file_table.iter() {
            let path = snapshot_path_for_id(&fresh, id).unwrap();
            let live = current
                .snapshot
                .file_table
                .get(current.paths[path])
                .unwrap();
            assert_eq!((live.size, live.mtime), (meta.size, meta.mtime), "{path}");
        }
    }

    #[test]
    fn memory_estimate_counts_path_tree_nodes_and_link_group_storage() {
        let directory = tempdir().unwrap();
        let root = tempdir().unwrap();
        let original = root.path().join("original");
        std::fs::write(&original, "contents").unwrap();
        std::fs::hard_link(original, root.path().join("alias")).unwrap();
        let mut state = build_state(root.path(), directory.path());

        let total = state.estimated_state_allocated_bytes();
        let group = state.hard_links.values_mut().next().unwrap();
        let capacity = group.capacity();
        *group = HashSet::new();
        let without_group = state.estimated_state_allocated_bytes();
        assert!(total - without_group >= (capacity * std::mem::size_of::<FileId>()) as u64);

        let path_count = state.paths.len();
        state.paths.clear();
        let without_tree = state.estimated_state_allocated_bytes();
        assert!(
            without_group - without_tree
                > (path_count * std::mem::size_of::<(String, FileId)>()) as u64
        );
    }

    #[test]
    fn rebuild_queue_caps_unique_paths_and_replaces_overflow_with_rescan() {
        let mut events = RebuildEvents {
            pending: Some(RebuildChanges::default()),
            ..RebuildEvents::default()
        };
        let batch: Vec<_> = (0..=REBUILD_EVENT_CAPACITY)
            .map(|i| IndexUpdate {
                path: format!("fixture-{i}.txt").into(),
                recursive: false,
            })
            .collect();
        events.remember(&batch[..1]);
        events.remember(&batch[..REBUILD_EVENT_CAPACITY]);
        assert!(!events.pending.as_ref().unwrap().overflowed);
        events.remember(&batch[REBUILD_EVENT_CAPACITY..]);
        events.remember(&batch);
        let pending = events.pending.take().unwrap();
        assert!(pending.overflowed);
        assert_eq!(pending.paths.len(), REBUILD_EVENT_CAPACITY);
        assert!(events.take_reconcile_request());
        assert!(!events.take_reconcile_request());
    }

    #[test]
    fn failed_reconciliation_keeps_the_consumed_overflow_request_pending() {
        let directory = tempdir().unwrap();
        let root = tempdir().unwrap();
        let state = Arc::new(RwLock::new(build_state(root.path(), directory.path())));
        let events = Mutex::new(RebuildEvents::default());
        let shutdown = AtomicBool::new(false);

        events.lock().unwrap().request_reconcile();
        assert!(events.lock().unwrap().take_reconcile_request());
        let result = rebuild_with(
            &state,
            &events,
            &Mutex::new(()),
            &shutdown,
            |_| {
                Err(vicaya_core::Error::Scanner(
                    "injected transient failure".into(),
                ))
            },
            refresh_rebuilt,
        );
        assert!(result.is_err());
        assert!(!state.read().unwrap().reconciling);
        assert!(events.lock().unwrap().take_reconcile_request());
        assert!(!events.lock().unwrap().take_reconcile_request());
    }

    #[test]
    fn initial_index_publishes_when_the_rebuild_queue_overflows() {
        let directory = tempdir().unwrap();
        let root = tempdir().unwrap();
        let initial = root.path().join("initial");
        let during_scan = root.path().join("during-scan");
        let removed = root.path().join("removed-during-scan");
        let reused = root.path().join("reused");
        let replaced = root.path().join("replaced");
        let destination = root.path().join("destination");
        let source = root.path().join("source");
        std::fs::write(&initial, "from the fresh walk").unwrap();
        std::fs::write(&removed, "must disappear").unwrap();
        std::fs::write(&reused, "first contents").unwrap();
        std::fs::create_dir_all(&replaced).unwrap();
        std::fs::write(replaced.join("child"), "").unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("child"), "must move").unwrap();
        let config = test_config(root.path(), directory.path());
        let mut initial_state = DaemonState::new(
            config,
            directory.path().join("index.bin"),
            IndexSnapshot::empty(),
        );
        initial_state.initializing = true;
        let state = Arc::new(RwLock::new(initial_state));
        let events = Mutex::new(RebuildEvents::default());
        let shutdown = AtomicBool::new(false);

        let result = rebuild_with(
            &state,
            &events,
            &Mutex::new(()),
            &shutdown,
            |config| {
                let snapshot = Scanner::new(config.clone()).scan()?;
                for start in (0..2 * REBUILD_EVENT_CAPACITY).step_by(256) {
                    let paths: Vec<_> = (start..start + 256)
                        .map(|n| IndexUpdate {
                            path: root.path().join(format!("transient-{n}")),
                            recursive: false,
                        })
                        .collect();
                    crate::apply_watcher_updates(&state, paths, &shutdown, &events)?;
                }
                let apply = |paths| crate::apply_watcher_updates(&state, paths, &shutdown, &events);
                std::fs::remove_file(&removed)?;
                std::fs::remove_file(&reused)?;
                std::fs::remove_dir_all(&replaced)?;
                apply(vec![
                    IndexUpdate {
                        path: removed.clone(),
                        recursive: false,
                    },
                    IndexUpdate {
                        path: reused.clone(),
                        recursive: false,
                    },
                    IndexUpdate {
                        path: replaced.clone(),
                        recursive: true,
                    },
                    IndexUpdate {
                        path: destination.join("child"),
                        recursive: false,
                    },
                ])?;
                std::fs::write(&during_scan, "arrived after the walk")?;
                std::fs::write(&reused, "latest contents")?;
                std::fs::write(&replaced, "now a file")?;
                std::fs::rename(&source, &destination)?;
                apply(vec![
                    IndexUpdate {
                        path: during_scan.clone(),
                        recursive: false,
                    },
                    IndexUpdate {
                        path: reused.clone(),
                        recursive: false,
                    },
                    IndexUpdate {
                        path: replaced.clone(),
                        recursive: false,
                    },
                    IndexUpdate {
                        path: source.clone(),
                        recursive: true,
                    },
                    IndexUpdate {
                        path: destination.clone(),
                        recursive: true,
                    },
                ])?;
                Ok(snapshot)
            },
            |_, _, _| panic!("first publication walked the filesystem again"),
        )
        .unwrap();

        assert!(result.is_some(), "the first index was discarded");
        let state = state.read().unwrap();
        assert!(!state.initializing);
        assert!(state.paths.contains_key(initial.to_string_lossy().as_ref()));
        assert!(state
            .paths
            .contains_key(during_scan.to_string_lossy().as_ref()));
        assert!(
            !state.paths.contains_key(removed.to_str().unwrap()),
            "late deletion was lost"
        );
        assert!(!state
            .paths
            .contains_key(replaced.join("child").to_str().unwrap()));
        assert!(!state
            .paths
            .contains_key(source.join("child").to_str().unwrap()));
        let file = |path: &Path| {
            state
                .snapshot
                .file_table
                .get(state.paths[path.to_str().unwrap()])
                .unwrap()
        };
        assert_eq!(file(&reused).size, 15);
        assert_eq!(file(&replaced).size, 10);
        assert_eq!(file(&destination.join("child")).size, 9);
        assert!(!events.lock().unwrap().take_reconcile_request());
    }

    #[test]
    fn startup_overlay_ceiling_publishes_and_reports_catching_up_until_retry() {
        let directory = tempdir().unwrap();
        let root = tempdir().unwrap();
        let file = root.path().join("late-file");
        let config = test_config(root.path(), directory.path());
        let mut initial = DaemonState::new(
            config,
            directory.path().join("index.bin"),
            IndexSnapshot::empty(),
        );
        initial.initializing = true;
        let state = Arc::new(RwLock::new(initial));
        let events = Mutex::new(RebuildEvents {
            startup_budget_override: Some(1),
            ..RebuildEvents::default()
        });
        let shutdown = AtomicBool::new(false);
        assert!(rebuild_with(
            &state,
            &events,
            &Mutex::new(()),
            &shutdown,
            |config| {
                let snapshot = Scanner::new(config.clone()).scan()?;
                std::fs::write(&file, "beyond the startup safety ceiling")?;
                crate::apply_watcher_updates(
                    &state,
                    vec![IndexUpdate {
                        path: file.clone(),
                        recursive: false,
                    }],
                    &shutdown,
                    &events,
                )?;
                Ok(snapshot)
            },
            |_, _, _| panic!("first publication walked the filesystem again"),
        )
        .unwrap()
        .is_some());
        assert!(!state.read().unwrap().initializing);
        assert!(state.read().unwrap().reconciling);
        assert!(events.lock().unwrap().take_immediate_reconcile());
        assert!(!events.lock().unwrap().take_immediate_reconcile());
        assert!(events.lock().unwrap().take_reconcile_request());
        assert!(
            full_rebuild_from_disk(&state, &events, &Mutex::new(()), &shutdown)
                .unwrap()
                .is_some()
        );
        let state = state.read().unwrap();
        assert!(!state.reconciling);
        assert!(state.paths.contains_key(file.to_str().unwrap()));
    }

    #[test]
    #[ignore = "manual measurement on 100,000 synthetic in-memory scopes"]
    fn measures_large_startup_overlay_publication() {
        fn resident_bytes() -> usize {
            let pid = std::process::id().to_string();
            let result = std::process::Command::new("ps")
                .args(["-o", "rss=", "-p", &pid])
                .output()
                .unwrap();
            assert!(result.status.success());
            String::from_utf8(result.stdout)
                .unwrap()
                .trim()
                .parse::<usize>()
                .unwrap()
                * 1024
        }

        vicaya_core::logging::init();
        let directory = tempdir().unwrap();
        let root = tempdir().unwrap();
        let config = test_config(root.path(), directory.path());
        let mut initial = DaemonState::new(
            config,
            directory.path().join("index.bin"),
            IndexSnapshot::empty(),
        );
        initial.initializing = true;
        let prefix = root
            .path()
            .join("synthetic-path-component")
            .join("nested-synthetic-directory");
        let count = 100_000;
        let entry = |number| prefix.join(format!("synthetic-startup-entry-{number:06}.txt"));
        for number in 0..count {
            let path = entry(number);
            initial.apply_prepared_update(PreparedIndexUpdate::Upsert(PreparedFileMeta {
                name: path.file_name().unwrap().to_string_lossy().into_owned(),
                path: path.to_string_lossy().into_owned(),
                size: 20,
                mtime: 1,
                dev: 1,
                ino: number as u64,
                linked: false,
            }));
        }
        let state = Arc::new(RwLock::new(initial));
        let events = Mutex::new(RebuildEvents::default());
        let shutdown = AtomicBool::new(false);
        let start = std::time::Instant::now();
        let indexed = rebuild_with(
            &state, &events, &Mutex::new(()), &shutdown,
            |_| {
                let before = resident_bytes();
                for number in 0..count {
                    events.lock().unwrap().remember(&[IndexUpdate { path: entry(number), recursive: false }]);
                }
                let measured = resident_bytes().saturating_sub(before);
                println!(
                    "{count} scopes, {} path bytes, {:.1} resident bytes per scope, {} charged bytes per scope",
                    entry(0).as_os_str().len(), measured as f64 / count as f64, startup_scope_bytes(&entry(0))
                );
                Ok(IndexSnapshot::empty())
            },
            |_, _, _| panic!("first publication walked the filesystem again"),
        ).unwrap();
        assert_eq!(indexed, Some(count));
        println!("100k overlay total elapsed: {:?}", start.elapsed());
    }

    #[test]
    fn busy_rebuild_publishes_the_latest_live_paths_without_an_empty_queue() {
        let directory = tempdir().unwrap();
        let root = tempdir().unwrap();
        let project = root.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let original = project.join("original");
        std::fs::write(&original, "starts in the snapshot").unwrap();
        let config = test_config(root.path(), directory.path());
        let initial = DaemonState::new(
            config,
            directory.path().join("index.bin"),
            IndexSnapshot::empty(),
        );
        let state = Arc::new(RwLock::new(initial));
        let events = Mutex::new(RebuildEvents::default());
        let shutdown = AtomicBool::new(false);
        let newest = project.join("latest");
        let apply = || {
            crate::apply_watcher_updates(
                &state,
                vec![IndexUpdate {
                    path: project.clone(),
                    recursive: true,
                }],
                &shutdown,
                &events,
            )
        };
        let mut pass = 0;
        let result = rebuild_with(
            &state,
            &events,
            &Mutex::new(()),
            &shutdown,
            |config| {
                let snapshot = Scanner::new(config.clone()).scan()?;
                std::fs::write(&newest, "begins after the initial walk")?;
                apply()?;
                Ok(snapshot)
            },
            |rebuilt, paths, cancelled| {
                refresh_rebuilt(rebuilt, paths, cancelled)?;
                pass += 1;
                if pass == REBUILD_CATCH_UP_PASSES {
                    std::fs::remove_file(&original)?;
                }
                std::fs::write(&newest, "x".repeat(pass))?;
                apply()
            },
        )
        .unwrap();

        assert_eq!(pass, REBUILD_CATCH_UP_PASSES);
        assert!(
            result.is_some(),
            "the busy directory prevented index publication"
        );
        let config = state.read().unwrap().config.clone();
        let fresh = Scanner::new(config.clone()).scan().unwrap();
        let expected = DaemonState::new(config, directory.path().join("index.bin"), fresh);
        let current = state.read().unwrap();
        assert!(!current.initializing);
        assert_eq!(
            current.paths.keys().collect::<Vec<_>>(),
            expected.paths.keys().collect::<Vec<_>>()
        );
        let path = newest.to_str().unwrap();
        let size = |state: &DaemonState| {
            state
                .snapshot
                .file_table
                .get(state.paths[path])
                .unwrap()
                .size
        };
        assert_eq!(size(&current), size(&expected));
    }

    #[test]
    fn deleting_from_overlapping_roots_removes_every_search_entry_for_the_path() {
        let directory = tempdir().unwrap();
        let root = tempdir().unwrap();
        let nested = root.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        let path = nested.join("unique-deleted-file");
        std::fs::write(&path, "").unwrap();
        let mut config = test_config(root.path(), directory.path());
        config.index_roots.push(nested);
        let snapshot = Scanner::new(config.clone()).scan().unwrap();
        let mut state = DaemonState::new(config, directory.path().join("index.bin"), snapshot);

        std::fs::remove_file(&path).unwrap();
        state.apply_update(IndexUpdate {
            path: path.clone(),
            recursive: false,
        });
        let engine = QueryEngine::new(
            &state.snapshot.file_table,
            &state.snapshot.string_arena,
            &state.snapshot.trigram_index,
        );
        assert!(engine
            .search(&Query {
                term: "unique-deleted-file".into(),
                limit: 10,
                scope: None,
                filter_scope: None,
            })
            .is_empty());
    }

    #[test]
    fn full_rebuild_refreshes_last_updated_after_swap() {
        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        std::fs::write(root.path().join("Cargo.toml"), "[package]\n").unwrap();

        let state = Arc::new(RwLock::new(build_state(root.path(), vicaya_dir.path())));
        state.write().unwrap().last_updated = 0;
        let retirement_probe = retirement_probe();
        state.write().unwrap().retirement_probe = Some(Arc::clone(&retirement_probe));
        let retired_before = retirement_probe.load(std::sync::atomic::Ordering::SeqCst);

        let files_indexed = full_rebuild_from_disk(
            &state,
            &Mutex::new(RebuildEvents::default()),
            &Mutex::new(()),
            &AtomicBool::new(false),
        )
        .unwrap();

        assert!(files_indexed.unwrap() >= 1);
        let state = state.read().unwrap();
        assert!(state.last_updated > 0);
        assert!(!state.reconciling);
        drop(state);
        wait_for_retired_state_drop(&retirement_probe, retired_before);
    }

    #[test]
    fn replace_state_retires_old_state_without_leaking_it() {
        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        std::fs::write(root.path().join("Cargo.toml"), "[package]\n").unwrap();

        let state = Arc::new(RwLock::new(build_state(root.path(), vicaya_dir.path())));
        let rebuilt = build_state(root.path(), vicaya_dir.path());
        let retirement_probe = retirement_probe();
        state.write().unwrap().retirement_probe = Some(Arc::clone(&retirement_probe));
        let before = retirement_probe.load(std::sync::atomic::Ordering::SeqCst);

        replace_state(&state, rebuilt);
        wait_for_retired_state_drop(&retirement_probe, before);
    }

    #[test]
    fn ipc_server_handle_request_covers_status_search_rebuild_and_shutdown() {
        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        let cargo = root.path().join("Cargo.toml");
        std::fs::write(&cargo, "[package]\n").unwrap();

        let state = Arc::new(RwLock::new(build_state(root.path(), vicaya_dir.path())));
        let shutdown = Arc::new(AtomicBool::new(false));
        let rebuild_events = Arc::new(Mutex::new(RebuildEvents::default()));
        let rebuild_lock = Arc::new(Mutex::new(()));
        let socket = vicaya_dir.path().join("daemon.sock");
        let server = IpcServer::new(
            &socket,
            state,
            shutdown.clone(),
            rebuild_events,
            rebuild_lock,
        )
        .unwrap();

        match server.handle_request(Request::Status) {
            Response::Status {
                indexed_files,
                trigram_count,
                ..
            } => {
                assert!(indexed_files >= 1);
                assert!(trigram_count > 0);
            }
            other => panic!("unexpected status response: {other:?}"),
        }

        match server.handle_request(Request::Search {
            query: "Cargo".to_string(),
            limit: 10,
            scope: Some(root.path().to_string_lossy().to_string()),
            filter_scope: Some(root.path().to_string_lossy().to_string()),
            recent_if_empty: false,
        }) {
            Response::SearchResults { results } => {
                assert_eq!(results.len(), 1);
                assert_eq!(results[0].path, cargo.to_string_lossy());
            }
            other => panic!("unexpected search response: {other:?}"),
        }

        match server.handle_request(Request::Search {
            query: String::new(),
            limit: 10,
            scope: None,
            filter_scope: Some(root.path().to_string_lossy().to_string()),
            recent_if_empty: true,
        }) {
            Response::SearchResults { results } => {
                assert!(results.iter().any(|r| r.path == cargo.to_string_lossy()))
            }
            other => panic!("unexpected recent response: {other:?}"),
        }

        match server.handle_request(Request::Rebuild { dry_run: true }) {
            Response::RebuildComplete { files_indexed } => assert!(files_indexed >= 1),
            other => panic!("unexpected rebuild response: {other:?}"),
        }
    }

    #[test]
    fn smriti_recording_boosts_matching_search_results_and_lists_history() {
        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        let preferred = root.path().join("old").join("config.toml");
        let newer = root.path().join("new").join("config.toml");
        std::fs::create_dir_all(preferred.parent().unwrap()).unwrap();
        std::fs::create_dir_all(newer.parent().unwrap()).unwrap();
        std::fs::write(&preferred, "[package]\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        std::fs::write(&newer, "[package]\n").unwrap();

        let state = Arc::new(RwLock::new(build_state(root.path(), vicaya_dir.path())));
        let shutdown = Arc::new(AtomicBool::new(false));
        let rebuild_events = Arc::new(Mutex::new(RebuildEvents::default()));
        let rebuild_lock = Arc::new(Mutex::new(()));
        let socket = vicaya_dir.path().join("daemon.sock");
        let server = IpcServer::new(
            &socket,
            state,
            shutdown.clone(),
            rebuild_events,
            rebuild_lock,
        )
        .unwrap();

        assert!(matches!(
            server.handle_request(Request::SmritiRecord {
                path: preferred.to_string_lossy().to_string(),
                query: "config".to_string(),
                action: vicaya_core::smriti::SmritiAction::Open,
            }),
            Response::Ok
        ));

        match server.handle_request(Request::Search {
            query: "config".to_string(),
            limit: 2,
            scope: Some(root.path().to_string_lossy().to_string()),
            filter_scope: Some(root.path().to_string_lossy().to_string()),
            recent_if_empty: false,
        }) {
            Response::SearchResults { results } => {
                assert_eq!(
                    results.first().map(|r| r.path.as_str()),
                    Some(preferred.to_string_lossy().as_ref())
                );
            }
            other => panic!("unexpected search response: {other:?}"),
        }

        match server.handle_request(Request::Search {
            query: "config.toml".to_string(),
            limit: 2,
            scope: Some(root.path().to_string_lossy().to_string()),
            filter_scope: Some(root.path().to_string_lossy().to_string()),
            recent_if_empty: false,
        }) {
            Response::SearchResults { results } => {
                assert_eq!(
                    results.first().map(|r| r.path.as_str()),
                    Some(preferred.to_string_lossy().as_ref())
                );
            }
            other => panic!("unexpected exact-name search response: {other:?}"),
        }

        match server.handle_request(Request::SmritiList {
            query: Some("config".to_string()),
            limit: 10,
            filter_scope: Some(root.path().to_string_lossy().to_string()),
        }) {
            Response::SmritiEntries { entries } => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].path, preferred.to_string_lossy());
                assert_eq!(entries[0].total_count, 1);
            }
            other => panic!("unexpected smriti list response: {other:?}"),
        }

        assert!(matches!(
            server.handle_request(Request::SmritiForget {
                path: preferred.to_string_lossy().to_string(),
            }),
            Response::SmritiForgot { removed: true }
        ));
        assert!(matches!(
            server.handle_request(Request::SmritiForget {
                path: preferred.to_string_lossy().to_string(),
            }),
            Response::SmritiForgot { removed: false }
        ));
        match server.handle_request(Request::SmritiList {
            query: None,
            limit: 10,
            filter_scope: None,
        }) {
            Response::SmritiEntries { entries } => assert!(entries.is_empty()),
            other => panic!("unexpected smriti list response: {other:?}"),
        }
    }

    #[test]
    fn scoped_file_ids_up_to_reports_incomplete_large_scope() {
        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), "a").unwrap();
        std::fs::write(root.path().join("b.txt"), "b").unwrap();
        std::fs::write(root.path().join("c.txt"), "c").unwrap();

        let state = build_state(root.path(), vicaya_dir.path());
        let (ids, complete) = state.scoped_file_ids_up_to(root.path(), 1).unwrap();

        assert!(!complete);
        assert_eq!(ids.len(), 2);
    }

    #[test]
    fn scoped_file_ids_include_incremental_path_changes() {
        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        let mut state = build_state(root.path(), vicaya_dir.path());

        let new_file = root.path().join("new.txt");
        std::fs::write(&new_file, "new").unwrap();
        state.apply_update(IndexUpdate {
            path: new_file.clone(),
            recursive: false,
        });

        assert!(
            state
                .scoped_file_ids_up_to(root.path(), 10)
                .unwrap()
                .0
                .len()
                > 1
        );
    }

    #[test]
    fn exact_name_search_is_filtered_inside_scope() {
        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        let inside_dir = root.path().join("inside");
        let outside_dir = root.path().join("outside");
        std::fs::create_dir_all(&inside_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        let inside = inside_dir.join("main.go");
        let outside = outside_dir.join("main.go");
        std::fs::write(&inside, "package main\n").unwrap();
        std::fs::write(&outside, "package main\n").unwrap();

        let state = Arc::new(RwLock::new(build_state(root.path(), vicaya_dir.path())));
        let shutdown = Arc::new(AtomicBool::new(false));
        let rebuild_events = Arc::new(Mutex::new(RebuildEvents::default()));
        let rebuild_lock = Arc::new(Mutex::new(()));
        let socket = vicaya_dir.path().join("daemon.sock");
        let server =
            IpcServer::new(&socket, state, shutdown, rebuild_events, rebuild_lock).unwrap();

        match server.handle_request(Request::Search {
            query: "main.go".to_string(),
            limit: 10,
            scope: Some(inside_dir.to_string_lossy().to_string()),
            filter_scope: Some(inside_dir.to_string_lossy().to_string()),
            recent_if_empty: false,
        }) {
            Response::SearchResults { results } => {
                assert_eq!(results.len(), 1);
                assert_eq!(results[0].path, inside.to_string_lossy());
            }
            other => panic!("unexpected exact scoped search response: {other:?}"),
        }

        assert!(outside.exists());
    }

    #[test]
    fn ipc_server_accepts_persistent_client_requests() {
        use std::io::Write as _;
        use std::os::unix::net::UnixStream;

        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        let cargo = root.path().join("Cargo.toml");
        std::fs::write(&cargo, "[package]\n").unwrap();

        let state = Arc::new(RwLock::new(build_state(root.path(), vicaya_dir.path())));
        let shutdown = Arc::new(AtomicBool::new(false));
        let rebuild_events = Arc::new(Mutex::new(RebuildEvents::default()));
        let rebuild_lock = Arc::new(Mutex::new(()));
        let socket = vicaya_dir.path().join("daemon.sock");
        let server = IpcServer::new(
            &socket,
            state,
            shutdown.clone(),
            rebuild_events,
            rebuild_lock,
        )
        .unwrap();
        let server_thread = std::thread::spawn(move || server.run().unwrap());

        let mut stream = UnixStream::connect(&socket).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());

        let send = |stream: &mut UnixStream, request: Request| {
            let mut json = request.to_json().unwrap();
            json.push('\n');
            stream.write_all(json.as_bytes()).unwrap();
        };

        send(&mut stream, Request::Status);
        let line = vicaya_core::ipc::read_message(&mut reader)
            .unwrap()
            .unwrap();
        assert!(matches!(
            Response::from_json(&line).unwrap(),
            Response::Status { .. }
        ));

        send(
            &mut stream,
            Request::Search {
                query: "Cargo".to_string(),
                limit: 10,
                scope: Some(root.path().to_string_lossy().to_string()),
                filter_scope: Some(root.path().to_string_lossy().to_string()),
                recent_if_empty: false,
            },
        );
        let line = vicaya_core::ipc::read_message(&mut reader)
            .unwrap()
            .unwrap();
        match Response::from_json(&line).unwrap() {
            Response::SearchResults { results } => assert_eq!(results.len(), 1),
            other => panic!("unexpected persistent search response: {other:?}"),
        }

        send(&mut stream, Request::Shutdown);
        let line = vicaya_core::ipc::read_message(&mut reader)
            .unwrap()
            .unwrap();
        assert!(matches!(Response::from_json(&line).unwrap(), Response::Ok));

        drop(reader);
        drop(stream);
        server_thread.join().unwrap();
        assert!(shutdown.load(Ordering::Relaxed));
    }

    #[test]
    fn ipc_server_handles_multiple_tui_clients_concurrently() {
        use std::io::Write as _;
        use std::os::unix::net::UnixStream;

        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        let cargo = root.path().join("Cargo.toml");
        std::fs::write(&cargo, "[package]\n").unwrap();

        let state = Arc::new(RwLock::new(build_state(root.path(), vicaya_dir.path())));
        let shutdown = Arc::new(AtomicBool::new(false));
        let rebuild_events = Arc::new(Mutex::new(RebuildEvents::default()));
        let rebuild_lock = Arc::new(Mutex::new(()));
        let socket = vicaya_dir.path().join("daemon.sock");
        let server = IpcServer::new(
            &socket,
            state,
            shutdown.clone(),
            rebuild_events,
            rebuild_lock,
        )
        .unwrap();
        let server_thread = std::thread::spawn(move || server.run().unwrap());

        let mut clients = Vec::new();
        for _ in 0..4 {
            let socket = socket.clone();
            let scope = root.path().to_string_lossy().to_string();
            clients.push(std::thread::spawn(move || {
                let mut stream = UnixStream::connect(&socket).unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());

                let send = |stream: &mut UnixStream, request: Request| {
                    let mut json = request.to_json().unwrap();
                    json.push('\n');
                    stream.write_all(json.as_bytes()).unwrap();
                };

                send(&mut stream, Request::Status);
                let line = vicaya_core::ipc::read_message(&mut reader)
                    .unwrap()
                    .unwrap();
                assert!(matches!(
                    Response::from_json(&line).unwrap(),
                    Response::Status { .. }
                ));

                send(
                    &mut stream,
                    Request::Search {
                        query: "Cargo".to_string(),
                        limit: 10,
                        scope: Some(scope.clone()),
                        filter_scope: Some(scope),
                        recent_if_empty: false,
                    },
                );
                let line = vicaya_core::ipc::read_message(&mut reader)
                    .unwrap()
                    .unwrap();
                match Response::from_json(&line).unwrap() {
                    Response::SearchResults { results } => assert_eq!(results.len(), 1),
                    other => panic!("unexpected concurrent search response: {other:?}"),
                }
            }));
        }

        for client in clients {
            client.join().unwrap();
        }

        let mut stream = UnixStream::connect(&socket).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut json = Request::Shutdown.to_json().unwrap();
        json.push('\n');
        stream.write_all(json.as_bytes()).unwrap();
        let line = vicaya_core::ipc::read_message(&mut reader)
            .unwrap()
            .unwrap();
        assert!(matches!(Response::from_json(&line).unwrap(), Response::Ok));

        server_thread.join().unwrap();
        assert!(shutdown.load(Ordering::Relaxed));
    }
}
