use anyhow::{Context, Result};
use librqbit::{
    api::TorrentIdOrHash, AddTorrent, AddTorrentOptions, ManagedTorrent, Session, SessionOptions,
    SessionPersistenceConfig, TorrentStatsState,
};

#[path = "torrent_metadata_cache.rs"]
mod metadata_cache;
use metadata_cache::MetadataCache;

#[path = "torrent_removal.rs"]
mod removal_journal;
#[path = "torrent_session_lock.rs"]
mod session_lock;

/// The handle type as re-exported by the crate root is unavailable in 9.1.0;
/// mirror its definition here.
type ManagedTorrentHandle = Arc<ManagedTorrent>;

use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};

// Test-only deterministic terminal watcher failure: it leaves librqbit's
// paused/resumable payload intact and exercises NSL's retry/cancel lifecycle.
// It does not claim to simulate a real librqbit storage error.
#[cfg(test)]
fn simulated_terminal_faults() -> &'static Mutex<std::collections::HashSet<(PathBuf, String)>> {
    static FAULTS: std::sync::OnceLock<Mutex<std::collections::HashSet<(PathBuf, String)>>> =
        std::sync::OnceLock::new();
    FAULTS.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

/// Test-only forced `Session::delete` lookup failure, keyed to one disposable
/// torrent and armed for exactly one request. The actual torrent stays live.
#[cfg(test)]
fn simulated_delete_failures() -> &'static Mutex<std::collections::HashSet<(PathBuf, String)>> {
    static FAULTS: std::sync::OnceLock<Mutex<std::collections::HashSet<(PathBuf, String)>>> =
        std::sync::OnceLock::new();
    FAULTS.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

/// A real Windows rename denial armed *after* the normal persistence
/// preflight, to reproduce librqbit 9.1.0's silently swallowed JSON flush
/// failure. No production build can arm this scheduling hook.
#[cfg(all(test, windows))]
fn simulated_late_json_locks() -> &'static Mutex<std::collections::HashSet<(PathBuf, String)>> {
    static FAULTS: std::sync::OnceLock<Mutex<std::collections::HashSet<(PathBuf, String)>>> =
        std::sync::OnceLock::new();
    FAULTS.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

/// One tracked download. The engine thread updates its fields; the UI reads
/// them without blocking.
#[derive(Clone, Debug, Default)]
pub struct TorrentProgress {
    pub name: String,
    /// Actual resolved download directory, also stable after librqbit
    /// restores a job with a new runtime key on the next NSL launch.
    pub output_folder: Option<PathBuf>,
    pub total_bytes: u64,
    pub progress_bytes: u64,
    pub download_speed_bps: u64,
    /// Currently connected seeders; None if the live connection state is unavailable.
    pub active_seeders: Option<u32>,
    /// Currently connected non-seeding peers (excludes active_seeders).
    pub active_peers: Option<u32>,
    pub finished: bool,
    pub paused: bool,
    pub state: String,
    pub error: Option<String>,
}

pub(crate) fn retryable_failed_transfer(progress: &TorrentProgress) -> bool {
    progress.error.is_some() && !progress.finished && progress.output_folder.is_some()
}

/// Actionable UI guidance while retaining the raw Windows/rqbit error in the
/// tooltip. A WSL device failure (31) must not be mislabeled disk full 112.
pub(crate) fn retryable_storage_error_hint(error: &str) -> Option<&'static str> {
    if error.contains("(os error 112)") {
        return Some(
            "저장 공간이 부족합니다. 다운로드 드라이브의 여유 공간을 확보한 후 재시도하세요.",
        );
    }
    if [
        "(os error 53)",
        "(os error 64)",
        "(os error 67)",
        "(os error 121)",
        "(os error 1231)",
    ]
    .iter()
    .any(|code| error.contains(code))
    {
        return Some(
            "네트워크 공유에 연결할 수 없습니다. SMB 경로와 서버 연결을 확인한 후 재시도하세요.",
        );
    }
    if error.contains("(os error 31)") {
        return Some("저장 장치에 접근할 수 없습니다. 연결과 접근 권한을 확인한 후 재시도하세요.");
    }
    None
}

/// Split rqbit's connected-peer total into seeders and non-seeding peers.
/// A paused, completed or failed torrent has no valid live connection count.
fn connected_peer_counts(live: Option<(u32, u32)>, inactive: bool) -> (Option<u32>, Option<u32>) {
    match (live, inactive) {
        (Some((total, seeders)), false) => {
            let seeders = seeders.min(total);
            (Some(seeders), Some(total - seeders))
        }
        _ => (None, None),
    }
}

/// `(job key, progress)` pairs as delivered to the UI.
pub type ProgressList = Vec<(String, TorrentProgress)>;
/// Keep user commands separate from actual transfer completion.
pub enum EngineNotice {
    Download {
        key: String,
        result: Result<(), String>,
    },
    Command {
        key: String,
        action: &'static str,
        result: Result<(), String>,
    },
}
pub type CompletionList = Vec<EngineNotice>;

/// One file from the validated torrent metadata, preserving its original ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentFileEntry {
    pub index: usize,
    pub path: PathBuf,
    pub size: u64,
}

/// Read-only torrent preview; the raw metadata is reused when starting.
#[derive(Debug)]
pub struct TorrentPreview {
    pub files: Vec<TorrentFileEntry>,
    pub torrent_bytes: Vec<u8>,
}

pub struct TorrentPreviewRequest {
    pub receiver: mpsc::Receiver<Result<TorrentPreview, String>>,
    cancel: Arc<AtomicBool>,
}

#[cfg(test)]
pub(crate) fn synthetic_preview_request() -> (
    TorrentPreviewRequest,
    mpsc::Sender<Result<TorrentPreview, String>>,
    Arc<AtomicBool>,
) {
    let (sender, receiver) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    (
        TorrentPreviewRequest {
            receiver,
            cancel: cancel.clone(),
        },
        sender,
        cancel,
    )
}

