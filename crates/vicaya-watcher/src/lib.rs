//! Filesystem notifications for refreshing indexed paths.

use notify::event::{CreateKind, MetadataKind, ModifyKind, RemoveKind};
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use vicaya_core::Result;

const EVENT_CAPACITY: usize = 8192;
const ROOT_CHECK_INTERVAL: Duration = Duration::from_millis(250);

/// Paths whose current contents should be checked, regardless of event order.
#[derive(Debug, Clone)]
pub struct IndexUpdate {
    pub path: PathBuf,
    pub recursive: bool,
}

/// Bounded path changes and one notification-loss hint for the reconciler.
pub struct WatchBatch {
    pub updates: Vec<IndexUpdate>,
    pub needs_reconcile: bool,
}

#[derive(Default)]
struct Pending {
    paths: BTreeMap<PathBuf, bool>,
    needs_rescan: bool,
}

impl Pending {
    fn insert(&mut self, path: PathBuf, recursive: bool) {
        if let Some(current) = self.paths.get_mut(&path) {
            *current |= recursive;
        } else if self.paths.len() < EVENT_CAPACITY {
            self.paths.insert(path, recursive);
        } else {
            self.needs_rescan = true;
        }
    }
}

struct Subscription {
    _watcher: RecommendedWatcher,
    pending: Arc<Mutex<Pending>>,
}

impl Subscription {
    fn new(config: &vicaya_core::Config) -> Result<Self> {
        let aliases: Vec<_> = config
            .index_roots
            .iter()
            .filter_map(|root| Some((root.canonicalize().ok()?, root.clone())))
            .collect();
        let watch_paths: std::collections::BTreeSet<_> =
            aliases.iter().map(|(real, _)| real.clone()).collect();
        let internal_dir = vicaya_core::paths::vicaya_dir();
        let index_dir = config.index_path.clone();
        let exclusions = config.exclusions.clone();
        let use_ignore_rules = config.respect_ignore_files;
        let pending = Arc::new(Mutex::new(Pending::default()));
        let receiver = Arc::clone(&pending);
        let mut watcher = RecommendedWatcher::new(
            move |event: notify::Result<Event>| {
                let mut pending = receiver.lock().unwrap();
                let Ok(event) = event else {
                    pending.needs_rescan = true;
                    return;
                };
                if event.need_rescan() {
                    pending.needs_rescan = true;
                    return;
                }
                let kind = event.kind;
                for path in event.paths {
                    for (real_root, root) in &aliases {
                        let Ok(relative) = path.strip_prefix(real_root) else {
                            continue;
                        };
                        let requested = if relative.as_os_str().is_empty() {
                            root.clone()
                        } else {
                            root.join(relative)
                        };
                        if requested.starts_with(&internal_dir) || requested.starts_with(&index_dir)
                        {
                            continue;
                        }
                        let scope = use_ignore_rules
                            .then(|| ignore_rule_scope(&requested))
                            .flatten();
                        let rules_changed = scope.is_some();
                        let requested = scope.unwrap_or(requested);
                        if vicaya_core::filter::should_index_path(&requested, &exclusions) {
                            if let Some(recursive) = refresh_kind(kind, &requested) {
                                pending.insert(requested, recursive || rules_changed);
                            }
                        }
                    }
                }
            },
            Config::default(),
        )
        .map_err(|error| vicaya_core::Error::Watcher(error.to_string()))?;

        for real_path in watch_paths {
            info!("Watching path: {}", real_path.display());
            watcher
                .watch(&real_path, RecursiveMode::Recursive)
                .map_err(|error| vicaya_core::Error::Watcher(error.to_string()))?;
        }
        Ok(Self {
            _watcher: watcher,
            pending,
        })
    }
}

/// Filesystem watcher that reattaches when a configured root changes identity.
pub struct FileWatcher {
    config: vicaya_core::Config,
    identities: Vec<Option<(PathBuf, u64, u64)>>,
    subscription: Subscription,
    next_root_check: Instant,
}

impl FileWatcher {
    /// Subscribe before scanning so startup changes remain queued.
    pub fn new(config: vicaya_core::Config) -> Result<Self> {
        let identities = config
            .index_roots
            .iter()
            .map(|path| root_identity(path))
            .collect();
        let subscription = Subscription::new(&config)?;
        Ok(Self {
            config,
            identities,
            subscription,
            next_root_check: Instant::now() + ROOT_CHECK_INTERVAL,
        })
    }

    /// Take coalesced path requests without waiting for any reconciliation.
    pub fn poll_updates(&mut self) -> WatchBatch {
        let now = Instant::now();
        let mut changed_roots = Vec::new();
        let mut old_paths = BTreeMap::new();
        if now >= self.next_root_check {
            self.next_root_check = now + ROOT_CHECK_INTERVAL;
            let identities: Vec<_> = self
                .config
                .index_roots
                .iter()
                .map(|path| root_identity(path))
                .collect();
            if identities != self.identities {
                match Subscription::new(&self.config) {
                    Ok(subscription) => {
                        changed_roots.extend(
                            self.config
                                .index_roots
                                .iter()
                                .zip(self.identities.iter().zip(&identities))
                                .filter(|(_, (old, new))| old != new)
                                .map(|(path, _)| path.clone()),
                        );
                        self.identities = identities;
                        let old = std::mem::replace(&mut self.subscription, subscription);
                        old_paths = std::mem::take(&mut old.pending.lock().unwrap().paths);
                        self.subscription.pending.lock().unwrap().needs_rescan = true;
                    }
                    Err(error) => warn!("Could not reattach filesystem watcher: {error}"),
                }
            }
        }

        let pending = std::mem::take(&mut *self.subscription.pending.lock().unwrap());
        let mut paths = pending.paths;
        for (path, recursive) in old_paths {
            paths
                .entry(path)
                .and_modify(|current| *current |= recursive)
                .or_insert(recursive);
        }
        for path in changed_roots {
            paths.insert(path, true);
        }
        WatchBatch {
            updates: paths
                .into_iter()
                .map(|(path, recursive)| IndexUpdate { path, recursive })
                .collect(),
            needs_reconcile: pending.needs_rescan,
        }
    }
}

