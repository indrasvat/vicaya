//! vicaya-daemon: Background service for vicaya.

mod ipc_server;

use clap::Parser;
use std::os::unix::net::UnixStream;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock};
use tracing::{info, warn};
use vicaya_core::{Config, Result};
use vicaya_scanner::IndexSnapshot;
use vicaya_watcher::{FileWatcher, IndexUpdate};

use crate::ipc_server::{
    prepare_refresh, DaemonState, IpcServer, PreparedIndexUpdate, RebuildEvents, SharedState,
};

const WATCHER_APPLY_CHUNK_SIZE: usize = 256;

#[cfg(test)]
thread_local! {
    static WATCHER_STATE_WRITE_HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Parser)]
#[command(about = "Run the vicaya indexing daemon", disable_version_flag = true)]
struct Args {
    /// Print the daemon version.
    #[arg(short = 'V', long)]
    version: bool,
}

fn main() -> Result<()> {
    if Args::parse().version {
        println!(
            "{}",
            vicaya_core::build_info::BUILD_INFO.version_line("vicaya-daemon")
        );
        return Ok(());
    }

    let lock_deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
    let _owner = loop {
        if let Some(owner) = vicaya_core::daemon::try_claim_index()? {
            break owner;
        }
        if std::time::Instant::now() >= lock_deadline {
            return Err(vicaya_core::Error::Config(
                "Index already owned by another process".into(),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let socket_path = vicaya_core::ipc::socket_path();
    // Older daemons do not hold daemon.lock. Check their socket before migrating
    // the on-disk cache, just as we would before binding a new listener.
    match UnixStream::connect(&socket_path) {
        Ok(_) => return Err(vicaya_core::Error::Config("Daemon already running".into())),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) => {}
        Err(error) => return Err(error.into()),
    }
    vicaya_core::logging::init();
    info!("vicaya daemon starting...");

    // Load or create default config
    let config = load_config()?;
    config.ensure_index_dir()?;
    let _snapshot_owner = vicaya_core::daemon::claim_snapshot_directory(&config.index_path)?;
    if let Err(error) = IndexSnapshot::remove_abandoned_temps(&config.index_path) {
        warn!("Could not clean up abandoned snapshots: {error}");
    }

    let index_file = config.index_path.join("index.bin");
    let legacy_journal = config.index_path.join("index.journal");
    if let Err(error) = std::fs::remove_file(&legacy_journal) {
        if error.kind() != std::io::ErrorKind::NotFound {
            warn!(
                "Could not remove obsolete journal {}: {error}",
                legacy_journal.display()
            );
        }
    }
    let watcher = FileWatcher::new(config.clone())?;

    // Check if index exists, otherwise build it
    let mut startup_notice = None;
    let (snapshot, initializing) = match IndexSnapshot::load(&index_file) {
        Ok(snapshot) => (snapshot, false),
        Err(error) => {
            if !matches!(&error, vicaya_core::Error::Io(err) if err.kind() == std::io::ErrorKind::NotFound)
            {
                let notice = format!("Index was damaged or incompatible; rebuilding ({error})");
                eprintln!("{notice}");
                startup_notice = Some(notice);
            }
            (IndexSnapshot::empty(), true)
        }
    };

    if !initializing {
        info!("Loaded {} index entries", snapshot.file_table.len());
    }

    let mut initial_state = DaemonState::new(config.clone(), index_file.clone(), snapshot);
    initial_state.startup_notice = startup_notice;
    initial_state.initializing = initializing;
    initial_state.reconciling = initializing;
    let state: SharedState = Arc::new(RwLock::new(initial_state));

    let shutdown = Arc::new(AtomicBool::new(false));
    let rebuild_events = Arc::new(Mutex::new(RebuildEvents::default()));
    let rebuild_lock = Arc::new(Mutex::new(()));

    // Bind only after the index and watcher are initialized.
    let server = IpcServer::new(
        &socket_path,
        Arc::clone(&state),
        Arc::clone(&shutdown),
        Arc::clone(&rebuild_events),
        Arc::clone(&rebuild_lock),
    )?;

    // Record PID once we're successfully bound.
    vicaya_core::daemon::write_pid(std::process::id() as i32)?;

    // Start watcher thread
    let watcher_thread = start_watcher_thread(
        watcher,
        Arc::clone(&state),
        Arc::clone(&shutdown),
        Arc::clone(&rebuild_events),
    )?;

    // Start reconciliation thread to catch up on missed updates during downtime.
    let reconcile_thread = start_reconcile_thread(
        config.clone(),
        Arc::clone(&state),
        Arc::clone(&shutdown),
        Arc::clone(&rebuild_events),
        Arc::clone(&rebuild_lock),
    )?;

    info!("vicaya daemon running. Press Ctrl+C to stop.");

    // Run the IPC server (blocks until shutdown)
    let server_result = server.run();

    shutdown.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Err(e) = watcher_thread.join() {
        warn!("Watcher thread did not shut down cleanly: {:?}", e);
    }
    if let Err(e) = reconcile_thread.join() {
        warn!("Reconcile thread did not shut down cleanly: {:?}", e);
    }

    // An IPC rebuild can still be finishing a snapshot write on its client thread.
    let _rebuild_guard = rebuild_lock.lock().unwrap();

    // Best-effort cleanup.
    let _ = vicaya_core::daemon::remove_pid_file();

    server_result
}

fn load_config() -> Result<Config> {
    let config_path = vicaya_core::paths::config_path();

    if config_path.exists() {
        Config::load(&config_path)
    } else {
        let config = Config::default();
        std::fs::create_dir_all(config_path.parent().unwrap())?;
        config.save(&config_path)?;
        Ok(config)
    }
}

fn start_watcher_thread(
    mut watcher: FileWatcher,
    state: SharedState,
    shutdown: Arc<AtomicBool>,
    rebuild_events: Arc<Mutex<RebuildEvents>>,
) -> Result<std::thread::JoinHandle<()>> {
    let handle = std::thread::spawn(move || {
        while !shutdown.load(std::sync::atomic::Ordering::Relaxed) {
            let batch = watcher.poll_updates();
            if batch.needs_reconcile {
                rebuild_events.lock().unwrap().request_reconcile();
            }
            let updates = batch.updates;

            if updates.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(50));
                continue;
            }

            if let Err(error) = apply_watcher_updates(&state, updates, &shutdown, &rebuild_events) {
                warn!("Could not refresh indexed paths: {error}");
            }
        }

        info!("Watcher thread exiting");
    });

    Ok(handle)
}

fn apply_watcher_updates(
    state: &SharedState,
    updates: Vec<IndexUpdate>,
    shutdown: &AtomicBool,
    rebuild_events: &Mutex<RebuildEvents>,
) -> Result<()> {
    let config = { state.read().unwrap().config.clone() };
    loop {
        let generation = rebuild_events.lock().unwrap().generation();
        let refresh = prepare_refresh(&config, updates.iter().cloned(), shutdown)?;
        let mut events = rebuild_events.lock().unwrap();
        if events.generation() != generation {
            // The snapshot changed during the walk. Refresh again against disk
            // before applying metadata prepared for the previous generation.
            continue;
        }
        events.remember(&updates);
        let updates = refresh.into_updates(&state.read().unwrap());
        apply_watcher_updates_chunked(state, updates, WATCHER_APPLY_CHUNK_SIZE, |_| {
            std::thread::yield_now();
        });
        return Ok(());
    }
}

fn apply_watcher_updates_chunked<F>(
    state: &SharedState,
    updates: Vec<PreparedIndexUpdate>,
    chunk_size: usize,
    mut after_chunk: F,
) where
    F: FnMut(usize),
{
    let chunk_size = chunk_size.max(1);
    let mut updates = updates.into_iter().peekable();

    let mut chunks = 0;
    while updates.peek().is_some() {
        let mut state = state.write().unwrap();
        let acquired = std::time::Instant::now();
        #[cfg(test)]
        WATCHER_STATE_WRITE_HELD.set(true);
        for update in updates.by_ref().take(chunk_size) {
            state.apply_prepared_update(update);
            if acquired.elapsed() >= std::time::Duration::from_millis(4) {
                break;
            }
        }
        let elapsed = acquired.elapsed();
        drop(state);
        #[cfg(test)]
        WATCHER_STATE_WRITE_HELD.set(false);
        tracing::debug!(target: "vicaya_watcher_timing", write_hold_us = elapsed.as_micros() as u64, "watcher applied index writes");
        chunks += 1;
        if updates.peek().is_some() {
            after_chunk(chunks);
        }
    }
}

fn start_reconcile_thread(
    config: Config,
    state: SharedState,
    shutdown: Arc<AtomicBool>,
    rebuild_events: Arc<Mutex<RebuildEvents>>,
    rebuild_lock: Arc<Mutex<()>>,
) -> Result<std::thread::JoinHandle<()>> {
    let handle = std::thread::spawn(move || {
        use std::time::{Duration, Instant};

        let mut daily = Instant::now(); // Reconcile the startup cache immediately.
        let mut pace = ReconcilePace::new(daily);
        while !shutdown.load(std::sync::atomic::Ordering::Relaxed) {
            let now = Instant::now();
            let immediate = rebuild_events.lock().unwrap().take_immediate_reconcile();
            if !immediate && !pace.ready(now) {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            let requested = rebuild_events.lock().unwrap().take_reconcile_request();
            if !immediate && !requested && now < daily {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }

            let result = crate::ipc_server::full_rebuild_from_disk(
                &state,
                &rebuild_events,
                &rebuild_lock,
                &shutdown,
            );
            let finished = Instant::now();
            pace.finish(now, finished);
            daily = finished + next_reconcile_sleep(config.performance.reconcile_hour);

            match result {
                Ok(Some(_)) => {}
                Ok(None) => {
                    info!("Filesystem changes outpaced reconciliation; queued another scan")
                }
                Err(error) => {
                    if shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    warn!("Reconciliation failed: {error}");
                    if state.read().unwrap().initializing {
                        shutdown.store(true, std::sync::atomic::Ordering::Relaxed);
                        return;
                    }
                }
            }
        }
    });

    Ok(handle)
}

struct ReconcilePace {
    next_allowed: std::time::Instant,
}

impl ReconcilePace {
    fn new(now: std::time::Instant) -> Self {
        Self { next_allowed: now }
    }

    fn ready(&self, now: std::time::Instant) -> bool {
        now >= self.next_allowed
    }

    fn finish(&mut self, started: std::time::Instant, finished: std::time::Instant) {
        use std::time::Duration;
        let cooldown = finished
            .duration_since(started)
            .saturating_mul(4)
            .clamp(Duration::from_secs(2), Duration::from_secs(300));
        self.next_allowed = finished + cooldown;
    }
}

fn next_reconcile_sleep(reconcile_hour: u8) -> std::time::Duration {
    use chrono::{Local, TimeZone};

    let now = Local::now();
    let today = now.date_naive();
    let hour = reconcile_hour as u32;

    let naive_today = today
        .and_hms_opt(hour, 0, 0)
        .unwrap_or_else(|| today.and_hms_opt(3, 0, 0).unwrap());

    let mut target = Local
        .from_local_datetime(&naive_today)
        .earliest()
        .unwrap_or(now);

    if target <= now {
        let tomorrow = today + chrono::Duration::days(1);
        let naive_tomorrow = tomorrow
            .and_hms_opt(hour, 0, 0)
            .unwrap_or_else(|| tomorrow.and_hms_opt(3, 0, 0).unwrap());
        target = Local
            .from_local_datetime(&naive_tomorrow)
            .earliest()
            .unwrap_or(now + chrono::Duration::hours(24));
    }

    let delta = target - now;
    delta.to_std().unwrap_or(std::time::Duration::from_secs(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tempfile::tempdir;
    use vicaya_core::config::PerformanceConfig;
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
            smriti: vicaya_core::config::SmritiConfig::default(),
            content_search: vicaya_core::config::ContentSearchConfig::default(),
        }
    }

    fn build_state(root: &Path, vicaya_dir: &Path) -> SharedState {
        let config = test_config(root, vicaya_dir);
        std::fs::create_dir_all(&config.index_path).unwrap();
        let snapshot = Scanner::new(config.clone()).scan().unwrap();
        Arc::new(RwLock::new(DaemonState::new(
            config,
            vicaya_dir.join("index.bin"),
            snapshot,
        )))
    }

    fn state_contains_path(state: &DaemonState, path: &Path) -> bool {
        let needle = path.to_string_lossy();
        state.snapshot.file_table.iter().any(|(_, meta)| {
            if meta.path_len == 0 {
                return false;
            }

            state
                .snapshot
                .string_arena
                .get(meta.path_offset, meta.path_len)
                .is_some_and(|indexed| indexed == needle)
        })
    }

    #[test]
    fn watcher_updates_release_state_lock_between_chunks() {
        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        let state = build_state(root.path(), vicaya_dir.path());

        let first = root.path().join("one.txt");
        let second = root.path().join("two.txt");
        std::fs::write(&first, "one").unwrap();
        std::fs::write(&second, "two").unwrap();

        let refresh = prepare_refresh(
            &state.read().unwrap().config,
            vec![
                IndexUpdate {
                    path: first.clone(),
                    recursive: false,
                },
                IndexUpdate {
                    path: second.clone(),
                    recursive: false,
                },
            ],
            &AtomicBool::new(false),
        )
        .unwrap();
        let updates = refresh.into_updates(&state.read().unwrap());
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let worker_state = Arc::clone(&state);

        let worker = std::thread::spawn(move || {
            apply_watcher_updates_chunked(&worker_state, updates, 1, |chunk| {
                if chunk == 1 {
                    ready_tx.send(()).unwrap();
                    resume_rx.recv().unwrap();
                }
            });
        });

        ready_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        {
            let state = state.read().unwrap();
            assert!(!state.paths.is_empty());
        }
        resume_tx.send(()).unwrap();
        worker.join().unwrap();

        let state = state.read().unwrap();
        assert!(state_contains_path(&state, &first));
        assert!(state_contains_path(&state, &second));
    }

    #[test]
    fn first_notification_for_a_new_hard_link_does_not_walk_under_the_write_lock() {
        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        let original = root.path().join("original");
        let alias = root.path().join("alias");
        std::fs::write(&original, "initial").unwrap();
        let state = build_state(root.path(), vicaya_dir.path());
        std::fs::hard_link(&original, &alias).unwrap();
        std::fs::write(&alias, "longer content").unwrap();

        apply_watcher_updates(
            &state,
            vec![IndexUpdate {
                path: alias.clone(),
                recursive: false,
            }],
            &AtomicBool::new(false),
            &Mutex::new(RebuildEvents::default()),
        )
        .unwrap();

        let state = state.read().unwrap();
        for path in [&original, &alias] {
            let id = state.paths[&path.to_string_lossy().into_owned()];
            assert_eq!(state.snapshot.file_table.get(id).unwrap().size, 14);
        }
    }

    #[test]
    fn a_sixty_second_scan_under_constant_overflow_uses_one_fifth_of_the_time() {
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let mut pace = ReconcilePace::new(start);
        let mut events = RebuildEvents::default();
        let mut scan_ends = None;
        let mut scanning = 0;
        let mut starts = Vec::new();
        for second in 0..1200 {
            let now = start + Duration::from_secs(second);
            events.request_reconcile();
            if let Some(begin) = scan_ends
                .filter(|&(_, end)| end == now)
                .map(|(begin, _)| begin)
            {
                pace.finish(begin, now);
                scan_ends = None;
            }
            if scan_ends.is_none() && pace.ready(now) && events.take_reconcile_request() {
                starts.push(second);
                scan_ends = Some((now, now + Duration::from_secs(60)));
            }
            if scan_ends.is_some() {
                scanning += 1;
            }
        }
        println!("60-second fake scans under continuous overflow: {scanning}/1200 seconds");
        assert_eq!(starts, [0, 300, 600, 900]);
        assert_eq!(scanning, 240);
        assert!(events.take_reconcile_request());
        assert!(!events.take_reconcile_request());

        let vicaya_dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        let state = build_state(root.path(), vicaya_dir.path());
        state.write().unwrap().reconciling = true; // The fake scan is in flight.
        let events = Mutex::new(events);
        let needle = root.path().join("exact-path-during-scan");
        let edit_started = Instant::now();
        std::fs::write(&needle, "still searchable").unwrap();
        apply_watcher_updates(
            &state,
            vec![IndexUpdate {
                path: needle.clone(),
                recursive: false,
            }],
            &AtomicBool::new(false),
            &events,
        )
        .unwrap();
        let state = state.read().unwrap();
        let engine = vicaya_index::QueryEngine::new(
            &state.snapshot.file_table,
            &state.snapshot.string_arena,
            &state.snapshot.trigram_index,
        );
        let results = engine.search(&vicaya_index::Query {
            term: "exact-path-during-scan".to_string(),
            limit: 1,
            scope: None,
            filter_scope: None,
        });
        assert!(state.reconciling);
        assert_eq!(results[0].path, needle.to_string_lossy());
        assert!(edit_started.elapsed() < Duration::from_secs(2));
    }
}