impl Drop for TorrentPreviewRequest {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

fn safe_sub_folder(path: &Path) -> bool {
    let mut components = path.components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn is_restorable_folder(output: &Path, default: &Path) -> bool {
    // A restored torrent may be deleted with its downloaded files. Only
    // restore dedicated direct children, never the downloads root itself,
    // a sibling, a nested path, or a symlink escaping the root. Incomplete
    // magnet downloads may not have created their child folder yet.
    let Some(std::path::Component::Normal(_)) = output.components().next_back() else {
        return false;
    };
    let (Ok(expected), Some(parent)) = (default.canonicalize(), output.parent()) else {
        return false;
    };
    if parent.canonicalize().ok().as_deref() != Some(expected.as_path()) {
        return false;
    }
    // Existing symlinks or junctions must resolve to a direct child; a
    // missing folder is also valid because rqbit creates it on demand.
    match std::fs::symlink_metadata(output) {
        Ok(_) => output
            .canonicalize()
            .ok()
            .is_some_and(|actual| actual.parent() == Some(expected.as_path())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// Controls the engine executes against a torrent session.
pub enum EngineCommand {
    /// Add a new magnet download.
    Add(TorrentJob),
    /// Metadata-only preview; no file transfers.
    Preview {
        magnet: String,
        response: mpsc::Sender<Result<TorrentPreview, String>>,
        cancel: Arc<AtomicBool>,
        timeout_secs: u64,
    },
    /// Pause the torrent behind a progress key.
    Pause(String),
    /// Resume a previously paused torrent.
    Resume(String),
    /// Retry a terminal transfer error using its existing persisted torrent.
    Retry(String),
    /// Remove a torrent from the session. The flag controls whether the
    /// downloaded files are deleted along with it.
    Cancel(String, bool),
    /// Release a verified completed batch transfer without deleting data.
    Handoff(String, PathBuf),
    /// Remove only fully published batch inputs from a detached transfer.
    CleanupBatch(
        String,
        PathBuf,
        Vec<BatchCleanupFile>,
        Vec<BatchCleanupFile>,
    ),
}

#[derive(Clone)]
pub(crate) struct BatchCleanupFile {
    pub path: PathBuf,
    pub size: u64,
    pub modified: std::time::SystemTime,
}

pub struct TorrentJob {
    pub key: String,
    pub magnet: String,
    /// Per-torrent sub-folder created under the session's default output
    /// folder, e.g. `downloads/Barbie Rewind/...`.
    pub sub_folder: PathBuf,
    pub torrent_bytes: Option<Vec<u8>>,
    pub only_files: Option<Vec<usize>>,
    pub cancel: Arc<AtomicBool>,
}

/// Owns the librqbit session on a dedicated tokio runtime. All public methods
/// are non-blocking so the egui UI never waits on the network.
pub struct TorrentEngine {
    command_tx: mpsc::Sender<EngineCommand>,
    progress: Arc<Mutex<HashMap<String, TorrentProgress>>>,
    cancels: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    handles: Arc<Mutex<HashMap<String, ManagedTorrentHandle>>>,
    handoffs: Arc<Mutex<HashMap<String, HandoffState>>>,
    done_rx: Mutex<mpsc::Receiver<EngineNotice>>,
    counter: Arc<AtomicU64>,
}

/// Keep the completed UI row but not rqbit's writable storage.
#[derive(Clone)]
struct DetachedDownload {
    folder: PathBuf,
    canonical_folder: PathBuf,
    files: Vec<PathBuf>,
}

enum HandoffState {
    Pending(u8),
    Retry {
        attempts: u8,
        at: std::time::Instant,
        error: String,
    },
    Detached(DetachedDownload),
}

#[allow(clippy::too_many_arguments)]
fn spawn_engine(
    default_folder: PathBuf,
    session_root: PathBuf,
    command_rx: mpsc::Receiver<EngineCommand>,
    progress: Arc<Mutex<HashMap<String, TorrentProgress>>>,
    cancels: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    handles: Arc<Mutex<HashMap<String, ManagedTorrentHandle>>>,
    handoffs: Arc<Mutex<HashMap<String, HandoffState>>>,
    done_tx: mpsc::Sender<EngineNotice>,
) -> Result<()> {
    let (ready_tx, ready_rx) = mpsc::sync_channel::<std::result::Result<(), String>>(1);
    std::thread::Builder::new()
        .name("torrent-engine".into())
        .spawn(move || -> anyhow::Result<()> {
            // Acquire before librqbit has a chance to restore, write, or
            // reconcile session.json. This must outlive the tokio runtime,
            // not merely NSL's initial startup handshake.
            let _session_guard = match session_lock::SessionLock::acquire(&session_root) {
                Ok(guard) => guard,
                Err(error) => {
                    let _ = ready_tx.send(Err(error.clone()));
                    anyhow::bail!(error);
                }
            };
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = ready_tx.send(Err(error.to_string()));
                    return Err(error.into());
                }
            };
            // Session state lives in the app folder (not inside `downloads`)
            // so the user can wipe the whole download tree without losing
            // resume data, and without seeing dot-folders among game files.
            let persistence_folder = session_root
                .parent()
                .map(|parent| parent.join("torrent-session"))
                .unwrap_or_else(|| session_root.join(".rqbit-session"));
            // Stage 23: an interrupted removal must not be restored (or
            // contacted over the network) even briefly. Reconcile the
            // exact-match JSON entries *before* Session::new_with_opts.
            // Fail closed if the journal is corrupt or atomic replacement
            // cannot be committed; the process lock remains held throughout.
            if let Err(error) = removal_journal::reconcile_before_restore(&persistence_folder) {
                let _ = ready_tx.send(Err(error.clone()));
                anyhow::bail!(error);
            }
            // Limit initialization and per-torrent peer fan-out under large queues.
            // Serialize ID allocation, persistence and state mutations separately;
            // transferring payload and resolving peer metadata remain concurrent.
            let mutation_gate = Arc::new(tokio::sync::Mutex::new(()));
            let metadata_cache = Arc::new(MetadataCache::new(&default_folder));
            #[allow(unused_mut)]
            let mut session_options = SessionOptions {
                concurrent_init_limit: Some(2),
                peer_limit: Some(32),
                persistence: Some(SessionPersistenceConfig::Json {
                    folder: Some(persistence_folder.clone()),
                }),
                ..Default::default()
            };
            // Every QA engine is loopback-only, including its listener. Never
            // expose even synthetic fixtures to LAN/public peers during tests.
            #[cfg(test)]
            {
                session_options.dht = None;
                session_options.disable_local_service_discovery = true;
                // Stage 21 isolated storage-fault QA: trigger the real
                // librqbit fastresume bitfield loading path in only a
                // disposable test folder. Production remains full-check by
                // default; do not weaken integrity checks for regular users.
                session_options.fastresume = default_folder.parent().is_some_and(|parent| {
                    parent.join(".stage21-enable-test-fastresume").is_file()
                });
                session_options.listen = Some(librqbit::ListenerOptions {
                    mode: librqbit::ListenerMode::TcpOnly,
                    listen_addr: "127.0.0.1:0".parse()?,
                    ..Default::default()
                });
            }
            let session = runtime.block_on(Session::new_with_opts(
                default_folder.clone(),
                session_options,
            ));
            let session = match session {
                Ok(session) => session,
                Err(error) => {
                    let _ = ready_tx.send(Err(format!("토렌트 세션 초기화 실패: {error:#}")));
                    return Err(error);
                }
            };
            // Reconcile any deletion that reached rqbit's in-memory removal
            // but failed to persist session.json (including a crash after
            // creating its durable intent). The identity check must match
            // id, info hash AND destination. Never delete payload files here.
            match removal_journal::pending(&persistence_folder) {
                Ok(pending) => {
                    for (intent, path) in pending {
                        let id = TorrentIdOrHash::Id(intent.id);
                        let registered = session.get(id);
                        if let Some(handle) = registered.as_ref() {
                            if !intent.matches_handle(handle) {
                                // The old id was reused for a different
                                // torrent: never remove the new owner's data.
                                let _ = removal_journal::finish(&path);
                                continue;
                            }
                            let _ = runtime.block_on(session.delete(id, false));
                        }
                        let removed = session.get(id).is_none();
                        match removal_journal::still_persisted(&persistence_folder, &intent) {
                            Ok(false) if removed => {
                                let _ = removal_journal::finish(&path);
                            }
                            state => {
                                if let Some(handle) = registered {
                                    // If recovery still cannot remove the
                                    // session, do not seed/download a job
                                    // the user explicitly asked to delete.
                                    if !removed {
                                        let _ = runtime.block_on(session.pause(&handle));
                                    }
                                }
                                let detail = match state {
                                    Err(error) => error,
                                    _ => "삭제된 토렌트의 세션 기록이 아직 남아 있습니다".into(),
                                };
                                let _ = done_tx.send(EngineNotice::Command {
                                    key: format!("r{}", intent.id),
                                    action: "remove",
                                    result: Err(format!(
                                        "토렌트 세션 복구 정리가 보류됐습니다: {detail}"
                                    )),
                                });
                            }
                        }
                    }
                }
                Err(error) => {
                    let _ = done_tx.send(EngineNotice::Command {
                        key: "session".into(),
                        action: "remove",
                        result: Err(format!("토렌트 삭제 복구 기록을 읽지 못했습니다: {error}")),
                    });
                }
            }
            // Torrents restored from the persisted session (a previous run)
            // resume downloading automatically but have no tracked job, so the
            // UI would show an empty download list. Adopt each of them into a
            // watch loop right away.
            let restored: Vec<ManagedTorrentHandle> = session
                .with_torrents(|torrents| torrents.map(|(_, handle)| handle.clone()).collect());
            let mut stale_ids: Vec<librqbit::api::TorrentIdOrHash> = Vec::new();
            for handle in restored {
                // A session saved by an older build may point at a scan folder
                // (or a since-deleted path). Drop those entries so the user can
                // re-download into the current downloads directory instead of
                // seeing a stale 100% row with no files behind it.
                let stale = !is_restorable_folder(handle.output_folder(), &default_folder);
                if stale {
                    stale_ids.push(librqbit::api::TorrentIdOrHash::Id(handle.id()));
                    continue;
                }
                let key = format!("r{}", handle.id());
                if let Ok(mut map) = handles.lock() {
                    map.insert(key.clone(), handle.clone());
                }
                let progress = progress.clone();
                let cancels = cancels.clone();
                let handles = handles.clone();
                let session = session.clone();
                let done_tx = done_tx.clone();
                let mutation_gate = mutation_gate.clone();
                runtime.spawn(async move {
                    let cancel = Arc::new(AtomicBool::new(false));
                    if let Some(result) = watch_torrent(
                        session,
                        key.clone(),
                        handle,
                        progress,
                        cancels,
                        handles,
                        cancel,
                        mutation_gate,
                    )
                    .await
                    {
                        let _ = done_tx.send(EngineNotice::Download { key, result });
                    }
                });
            }
            // Purge stale session entries (old output folders) off the runtime.
            if !stale_ids.is_empty() {
                let session = session.clone();
                let mutation_gate = mutation_gate.clone();
                runtime.spawn(async move {
                    let _guard = mutation_gate.lock().await;
                    for id in stale_ids {
                        let _ = session.delete(id, false).await;
                    }
                });
            }
            // Publish readiness only after restored handles are registered.
            let _ = ready_tx.send(Ok(()));
            // `run_job` must be able to register handles too, so wrap the
            // shared maps once more for the loop below.
            let loop_handles = handles.clone();
            // Separate cancel commands are dispatched onto the async runtime.
            // Reserve each underlying torrent identity so two rapid Remove
            // clicks cannot mutate the same persisted JSON/journal or delete
            // its output concurrently. Independent torrents stay parallel.
            let active_removals: Arc<Mutex<HashSet<String>>> =
                Arc::new(Mutex::new(HashSet::new()));
            while let Ok(command) = command_rx.recv() {
                let session = session.clone();
                let progress = progress.clone();
                let cancels = cancels.clone();
                let handles = loop_handles.clone();
                let done_tx = done_tx.clone();
                let persistence_folder = persistence_folder.clone();
                let active_removals = active_removals.clone();
                let default_folder_for_commands = default_folder.clone();
                let mutation_gate = mutation_gate.clone();
                let metadata_cache = metadata_cache.clone();
                let handoffs = handoffs.clone();
                runtime.spawn(async move {
                    let notice = match command {
                        EngineCommand::Add(job) => {
                            run_job(session, job, progress, cancels, handles, mutation_gate, metadata_cache).await
                        }
                        EngineCommand::Preview {
                            magnet,
                            response,
                            cancel,
                            timeout_secs,
                        } => {
                            let result = tokio::select! {
                                result = tokio::time::timeout(
                                    Duration::from_secs(timeout_secs),
                                    preview_torrent(&session, &magnet, &metadata_cache),
                                ) => match result {
                                    Ok(result) => result.map_err(|error| format!("{error:#}")),
                                    Err(_) => Err("토렌트 파일 목록 조회 시간이 초과되었습니다".into()),
                                },
                                _ = async {
                                    while !cancel.load(Ordering::Relaxed) {
                                        tokio::time::sleep(Duration::from_millis(100)).await;
                                    }
                                } => return,
                            };
                            let _ = response.send(result);
                            None
                        }
                        EngineCommand::Pause(key) => {
                            let _guard = mutation_gate.lock().await;
                            let result = pause_torrent(&session, &handles, &key, true).await;
                            Some(EngineNotice::Command {
                                key,
                                action: "pause",
                                result,
                            })
                        }
                        EngineCommand::Resume(key) => {
                            let _guard = mutation_gate.lock().await;
                            let result = pause_torrent(&session, &handles, &key, false).await;
                            Some(EngineNotice::Command {
                                key,
                                action: "resume",
                                result,
                            })
                        }
                        EngineCommand::Retry(key) => {
                            let _guard = mutation_gate.lock().await;
                            let result = retry_failed_torrent(
                                session,
                                key.clone(),
                                progress,
                                cancels,
                                handles,
                                done_tx.clone(),
                                mutation_gate.clone(),
                                &default_folder_for_commands,
                                &persistence_folder,
                            )
                            .await;
                            Some(EngineNotice::Command {
                                key,
                                action: "retry",
                                result,
                            })
                        }
                        EngineCommand::Handoff(key, folder) => {
                            let _guard = mutation_gate.lock().await;
                            let attempts = handoffs.lock().ok().and_then(|map| {
                                match map.get(&key) {
                                    Some(HandoffState::Pending(n)) => Some(*n),
                                    _ => None,
                                }
                            });
                            let Some(attempts) = attempts else { return; };
                            let owned = completed_handoff_paths(&handles, &key, &folder, &default_folder_for_commands);
                            let (result, detached) = match owned {
                                Ok(owned) => {
                                    let (result, removed) = remove_torrent(&session, &handles, &key, false, &persistence_folder).await;
                                    (result, removed.then_some(owned))
                                }
                                Err(error) => (Err(error), None),
                            };
                            if let Some(owned) = detached {
                                if let Ok(mut map) = handles.lock() { map.remove(&key); }
                                if let Ok(mut map) = cancels.lock() { map.remove(&key); }
                                if let Ok(mut map) = handoffs.lock() { map.insert(key.clone(), HandoffState::Detached(owned)); }
                                if let Ok(mut map) = progress.lock() {
                                    if let Some(row) = map.get_mut(&key) {
                                        row.state = "완료 · 병합 인계".into();
                                        row.paused = true;
                                        row.finished = true;
                                        row.error = None;
                                        row.download_speed_bps = 0;
                                    }
                                }
                            } else if let Ok(mut map) = handoffs.lock() {
                                map.insert(key.clone(), HandoffState::Retry {
                                    attempts,
                                    at: std::time::Instant::now() + Duration::from_millis(500 * u64::from(attempts)),
                                    error: result.as_ref().err().cloned().unwrap_or_else(|| "완료된 토렌트 파일 잠금 해제 실패".into()),
                                });
                            }
                            Some(EngineNotice::Command { key, action: "handoff", result })
                        }
                        EngineCommand::CleanupBatch(key, folder, files, publications) => {
                            let _guard = mutation_gate.lock().await;
                            let active = handles.lock().map_or(true, |map| map.values().any(|handle| handle.output_folder() == folder));
                            let detached = handoffs.lock().ok().and_then(|map| match map.get(&key) {
                                Some(HandoffState::Detached(owned)) if owned.folder == folder => Some(owned.clone()),
                                _ => None,
                            });
                            let result = if active {
                                Err("아직 등록된 다운로드 세션이 있어 자동 정리를 보류합니다".into())
                            } else if let Some(owned) = detached {
                                let mut result = cleanup_with_publication_guards(&owned, &default_folder_for_commands, &files, &publications);
                                for _ in 0..2 {
                                    if result.is_ok() { break; }
                                    tokio::time::sleep(Duration::from_millis(200)).await;
                                    result = cleanup_with_publication_guards(&owned, &default_folder_for_commands, &files, &publications);
                                }
                                result
                            } else {
                                Err("자동 정리 대상 다운로드의 소유 기록이 없습니다".into())
                            };
                            if result.is_ok() {
                                if let Ok(mut map) = handoffs.lock() { map.remove(&key); }
                                if let Ok(mut map) = progress.lock() { map.remove(&key); }
                            }
                            Some(EngineNotice::Command { key, action: "cleanup", result })
                        }
                        EngineCommand::Cancel(key, delete_files) => {
                            let reservation = handles
                                .lock()
                                .ok()
                                .and_then(|map| map.get(&key).map(|handle| format!("id:{}", handle.id())))
                                .unwrap_or_else(|| format!("key:{key}"));
                            let claimed = active_removals
                                .lock()
                                .is_ok_and(|mut ongoing| ongoing.insert(reservation.clone()));
                            if !claimed {
                                let _ = done_tx.send(EngineNotice::Command {
                                    key,
                                    action: "remove",
                                    result: Err("이 토렌트는 이미 삭제 처리 중입니다".into()),
                                });
                                return;
                            }
                            // Keep the watcher and its progress visible until
                            // the session actually drops the torrent. A failed
                            // delete (e.g. a stale id) must not strand a
                            // cancelled but still-registered transfer.
                            let _guard = mutation_gate.lock().await;
                            let detached = handoffs.lock().ok().and_then(|map| match map.get(&key) {
                                Some(HandoffState::Detached(owned)) => Some(owned.clone()),
                                _ => None,
                            });
                            let (result, session_removed) = if let Some(owned) = detached {
                                let result = if delete_files {
                                    delete_detached_download(&owned, &default_folder_for_commands)
                                } else { Ok(()) };
                                let removed = result.is_ok();
                                (result, removed)
                            } else {
                                remove_torrent(
                                    &session,
                                    &handles,
                                    &key,
                                    delete_files,
                                    &persistence_folder,
                                )
                                .await
                            };
                            if session_removed {
                                if let Ok(mut map) = handoffs.lock() { map.remove(&key); }
                                if let Ok(map) = cancels.lock() {
                                    if let Some(flag) = map.get(&key) {
                                        flag.store(true, Ordering::Release);
                                    }
                                }
                                if let Ok(mut map) = progress.lock() {
                                    map.remove(&key);
                                }
                                if let Ok(mut map) = cancels.lock() {
                                    map.remove(&key);
                                }
                                if let Ok(mut map) = handles.lock() {
                                    map.remove(&key);
                                }
                            }
                            if let Ok(mut ongoing) = active_removals.lock() {
                                ongoing.remove(&reservation);
                            }
                            Some(EngineNotice::Command {
                                key,
                                action: "remove",
                                result,
                            })
                        }
                    };
                    if let Some(notice) = notice {
                        let _ = done_tx.send(notice);
                    }
                });
            }
            Ok(())
        })
        .map_err(|e| anyhow::anyhow!("토렌트 엔진 스레드를 시작하지 못했습니다: {e}"))?;
    let ready = ready_rx
        .recv_timeout(Duration::from_secs(30))
        .context("토렌트 엔진 초기화 응답 시간 초과")?;
    ready.map_err(anyhow::Error::msg)
}

async fn pause_torrent(
    session: &Arc<Session>,
    handles: &Arc<Mutex<HashMap<String, ManagedTorrentHandle>>>,
    key: &str,
    pause: bool,
) -> Result<(), String> {
    let handle = handles
        .lock()
        .ok()
        .and_then(|map| map.get(key).cloned())
        .ok_or_else(|| "해당 다운로드 항목을 찾을 수 없습니다".to_string())?;
    if handle.is_paused() == pause && handle.stats().error.is_none() {
        return Ok(());
    }
    let outcome = if pause {
        session.pause(&handle).await
    } else {
        session.unpause(&handle).await
    };
    outcome.map_err(|e| format!("토렌트 상태 변경 실패: {e:#}"))
}

/// A failed transfer has no watch task anymore: merely unpausing its session
/// handle would leave the UI stuck on an old error forever. Reserve the key
/// before awaiting so repeated retry clicks cannot start multiple watchers.
#[allow(clippy::too_many_arguments)]
async fn retry_failed_torrent(
    session: Arc<Session>,
    key: String,
    progress: Arc<Mutex<HashMap<String, TorrentProgress>>>,
    cancels: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    handles: Arc<Mutex<HashMap<String, ManagedTorrentHandle>>>,
    done_tx: mpsc::Sender<EngineNotice>,
    mutation_gate: Arc<tokio::sync::Mutex<()>>,
    default_folder: &Path,
    persistence_folder: &Path,
) -> Result<(), String> {
    let failed = progress.lock().ok().and_then(|map| map.get(&key).cloned());
    if !failed.is_some_and(|row| retryable_failed_transfer(&row)) {
        return Err(
            "실패한 전송 기록이 없습니다. 메타데이터 실패라면 스토어에서 다시 선택하세요".into(),
        );
    }
    let mut handle = handles
        .lock()
        .ok()
        .and_then(|map| map.get(&key).cloned())
        .ok_or_else(|| "복구할 토렌트 세션을 찾을 수 없습니다".to_owned())?;
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut active = cancels
            .lock()
            .map_err(|_| "토렌트 재시도 상태를 잠글 수 없습니다".to_owned())?;
        if active.contains_key(&key) {
            return Err("이 다운로드를 이미 복구 중입니다".into());
        }
        active.insert(key.clone(), cancel.clone());
    }
    // Delete may race with the queued retry before the storage is re-opened.
    // If the command is cancelled, do not touch a removed torrent handle.
    if cancel.load(Ordering::Acquire) {
        if let Ok(mut active) = cancels.lock() {
            if active
                .get(&key)
                .is_some_and(|flag| Arc::ptr_eq(flag, &cancel))
            {
                active.remove(&key);
            }
        }
        return Err("취소한 다운로드는 재시도할 수 없습니다".into());
    }
    let resumed = if broken_none_state(&handle) {
        match rebuild_broken_handle(
            &session,
            &handles,
            &key,
            &handle,
            default_folder,
            persistence_folder,
        )
        .await
        {
            Ok(rebuilt) => {
                handle = rebuilt;
                Ok(())
            }
            Err(error) => Err(error),
        }
    } else {
        session
            .unpause(&handle)
            .await
            .map_err(|error| format!("{error:#}"))
    };
    if let Err(error) = resumed {
        if let Ok(mut active) = cancels.lock() {
            active.remove(&key);
        }
        return Err(format!("다운로드 재연결 실패: {error:#}"));
    }
    if cancel.load(Ordering::Relaxed) {
        if let Ok(mut active) = cancels.lock() {
            if active
                .get(&key)
                .is_some_and(|flag| Arc::ptr_eq(flag, &cancel))
            {
                active.remove(&key);
            }
        }
        return Err("취소된 다운로드는 재시도할 수 없습니다".into());
    }
    let updated = progress.lock().ok().is_some_and(|mut map| {
        if let Some(row) = map.get_mut(&key) {
            if row.error.is_some() && !row.finished {
                row.error = None;
                row.paused = false;
                row.state = "재연결 중".into();
                row.download_speed_bps = 0;
                return true;
            }
        }
        false
    });
    if !updated {
        if let Ok(mut active) = cancels.lock() {
            active.remove(&key);
        }
        return Err("재시도 중 다운로드 항목이 변경되었습니다".into());
    }
    tokio::spawn(async move {
        if let Some(result) = watch_torrent(
            session,
            key.clone(),
            handle,
            progress,
            cancels,
            handles,
            cancel,
            mutation_gate,
        )
        .await
        {
            let _ = done_tx.send(EngineNotice::Download { key, result });
        }
    });
    Ok(())
}

fn broken_none_state(handle: &ManagedTorrentHandle) -> bool {
    handle.stats().error.as_deref() == Some("bug: torrent in broken \"None\" state")
}

/// Caller holds the session mutation gate. Preserve all existing payloads,
/// rebuild from the exact persisted infohash and original selected-file set.
async fn rebuild_broken_handle(
    session: &Arc<Session>,
    handles: &Arc<Mutex<HashMap<String, ManagedTorrentHandle>>>,
    key: &str,
    handle: &ManagedTorrentHandle,
    default_folder: &Path,
    persistence_folder: &Path,
) -> Result<ManagedTorrentHandle, String> {
    let folder = handle.output_folder().to_path_buf();
    if !is_restorable_folder(&folder, default_folder) {
        return Err("복구 경로가 현재 다운로드 폴더와 일치하지 않습니다".into());
    }
    let sub_folder = folder
        .strip_prefix(default_folder)
        .map_err(|_| "복구 대상 경로 오류".to_string())?
        .to_path_buf();
    let bytes = handle
        .with_metadata(|meta| meta.torrent_bytes.to_vec())
        .map_err(|error| format!("{error:#}"))?;
    let magnet = librqbit::Magnet::from_id20(
        handle.info_hash(),
        handle
            .shared()
            .trackers
            .iter()
            .map(ToString::to_string)
            .collect(),
        None,
    )
    .to_string();
    let job = TorrentJob {
        key: key.to_owned(),
        magnet,
        sub_folder,
        torrent_bytes: Some(bytes),
        only_files: handle.only_files(),
        cancel: Arc::new(AtomicBool::new(false)),
    };
    let (result, removed) = remove_torrent(session, handles, key, false, persistence_folder).await;
    result?;
    if !removed {
        return Err("손상된 세션 제거를 확인하지 못했습니다".into());
    }
    if let Ok(mut map) = handles.lock() {
        map.remove(key);
    }
    let rebuilt = add_torrent(session, &job)
        .await
        .map_err(|error| format!("{error:#}"))?;
    if let Ok(mut map) = handles.lock() {
        map.insert(key.to_owned(), rebuilt.clone());
    }
    Ok(rebuilt)
}

/// File removal in librqbit 9.1.0 is best-effort and can quietly ignore
/// Windows sharing violations. Test DELETE access without changing any file
/// before dropping the torrent from its resumable session. Files may still be
/// locked between this check and deletion; the post-check handles that race.
#[cfg(windows)]
fn preflight_file_deletion(paths: &[PathBuf]) -> Result<(), String> {
    use std::os::windows::fs::OpenOptionsExt;
    for path in paths {
        match std::fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("삭제할 파일 상태를 확인하지 못했습니다: {error}")),
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err("파일 링크가 포함돼 안전하게 삭제할 수 없습니다".into());
            }
            Ok(_) => {}
        }
        // DELETE access (0x10000) and FILE_SHARE_READ|WRITE|DELETE (0x7).
        // An open handle that denies delete or an ACL restriction produces
        // an error without ever modifying the target file.
        std::fs::OpenOptions::new()
            .access_mode(0x0001_0000)
            .share_mode(0x1 | 0x2 | 0x4)
            .open(path)
            .map_err(|error| {
                format!(
                    "파일이 사용 중이거나 삭제 권한이 없습니다. 잠금 해제 후 다시 삭제하세요 ({}): {error}",
                    path.display()
                )
            })?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn preflight_file_deletion(_paths: &[PathBuf]) -> Result<(), String> {
    Ok(())
}

/// A locked or read-only session.json can make librqbit's persistence flush
/// fail silently *after* removing the live session entry. Refuse deletion
/// before changing any session or file data when that known condition exists.
#[cfg(windows)]
fn preflight_session_persistence(folder: &Path) -> Result<(), String> {
    use std::os::windows::fs::OpenOptionsExt;
    let db = folder.join("session.json");
    let metadata = match std::fs::symlink_metadata(&db) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("토렌트 세션 기록을 확인하지 못했습니다: {error}")),
    };
    if !metadata.is_file() || metadata.permissions().readonly() {
        return Err("토렌트 세션 기록이 읽기 전용이거나 일반 파일이 아닙니다".into());
    }
    std::fs::OpenOptions::new()
        .access_mode(0x0001_0000)
        .share_mode(0x1 | 0x2 | 0x4)
        .open(&db)
        .map_err(|error| {
            format!("세션 기록 파일이 사용 중입니다. 잠금 해제 후 다시 삭제하세요: {error}")
        })?;
    Ok(())
}

