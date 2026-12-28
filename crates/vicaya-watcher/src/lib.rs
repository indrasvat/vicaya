//! Filesystem notifications for refreshing indexed paths.

use notify::event::{CreateKind, ModifyKind, RemoveKind};
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};
use vicaya_core::Result;

const EVENT_CAPACITY: usize = 8192;
const ROOT_CHECK_INTERVAL: Duration = Duration::from_millis(250);

/// Paths whose current contents should be checked, regardless of event order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IndexUpdate {
    Create {
        path: String,
    },
    Modify {
        path: String,
    },
    Delete {
        path: String,
    },
    Move {
        from: String,
        to: String,
    },
    /// Refresh a subtree or all roots when notification coverage is uncertain.
    Rescan {
        path: Option<String>,
    },
}

struct Subscription {
    _watcher: RecommendedWatcher,
    receiver: Receiver<Event>,
    lost_events: Arc<AtomicBool>,
    aliases: Vec<(PathBuf, PathBuf)>,
}

impl Subscription {
    fn new(roots: &[PathBuf]) -> Result<Self> {
        let (tx, receiver) = sync_channel(EVENT_CAPACITY);
        let lost_events = Arc::new(AtomicBool::new(false));
        let lost = Arc::clone(&lost_events);
        let mut watcher = RecommendedWatcher::new(
            move |event: notify::Result<Event>| {
                if !event.is_ok_and(|event| tx.try_send(event).is_ok()) {
                    lost.store(true, Ordering::Release);
                }
            },
            Config::default(),
        )
        .map_err(|error| vicaya_core::Error::Watcher(error.to_string()))?;

        let mut aliases = Vec::new();
        for root in roots {
            let Ok(real_path) = root.canonicalize() else {
                continue;
            };
            if !aliases.iter().any(|(path, _)| path == &real_path) {
                info!("Watching path: {}", root.display());
                watcher
                    .watch(&real_path, RecursiveMode::Recursive)
                    .map_err(|error| vicaya_core::Error::Watcher(error.to_string()))?;
            }
            aliases.push((real_path, root.clone()));
        }
        Ok(Self {
            _watcher: watcher,
            receiver,
            lost_events,
            aliases,
        })
    }
}

/// Filesystem watcher that reattaches when a configured root changes identity.
pub struct FileWatcher {
    roots: Vec<PathBuf>,
    identities: Vec<Option<(u64, u64)>>,
    subscription: Subscription,
    next_root_check: Instant,
}

impl FileWatcher {
    /// Subscribe before scanning so startup changes remain queued.
    pub fn new(paths: &[PathBuf]) -> Result<Self> {
        let identities = paths.iter().map(|path| root_identity(path)).collect();
        let subscription = Subscription::new(paths)?;
        Ok(Self {
            roots: paths.to_vec(),
            identities,
            subscription,
            next_root_check: Instant::now() + ROOT_CHECK_INTERVAL,
        })
    }

    /// Drain a bounded batch without blocking. Dropped events trigger a rescan.
    pub fn poll_updates(&mut self) -> Vec<IndexUpdate> {
        if Instant::now() >= self.next_root_check {
            self.next_root_check = Instant::now() + ROOT_CHECK_INTERVAL;
            let identities: Vec<_> = self.roots.iter().map(|path| root_identity(path)).collect();
            if identities != self.identities {
                match Subscription::new(&self.roots) {
                    Ok(subscription) => {
                        self.identities = identities;
                        self.subscription = subscription;
                        return vec![IndexUpdate::Rescan { path: None }];
                    }
                    Err(error) => warn!("Could not reattach filesystem watcher: {error}"),
                }
            }
        }

        let mut updates = Vec::new();
        for event in self.subscription.receiver.try_iter().take(EVENT_CAPACITY) {
            if event.need_rescan() {
                self.subscription.lost_events.store(true, Ordering::Release);
            } else {
                for path in &event.paths {
                    for (real_root, root) in &self.subscription.aliases {
                        if let Ok(relative) = path.strip_prefix(real_root) {
                            let requested = if relative.as_os_str().is_empty() {
                                root.clone()
                            } else {
                                root.join(relative)
                            };
                            if let Some(update) = path_update(&event, &requested) {
                                updates.push(update);
                            }
                        }
                    }
                }
            }
        }
        if self.subscription.lost_events.swap(false, Ordering::AcqRel) {
            return vec![IndexUpdate::Rescan { path: None }];
        }
        updates
    }
}

fn root_identity(path: &Path) -> Option<(u64, u64)> {
    let metadata = path.metadata().ok()?;
    metadata.is_dir().then(|| (metadata.dev(), metadata.ino()))
}

fn path_update(event: &Event, path: &Path) -> Option<IndexUpdate> {
    let path = path.to_string_lossy().into_owned();
    Some(match event.kind {
        EventKind::Create(CreateKind::Folder)
        | EventKind::Remove(RemoveKind::Folder)
        | EventKind::Modify(ModifyKind::Name(_)) => IndexUpdate::Rescan { path: Some(path) },
        EventKind::Create(_) => IndexUpdate::Create { path },
        EventKind::Remove(_) => IndexUpdate::Delete { path },
        EventKind::Modify(_) | EventKind::Any => IndexUpdate::Modify { path },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::RenameMode;

    #[test]
    fn ambiguous_rename_refreshes_each_reported_endpoint() {
        let event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any)));
        for path in ["/project/old", "/project/new"] {
            assert!(matches!(
                path_update(&event, Path::new(path)),
                Some(IndexUpdate::Rescan { path: Some(candidate) }) if candidate == path
            ));
        }
    }
}