fn root_identity(path: &Path) -> Option<(PathBuf, u64, u64)> {
    let resolved = path.canonicalize().ok()?;
    let metadata = resolved.metadata().ok()?;
    metadata
        .is_dir()
        .then(|| (resolved, metadata.dev(), metadata.ino()))
}

fn refresh_kind(kind: EventKind, path: &Path) -> Option<bool> {
    Some(match kind {
        EventKind::Create(CreateKind::Folder | CreateKind::Any | CreateKind::Other)
        | EventKind::Remove(RemoveKind::Folder | RemoveKind::Any | RemoveKind::Other)
        | EventKind::Modify(ModifyKind::Name(_)) => true,
        EventKind::Modify(ModifyKind::Metadata(
            MetadataKind::Any | MetadataKind::Permissions | MetadataKind::Ownership,
        )) => path.is_dir(),
        EventKind::Create(_) | EventKind::Remove(_) => false,
        EventKind::Modify(_) | EventKind::Any => false,
        _ => return None,
    })
}

fn ignore_rule_scope(path: &Path) -> Option<PathBuf> {
    if matches!(path.file_name()?.to_str()?, ".ignore" | ".gitignore") {
        return path.parent().map(Path::to_path_buf);
    }
    for (ending, levels) in [(".git", 1), (".git/info", 2), (".git/info/exclude", 3)] {
        if path.ends_with(ending) {
            return path.ancestors().nth(levels).map(Path::to_path_buf);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::RenameMode;

    #[test]
    fn ambiguous_rename_and_mount_both_refresh_subtrees() {
        let rename = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any)));
        assert_eq!(refresh_kind(rename.kind, Path::new("fixture")), Some(true));
        let mount = Event::new(EventKind::Create(CreateKind::Other)).set_info("mount");
        assert_eq!(refresh_kind(mount.kind, Path::new("fixture")), Some(true));
    }

    #[test]
    fn directory_permission_notifications_refresh_the_subtree() {
        let root = tempfile::tempdir().unwrap();
        let child = root.path().join("child");
        std::fs::write(&child, "").unwrap();
        for kind in [MetadataKind::Any, MetadataKind::Ownership] {
            let event = EventKind::Modify(ModifyKind::Metadata(kind));
            assert_eq!(refresh_kind(event, root.path()), Some(true));
            assert_eq!(refresh_kind(event, &child), Some(false));
        }
    }

    #[test]
    fn repeated_notifications_share_capacity_and_keep_recursive_scope() {
        let mut pending = Pending::default();
        let path = PathBuf::from("fixture");
        for _ in 0..=EVENT_CAPACITY {
            pending.insert(path.clone(), false);
        }
        pending.insert(path.clone(), true);
        assert_eq!(pending.paths, BTreeMap::from([(path, true)]));
        assert!(!pending.needs_rescan);
    }

    #[test]
    fn reattaches_when_a_moved_root_remains_reachable_through_a_symlink() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        let moved = fixture.path().join("moved");
        std::fs::create_dir(&root).unwrap();
        let config = vicaya_core::Config {
            index_roots: vec![root.clone()],
            ..Default::default()
        };
        let mut watcher = FileWatcher::new(config).unwrap();
        let original_identity = watcher.identities.clone();

        std::fs::rename(&root, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &root).unwrap();
        watcher.next_root_check = Instant::now();
        let batch = watcher.poll_updates();

        assert_ne!(watcher.identities, original_identity);
        assert!(batch.needs_reconcile);
        assert!(batch
            .updates
            .iter()
            .any(|update| update.path == root && update.recursive));
    }

    #[test]
    fn overflow_hint_preserves_pending_paths_and_is_consumed_once() {
        let mut config = vicaya_core::Config::default();
        config.index_roots.clear();
        let mut watcher = FileWatcher::new(config).unwrap();
        let seed = 0x55CAFEu64;
        println!("overflow fixture seed {seed:#x}");
        let mut random = seed;
        let mut expected = BTreeMap::new();
        for _ in 0..32 {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            let path = PathBuf::from(format!("fixture-{}", (random >> 32) % 8));
            let recursive = (random >> 31) & 1 == 0;
            expected
                .entry(path.clone())
                .and_modify(|r| *r |= recursive)
                .or_insert(recursive);
            let mut pending = watcher.subscription.pending.lock().unwrap();
            pending.insert(path, recursive);
            pending.needs_rescan = true;
        }

        let batch = watcher.poll_updates();
        let actual: BTreeMap<_, _> = batch
            .updates
            .into_iter()
            .map(|request| (request.path, request.recursive))
            .collect();
        assert!(batch.needs_reconcile);
        assert_eq!(actual, expected);
        assert!(!watcher.poll_updates().needs_reconcile);
    }
}