#[cfg(not(windows))]
fn preflight_session_persistence(_folder: &Path) -> Result<(), String> {
    Ok(())
}

fn ordinary_storage_entry(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    true
}

/// Validate each component to prevent a junction from redirecting deletion.
fn detached_owned_file(folder: &Path, relative: &Path) -> Result<Option<PathBuf>, String> {
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err("다운로드 삭제 파일명이 안전하지 않습니다".into());
    }
    let mut path = folder.to_path_buf();
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        path.push(part.as_os_str());
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Ok(meta)
                if ordinary_storage_entry(&meta)
                    && if parts.peek().is_some() {
                        meta.is_dir()
                    } else {
                        meta.is_file()
                    } => {}
            Ok(_) => {
                return Err(
                    "다운로드 파일 경로에 링크 또는 일반 파일이 아닌 항목이 있습니다".into(),
                )
            }
            Err(error) => return Err(format!("다운로드 파일 확인 실패: {error}")),
        }
    }
    Ok(Some(path))
}

fn completed_handoff_paths(
    handles: &Mutex<HashMap<String, ManagedTorrentHandle>>,
    key: &str,
    folder: &Path,
    default_folder: &Path,
) -> Result<DetachedDownload, String> {
    let handle = handles
        .lock()
        .ok()
        .and_then(|map| map.get(key).cloned())
        .ok_or_else(|| "병합 인계 대상 토렌트를 찾을 수 없습니다".to_owned())?;
    if handle.output_folder() != folder
        || !is_restorable_folder(folder, default_folder)
        || !handle.stats().finished
        || !handle.is_paused()
    {
        return Err("완료 및 일시정지가 확인된 토렌트만 병합에 인계할 수 있습니다".into());
    }
    let selected = handle
        .only_files()
        .map(|files| files.into_iter().collect::<HashSet<_>>());
    let files = handle
        .with_metadata(|metadata| {
            metadata
                .file_infos
                .iter()
                .enumerate()
                .filter(|(i, info)| {
                    !info.attrs.padding && selected.as_ref().is_none_or(|ids| ids.contains(i))
                })
                .map(|(_, info)| info.relative_filename.clone())
                .collect::<Vec<_>>()
        })
        .map_err(|error| format!("병합 인계 파일 목록을 확인하지 못했습니다: {error:#}"))?;
    if files.is_empty()
        || files.iter().any(|path| {
            path.as_os_str().is_empty()
                || !path
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
        })
    {
        return Err("병합 인계 파일 목록의 경로가 안전하지 않습니다".into());
    }
    let canonical_folder = folder
        .canonicalize()
        .map_err(|error| format!("병합 인계 폴더 확인 실패: {error}"))?;
    if !std::fs::symlink_metadata(folder)
        .is_ok_and(|meta| meta.is_dir() && ordinary_storage_entry(&meta))
    {
        return Err("병합 인계 폴더가 일반 디렉터리가 아닙니다".into());
    }
    Ok(DetachedDownload {
        folder: folder.to_path_buf(),
        canonical_folder,
        files,
    })
}

fn cleanup_with_publication_guards(
    owned: &DetachedDownload,
    root: &Path,
    inputs: &[BatchCleanupFile],
    publications: &[BatchCleanupFile],
) -> Result<(), String> {
    if publications.is_empty() {
        return Err("검증된 병합 결과가 없습니다".into());
    }
    let root_path = root.canonicalize().map_err(|error| error.to_string())?;
    let mut guards = Vec::new();
    for output in publications {
        let canonical = output
            .path
            .canonicalize()
            .map_err(|error| error.to_string())?;
        if canonical.starts_with(&root_path)
            || !std::fs::symlink_metadata(&output.path)
                .is_ok_and(|meta| meta.is_file() && ordinary_storage_entry(&meta))
        {
            return Err("병합 결과 경로가 안전하지 않아 자동 정리를 보류합니다".into());
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(1).custom_flags(0x0020_0000);
        }
        let guard = options
            .open(&output.path)
            .map_err(|error| format!("병합 결과를 안전하게 열 수 없어 자동 정리 보류: {error}"))?;
        let meta = guard.metadata().map_err(|error| error.to_string())?;
        #[cfg(windows)]
        if cleanup_handle_path(&guard)? != canonical {
            return Err("병합 결과 경로가 열기 중 변경되었습니다".into());
        }
        if !meta.is_file()
            || !ordinary_storage_entry(&meta)
            || meta.len() != output.size
            || meta.modified().ok() != Some(output.modified)
            || !output
                .path
                .canonicalize()
                .is_ok_and(|path| !path.starts_with(&root_path))
        {
            return Err("DB 반영 이후 병합 결과가 변경되어 자동 정리를 보류합니다".into());
        }
        guards.push(guard);
    }
    // Keep every verified publication open for the duration of deletion.
    let result = delete_completed_batch_download(owned, root, inputs);
    drop(guards);
    result
}

fn delete_completed_batch_download(
    owned: &DetachedDownload,
    default_folder: &Path,
    inputs: &[BatchCleanupFile],
) -> Result<(), String> {
    if inputs.is_empty() || !is_restorable_folder(&owned.folder, default_folder) {
        return Err("자동 정리 대상 경로가 안전하지 않습니다".into());
    }
    let owned_paths: HashSet<&Path> = owned.files.iter().map(PathBuf::as_path).collect();
    let mut expected = HashMap::with_capacity(inputs.len());
    for input in inputs {
        let relative = input
            .path
            .strip_prefix(&owned.folder)
            .map_err(|_| "병합 입력이 다운로드 전용 폴더 밖에 있습니다".to_owned())?;
        if expected.insert(relative, input).is_some() || input.size == 0 {
            return Err("자동 정리 대상 파일 목록이 올바르지 않습니다".into());
        }
        if let Some(path) = detached_owned_file(&owned.folder, relative)? {
            if !owned_paths.contains(relative) {
                return Err("병합 입력의 다운로드 소유 기록이 없습니다".into());
            }
            let meta = std::fs::symlink_metadata(&path).map_err(|error| error.to_string())?;
            if !meta.is_file()
                || !ordinary_storage_entry(&meta)
                || meta.len() != input.size
                || meta.modified().ok() != Some(input.modified)
            {
                return Err("병합 이후 다운로드 파일이 변경되어 자동 삭제하지 않습니다".into());
            }
        }
    }
    // Do not remove additional selected members that were not used by a
    // published batch job. Missing inputs are fine after interrupted cleanup.
    if owned
        .files
        .iter()
        .any(|file| !expected.contains_key(file.as_path()))
    {
        return Err("아직 병합하지 않은 다운로드 파일이 있어 자동 정리를 보류합니다".into());
    }
    delete_detached_download_inner(owned, default_folder, Some(&expected))?;
    // A file that appeared again or is still delete-pending must not receive
    // a successful journal acknowledgement. Retry without touching it.
    for input in inputs {
        match std::fs::symlink_metadata(&input.path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err("자동 정리 후 모든 다운로드 파일의 삭제를 확인하지 못했습니다".into()),
        }
    }
    Ok(())
}

fn delete_detached_download(owned: &DetachedDownload, default_folder: &Path) -> Result<(), String> {
    delete_detached_download_inner(owned, default_folder, None)
}

/// Resolve the opened object rather than trusting a second pathname lookup.
#[cfg(windows)]
fn cleanup_handle_path(file: &std::fs::File) -> Result<PathBuf, String> {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{GetFinalPathNameByHandleW, GETFINALPATHNAMEBYHANDLE_FLAGS},
    };
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: the handle remains valid and the buffer is writable.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                HANDLE(file.as_raw_handle()),
                &mut buf,
                GETFINALPATHNAMEBYHANDLE_FLAGS(0),
            )
        } as usize;
        if len == 0 {
            return Err(format!(
                "열린 파일 경로 확인 실패: {}",
                std::io::Error::last_os_error()
            ));
        }
        if len < buf.len() {
            return Ok(PathBuf::from(std::ffi::OsString::from_wide(&buf[..len])));
        }
        if len >= 32768 {
            return Err("열린 파일 경로가 너무 깁니다".into());
        }
        buf.resize(len + 1, 0);
    }
}

fn cleanup_stamp_matches(meta: &std::fs::Metadata, input: &BatchCleanupFile) -> bool {
    meta.is_file()
        && ordinary_storage_entry(meta)
        && meta.len() == input.size
        && meta.modified().ok() == Some(input.modified)
}

/// Acquire every delete handle before changing any payload. The Windows
/// share mode denies writes and renames until deletion of the exact opened
/// object. A partial OS failure is still recoverable from the batch journal.
#[cfg(windows)]
fn prepare_verified_batch_delete(
    path: &Path,
    canonical: &Path,
    input: &BatchCleanupFile,
) -> Result<std::fs::File, String> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION},
    };
    let file = std::fs::OpenOptions::new()
        .access_mode(0x0001_0000 | 0x80) // DELETE | FILE_READ_ATTRIBUTES
        .share_mode(1) // FILE_SHARE_READ only
        .custom_flags(0x0020_0000) // FILE_FLAG_OPEN_REPARSE_POINT
        .open(path)
        .map_err(|error| format!("다운로드 파일 잠금 또는 삭제 권한 문제: {error}"))?;
    let meta = file.metadata().map_err(|error| error.to_string())?;
    if !cleanup_stamp_matches(&meta, input)
        || meta.permissions().readonly()
        || cleanup_handle_path(&file)? != canonical
    {
        return Err("검증 이후 다운로드 파일이 변경되었거나 읽기 전용입니다".into());
    }
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns the handle; info is a writable initialized structure.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
        .map_err(|error| error.to_string())?;
    if info.nNumberOfLinks != 1 {
        return Err("하드링크로 공유된 파일은 자동 삭제하지 않습니다".into());
    }
    Ok(file)
}

#[cfg(windows)]
fn delete_verified_batch_handle(file: std::fs::File) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            FileDispositionInfo, SetFileInformationByHandle, FILE_DISPOSITION_INFO,
        },
    };
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: the open handle has DELETE access and the input is the correct
    // FILE_DISPOSITION_INFO structure with its exact byte length.
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            (&disposition as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    }
    .map_err(|error| format!("검증된 다운로드 파일 삭제 실패: {error}"))?;
    drop(file);
    Ok(())
}

fn delete_detached_download_inner(
    owned: &DetachedDownload,
    default_folder: &Path,
    expected: Option<&HashMap<&Path, &BatchCleanupFile>>,
) -> Result<(), String> {
    if !is_restorable_folder(&owned.folder, default_folder) {
        return Err("다운로드 삭제 경로가 안전하지 않습니다".into());
    }
    let folder = match owned.folder.canonicalize() {
        Ok(folder) => folder,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("다운로드 폴더 확인 실패: {error}")),
    };
    if folder != owned.canonical_folder
        || !std::fs::symlink_metadata(&owned.folder)
            .is_ok_and(|meta| meta.is_dir() && ordinary_storage_entry(&meta))
    {
        return Err("인계 이후 다운로드 폴더가 변경되어 삭제를 중단했습니다".into());
    }
    let mut existing = Vec::new();
    #[cfg(windows)]
    let mut verified_handles = Vec::new();
    for relative in &owned.files {
        if let Some(path) = detached_owned_file(&owned.folder, relative)? {
            let canonical = path.canonicalize().map_err(|error| error.to_string())?;
            if !canonical.starts_with(&folder) {
                return Err("다운로드 파일이 전용 폴더 밖을 가리킵니다".into());
            }
            if let Some(expected) = expected {
                let input = expected
                    .get(relative.as_path())
                    .ok_or_else(|| "자동 삭제 소유 기록이 없습니다".to_owned())?;
                #[cfg(windows)]
                {
                    verified_handles.push(prepare_verified_batch_delete(&path, &canonical, input)?);
                    continue;
                }
                #[cfg(not(windows))]
                if !std::fs::symlink_metadata(&path)
                    .is_ok_and(|meta| cleanup_stamp_matches(&meta, input))
                {
                    return Err("검증 이후 다운로드 파일이 변경되었습니다".into());
                }
            }
            existing.push(path);
        }
    }
    #[cfg(windows)]
    for handle in verified_handles {
        delete_verified_batch_handle(handle)?;
    }
    preflight_file_deletion(&existing)?;
    for path in existing {
        if let Err(error) = std::fs::remove_file(&path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(format!("인계 완료 다운로드 파일 삭제 실패: {error}"));
            }
        }
    }
    // Prune only empty directories on paths belonging to this transfer.
    // Unselected files, sibling downloads, and user-created files survive.
    let mut parents = HashSet::new();
    for relative in &owned.files {
        let mut parent = relative.parent();
        while let Some(path) = parent.filter(|path| !path.as_os_str().is_empty()) {
            parents.insert(owned.folder.join(path));
            parent = path.parent();
        }
    }
    let mut parents = parents.into_iter().collect::<Vec<_>>();
    parents.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for parent in parents {
        if std::fs::symlink_metadata(&parent)
            .is_ok_and(|meta| meta.is_dir() && ordinary_storage_entry(&meta))
            && parent
                .canonicalize()
                .is_ok_and(|actual| actual.starts_with(&folder))
        {
            let _ = std::fs::remove_dir(&parent);
        }
    }
    // Never recursively delete a folder that might also contain user files.
    let _ = std::fs::remove_dir(&owned.folder);
    Ok(())
}

async fn remove_torrent(
    session: &Arc<Session>,
    handles: &Arc<Mutex<HashMap<String, ManagedTorrentHandle>>>,
    key: &str,
    delete_files: bool,
    persistence_folder: &Path,
) -> (Result<(), String>, bool) {
    // Deleting files requires the handle: rqbit removes the torrent's output
    // tree from the handle's resolved folder.
    let handle = handles.lock().ok().and_then(|map| map.get(key).cloned());
    let id = match &handle {
        Some(handle) => handle.id(),
        None => {
            // A magnet can still be fetching metadata: the shared cancel flag
            // stops its future, with no managed torrent to delete yet.
            if key.starts_with('t') {
                return (Ok(()), true);
            }
            // Restored torrents adopted as r{session id}; parse the id back.
            match key
                .strip_prefix('r')
                .and_then(|id| id.parse::<usize>().ok())
            {
                Some(id) => id,
                None => return (Err("해당 다운로드 항목을 찾을 수 없습니다".into()), false),
            }
        }
    };
    if let Err(error) = preflight_session_persistence(persistence_folder) {
        return (Err(error), false);
    }
    // Snapshot only validated torrent-owned file paths. librqbit 9.1.0 logs
    // individual remove_file failures but may still return Ok; verify those
    // outputs afterward before claiming that file deletion succeeded.
    let delete_paths = if delete_files {
        let owned_handle = handle
            .clone()
            .or_else(|| session.get(TorrentIdOrHash::Id(id)));
        let Some(owned_handle) = owned_handle else {
            return (
                Err("삭제할 토렌트 파일 목록을 확인하지 못했습니다".into()),
                false,
            );
        };
        match owned_handle.with_metadata(|metadata| {
            metadata
                .file_infos
                .iter()
                .filter(|info| !info.attrs.padding)
                .map(|info| info.relative_filename.clone())
                .collect::<Vec<_>>()
        }) {
            Ok(relative_paths)
                if relative_paths.iter().all(|relative| {
                    relative
                        .components()
                        .all(|component| matches!(component, Component::Normal(_)))
                }) =>
            {
                relative_paths
                    .into_iter()
                    .map(|relative| owned_handle.output_folder().join(relative))
                    .collect::<Vec<_>>()
            }
            _ => {
                return (
                    Err(
                        "토렌트 삭제를 중단했습니다: 안전한 파일 목록을 확인하지 못했습니다".into(),
                    ),
                    false,
                );
            }
        }
    } else {
        Vec::new()
    };
    if let Err(error) = preflight_file_deletion(&delete_paths) {
        // No session mutation took place, so the current watcher and its
        // persisted download stay usable. The user can release the lock and
        // retry the same deletion without losing completed pieces.
        return (Err(error), false);
    }
    let owned_for_intent = handle
        .clone()
        .or_else(|| session.get(TorrentIdOrHash::Id(id)));
    let Some(owned_for_intent) = owned_for_intent else {
        return (Err("삭제할 토렌트 세션을 찾을 수 없습니다".into()), false);
    };
    let (intent, intent_path) = match removal_journal::begin(persistence_folder, &owned_for_intent)
    {
        Ok(record) => record,
        Err(error) => return (Err(error), false),
    };
    // Fault injection calls the real librqbit delete API with a guaranteed
    // absent identifier. This tests a genuine delete error without ever
    // modifying the live synthetic transfer or its output data.
    #[cfg(test)]
    let requested_id = if handle.as_ref().is_some_and(|handle| {
        simulated_delete_failures().lock().is_ok_and(|mut faults| {
            faults.remove(&(handle.output_folder().to_path_buf(), key.to_owned()))
        })
    }) {
        usize::MAX
    } else {
        id
    };
    #[cfg(not(test))]
    let requested_id = id;
    // The test-only hook introduces an actual Windows sharing violation
    // after the preflight, exercising rqbit's swallowed JSON rename error.
    #[cfg(all(test, windows))]
    let late_json_guard = if simulated_late_json_locks().lock().is_ok_and(|mut faults| {
        faults.remove(&(
            owned_for_intent.output_folder().to_path_buf(),
            key.to_owned(),
        ))
    }) {
        use std::os::windows::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2)
            .open(persistence_folder.join("session.json"))
        {
            Ok(guard) => Some(guard),
            Err(error) => {
                let _ = removal_journal::finish(&intent_path);
                return (Err(format!("Stage 21 fault setup failed: {error}")), false);
            }
        }
    } else {
        None
    };
    // When delete_files is false the downloaded bytes stay on disk.
    let result = session
        .delete(TorrentIdOrHash::Id(requested_id), delete_files)
        .await;
    #[cfg(all(test, windows))]
    drop(late_json_guard);
    // librqbit can remove a torrent from the session before encountering an
    // error in file cleanup. Reconcile against the real session, not merely
    // the delete() result, to prevent a dead row with a stale handle.
    let session_removed = session.get(TorrentIdOrHash::Id(id)).is_none();
    let mut result = result.map_err(|error| {
        if session_removed && delete_files {
            format!(
                "토렌트 세션은 제거됐지만 파일 정리를 완료하지 못했습니다. 다운로드 폴더에 남은 파일을 확인하세요: {error:#}"
            )
        } else {
            format!("토렌트 제거 실패: {error:#}")
        }
    });
    if session_removed {
        match removal_journal::still_persisted(persistence_folder, &intent) {
            Ok(true) => {
                result = Err(
                    "토렌트는 제거됐지만 세션 기록 저장에 실패했습니다. 다음 NSL 실행에서 삭제 기록을 자동 정리합니다".into(),
                );
            }
            Ok(false) => {
                if let Err(error) = removal_journal::finish(&intent_path) {
                    result = Err(error);
                }
            }
            Err(error) => {
                result = Err(format!(
                    "토렌트는 제거됐지만 세션 저장을 확인하지 못했습니다. 다음 실행에서 복구합니다: {error}"
                ));
            }
        }
    } else if let Err(error) = removal_journal::finish(&intent_path) {
        result = Err(format!("토렌트 제거 실패 후 삭제 기록 정리 실패: {error}"));
    }
    if session_removed && delete_files && result.is_ok() {
        let remaining = delete_paths
            .iter()
            .filter(|path| match std::fs::symlink_metadata(path) {
                Ok(_) => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) => true, // Unknown I/O status must not become a false success.
            })
            .count();
        if remaining > 0 {
            result = Err(format!(
                "토렌트 세션은 제거됐지만 {remaining}개 파일이 남았습니다. 다운로드 폴더를 확인하세요"
            ));
        }
    }
    (result, session_removed)
}

/// Watch one torrent (restored or newly added) and mirror its progress into
/// the shared map. Exits when the torrent finishes, errors, or the cancel flag
/// is set by an engine command.
#[allow(clippy::too_many_arguments)]
async fn watch_torrent(
    session: Arc<Session>,
    key: String,
    handle: ManagedTorrentHandle,
    progress: Arc<Mutex<HashMap<String, TorrentProgress>>>,
    cancels: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    handles: Arc<Mutex<HashMap<String, ManagedTorrentHandle>>>,
    cancel: Arc<AtomicBool>,
    mutation_gate: Arc<tokio::sync::Mutex<()>>,
) -> Option<Result<(), String>> {
    if let Ok(mut map) = handles.lock() {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        map.insert(key.clone(), handle.clone());
    }
    if let Ok(mut map) = cancels.lock() {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        map.insert(key.clone(), cancel.clone());
    }
    let name = handle.name().unwrap_or_default();
    let mut no_peers_since: Option<std::time::Instant> = None;
    loop {
        if cancel.load(Ordering::Relaxed) {
            // Cancel semantics: the entry disappears from the list; downloaded
            // bytes stay on disk.
            if let Ok(mut map) = progress.lock() {
                map.remove(&key);
            }
            if let Ok(mut map) = cancels.lock() {
                map.remove(&key);
            }
            // Do not remove the managed handle here: the Cancel command still
            // needs its session id to delete persistence and optional files.
            return None;
        }
        #[cfg(test)]
        if simulated_terminal_faults().lock().is_ok_and(|mut faults| {
            faults.remove(&(handle.output_folder().to_path_buf(), key.clone()))
        }) {
            // Pause the real torrent so already verified pieces are retained;
            // deliberately end only the NSL watcher with a terminal failure.
            let error = "STAGE19_TEST_TERMINAL_WATCHER_FAILURE".to_owned();
            let _ = session.pause(&handle).await;
            if let Ok(mut map) = progress.lock() {
                if let Some(row) = map.get_mut(&key) {
                    row.error = Some(error.clone());
                    row.paused = false;
                    row.state = "실패".into();
                    row.download_speed_bps = 0;
                }
            }
            if let Ok(mut map) = cancels.lock() {
                map.remove(&key);
            }
            return Some(Err(error));
        }
        let stats = handle.stats();
        let paused = handle.is_paused();
        // rqbit's own speed estimator uses a moving average, which reads much
        // smoother than per-sample deltas (that oscillated 0 ↔ burst).
        let live_speed_bps = stats
            .live
            .as_ref()
            .map(|live| live.download_speed.as_bytes())
            .unwrap_or(0);
        let (active_seeders, active_peers) = connected_peer_counts(
            stats.live.as_ref().map(|live| {
                (
                    live.snapshot.peer_stats.live,
                    live.snapshot.peer_stats.live_seeders,
                )
            }),
            paused || stats.finished || stats.error.is_some(),
        );
        // Zero *connected* peers does not prove zero available seeds in the
        // swarm. Show an informational state only after sustained inactivity.
        let no_live_connections = !paused
            && !stats.finished
            && stats.error.is_none()
            && stats.total_bytes > stats.progress_bytes
            && live_speed_bps == 0
            && active_seeders == Some(0)
            && active_peers == Some(0);
        if no_live_connections {
            no_peers_since.get_or_insert_with(std::time::Instant::now);
        } else {
            no_peers_since = None;
        }
        let prolonged_wait =
            no_peers_since.is_some_and(|since| since.elapsed() >= Duration::from_secs(15));
        let update = TorrentProgress {
            name: name.to_owned(),
            output_folder: Some(handle.output_folder().to_path_buf()),
            total_bytes: stats.total_bytes,
            progress_bytes: stats.progress_bytes,
            active_seeders,
            active_peers,
            finished: stats.finished,
            paused,
            state: if paused {
                "일시정지".into()
            } else {
                match stats.state {
                    TorrentStatsState::Initializing { .. } => "초기화".into(),
                    TorrentStatsState::Live if prolonged_wait => {
                        "연결된 시더·피어 없음 · 재연결 대기".into()
                    }
                    TorrentStatsState::Live => "다운로드".into(),
                    TorrentStatsState::Paused => "일시정지".into(),
                    TorrentStatsState::Error => "오류".into(),
                }
            },
            error: stats.error.clone(),
            download_speed_bps: if paused { 0 } else { live_speed_bps },
        };
        let completed = update.finished;
        let error = update.error.clone();
        if let Ok(mut map) = progress.lock() {
            // A successful Cancel can remove the row while this watcher is
            // awaiting its next sample. Never resurrect a deleted transfer.
            if !cancel.load(Ordering::Acquire) {
                map.insert(key.clone(), update);
            }
        }
        if completed || error.is_some() {
            // Stop writes before reporting verified completion. rqbit's paused
            // state still owns writable file handles; the batch app requests
            // a separate journaled Handoff before native merge processing.
            let _guard = mutation_gate.lock().await;
            if cancel.load(Ordering::Acquire) {
                return None;
            }
            let pause_result = if error.is_some() || handle.is_paused() {
                Ok(())
            } else {
                session.pause(&handle).await
            };
            if let Ok(mut map) = cancels.lock() {
                map.remove(&key);
            }
            return Some(match error {
                Some(error) => Err(error),
                None => pause_result
                    .map_err(|e| format!("완료된 토렌트를 일시정지하지 못했습니다: {e:#}")),
            });
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn run_job(
    session: Arc<Session>,
    job: TorrentJob,
    progress: Arc<Mutex<HashMap<String, TorrentProgress>>>,
    cancels: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    handles: Arc<Mutex<HashMap<String, ManagedTorrentHandle>>>,
    mutation_gate: Arc<tokio::sync::Mutex<()>>,
    metadata_cache: Arc<MetadataCache>,
) -> Option<EngineNotice> {
    let mut job = job;
    let key = job.key.clone();
    let added = async {
        if job.torrent_bytes.is_none() {
            // Preserve a magnet's explicit file-selection parameter when
            // resolving metadata before the serialized registration step.
            if job.only_files.is_none() {
                job.only_files = librqbit::Magnet::parse(&job.magnet)?.get_select_only();
            }
            let preview = tokio::select! {
                result = tokio::time::timeout(Duration::from_secs(90), preview_torrent(&session, &job.magnet, &metadata_cache)) =>
                    result.context("토렌트 메타데이터 응답 시간 초과")??,
                _ = async {
                    while !job.cancel.load(Ordering::Acquire) {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                } => anyhow::bail!("다운로드 취소"),
            };
            job.torrent_bytes = Some(preview.torrent_bytes);
        }
        let _guard = mutation_gate.lock().await;
        anyhow::ensure!(!job.cancel.load(Ordering::Acquire), "다운로드 취소");
        let handle = add_torrent(&session, &job).await?;
        // Register ownership before releasing the gate. Cancel can now
        // remove exactly this handle, never an in-flight foreign session.
        if let Ok(mut map) = handles.lock() {
            map.insert(key.clone(), handle.clone());
        }
        Ok::<_, anyhow::Error>(handle)
    }.await;
    if job.cancel.load(Ordering::Acquire) {
        return None;
    }
    let result = match added {
        Ok(handle) => {
            // Hand the torrent over to the shared watch loop so pause/resume
            // and cancel keep working after the magnet handshake.
            watch_torrent(
                session,
                key.clone(),
                handle,
                progress,
                cancels,
                handles,
                job.cancel,
                mutation_gate,
            )
            .await
        }
        Err(error) => {
            let _guard = mutation_gate.lock().await;
            if job.cancel.load(Ordering::Acquire)
                || !cancels.lock().is_ok_and(|map| {
                    map.get(&key)
                        .is_some_and(|flag| Arc::ptr_eq(flag, &job.cancel))
                })
            {
                return None;
            }
            if let Ok(mut map) = cancels.lock() {
                map.remove(&key);
            }
            let text = format!("{error:#}");
            let mut final_state = progress
                .lock()
                .ok()
                .and_then(|map| map.get(&key).cloned())
                .unwrap_or_default();
            final_state.state = "실패".into();
            final_state.error = Some(text.clone());
            if let Ok(mut map) = progress.lock() {
                map.insert(key.clone(), final_state);
            }
            Some(Err(text))
        }
    };
    result.map(|result| EngineNotice::Download { key, result })
}

async fn preview_torrent(
    session: &Arc<Session>,
    magnet: &str,
    cache: &Arc<MetadataCache>,
) -> Result<TorrentPreview> {
    let expected = librqbit::Magnet::parse(magnet)?
        .as_id20()
        .context("지원되지 않는 토렌트 정보 해시")?;
    let key = expected
        .0
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    // Both update and DLC audits share a single lookup per infohash.
    let lock = cache.lock_for(&key);
    let _guard = lock.lock().await;
    if let Some(bytes) = cache.read_async(key.clone()).await {
        if let Ok(librqbit::AddTorrentResponse::ListOnly(info)) = session
            .add_torrent(
                AddTorrent::from_bytes(bytes),
                Some(AddTorrentOptions {
                    list_only: true,
                    ..Default::default()
                }),
            )
            .await
        {
            if info.info_hash == expected {
                if let Ok(preview) = checked_preview(info) {
                    return Ok(preview);
                }
            }
        }
    }
    let response = session
        .add_torrent(
            AddTorrent::from_url(magnet.to_owned()),
            Some(AddTorrentOptions {
                list_only: true,
                ..Default::default()
            }),
        )
        .await
        .context("토렌트 파일 목록을 읽어오지 못했습니다")?;
    let librqbit::AddTorrentResponse::ListOnly(info) = response else {
        anyhow::bail!("다운로드 대상 파일 목록을 확인할 수 없습니다");
    };
    anyhow::ensure!(
        info.info_hash == expected,
        "토렌트 메타데이터 정보 해시가 일치하지 않습니다"
    );
    let preview = checked_preview(info)?;
    cache.store_async(key, preview.torrent_bytes.clone()).await;
    Ok(preview)
}

fn checked_preview(info: librqbit::ListOnlyResponse) -> Result<TorrentPreview> {
    anyhow::ensure!(
        info.torrent_bytes.len() <= 64 * 1024 * 1024,
        "토렌트 메타데이터가 64MB를 초과했습니다"
    );
    let mut files = Vec::new();
    for (index, file) in info.info.iter_file_details().enumerate() {
        anyhow::ensure!(index < 100_000, "토렌트 파일이 너무 많습니다");
        let path = file.filename.to_pathbuf();
        anyhow::ensure!(
            !path.as_os_str().is_empty()
                && path
                    .components()
                    .all(|component| matches!(component, Component::Normal(_))),
            "안전하지 않은 토렌트 파일 경로: {}",
            path.display()
        );
        files.push(TorrentFileEntry {
            index,
            path,
            size: file.len,
        });
    }
    anyhow::ensure!(!files.is_empty(), "이 토렌트에 다운로드할 파일이 없습니다");
    Ok(TorrentPreview {
        files,
        torrent_bytes: info.torrent_bytes.to_vec(),
    })
}

async fn add_torrent(
    session: &Arc<Session>,
    job: &TorrentJob,
) -> anyhow::Result<ManagedTorrentHandle> {
    // Every torrent lands in its own sub-folder under the session's default
    // output folder (`downloads`), so single-file and multi-file releases stay
    // separated per game instead of mixing into one flat directory.
    let opts = AddTorrentOptions {
        sub_folder: Some(job.sub_folder.to_string_lossy().into_owned()),
        only_files: job.only_files.clone(),
        // Metadata returned by a magnet peer need not carry the original
        // magnet's tracker URLs. Restore them when starting from the cached
        // .torrent bytes, otherwise tracker-only/private torrents can stall.
        trackers: librqbit::Magnet::parse(&job.magnet)
            .ok()
            .map(|magnet| magnet.trackers),
        overwrite: true,
        ..Default::default()
    };
    let bytes = job
        .torrent_bytes
        .as_ref()
        .context("토렌트 메타데이터 없음")?;
    anyhow::ensure!(
        bytes.len() <= 64 * 1024 * 1024,
        "토렌트 메타데이터가 너무 큽니다"
    );
    let expected_hash = librqbit::Magnet::parse(&job.magnet)?
        .as_id20()
        .context("지원되지 않는 토렌트 정보 해시")?;
    let preview = session
        .add_torrent(
            AddTorrent::from_bytes(bytes.clone()),
            Some(AddTorrentOptions {
                list_only: true,
                only_files: job.only_files.clone(),
                ..Default::default()
            }),
        )
        .await?;
    let librqbit::AddTorrentResponse::ListOnly(preview) = preview else {
        anyhow::bail!("토렌트 메타데이터 확인 실패");
    };
    anyhow::ensure!(
        preview.info_hash == expected_hash,
        "마그넷과 토렌트 메타데이터 정보 해시가 다릅니다"
    );
    let response = session
        .add_torrent(AddTorrent::from_bytes(bytes.clone()), Some(opts))
        .await?;
    let handle = match response {
        librqbit::AddTorrentResponse::Added(_, handle) => handle,
        librqbit::AddTorrentResponse::AlreadyManaged(_, _) => {
            anyhow::bail!(
                "동일 토렌트가 이미 등록되어 있습니다. 기존 작업을 유지하며 중복 등록하지 않습니다"
            );
        }
        librqbit::AddTorrentResponse::ListOnly(_) => anyhow::bail!("토렌트 등록 실패"),
    };
    if let Some(expected) = &job.only_files {
        let expected = expected.iter().copied().collect::<HashSet<_>>();
        let actual = handle
            .only_files()
            .map(|files| files.into_iter().collect::<HashSet<_>>());
        if actual.as_ref() != Some(&expected) {
            let removal = session
                .delete(TorrentIdOrHash::Id(handle.id()), false)
                .await;
            anyhow::bail!("토렌트 선택 파일 목록이 일치하지 않습니다 (세션 정리: {removal:?})");
        }
    }
    Ok(handle)
}

impl TorrentEngine {
    /// Where the engine stores its resume state (`session.json` + torrent
    /// metadata). Exposed so the settings UI can offer to clear it.
    pub fn session_state_path(default_folder: &std::path::Path) -> PathBuf {
        default_folder
            .parent()
            .map(|parent| parent.join("torrent-session"))
            .unwrap_or_else(|| default_folder.join(".rqbit-session"))
    }

    /// Remove all session state (resume data, cached torrent metadata).
    /// Downloads already on disk are untouched. Returns the number of bytes
    /// freed. Only works when the engine is idle enough to not race with new
    /// writes; called from the settings screen before any torrent is added.
    pub fn clear_session_state(default_folder: &std::path::Path) -> Result<u64> {
        let path = Self::session_state_path(default_folder);
        if !path.exists() {
            return Ok(0);
        }
        // A GUI settings action must not delete another NSL process's live
        // session records, even if no user-visible torrent is currently busy.
        let _session_guard =
            session_lock::SessionLock::acquire(default_folder).map_err(anyhow::Error::msg)?;
        let mut freed = 0u64;
        for entry in walkdir::WalkDir::new(&path)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if entry.file_type().is_file() {
                freed += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
        std::fs::remove_dir_all(&path)
            .map_err(|e| anyhow::anyhow!("세션 데이터 삭제 실패: {e}"))?;
        Ok(freed)
    }

    pub fn new(default_folder: PathBuf) -> Result<Self> {
        // Production keeps the writable session and lock next to downloads.
        // The private Stage 24 quota test instead exercises a WSL payload
        // filesystem with an ordinary NTFS-backed session and lock.
        Self::new_with_session_root(default_folder.clone(), default_folder)
    }

    fn new_with_session_root(default_folder: PathBuf, session_root: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&default_folder)?;
        std::fs::create_dir_all(&session_root)?;
        let (command_tx, command_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let progress: Arc<Mutex<HashMap<String, TorrentProgress>>> = Arc::default();
        let cancels: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>> = Arc::default();
        let handles: Arc<Mutex<HashMap<String, ManagedTorrentHandle>>> = Arc::default();
        let handoffs = Arc::new(Mutex::new(HashMap::new()));
        spawn_engine(
            default_folder,
            session_root,
            command_rx,
            progress.clone(),
            cancels.clone(),
            handles.clone(),
            handoffs.clone(),
            done_tx,
        )?;
        Ok(Self {
            command_tx,
            progress,
            cancels,
            handles,
            handoffs,
            done_rx: Mutex::new(done_rx),
            counter: Arc::new(AtomicU64::new(1)),
        })
    }

    #[cfg(test)]
    fn inject_terminal_watcher_failure(&self, key: &str) -> Result<()> {
        let output = self
            .progress
            .lock()
            .ok()
            .and_then(|jobs| jobs.get(key).cloned())
            .filter(|job| !job.finished && job.error.is_none() && job.progress_bytes > 0)
            .and_then(|job| job.output_folder)
            .context("Stage 19 fault injection requires a live partially downloaded torrent")?;
        simulated_terminal_faults()
            .lock()
            .map_err(|_| anyhow::anyhow!("Stage 19 test fault map unavailable"))?
            .insert((output, key.to_owned()));
        Ok(())
    }

    #[cfg(test)]
    fn inject_session_delete_failure(&self, key: &str) -> Result<()> {
        let output = self
            .progress
            .lock()
            .ok()
            .and_then(|jobs| jobs.get(key).cloned())
            .filter(|job| !job.finished && job.error.is_none() && job.progress_bytes > 0)
            .and_then(|job| job.output_folder)
            .context("Stage 20 delete fault needs an active partially downloaded torrent")?;
        simulated_delete_failures()
            .lock()
            .map_err(|_| anyhow::anyhow!("Stage 20 test delete fault map unavailable"))?
            .insert((output, key.to_owned()));
        Ok(())
    }

    #[cfg(all(test, windows))]
    fn inject_late_session_json_rename_denial(&self, key: &str) -> Result<()> {
        let output = self
            .progress
            .lock()
            .ok()
            .and_then(|jobs| jobs.get(key).cloned())
            .filter(|job| job.output_folder.is_some())
            .and_then(|job| job.output_folder)
            .context("Stage 21 late JSON fault requires a managed torrent")?;
        simulated_late_json_locks()
            .lock()
            .map_err(|_| anyhow::anyhow!("Stage 21 fault map unavailable"))?
            .insert((output, key.to_owned()));
        Ok(())
    }

    /// Queue a magnet for download. Returns the progress key.
    #[cfg(test)]
    pub fn start_download(&self, label: &str, magnet: &str, sub_folder: PathBuf) -> Result<String> {
        self.start_download_selected(label, magnet, sub_folder, None, None)
    }

    /// Resolve the magnet metadata without starting a download. The receiver
    /// is polled by egui; dropping the request cancels metadata resolution.
    pub fn preview_files(&self, magnet: &str) -> Result<TorrentPreviewRequest> {
        self.preview_files_with_timeout(magnet, 90)
    }

    /// Batch catalog probes use a bounded shorter timeout so one offline
    /// magnet does not hold back the rest of the catalog for 90 seconds.
    pub fn preview_files_with_timeout(
        &self,
        magnet: &str,
        timeout_secs: u64,
    ) -> Result<TorrentPreviewRequest> {
        anyhow::ensure!(
            (10..=90).contains(&timeout_secs),
            "토렌트 메타데이터 제한시간 범위 오류"
        );
        anyhow::ensure!(
            magnet.starts_with("magnet:?"),
            "올바른 마그넷 링크가 아닙니다"
        );
        let (response, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.command_tx
            .send(EngineCommand::Preview {
                magnet: magnet.to_owned(),
                response,
                cancel: cancel.clone(),
                timeout_secs,
            })
            .map_err(|_| anyhow::anyhow!("토렌트 엔진이 중지되었습니다"))?;
        Ok(TorrentPreviewRequest { receiver, cancel })
    }

    /// Start exactly the files chosen in the metadata preview. The original
    /// torrent bytes let rqbit apply only_files BEFORE creating any payloads,
    /// rather than downloading all files and filtering after transfer.
    pub fn start_download_selected(
        &self,
        label: &str,
        magnet: &str,
        sub_folder: PathBuf,
        torrent_bytes: Option<Vec<u8>>,
        only_files: Option<Vec<usize>>,
    ) -> Result<String> {
        anyhow::ensure!(
            safe_sub_folder(&sub_folder),
            "다운로드 하위 폴더가 안전하지 않습니다"
        );
        anyhow::ensure!(
            magnet.starts_with("magnet:?"),
            "올바른 마그넷 링크가 아닙니다"
        );
        if let Some(indices) = &only_files {
            anyhow::ensure!(!indices.is_empty(), "파일을 하나 이상 선택하세요");
            let unique = indices
                .iter()
                .copied()
                .collect::<std::collections::HashSet<_>>();
            anyhow::ensure!(
                indices.len() == unique.len(),
                "중복된 토렌트 파일 선택입니다"
            );
            anyhow::ensure!(
                torrent_bytes.is_some(),
                "파일별 다운로드에는 검증된 토렌트 메타데이터가 필요합니다"
            );
        }
        let seq = self.counter.fetch_add(1, Ordering::Relaxed);
        let key = format!("t{seq}");
        let job = TorrentJob {
            key: key.clone(),
            magnet: magnet.to_owned(),
            sub_folder,
            torrent_bytes,
            only_files,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        if let Ok(mut cancels) = self.cancels.lock() {
            cancels.insert(key.clone(), job.cancel.clone());
        }
        if let Ok(mut map) = self.progress.lock() {
            // Show the entry immediately with the human-readable game title,
            // before any peer connects. The engine overwrites `name` from the
            // torrent metadata, but the catalog title is friendlier, so it is
            // only used as the initial placeholder.
            map.insert(
                key.clone(),
                TorrentProgress {
                    name: label.to_owned(),
                    state: "메타데이터 대기".into(),
                    ..Default::default()
                },
            );
        }
        if self.command_tx.send(EngineCommand::Add(job)).is_err() {
            if let Ok(mut map) = self.cancels.lock() {
                map.remove(&key);
            }
            if let Ok(mut map) = self.progress.lock() {
                map.remove(&key);
            }
            anyhow::bail!("토렌트 엔진이 중지되었습니다");
        }
        Ok(key)
    }

    /// Pause a running download. Downloaded bytes are kept.
    pub fn pause(&self, key: &str) {
        let _ = self.command_tx.send(EngineCommand::Pause(key.to_owned()));
    }

    /// Release only after the completed batch journal is durable. Match by
    /// destination rather than a runtime key reused on restart.
    pub(crate) fn prepare_merge(&self, folder: &Path) -> Result<bool, String> {
        let matching = self
            .handles
            .lock()
            .map_err(|_| "토렌트 인계 상태 잠금 실패".to_owned())?
            .iter()
            .filter(|(_, handle)| handle.output_folder() == folder)
            .map(|(key, handle)| (key.clone(), handle.clone()))
            .collect::<Vec<_>>();
        let [(key, handle)] = matching.as_slice() else {
            return if matching.is_empty() {
                Ok(true)
            } else {
                Err("다운로드 폴더에 여러 토렌트가 등록되어 병합할 수 없습니다".into())
            };
        };
        let stats = handle.stats();
        if let Some(error) = stats.error {
            return Err(error);
        }
        if !stats.finished && matches!(stats.state, TorrentStatsState::Paused) {
            return Err("다운로드 완료 기록과 현재 토렌트 검증 상태가 다릅니다. 다운로드를 재개한 뒤 병합을 다시 시도하세요".into());
        }
        if !stats.finished || !handle.is_paused() {
            return Ok(false);
        }
        let mut handoffs = self
            .handoffs
            .lock()
            .map_err(|_| "토렌트 인계 상태 잠금 실패".to_owned())?;
        let attempts = match handoffs.get(key) {
            Some(HandoffState::Pending(_)) => return Ok(false),
            Some(HandoffState::Detached(_)) => return Ok(true),
            Some(HandoffState::Retry {
                attempts, error, ..
            }) if *attempts >= 3 => return Err(format!("다운로드 파일 잠금 해제 실패: {error}")),
            Some(HandoffState::Retry { at, .. }) if *at > std::time::Instant::now() => {
                return Ok(false)
            }
            Some(HandoffState::Retry { attempts, .. }) => attempts + 1,
            None => 1,
        };
        handoffs.insert(key.clone(), HandoffState::Pending(attempts));
        if self
            .command_tx
            .send(EngineCommand::Handoff(key.clone(), folder.to_path_buf()))
            .is_err()
        {
            handoffs.remove(key);
            return Err("토렌트 엔진이 종료되어 병합 인계를 요청할 수 없습니다".into());
        }
        Ok(false)
    }

    pub(crate) fn reset_merge_handoff(&self, folder: &Path) {
        let keys = self
            .handles
            .lock()
            .ok()
            .map(|map| {
                map.iter()
                    .filter(|(_, handle)| handle.output_folder() == folder)
                    .map(|(key, _)| key.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if let Ok(mut states) = self.handoffs.lock() {
            for key in keys {
                if matches!(states.get(&key), Some(HandoffState::Retry { .. })) {
                    states.remove(&key);
                }
            }
        }
    }

    pub(crate) fn has_registered_folder(&self, folder: &Path) -> bool {
        self.handles.lock().map_or(true, |map| {
            map.values().any(|handle| handle.output_folder() == folder)
        })
    }

    /// Queue cleanup only for a uniquely identified detached download row.
    /// None means no owner is available; the caller must not delete files.
    pub(crate) fn request_batch_cleanup(
        &self,
        folder: &Path,
        inputs: Vec<BatchCleanupFile>,
        publications: Vec<BatchCleanupFile>,
    ) -> Result<Option<String>, String> {
        if self.has_registered_folder(folder) {
            return Ok(None);
        }
        let states = self
            .handoffs
            .lock()
            .map_err(|_| "다운로드 소유 기록 잠금 실패".to_owned())?;
        let mut keys = states.iter().filter_map(|(key, state)| match state {
            HandoffState::Detached(owned) if owned.folder == folder => Some(key.clone()),
            _ => None,
        });
        let Some(key) = keys.next() else {
            return Ok(None);
        };
        if keys.next().is_some() {
            return Err("중복 다운로드 소유 기록으로 자동 정리를 보류합니다".into());
        }
        self.command_tx
            .send(EngineCommand::CleanupBatch(
                key.clone(),
                folder.to_path_buf(),
                inputs,
                publications,
            ))
            .map_err(|_| "토렌트 엔진이 종료되어 자동 정리를 보류합니다".to_owned())?;
        Ok(Some(key))
    }

    /// Rebuild completed history from the batch journal without re-registering
    /// the torrent or reopening its writable storage on restart.
    pub(crate) fn restore_detached_history(
        &self,
        root: &Path,
        folder: &Path,
        label: &str,
        files: &[(PathBuf, u64)],
    ) -> Result<(), String> {
        if self.has_registered_folder(folder) || !is_restorable_folder(folder, root) {
            return Ok(());
        }
        let canonical_folder = match folder.canonicalize() {
            Ok(path) => path,
            Err(_) => return Ok(()),
        };
        if !std::fs::symlink_metadata(folder)
            .is_ok_and(|meta| meta.is_dir() && ordinary_storage_entry(&meta))
        {
            return Ok(());
        }
        let mut owned = Vec::new();
        let mut bytes = 0u64;
        for (path, expected) in files {
            let Ok(relative) = path.strip_prefix(folder) else {
                continue;
            };
            if relative.as_os_str().is_empty()
                || !relative
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
            {
                continue;
            }
            if *expected == 0
                || !std::fs::symlink_metadata(path)
                    .is_ok_and(|meta| meta.file_type().is_file() && meta.len() == *expected)
                || !detached_owned_file(folder, relative).is_ok_and(|path| path.is_some())
                || !path
                    .canonicalize()
                    .is_ok_and(|actual| actual.starts_with(&canonical_folder))
            {
                continue;
            }
            if !owned.contains(&relative.to_path_buf()) {
                owned.push(relative.to_path_buf());
                bytes = bytes.saturating_add(*expected);
            }
        }
        if owned.is_empty() {
            return Ok(());
        }
        let mut handoffs = self
            .handoffs
            .lock()
            .map_err(|_| "다운로드 완료 기록 잠금 실패".to_owned())?;
        let mut progress = self
            .progress
            .lock()
            .map_err(|_| "다운로드 목록 잠금 실패".to_owned())?;
        if progress
            .values()
            .any(|row| row.output_folder.as_deref() == Some(folder))
        {
            return Ok(());
        }
        let key = format!("d{}", self.counter.fetch_add(1, Ordering::Relaxed));
        handoffs.insert(
            key.clone(),
            HandoffState::Detached(DetachedDownload {
                folder: folder.to_path_buf(),
                canonical_folder,
                files: owned,
            }),
        );
        progress.insert(
            key,
            TorrentProgress {
                name: label.into(),
                output_folder: Some(folder.to_path_buf()),
                total_bytes: bytes,
                progress_bytes: bytes,
                finished: true,
                paused: true,
                state: "완료 · 병합 인계".into(),
                ..Default::default()
            },
        );
        Ok(())
    }

    /// Resume a paused download.
    pub fn resume(&self, key: &str) {
        let _ = self.command_tx.send(EngineCommand::Resume(key.to_owned()));
    }

    /// Retry a failed transfer only when its managed torrent still exists.
    /// Metadata-only failures require a fresh selection from the store.
    pub fn retry(&self, key: &str) {
        let _ = self.command_tx.send(EngineCommand::Retry(key.to_owned()));
    }

    /// Ask a running job to stop. The engine removes the torrent from the
    /// session; when `delete_files` is set the downloaded files are deleted
    /// too. The entry disappears from the list either way.
    pub fn cancel(&self, key: &str, delete_files: bool) {
        let _ = self
            .command_tx
            .send(EngineCommand::Cancel(key.to_owned(), delete_files));
    }

    /// Remove a finished/failed entry from the visible list only.
    pub fn dismiss(&self, key: &str) {
        // Remove persistence too, otherwise dismissed jobs return on restart.
        self.cancel(key, false);
    }

    /// Drain completion events and snapshot live progress for the UI.
    /// Returns the finished jobs since the last poll so the caller can log
    /// them (the entries stay in the progress map until dismissed).
    pub fn poll(&self) -> (ProgressList, CompletionList) {
        let mut completions = Vec::new();
        loop {
            let received = self.done_rx.lock().ok().and_then(|rx| rx.try_recv().ok());
            match received {
                Some(event) => completions.push(event),
                None => break,
            }
        }
        let snapshot = self
            .progress
            .lock()
            .map(|map| {
                let mut items: Vec<(String, TorrentProgress)> =
                    map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                items.sort_by(|a, b| a.0.cmp(&b.0));
                items
            })
            .unwrap_or_default();
        (snapshot, completions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage701_cleanup_checks_ownership_and_unchanged_publication() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("downloads");
        let folder = root.join("batch-safe");
        std::fs::create_dir_all(&folder)?;
        let input = folder.join("patch.nsp");
        let other = folder.join("other.nsp");
        let output = temp.path().join("merged.nsz");
        std::fs::write(&input, b"patch")?;
        std::fs::write(&other, b"other")?;
        std::fs::write(&output, b"merged")?;
        let stamp = |path: &Path| -> anyhow::Result<BatchCleanupFile> {
            let meta = std::fs::metadata(path)?;
            Ok(BatchCleanupFile {
                path: path.to_path_buf(),
                size: meta.len(),
                modified: meta.modified()?,
            })
        };
        let mut owned = DetachedDownload {
            folder: folder.clone(),
            canonical_folder: folder.canonicalize()?,
            files: vec![PathBuf::from("patch.nsp"), PathBuf::from("other.nsp")],
        };
        let inputs = vec![stamp(&input)?];
        let outputs = vec![stamp(&output)?];
        assert!(cleanup_with_publication_guards(&owned, &root, &inputs, &outputs).is_err());
        assert!(input.exists() && other.exists());
        owned.files.pop();
        let mut wrong = outputs.clone();
        wrong[0].size += 1;
        assert!(cleanup_with_publication_guards(&owned, &root, &inputs, &wrong).is_err());
        assert!(input.exists());
        let mut wrong = inputs.clone();
        wrong[0].modified += Duration::from_secs(1);
        assert!(cleanup_with_publication_guards(&owned, &root, &wrong, &outputs).is_err());
        assert!(input.exists());
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let guard = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&input)?;
            assert!(cleanup_with_publication_guards(&owned, &root, &inputs, &outputs).is_err());
            assert!(input.exists());
            drop(guard);
        }
        cleanup_with_publication_guards(&owned, &root, &inputs, &outputs)
            .map_err(anyhow::Error::msg)?;
        assert!(!input.exists());
        assert_eq!(std::fs::read(&other)?, b"other");
        assert_eq!(std::fs::read(&output)?, b"merged");
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn stage702_verified_cleanup_locks_all_siblings_and_preserves_hardlinks() -> anyhow::Result<()>
    {
        use std::os::windows::fs::OpenOptionsExt;
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("downloads");
        let folder = root.join("batch");
        std::fs::create_dir_all(&folder)?;
        let a = folder.join("one.nsp");
        let b = folder.join("two.nsp");
        let sentinel = folder.join("user.txt");
        let published = temp.path().join("merged.nsz");
        let linked = temp.path().join("original.nsp");
        for path in [&a, &b, &sentinel, &published] {
            std::fs::write(path, b"unchanged")?;
        }
        let stamp = |path: &Path| -> anyhow::Result<BatchCleanupFile> {
            let meta = std::fs::metadata(path)?;
            Ok(BatchCleanupFile {
                path: path.to_owned(),
                size: meta.len(),
                modified: meta.modified()?,
            })
        };
        let inputs = [stamp(&a)?, stamp(&b)?];
        let outputs = [stamp(&published)?];
        let owned = DetachedDownload {
            folder: folder.clone(),
            canonical_folder: folder.canonicalize()?,
            files: vec![PathBuf::from("one.nsp"), PathBuf::from("two.nsp")],
        };
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&b)?;
        assert!(cleanup_with_publication_guards(&owned, &root, &inputs, &outputs).is_err());
        assert!(
            a.is_file() && b.is_file(),
            "locked sibling must prevent all deletion"
        );
        drop(lock);
        std::fs::hard_link(&b, &linked)?;
        assert!(cleanup_with_publication_guards(&owned, &root, &inputs, &outputs).is_err());
        assert!(
            a.is_file() && b.is_file() && linked.is_file(),
            "shared input must preserve all files"
        );
        std::fs::remove_file(&linked)?;
        let guard = prepare_verified_batch_delete(&a, &a.canonicalize()?, &inputs[0])
            .map_err(anyhow::Error::msg)?;
        assert!(std::fs::OpenOptions::new().write(true).open(&a).is_err());
        assert!(std::fs::rename(&a, folder.join("replaced.nsp")).is_err());
        delete_verified_batch_handle(guard).map_err(anyhow::Error::msg)?;
        assert!(!a.exists());
        // Simulate interruption after one successful delete: the remaining
        // exact owned sibling is safe to clean on retry.
        cleanup_with_publication_guards(&owned, &root, &inputs, &outputs)
            .map_err(anyhow::Error::msg)?;
        assert!(!b.exists());
        assert_eq!(std::fs::read(&sentinel)?, b"unchanged");
        assert_eq!(std::fs::read(&published)?, b"unchanged");
        Ok(())
    }

    #[test]
    fn progress_defaults_are_sane() {
        let p = TorrentProgress::default();
        assert!(!p.finished);
        assert_eq!(p.total_bytes, 0);
        assert!(p.error.is_none());
        assert_eq!((p.active_seeders, p.active_peers), (None, None));
        assert!(!retryable_failed_transfer(&p));
    }

    #[test]
    fn retry_requires_a_failed_transfer_with_a_persisted_session() {
        let mut p = TorrentProgress {
            output_folder: Some(PathBuf::from("downloads/session")),
            error: Some("temporary storage error".into()),
            ..Default::default()
        };
        assert!(retryable_failed_transfer(&p));
        p.finished = true;
        assert!(!retryable_failed_transfer(&p));
        p.finished = false;
        p.output_folder = None;
        assert!(!retryable_failed_transfer(&p));
        p.output_folder = Some(PathBuf::from("downloads/session"));
        p.error = None;
        assert!(!retryable_failed_transfer(&p));
    }

    #[test]
    fn stage28_win32_diskfull_and_smb_fault_messages_keep_retry_available() {
        for code in [112, 53, 64, 67, 121, 1231, 31] {
            let progress = TorrentProgress {
                output_folder: Some(PathBuf::from("downloads/private-test-session")),
                error: Some(format!("failed to write payload: (os error {code})")),
                ..Default::default()
            };
            assert!(
                retryable_failed_transfer(&progress),
                "retry disabled for OS error {code}"
            );
            assert!(
                retryable_storage_error_hint(progress.error.as_deref().unwrap()).is_some(),
                "missing actionable Korean guidance for OS error {code}"
            );
        }
        assert!(retryable_storage_error_hint("(os error 1120)").is_none());
        assert!(retryable_storage_error_hint("unknown failure").is_none());
        assert!(
            retryable_storage_error_hint("(os error 31)")
                .unwrap()
                .contains("저장 장치"),
            "WSL code 31 must not be mislabeled disk full 112"
        );
    }

    #[test]
    fn peer_counts_are_live_per_torrent_nonseeding_and_not_invented_when_idle() {
        assert_eq!(
            connected_peer_counts(Some((8, 3)), false),
            (Some(3), Some(5))
        );
        assert_eq!(
            connected_peer_counts(Some((0, 0)), false),
            (Some(0), Some(0))
        );
        assert_eq!(
            connected_peer_counts(Some((2, 5)), false),
            (Some(2), Some(0))
        );
        assert_eq!(connected_peer_counts(None, false), (None, None));
        assert_eq!(connected_peer_counts(Some((8, 3)), true), (None, None));
    }

    #[test]
    fn speed_computation_never_divides_by_zero() {
        // Regression: `delta / elapsed.max(0.001) as u64` truncated the
        // sub-second elapsed time (0.5s) to 0 and panicked with a division
        // by zero as soon as the first speed sample was due. The fixed
        // formula divides in f64 space, so any positive elapsed time yields
        // a finite speed.
        let compute =
            |delta: u64, elapsed: f64| -> u64 { (delta as f64 / elapsed.max(0.001)) as u64 };
        assert_eq!(compute(1_000_000, 0.5), 2_000_000);
        assert_eq!(compute(0, 0.5), 0);
        assert_eq!(compute(500, 2.0), 250);
        // A sub-millisecond elapsed value must not blow up either.
        assert!(compute(1, 0.0000001) > 0);
    }

    #[test]
    fn resume_accepts_children_but_rejects_external_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("downloads");
        let child = root.join("BASE-HASH");
        let outside = temp.path().join("unrelated");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        assert!(!is_restorable_folder(&root, &root));
        assert!(is_restorable_folder(&child, &root));
        assert!(!is_restorable_folder(&outside, &root));
        let grandchild = child.join("nested");
        std::fs::create_dir(&grandchild).unwrap();
        assert!(!is_restorable_folder(&grandchild, &root));
        assert!(is_restorable_folder(&root.join("missing"), &root));
        assert!(!is_restorable_folder(
            &root.join("..").join("unrelated"),
            &root
        ));
        #[cfg(windows)]
        {
            let link = root.join("link-out");
            if std::os::windows::fs::symlink_dir(&outside, &link).is_ok() {
                assert!(!is_restorable_folder(&link, &root));
            }
        }
        assert!(safe_sub_folder(Path::new("BASE-HASH")));
        assert!(!safe_sub_folder(Path::new("../escape")));
        assert!(!safe_sub_folder(&child));
    }

    #[test]
    fn unsafe_download_inputs_never_create_jobs_or_files() {
        let root = tempfile::tempdir().unwrap();
        let engine = TorrentEngine::new(root.path().join("downloads")).unwrap();
        for (magnet, folder) in [
            ("https://invalid.example/file", PathBuf::from("valid")),
            ("magnet:?xt=urn:btih:bad", PathBuf::from("../escape")),
            ("magnet:?xt=urn:btih:bad", root.path().join("escape")),
        ] {
            assert!(engine.start_download("invalid", magnet, folder).is_err());
        }
        let (progress, notices) = engine.poll();
        assert!(progress.is_empty());
        assert!(notices.is_empty());
        assert!(!root.path().join("escape").exists());
    }

    #[test]
    fn rejected_magnet_can_be_dismissed_without_deleting_other_files() {
        let root = tempfile::tempdir().unwrap();
        let downloads = root.path().join("downloads");
        let engine = TorrentEngine::new(downloads.clone()).unwrap();
        let sentinel = downloads.join("keep.bin");
        std::fs::write(&sentinel, b"keep this").unwrap();
        let key = engine
            .start_download("bad", "magnet:?xt=urn:btih:invalid", PathBuf::from("case"))
            .unwrap();
        let start = std::time::Instant::now();
        loop {
            let (items, notices) = engine.poll();
            if !notices.is_empty() {
                assert!(items
                    .iter()
                    .any(|(id, item)| id == &key && item.error.is_some()));
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(12),
                "invalid magnet hung"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        engine.dismiss(&key);
        let start = std::time::Instant::now();
        loop {
            if engine.poll().0.iter().all(|(id, _)| id != &key) {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(12), "dismiss hung");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep this");
    }
}

#[cfg(test)]
#[path = "torrent_e2e_tests.rs"]
mod localhost_tests;
