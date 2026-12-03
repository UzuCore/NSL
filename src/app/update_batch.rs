//! Missing Updates: catalog audit, per-title markings, and a selective queue.
//! The original game files are never changed by discovery or downloads.

use crate::*;
use anyhow::Context;
use std::path::Path;

// Streaming game merges can occupy tens of GiB of scratch disk space. Never
// start one worker per completed torrent: process just one merge at a time.
const MAX_PARALLEL_UPDATE_MERGES: usize = 1;

/// Keep the native core's strict sharing policy. The handoff can finish a
/// fraction of a second before rqbit drops its last storage Arc, so wait
/// briefly on sharing violations only; never accept a writable ROM source.
fn acquire_completed_input(
    path: &Path,
    control: &update_merge::MergeControl,
) -> anyhow::Result<std::fs::File> {
    for attempt in 0..8 {
        control.ensure_running()?;
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.share_mode(1);
        }
        match opts.open(path) {
            Ok(file) => return Ok(file),
            Err(error) if cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33)) && attempt < 7 => {
                control.stage("다운로드 파일 잠금 해제 대기");
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
            Err(error) => return Err(error).context("다운로드 파일의 안전한 읽기 잠금을 확보하지 못했습니다. 파일을 사용하는 작업을 종료한 후 재시도하세요"),
        }
    }
    unreachable!()
}

/// An absent file in an accessible, validated download root is different
/// from a network/permission error or a still-active sparse transfer.
pub(crate) fn missing_local_download(base: &Path, job: &update_batch::UpdateBatchJob) -> bool {
    let root = base.join("downloads");
    let Ok(canonical_root) = root.canonicalize() else {
        return false;
    };
    if !canonical_root.is_dir() || job.directory.parent() != Some(root.as_path()) {
        return false;
    }
    let Ok(relative) = job.output.strip_prefix(&job.directory) else {
        return false;
    };
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        return false;
    }
    match job.directory.canonicalize() {
        Ok(folder) if folder.parent() == Some(canonical_root.as_path()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => return false,
    }
    std::fs::symlink_metadata(&job.output)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

fn reset_download_row(row: &mut update_batch::UpdateBatchRow) {
    row.job = None;
    row.checked = false;
    row.failure = if row.found.is_none() {
        Some("다운로드 작업이 제거되었습니다. 다시 대조하여 다운로드할 수 있습니다".into())
    } else {
        None
    };
}

/// Keep each merge bounded and avoid leaving a lone final DLC when all
/// nine inputs are already ready. A larger queue is consumed incrementally.
pub(crate) fn local_group_chunk_len(ready: usize) -> usize {
    let limit = update_merge::MAX_LOCAL_GROUP;
    match ready {
        0..=1 => 0,
        n if n == limit + 1 => limit - 1,
        n => n.min(limit),
    }
}

/// A torrent may contain *multiple games' patches* as well as dozens of DLCs.
/// Register a single selected-files transfer per infohash for BOTH kinds:
/// librqbit keys by infohash, not the magnet tracker URL, and cannot safely
/// host multiple independent only_files handles of the same torrent.
pub(crate) fn grouped_batch_downloads(batch: &update_batch::UpdateBatch) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut magnets = HashMap::<String, usize>::new();
    for (index, row) in batch.rows.iter().enumerate() {
        if !row.checked || row.job.is_some() {
            continue;
        }
        let Some(found) = &row.found else {
            continue;
        };
        // Different tracker URLs can refer to the same infohash. Fall back
        // to the full magnet only when no infohash can be parsed at all.
        let identity = found
            .release
            .info_hash()
            .unwrap_or_else(|| found.release.magnet.clone());
        if let Some(group) = magnets.get(&identity) {
            groups[*group].push(index);
            continue;
        }
        magnets.insert(identity, groups.len());
        groups.push(vec![index]);
    }
    groups
}

/// Guard against conflicting previews for the same torrent. A stale or
/// untrusted catalog release must not map one selected torrent index to two
/// paths, sizes or different Title IDs, or assign two indices to one output
/// filename. Compute exactly once for both download selection and disk budget.
pub(crate) fn checked_group_selection(
    batch: &update_batch::UpdateBatch,
    ready: &[(usize, u64)],
) -> Result<(Vec<usize>, u64), String> {
    let mut indices =
        std::collections::BTreeMap::<usize, (PathBuf, u64, String, Option<String>)>::new();
    let mut output_paths = HashMap::<PathBuf, usize>::new();
    for &(row_index, _) in ready {
        let row = batch
            .rows
            .get(row_index)
            .ok_or_else(|| "일괄 다운로드 행 인덱스가 잘못되었습니다".to_string())?;
        let found = row
            .found
            .as_ref()
            .ok_or_else(|| "일괄 다운로드 선택 파일의 메타데이터가 없습니다".to_string())?;
        let file = &found.file;
        if file.size == 0
            || !file
                .path
                .components()
                .all(|component| matches!(component, std::path::Component::Normal(_)))
        {
            return Err("토렌트 파일 크기 또는 경로가 올바르지 않습니다".into());
        }
        let identity = (
            file.path.clone(),
            file.size,
            row.title_id.clone(),
            row.dlc_id.clone(),
        );
        if let Some(previous) = indices.get(&file.index) {
            if previous != &identity {
                return Err(
                    "동일 토렌트의 파일 인덱스에 서로 다른 게임 ID·경로·크기가 있습니다".into(),
                );
            }
        } else {
            if output_paths.insert(file.path.clone(), file.index).is_some() {
                return Err("다른 토렌트 인덱스가 동일 출력 파일명을 사용합니다".into());
            }
            indices.insert(file.index, identity);
        }
    }
    let mut bytes = 0u64;
    for (_, length, _, _) in indices.values() {
        bytes = bytes
            .checked_add(*length)
            .ok_or_else(|| "토렌트 파일 선택 크기 합계가 계산 범위를 초과했습니다".to_string())?;
    }
    Ok((indices.into_keys().collect(), bytes))
}

/// Persisted torrent runtime keys can be reused after restart. Rebind a
/// restored job using its dedicated output directory, never a stale `tNN`.
struct BatchProgressIndex<'a> {
    keys: HashMap<&'a str, Option<&'a (String, torrent::TorrentProgress)>>,
    folders: HashMap<&'a Path, Option<&'a (String, torrent::TorrentProgress)>>,
}
impl<'a> BatchProgressIndex<'a> {
    fn new(progress: &'a [(String, torrent::TorrentProgress)]) -> Self {
        let mut keys = HashMap::with_capacity(progress.len());
        let mut folders = HashMap::with_capacity(progress.len());
        for item in progress {
            keys.entry(item.0.as_str())
                .and_modify(|old| *old = None)
                .or_insert(Some(item));
            if let Some(folder) = item.1.output_folder.as_deref() {
                // Two handles claiming a folder are ambiguous; never pick
                // one just because it happened to be first in the list.
                folders
                    .entry(folder)
                    .and_modify(|old| *old = None)
                    .or_insert(Some(item));
            }
        }
        Self { keys, folders }
    }
    fn find(
        &self,
        job: &update_batch::UpdateBatchJob,
    ) -> Option<(&'a String, &'a torrent::TorrentProgress)> {
        let by_folder = self.folders.get(job.directory.as_path()).copied().flatten();
        if self.keys.get(job.key.as_str()).is_some_and(Option::is_none)
            || self
                .folders
                .get(job.directory.as_path())
                .is_some_and(Option::is_none)
        {
            return None;
        }
        let item = if job.recovering_since.is_some() {
            by_folder
        } else {
            self.keys
                .get(job.key.as_str())
                .copied()
                .flatten()
                .filter(|item| {
                    item.1
                        .output_folder
                        .as_deref()
                        .is_none_or(|folder| folder == job.directory.as_path())
                })
                .or(by_folder)
        }?;
        if self.keys.get(item.0.as_str()).is_some_and(Option::is_none) {
            return None;
        }
        Some((&item.0, &item.1))
    }
}

/// For DLCs of one base game, finish previously queued packages first and
/// feed the last published result into the next merge. Otherwise each DLC
/// would be merged against the original and the final file would lose DLCs.
/// Historical strict-order implementation retained for differential QA.
/// The live scheduler uses verified completed paths independent of row order.
#[cfg(test)]
pub(crate) fn cumulative_dlc_input(
    batch: &update_batch::UpdateBatch,
    index: usize,
) -> Option<Option<PathBuf>> {
    if batch.kind == update_batch::BatchKind::Update {
        return Some(None);
    }
    let row = &batch.rows[index];
    let mut latest = None;
    for earlier in batch.rows[..index]
        .iter()
        .filter(|prior| prior.title_id == row.title_id && prior.original_path == row.original_path)
    {
        if let Some(job) = &earlier.job {
            match &job.status {
                update_batch::UpdateBatchJobStatus::Merged(path) => latest = Some(path.clone()),
                // A verified-but-unpublished package is NOT an installed DLC.
                // The next DLC must never merge against the original while a
                // predecessor is waiting to publish its cumulative output.
                _ => return None, // Incomplete, verified or failed predecessor.
            }
        } else if earlier.checked && earlier.found.is_some() {
            // An earlier selected DLC may not have been admitted due to disk
            // shortage or a temporary torrent failure. Bypassing it would
            // make the later DLC's output appear complete without it.
            return None;
        }
    }
    Some(latest)
}

/// Calculate the entire batch's per-original cumulative predecessors in one
/// forward pass. Calling cumulative_dlc_input() for *every* ready row can be
/// quadratic when thousands of DLCs share one game and the first unfinished
/// merge is near the middle. The UI checks the ready queue every frame.
#[cfg(test)]
pub(crate) fn cumulative_dlc_inputs(
    batch: &update_batch::UpdateBatch,
) -> Vec<Option<Option<PathBuf>>> {
    if batch.kind == update_batch::BatchKind::Update {
        return vec![Some(None); batch.rows.len()];
    }
    let mut prior_by_game: HashMap<(&str, &Path), Option<Option<PathBuf>>> = HashMap::new();
    let mut inputs = Vec::with_capacity(batch.rows.len());
    for row in &batch.rows {
        let game = (row.title_id.as_str(), row.original_path.as_path());
        let predecessor = prior_by_game.get(&game).cloned().unwrap_or(Some(None));
        inputs.push(predecessor.clone());
        let next = match &row.job {
            Some(job) => match (&predecessor, &job.status) {
                (Some(_), update_batch::UpdateBatchJobStatus::Merged(path)) => {
                    Some(Some(path.clone()))
                }
                _ => None, // Failure is sticky for all following DLCs.
            },
            None if row.checked && row.found.is_some() => None,
            None => predecessor,
        };
        prior_by_game.insert(game, next);
    }
    inputs
}

fn same_base_family(a: &update_batch::UpdateBatchRow, b: &update_batch::UpdateBatchRow) -> bool {
    a.title_id.eq_ignore_ascii_case(&b.title_id)
}

/// Shared local merge lineage. The existing session layer still decides
/// whether two transfer requests can share a transport identity.
pub(crate) fn local_target_conflict(
    row: &update_batch::UpdateBatchRow,
    other: &update_batch::UpdateBatchRow,
) -> bool {
    use update_batch::UpdateBatchJobStatus as Status;
    if !same_base_family(row, other) || row.original_path == other.original_path {
        return false;
    }
    let Some(job) = &other.job else {
        return false;
    };
    if matches!(&job.status, Status::Merged(path)
        if path == &row.original_path || (path.parent()==row.original_path.parent()
            && other.original_type.eq_ignore_ascii_case(&row.original_type)))
    {
        return false; // Verified in the local cumulative planner, not trusted by name.
    }
    job.transfer_finished
        || matches!(
            job.status,
            Status::Queued | Status::Downloading | Status::Verifying
        )
}

fn local_lineage_related(
    candidate: &update_batch::UpdateBatchRow,
    row: &update_batch::UpdateBatchRow,
) -> bool {
    if !same_base_family(candidate, row) {
        return false;
    }
    if candidate.original_path == row.original_path {
        return true;
    }
    // A new audit may use a just-published sibling as its base. Only
    // completed sibling outputs with the same format can be candidates.
    // The worker verifies their exact decoded content and parent.
    candidate.job.as_ref().is_some_and(|job| {
        matches!(&job.status, update_batch::UpdateBatchJobStatus::Merged(path)
            if path==&row.original_path ||
                (path.parent()==row.original_path.parent()
                    && candidate.original_type.eq_ignore_ascii_case(&row.original_type)))
    })
}

/// The existing acquisition queue remains independent. This only plans
/// local completed-package merges and consumes exact journaled outputs.
pub(crate) fn local_merge_predecessors(
    batch: &update_batch::UpdateBatch,
    index: usize,
    same_kind: Option<PathBuf>,
    other: Option<&update_batch::UpdateBatch>,
) -> anyhow::Result<Option<Vec<PathBuf>>> {
    use update_batch::UpdateBatchJobStatus as Status;
    let row = batch.rows.get(index).context("Missing batch row")?;
    let related = |candidate: &update_batch::UpdateBatchRow| local_lineage_related(candidate, row);
    // Any completed sibling can be the latest cumulative output, including a
    // row later in the list. A failed or unstarted row is not installed.
    let completed = batch
        .rows
        .iter()
        .enumerate()
        .filter(|(i, candidate)| *i != index && related(candidate))
        .map(|(_, candidate)| candidate)
        .chain(
            other
                .into_iter()
                .flat_map(|b| &b.rows)
                .filter(|candidate| related(candidate)),
        )
        .filter_map(|candidate| {
            let job = candidate.job.as_ref()?;
            if let Status::Merged(path) = &job.status {
                Some((candidate, job, path))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    if batch.kind == update_batch::BatchKind::Dlc
        && other
            .into_iter()
            .flat_map(|b| &b.rows)
            .filter(|candidate| related(candidate))
            .any(|candidate| {
                candidate.job.as_ref().is_some_and(|job| {
                    job.transfer_finished
                        && matches!(
                            job.status,
                            Status::Queued | Status::Downloading | Status::Verifying
                        )
                })
            })
    {
        return Ok(None);
    }
    let mut expected = HashSet::with_capacity(completed.len());
    for (candidate, job, published) in &completed {
        let path = if let Some(id) = &candidate.dlc_id {
            update_merge::expected_dlc_output(
                &candidate.original_path,
                &candidate.title_id,
                id,
                job.expected_version,
            )?
        } else {
            update_merge::expected_update_output(
                &candidate.original_path,
                &candidate.title_id,
                job.expected_version,
            )?
        };
        if &path == *published {
            expected.insert(path);
        }
    }
    let mut paths = std::collections::BTreeSet::new();
    for path in completed
        .iter()
        .map(|(_, _, path)| *path)
        .chain(same_kind.as_ref())
    {
        anyhow::ensure!(
            expected.contains(path),
            "Invalid previous local publication identity"
        );
        if path != &row.original_path {
            paths.insert(path.clone());
        }
    }
    Ok(Some(paths.into_iter().collect()))
}

fn completed_prior_requirements(
    batch: &update_batch::UpdateBatch,
    index: usize,
    other: Option<&update_batch::UpdateBatch>,
) -> Vec<update_merge::PriorContentRequirement> {
    let row = &batch.rows[index];
    let mut versions = std::collections::BTreeMap::<(String, Option<String>), i64>::new();
    for prior in batch
        .rows
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != index)
        .map(|(_, r)| r)
        .chain(other.into_iter().flat_map(|b| &b.rows))
        .filter(|prior| local_lineage_related(prior, row))
    {
        if let Some(job) = &prior.job {
            if matches!(job.status, update_batch::UpdateBatchJobStatus::Merged(_)) {
                versions
                    .entry((
                        prior.title_id.to_ascii_uppercase(),
                        prior.dlc_id.as_ref().map(|id| id.to_ascii_uppercase()),
                    ))
                    .and_modify(|v| *v = (*v).max(job.expected_version))
                    .or_insert(job.expected_version);
            }
        }
    }
    versions
        .into_iter()
        .map(|((base, dlc), version)| (base, dlc, version))
        .collect()
}

/// A completed torrent is rechecked from disk after restart. Never trust a
/// filename or a progress bar without scanning the actual package CNMT.
fn spawn_batch_merge(
    base_dir: PathBuf,
    row: &mut update_batch::UpdateBatchRow,
    predecessors: Vec<PathBuf>,
    required: Vec<update_merge::PriorContentRequirement>,
) {
    let Some(job) = row.job.as_mut() else {
        return;
    };
    if job.verifying.is_some() {
        return;
    }
    job.transfer_finished = true;
    job.download_modified = std::fs::metadata(&job.output)
        .and_then(|m| m.modified())
        .ok();
    let path = job.output.clone();
    let directory = job.directory.clone();
    let title_id = row.title_id.clone();
    let dlc_id = row.dlc_id.clone();
    let wanted = job.expected_version;
    let installed = row.installed_version;
    let original = row.original_path.clone();
    let original_size = job.original_size;
    let expected_file_size = job.expected_file_size;
    let (sender, receiver) = mpsc::channel();
    let control = Arc::new(update_merge::MergeControl::default());
    control.stage("다운로드 파일 무결성 검증");
    job.verifying = Some(receiver);
    job.merge_control = Some(Arc::clone(&control));
    job.status = update_batch::UpdateBatchJobStatus::Verifying;
    std::thread::spawn(move || {
        let result = (|| -> anyhow::Result<Option<PathBuf>> {
            control.ensure_running()?;
            anyhow::ensure!(original_size > 0, "원본 게임 파일 크기 정보가 없습니다");
            anyhow::ensure!(
                std::fs::metadata(&original)?.len() == original_size,
                "다운로드 대기 중 원본 게임 크기가 변경되어 병합을 중단했습니다"
            );
            let source = update_merge::cumulative_merge_source(
                &original,
                &predecessors,
                &required,
                &control,
            )?;
            let root = base_dir.join("downloads").canonicalize()?;
            let folder = directory.canonicalize()?;
            let canonical = path.canonicalize()?;
            anyhow::ensure!(
                folder.parent() == Some(root.as_path())
                    && canonical.starts_with(&folder)
                    && std::fs::symlink_metadata(&path)?.file_type().is_file()
                    && canonical != source.canonicalize()?,
                "다운로드 작업 경로가 검증된 전용 폴더와 일치하지 않습니다"
            );
            anyhow::ensure!(
                expected_file_size > 0 && std::fs::metadata(&path)?.len() == expected_file_size,
                "다운로드 파일 크기가 검증된 토렌트 목록과 일치하지 않습니다"
            );
            let _stable = acquire_completed_input(&path, &control)?;
            if let Some(dlc_id) = &dlc_id {
                update_batch::verify_downloaded_dlc(&base_dir, &path, &title_id, dlc_id, wanted)?;
            } else {
                update_batch::verify_downloaded_patch(
                    &base_dir, &path, &title_id, wanted, installed,
                )?;
            }
            control.ensure_running()?;
            let merged = if let Some(dlc_id) = &dlc_id {
                update_merge::merge_or_recover_dlc_controlled(
                    &source, &path, &title_id, dlc_id, wanted, &control,
                )?
            } else {
                update_merge::merge_or_recover_existing_controlled(
                    &source, &path, &title_id, wanted, &control,
                )?
            };
            Ok(Some(merged))
        })()
        .map_err(|error| format!("{error:#}"));
        let _ = sender.send(result);
    });
}

/// One native worker may consume several already completed local inputs.
/// The member list is tied to the original batch kind and row index; the
/// audit toolbar refuses replacement while any of these rows is Verifying.
pub(crate) struct LocalMergeGroup {
    identity: (String, PathBuf),
    members: Vec<(update_batch::BatchKind, usize)>,
    pub(crate) control: Arc<update_merge::MergeControl>,
    result: mpsc::Receiver<Result<Option<PathBuf>, String>>,
}

#[derive(Clone)]
struct LocalGroupInput {
    patch: update_merge::LocalPatchInput,
    directory: PathBuf,
    size: u64,
    original_size: u64,
}

impl NslApp {
    fn poll_local_merge_group(&mut self, ctx: &egui::Context) {
        let Some(group) = self.local_merge_group.as_ref() else {
            return;
        };
        let result = match group.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => Err("Local group worker disconnected".into()),
        };
        let group = self.local_merge_group.take().unwrap();
        let cancelled = group.control.is_cancel_requested();
        let output = result.as_ref().ok().and_then(|r| r.as_ref()).cloned();
        let fallback = output.is_none() && !cancelled;
        if fallback {
            // Avoid a repeat loop on unsupported layouts or one invalid
            // member. Individual validation can still progress other rows.
            self.local_merge_group_excluded
                .insert(group.identity.clone());
        }
        for (kind, index) in &group.members {
            let batch = if *kind == update_batch::BatchKind::Update {
                &mut self.update_batch
            } else {
                &mut self.dlc_batch
            };
            if let Some(job) = batch
                .as_mut()
                .and_then(|b| b.rows.get_mut(*index))
                .and_then(|row| row.job.as_mut())
            {
                job.merge_control = None;
                job.status = if let Some(path) = &output {
                    update_batch::UpdateBatchJobStatus::Merged(path.clone())
                } else if cancelled {
                    update_batch::UpdateBatchJobStatus::Failed(
                        "로컬 통합 병합 중단 · 개별 재시도 가능".into(),
                    )
                } else {
                    update_batch::UpdateBatchJobStatus::Queued
                };
            }
        }
        if let Some(path) = output {
            self.batch_index_paths.insert(path);
            self.status = format!(
                "로컬 통합 병합 완료 · {}개 콘텐츠, 결과 파일 1개",
                group.members.len()
            );
        } else if fallback {
            self.status = "로컬 통합 병합을 지원하지 않는 입력 · 개별 병합으로 전환".into();
            if let Err(error) = result {
                let _ = self
                    .log_sender
                    .send(format!("ℹ 로컬 통합 병합 개별 처리 전환: {error}"));
            }
        } else {
            self.status = "로컬 통합 병합 중단 완료 · 원본 보존".into();
        }
        self.persist_batch_jobs();
        let _ = self.log_sender.send(self.status.clone());
    }

    fn try_start_local_merge_group(&mut self) {
        use update_batch::{BatchKind, UpdateBatchJobStatus as Status};
        if self.local_merge_group.is_some() || self.batch_journal_dirty {
            return;
        }
        let batches = self.update_batch.iter().chain(self.dlc_batch.iter());
        if batches
            .clone()
            .flat_map(|batch| &batch.rows)
            .any(|row| row.job.as_ref().is_some_and(|job| job.verifying.is_some()))
        {
            return;
        }
        // At least two ready DLCs are required to avoid changing the normal
        // low-latency single-patch route. An already ready update may join.
        // Use only completed files with an identical physical source path.
        type Member<'a> = (BatchKind, usize, &'a update_batch::UpdateBatchRow);
        let mut groups = std::collections::BTreeMap::<(String, PathBuf), Vec<Member<'_>>>::new();
        // All selected DLCs from a torrent share one storage handoff. Poll it
        // once per folder per planning pass, not once per selected file.
        let mut handoff_ready: HashMap<&Path, bool> = HashMap::new();
        let pending: HashSet<&Path> = self
            .pending_download_removals
            .values()
            .map(PathBuf::as_path)
            .collect();
        for batch in batches.filter(|b| !b.running) {
            for (index, row) in batch.rows.iter().enumerate() {
                let Some(job) = &row.job else {
                    continue;
                };
                if matches!(
                    row.original_type.to_ascii_lowercase().as_str(),
                    "nsp" | "nsz" | "xci" | "xcz"
                ) && job.transfer_finished
                    && matches!(job.status, Status::Queued | Status::Downloading)
                    && job.merge_control.is_none()
                    && job.expected_file_size > 0
                    && job.original_size > 0
                    && !pending.contains(job.directory.as_path())
                    && *handoff_ready
                        .entry(job.directory.as_path())
                        .or_insert_with(|| {
                            self.torrent_engine.as_ref().is_none_or(|engine| {
                                engine.prepare_merge(&job.directory) == Ok(true)
                            })
                        })
                {
                    let identity = (row.title_id.to_ascii_uppercase(), row.original_path.clone());
                    if !self.local_merge_group_excluded.contains(&identity) {
                        let group = groups.entry(identity).or_default();
                        // Two lookahead rows distinguish exactly nine from
                        // a longer queue while keeping per-family memory bounded.
                        if group.len() < update_merge::MAX_LOCAL_GROUP + 2 {
                            group.push((batch.kind, index, row));
                        }
                    }
                }
            }
        }
        let Some(((base_id, original), members)) = groups.into_iter().find(|(_, rows)| {
            rows.iter()
                .filter(|(kind, _, _)| *kind == BatchKind::Dlc)
                .count()
                >= 2
        }) else {
            return;
        };
        let chunk_len = local_group_chunk_len(members.len());
        let members = members.into_iter().take(chunk_len).collect::<Vec<_>>();
        if members
            .iter()
            .filter(|(kind, _, _)| *kind == BatchKind::Dlc)
            .count()
            < 2
        {
            return;
        }
        // A ready update is first, otherwise use the first ready DLC.
        let (kind, index, _) = members[0];
        let (batch, other) = if kind == BatchKind::Update {
            (&self.update_batch, &self.dlc_batch)
        } else {
            (&self.dlc_batch, &self.update_batch)
        };
        let Some(batch) = batch.as_ref() else {
            return;
        };
        let Ok(Some(predecessors)) = local_merge_predecessors(batch, index, None, other.as_ref())
        else {
            return;
        };
        let required = completed_prior_requirements(batch, index, other.as_ref());
        let mut inputs = Vec::with_capacity(members.len());
        let mut ids = HashSet::new();
        let mut paths = HashSet::new();
        for (_, _, row) in &members {
            let job = row.job.as_ref().unwrap();
            if !ids.insert(row.dlc_id.as_ref().map(|id| id.to_ascii_uppercase()))
                || !paths.insert(job.output.clone())
            {
                return;
            }
            if row.dlc_id.is_none() && job.expected_version <= row.installed_version {
                return;
            }
            inputs.push(LocalGroupInput {
                patch: update_merge::LocalPatchInput {
                    path: job.output.clone(),
                    dlc_id: row.dlc_id.clone(),
                    version: job.expected_version,
                },
                directory: job.directory.clone(),
                size: job.expected_file_size,
                original_size: job.original_size,
            });
        }
        let members = members
            .into_iter()
            .map(|(kind, index, _)| (kind, index))
            .collect::<Vec<_>>();
        // The durable record must describe every ready input before launching
        // a group worker. No new transport/session is created here.
        if !self.persist_batch_jobs() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let control = Arc::new(update_merge::MergeControl::default());
        control.stage("로컬 업데이트·DLC 통합 병합 준비");
        for (kind, index) in &members {
            let batch = if *kind == BatchKind::Update {
                &mut self.update_batch
            } else {
                &mut self.dlc_batch
            };
            let job = batch.as_mut().unwrap().rows[*index].job.as_mut().unwrap();
            job.download_modified = std::fs::metadata(&job.output)
                .and_then(|m| m.modified())
                .ok();
            job.status = Status::Verifying;
            job.merge_control = Some(Arc::clone(&control));
        }
        let base_dir = self.base_dir.clone();
        let worker_control = Arc::clone(&control);
        self.local_merge_group = Some(LocalMergeGroup {
            identity: (base_id.clone(), original.clone()),
            members,
            control,
            result: rx,
        });
        std::thread::spawn(move || {
            let result = (|| -> anyhow::Result<Option<PathBuf>> {
                worker_control.ensure_running()?;
                let source = update_merge::cumulative_merge_source(
                    &original,
                    &predecessors,
                    &required,
                    &worker_control,
                )?;
                let source_canonical = source.canonicalize()?;
                let original_len = std::fs::metadata(&original)?.len();
                let root = base_dir.join("downloads").canonicalize()?;
                let mut stable_inputs = Vec::with_capacity(inputs.len());
                for input in &inputs {
                    let folder = input.directory.canonicalize()?;
                    let canonical = input.patch.path.canonicalize()?;
                    anyhow::ensure!(
                        input.original_size == original_len
                            && folder.parent() == Some(root.as_path())
                            && canonical.starts_with(&folder)
                            && canonical != source_canonical
                            && std::fs::symlink_metadata(&input.patch.path)?
                                .file_type()
                                .is_file()
                            && std::fs::metadata(&input.patch.path)?.len() == input.size,
                        "Invalid completed local group input"
                    );
                    stable_inputs
                        .push(acquire_completed_input(&input.patch.path, &worker_control)?);
                }
                let patches = inputs
                    .into_iter()
                    .map(|input| input.patch)
                    .collect::<Vec<_>>();
                update_merge::merge_local_package_group(
                    &source,
                    &base_id,
                    &patches,
                    &worker_control,
                )
            })()
            .map_err(|error| format!("{error:#}"));
            let _ = tx.send(result);
        });
    }

    pub(crate) fn batch_for_visible_tab(&self) -> Option<&update_batch::UpdateBatch> {
        if self.folder_filter == "MISSING_DLCS" {
            self.dlc_batch.as_ref()
        } else {
            self.update_batch.as_ref()
        }
    }

    /// The two metadata-only searches have fully independent state and
    /// cancellation; the active toolbar uses the appropriate slot temporarily.
    fn with_dlc_batch<R>(&mut self, action: impl FnOnce(&mut Self) -> R) -> R {
        std::mem::swap(&mut self.update_batch, &mut self.dlc_batch);
        let result = action(self);
        std::mem::swap(&mut self.update_batch, &mut self.dlc_batch);
        result
    }

    pub(crate) fn missing_update_toolbar(&mut self, ui: &mut egui::Ui) {
        if self.folder_filter == "MISSING_DLCS" {
            self.with_dlc_batch(|app| app.missing_update_toolbar_active(ui));
        } else {
            self.missing_update_toolbar_active(ui);
        }
    }

    pub(crate) fn poll_missing_update_audit(&mut self, ctx: &egui::Context) {
        self.poll_local_merge_group(ctx);
        self.try_start_local_merge_group();
        self.poll_missing_update_audit_active(ctx);
        self.with_dlc_batch(|app| app.poll_missing_update_audit_active(ctx));
    }

    /// Reject deletion of a source being consumed by a native worker; block
    /// new workers until the asynchronous engine removal is acknowledged.
    pub(crate) fn begin_batch_download_removal(&mut self, key: &str) -> Result<(), String> {
        if self.pending_download_removals.contains_key(key) {
            return Err("다운로드 삭제가 이미 진행 중입니다".into());
        }
        let folder = self
            .torrent_progress
            .iter()
            .find(|(id, _)| id == key)
            .and_then(|(_, progress)| progress.output_folder.clone());
        let jobs = self
            .update_batch
            .iter()
            .chain(self.dlc_batch.iter())
            .flat_map(|batch| &batch.rows)
            .filter_map(|row| row.job.as_ref());
        let folder = folder.or_else(|| {
            let mut matches = jobs
                .clone()
                .filter(|job| {
                    job.key == key && !job.transfer_finished && job.recovering_since.is_none()
                })
                .map(|job| &job.directory);
            let first = matches.next()?;
            matches.all(|other| other == first).then(|| first.clone())
        });
        if let Some(folder) = folder {
            if jobs.clone().any(|job| {
                job.directory == folder && (job.merge_control.is_some() || job.verifying.is_some())
            }) {
                return Err(
                    "이 다운로드는 병합 중입니다. 먼저 병합을 중단하거나 완료될 때까지 기다리세요"
                        .into(),
                );
            }
            self.pending_download_removals
                .insert(key.to_owned(), folder);
        }
        Ok(())
    }

    pub(crate) fn finish_batch_download_removal(&mut self, key: &str, success: bool) {
        let Some(folder) = self.pending_download_removals.remove(key) else {
            return;
        };
        if !success {
            return;
        }
        let mut removed = 0;
        let mut dismissed = 0;
        for row in self
            .update_batch
            .iter_mut()
            .chain(self.dlc_batch.iter_mut())
            .flat_map(|batch| &mut batch.rows)
        {
            if let Some(job) = row.job.as_mut().filter(|job| {
                job.directory == folder
                    && matches!(job.status, update_batch::UpdateBatchJobStatus::Merged(_))
            }) {
                if !job.download_dismissed {
                    job.download_dismissed = true;
                    dismissed += 1;
                }
            }
            if row.job.as_ref().is_some_and(|job| {
                job.directory == folder
                    && job.merge_control.is_none()
                    && job.verifying.is_none()
                    && !matches!(job.status, update_batch::UpdateBatchJobStatus::Merged(_))
            }) {
                reset_download_row(row);
                removed += 1;
            }
        }
        if removed > 0 || dismissed > 0 {
            self.persist_batch_jobs();
            let _ = self
                .log_sender
                .send(format!("다운로드 작업 {removed}개 정리 · 재다운로드 가능"));
        }
    }

    /// Only clean a whole transfer after every referenced update/DLC has a
    /// durable merge publication and a current, verified library DB entry.
    /// Never turn a failed/partial publication into data loss.
    pub(crate) fn cleanup_published_batch_downloads(&mut self) {
        use update_batch::UpdateBatchJobStatus as Status;
        if self.batch_journal_dirty
            || self.local_merge_group.is_some()
            || self.scan_result.is_some()
        {
            return;
        }
        let Some(engine) = self.torrent_engine.clone() else {
            return;
        };
        let root = self.base_dir.join("downloads");
        let Ok(canonical_root) = root.canonicalize() else {
            return;
        };
        let publications = update_manifest::restored_publication_paths(
            self.update_batch.as_ref(),
            self.dlc_batch.as_ref(),
        );
        let mut groups =
            std::collections::BTreeMap::<PathBuf, Vec<&update_batch::UpdateBatchRow>>::new();
        for row in self
            .update_batch
            .iter()
            .chain(self.dlc_batch.iter())
            .flat_map(|batch| &batch.rows)
        {
            if let Some(job) = &row.job {
                groups.entry(job.directory.clone()).or_default().push(row);
            }
        }
        // One DB query and one content index per published output. A folder
        // containing many DLCs no longer scans the same CNMT vector per row.
        type ContentVersions = HashMap<String, HashMap<String, i64>>;
        let mut indexed =
            HashMap::<PathBuf, Option<(ContentVersions, torrent::BatchCleanupFile)>>::new();
        let mut original_safe: HashMap<&Path, bool> = HashMap::new();
        let pending: HashSet<&Path> = self
            .pending_download_removals
            .values()
            .map(PathBuf::as_path)
            .collect();
        let mut ready = Vec::new();
        for (folder, rows) in groups {
            if folder.parent() != Some(root.as_path())
                || engine.has_registered_folder(&folder)
                || pending.contains(folder.as_path())
            {
                continue;
            }
            let mut inputs = std::collections::BTreeMap::new();
            let mut outputs = std::collections::BTreeMap::new();
            let mut absent = true;
            let valid = rows.iter().all(|row| {
                let Some(job) = &row.job else {
                    return false;
                };
                let Status::Merged(output) = &job.status else {
                    return false;
                };
                let Some(modified) = job.download_modified else {
                    return false;
                };
                if !job.transfer_finished
                    || job.download_dismissed
                    || job.verifying.is_some()
                    || job.merge_control.is_some()
                    || job.expected_file_size == 0
                    || !publications.contains(output)
                    || output == &row.original_path
                    || !job.output.starts_with(&folder)
                    || !*original_safe
                        .entry(row.original_path.as_path())
                        .or_insert_with(|| {
                            row.original_path
                                .canonicalize()
                                .is_ok_and(|path| !path.starts_with(&canonical_root))
                        })
                {
                    return false;
                }
                let entry = indexed.entry(output.clone()).or_insert_with(|| {
                    (|| -> anyhow::Result<(ContentVersions, torrent::BatchCleanupFile)> {
                        let path = output.canonicalize()?;
                        anyhow::ensure!(
                            !path.starts_with(&canonical_root),
                            "publication inside download storage"
                        );
                        let meta = std::fs::symlink_metadata(output)?;
                        anyhow::ensure!(
                            meta.file_type().is_file(),
                            "publication is not an ordinary file"
                        );
                        let modified = meta.modified()?;
                        let mtime = modified
                            .duration_since(std::time::UNIX_EPOCH)?
                            .as_secs_f64();
                        let contents = self.db.indexed_contents_at(
                            &normalize_scan_path(output),
                            i64::try_from(meta.len())?,
                            mtime,
                        )?;
                        let mut versions = ContentVersions::new();
                        for content in contents.into_iter().filter(|content| {
                            matches!(
                                content.source.as_str(),
                                "header_cnmt" | "header_native" | "header_native_card"
                            )
                        }) {
                            if let Some(id) = content.title_id {
                                versions
                                    .entry(content.content_type)
                                    .or_default()
                                    .entry(id.to_ascii_uppercase())
                                    .and_modify(|version| {
                                        *version = (*version).max(content.version)
                                    })
                                    .or_insert(content.version);
                            }
                        }
                        Ok((
                            versions,
                            torrent::BatchCleanupFile {
                                path: output.clone(),
                                size: meta.len(),
                                modified,
                            },
                        ))
                    })()
                    .ok()
                });
                let Some((contents, stamp)) = entry else {
                    return false;
                };
                let contains = |kind: &str, id: &str, version: i64| {
                    contents
                        .get(kind)
                        .and_then(|by_id| by_id.get(&id.to_ascii_uppercase()))
                        .is_some_and(|actual| *actual >= version)
                };
                if !contains("base", &row.title_id, 0) {
                    return false;
                }
                let (kind, id) = if let Some(dlc) = &row.dlc_id {
                    ("dlc", dlc.clone())
                } else {
                    let Ok(base) = u64::from_str_radix(&row.title_id, 16) else {
                        return false;
                    };
                    ("update", format!("{:016X}", base | 0x800))
                };
                if !contains(kind, &id, job.expected_version) {
                    return false;
                }
                outputs.insert(output.clone(), stamp.clone());
                absent &= missing_local_download(&self.base_dir, job);
                let input = torrent::BatchCleanupFile {
                    path: job.output.clone(),
                    size: job.expected_file_size,
                    modified,
                };
                if let Some(prior) = inputs.insert(job.output.clone(), input) {
                    if prior.size != job.expected_file_size || prior.modified != modified {
                        return false;
                    }
                }
                true
            });
            if valid && !inputs.is_empty() {
                ready.push((
                    folder,
                    inputs.into_values().collect::<Vec<_>>(),
                    outputs.into_values().collect::<Vec<_>>(),
                    absent,
                ));
            }
        }
        for (folder, inputs, outputs, absent) in ready {
            match engine.request_batch_cleanup(&folder, inputs, outputs) {
                Ok(Some(key)) => {
                    self.pending_download_removals.insert(key, folder);
                }
                Ok(None) if absent && !engine.has_registered_folder(&folder) => {
                    // Recovery after deletion completed but before its journal acknowledgement.
                    self.mark_completed_batch_cleanup(&folder);
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = self
                        .log_sender
                        .send(format!("병합 완료 다운로드 자동 정리 보류: {error}"));
                }
            }
        }
    }

    fn mark_completed_batch_cleanup(&mut self, folder: &Path) {
        let mut cleaned = 0;
        for row in self
            .update_batch
            .iter_mut()
            .chain(self.dlc_batch.iter_mut())
            .flat_map(|batch| &mut batch.rows)
        {
            if let Some(job) = row.job.as_mut().filter(|job| {
                job.directory == folder
                    && job.transfer_finished
                    && !job.download_dismissed
                    && matches!(job.status, update_batch::UpdateBatchJobStatus::Merged(_))
            }) {
                job.download_dismissed = true;
                cleaned += 1;
            }
        }
        if cleaned > 0 {
            self.persist_batch_jobs();
            let _ = self.log_sender.send(format!(
                "병합·라이브러리 반영 완료 · 다운로드 {cleaned}개 자동 삭제 완료"
            ));
        }
    }

    pub(crate) fn finish_completed_batch_cleanup(&mut self, key: &str, success: bool) {
        if let Some(folder) = self
            .pending_download_removals
            .remove(key)
            .filter(|_| success)
        {
            self.mark_completed_batch_cleanup(&folder);
        }
    }

    /// Reconcile externally deleted payloads or pre-fix orphan batch records.
    /// Never clear a live/restored torrent, a merge worker, or a published
    /// predecessor. A missing/unavailable downloads root is not proof.
    pub(crate) fn reconcile_missing_batch_inputs(&mut self) {
        let Some(engine) = &self.torrent_engine else {
            return;
        };
        let mut removed = 0;
        for row in self
            .update_batch
            .iter_mut()
            .chain(self.dlc_batch.iter_mut())
            .flat_map(|batch| &mut batch.rows)
        {
            if row.job.as_ref().is_some_and(|job| {
                job.merge_control.is_none()
                    && job.verifying.is_none()
                    && !matches!(job.status, update_batch::UpdateBatchJobStatus::Merged(_))
                    && (job.transfer_finished
                        || matches!(job.status, update_batch::UpdateBatchJobStatus::Failed(_)))
                    && !engine.has_registered_folder(&job.directory)
                    && !self
                        .pending_download_removals
                        .values()
                        .any(|folder| folder == &job.directory)
                    && missing_local_download(&self.base_dir, job)
            }) {
                reset_download_row(row);
                removed += 1;
            }
        }
        if removed > 0 {
            self.persist_batch_jobs();
            let _ = self.log_sender.send(format!(
                "이미 삭제된 다운로드 작업 {removed}개 자동 정리 · 재다운로드 가능"
            ));
        }
    }

    pub(crate) fn restore_detached_download_history(&self) {
        let Some(engine) = &self.torrent_engine else {
            return;
        };
        let mut groups =
            std::collections::BTreeMap::<PathBuf, (String, Vec<(PathBuf, u64)>)>::new();
        for row in self
            .update_batch
            .iter()
            .chain(self.dlc_batch.iter())
            .flat_map(|batch| &batch.rows)
        {
            // Publication lineage survives a list-only removal, but the
            // explicitly dismissed download history must not resurrect.
            let Some(job) = row
                .job
                .as_ref()
                .filter(|job| job.transfer_finished && !job.download_dismissed)
            else {
                continue;
            };
            groups
                .entry(job.directory.clone())
                .or_insert_with(|| (row.name.clone(), Vec::new()))
                .1
                .push((job.output.clone(), job.expected_file_size));
        }
        let root = self.base_dir.join("downloads");
        for (folder, (label, files)) in groups {
            if let Err(error) = engine.restore_detached_history(&root, &folder, &label, &files) {
                let _ = self
                    .log_sender
                    .send(format!("다운로드 완료 기록 복원 실패: {error}"));
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn handle_missing_update_completion(
        &mut self,
        key: &str,
        result: &Result<(), String>,
    ) {
        let snapshot = self.torrent_progress.clone();
        self.handle_missing_update_completion_from_snapshot(key, result, &snapshot);
    }

    pub(crate) fn handle_missing_update_completion_from_snapshot(
        &mut self,
        key: &str,
        result: &Result<(), String>,
        snapshot: &[(String, torrent::TorrentProgress)],
    ) {
        let mut matching = snapshot.iter().filter(|(id, _)| id == key);
        let first = matching.next();
        if matching.next().is_some() {
            return; // A reused/ambiguous runtime key is not a completion identity.
        }
        let folder = first.and_then(|(_, progress)| progress.output_folder.as_deref());
        if let Some(folder) = folder {
            if snapshot
                .iter()
                .filter(|(_, p)| p.output_folder.as_deref() == Some(folder))
                .count()
                != 1
            {
                return;
            }
        } else {
            let mut directories = self
                .update_batch
                .iter()
                .chain(self.dlc_batch.iter())
                .flat_map(|batch| &batch.rows)
                .filter_map(|row| row.job.as_ref())
                .filter(|job| job.key == key && !job.transfer_finished)
                .map(|job| &job.directory);
            if let Some(first) = directories.next() {
                if directories.any(|path| path != first) {
                    return;
                }
            }
        }
        let updates_changed = self.handle_missing_update_completion_active(key, result, snapshot);
        let dlcs_changed = self.with_dlc_batch(|app| {
            app.handle_missing_update_completion_active(key, result, snapshot)
        });
        if updates_changed || dlcs_changed {
            self.persist_batch_jobs();
        }
    }
}

impl NslApp {
    pub(crate) fn retry_failed_batch_merge_row(&mut self, index: usize) -> bool {
        self.reconcile_missing_batch_inputs();
        let Some(job) = self
            .update_batch
            .as_mut()
            .and_then(|b| b.rows.get_mut(index))
            .and_then(|row| row.job.as_mut())
        else {
            return false;
        };
        if !job.transfer_finished
            || !matches!(job.status, update_batch::UpdateBatchJobStatus::Failed(_))
            || job.verifying.is_some()
        {
            return false;
        }
        job.status = update_batch::UpdateBatchJobStatus::Queued;
        if let Some(engine) = &self.torrent_engine {
            engine.reset_merge_handoff(&job.directory);
        }
        job.recovering_since = None;
        self.status = "선택한 로컬 병합 작업 재시도 대기".into();
        self.persist_batch_jobs();
        true
    }

    pub(crate) fn retry_failed_batch_merges(&mut self) {
        self.reconcile_missing_batch_inputs();
        let Some(batch) = self.update_batch.as_mut() else {
            return;
        };
        let mut queued = 0;
        for row in &mut batch.rows {
            let Some(job) = row.job.as_mut() else {
                continue;
            };
            if job.transfer_finished
                && matches!(job.status, update_batch::UpdateBatchJobStatus::Failed(_))
            {
                job.status = update_batch::UpdateBatchJobStatus::Queued;
                if let Some(engine) = &self.torrent_engine {
                    engine.reset_merge_handoff(&job.directory);
                }
                job.recovering_since = None;
                queued += 1;
            }
        }
        if queued > 0 {
            self.status =
                format!("다운로드 완료 항목 {queued}개를 재검증·병합 대기열에 등록했습니다");
            self.persist_batch_jobs();
        }
    }

    pub(crate) fn persist_batch_jobs(&mut self) -> bool {
        let result = match (&self.update_batch, &self.dlc_batch) {
            (Some(first), Some(second)) => {
                update_manifest::save_pair(&self.base_dir, first, second)
            }
            (Some(batch), None) | (None, Some(batch)) => {
                update_manifest::save(&self.base_dir, batch)
            }
            (None, None) => Ok(()),
        };
        self.batch_journal_dirty = result.is_err();
        self.batch_journal_retry_at = result
            .is_err()
            .then(|| std::time::Instant::now() + std::time::Duration::from_millis(500));
        if let Err(error) = result {
            self.status = format!("일괄 작업 복구 기록 저장 실패 · 신규 병합 대기: {error}");
            let _ = self.log_sender.send(format!("⚠ {}", self.status));
            false
        } else {
            true
        }
    }

    fn start_missing_update_audit_active(&mut self) {
        self.reconcile_missing_batch_inputs();
        let is_dlc = self.folder_filter == "MISSING_DLCS";
        if !is_dlc && self.folder_filter != "MISSING_UPDATES" {
            return;
        }
        if self.catalog_state.items.is_empty() {
            self.status = "스토어에서 게임 카탈로그를 먼저 받아주세요".into();
            return;
        }
        if self.torrent_engine.is_none() {
            self.status =
                "토렌트 엔진을 사용할 수 없어 카탈로그 파일 목록을 검사할 수 없습니다".into();
            return;
        }
        if self.update_batch.as_ref().is_some_and(|batch| {
            batch.rows.iter().any(|row| {
                row.job.as_ref().is_some_and(|job| {
                    matches!(
                        job.status,
                        update_batch::UpdateBatchJobStatus::Queued
                            | update_batch::UpdateBatchJobStatus::Downloading
                            | update_batch::UpdateBatchJobStatus::Verifying
                    )
                })
            })
        }) {
            self.status =
                "기존 일괄 다운로드가 진행 중입니다. 작업이 완료된 후 다시 대조할 수 있습니다"
                    .into();
            return;
        }
        let excluded = self
            .config
            .settings
            .get(if is_dlc {
                "exception_dlc"
            } else {
                "exception_update"
            })
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let batch = if is_dlc {
            update_batch::new_dlc_batch(&self.rows, &self.catalog_state.items, excluded)
        } else {
            update_batch::new_update_batch(&self.rows, &self.catalog_state.items, excluded)
        };
        let eligible = batch
            .rows
            .iter()
            .filter(|row| !row.candidates.is_empty())
            .count();
        let verified = batch
            .rows
            .iter()
            .filter(|row| row.merge_permitted && !row.candidates.is_empty())
            .count();
        self.status = format!(
            "{} 카탈로그 대조 시작: 항목 {}개, 토렌트 후보 {}개",
            if is_dlc { "DLC" } else { "업데이트" },
            batch.rows.len(),
            eligible
        );
        if is_dlc {
            self.status.push_str(&format!(
                " | 카탈로그 본편 릴리스가 있는 게임 {}개 / 검증 대기 DLC {}개 (토렌트 내부 DLC ID 검색 예정)",
                batch.pending_catalog_count(),
                batch.pending_dlc_id_count()
            ));
        }
        if !is_dlc {
            self.status.push_str(&format!(
                " | 카탈로그 ID 후보 {}개 (CNMT 검증 원본 {}개 · 재검증 대기 {}개). 실제 업데이트 파일은 별도 확인",
                batch.catalog_hint_count(),
                verified,
                batch.pending_catalog_count()
            ));
        }
        let withheld = self
            .rows
            .iter()
            .filter(|row| row.has_base && !row.verified_base)
            .count();
        if withheld != 0 {
            self.status.push_str(&format!(
                " | CNMT 출처 미검증 원본 {withheld}개 (병합 전 검증 필요)"
            ));
        }
        let mut batch = batch;
        let active_other: Vec<_> = self
            .dlc_batch
            .iter()
            .flat_map(|other| &other.rows)
            .filter(|row| {
                row.job.as_ref().is_some_and(|job| {
                    matches!(
                        job.status,
                        update_batch::UpdateBatchJobStatus::Queued
                            | update_batch::UpdateBatchJobStatus::Downloading
                            | update_batch::UpdateBatchJobStatus::Verifying
                    ) || (job.transfer_finished
                        && matches!(job.status, update_batch::UpdateBatchJobStatus::Failed(_)))
                })
            })
            .collect();
        if let Some(old) = self.update_batch.take() {
            let unfinished: HashSet<String> = old
                .rows
                .iter()
                .filter(|row| {
                    row.job.as_ref().is_some_and(|job| {
                        job.transfer_finished
                            && matches!(
                                job.status,
                                update_batch::UpdateBatchJobStatus::Failed(_)
                                    | update_batch::UpdateBatchJobStatus::Verified
                            )
                    })
                })
                .map(|row| row.title_id.to_ascii_uppercase())
                .collect();
            let mut retained: Vec<_> = old
                .rows
                .into_iter()
                .filter(|row| {
                    row.job.as_ref().is_some_and(|job| {
                        (job.transfer_finished
                            && matches!(
                                job.status,
                                update_batch::UpdateBatchJobStatus::Failed(_)
                                    | update_batch::UpdateBatchJobStatus::Verified
                            ))
                            || (matches!(job.status, update_batch::UpdateBatchJobStatus::Merged(_))
                                && ((!job.download_dismissed && job.download_modified.is_some())
                                    || unfinished.contains(&row.title_id.to_ascii_uppercase())
                                    || active_other
                                        .iter()
                                        .any(|other| same_base_family(row, other))))
                    })
                })
                .collect();
            if !retained.is_empty() {
                // A completed record is a local predecessor, not a new
                // catalog candidate. Never requeue it during a re-audit.
                for row in &mut retained {
                    row.candidates.clear();
                    row.found = None;
                    row.checked = false;
                }
                batch.rows.retain(|row| {
                    !retained.iter().any(|old| {
                        same_base_family(row, old)
                            && row.dlc_id == old.dlc_id
                            && old
                                .job
                                .as_ref()
                                .is_some_and(|job| job.expected_version >= row.latest_version)
                    })
                });
                retained.append(&mut batch.rows);
                batch.rows = retained;
            }
        }
        self.update_batch = Some(batch);
    }

    fn poll_missing_update_audit_active(&mut self, ctx: &egui::Context) {
        let Some(batch) = self.update_batch.as_mut() else {
            return;
        };
        let mut changed = false;
        let mut verify_rows = Vec::new();
        if batch.running {
            batch.tick(&self.catalog_state.items, self.torrent_engine.as_deref());
            if !batch.running {
                self.status = format!(
                    "카탈로그 대조 완료: {}개 중 {} 파일 확인 {}개",
                    batch.rows.len(),
                    if batch.kind == update_batch::BatchKind::Dlc {
                        "DLC"
                    } else {
                        "업데이트"
                    },
                    batch.eligible()
                );
                self.status.push_str(&format!(
                    " | 다운로드 파일 후보 {}개 · 병합 전 원본 CNMT 검증 필요 {}개",
                    batch.file_candidate_count(),
                    batch.unverified_file_candidate_count()
                ));
                if batch.kind == update_batch::BatchKind::Dlc {
                    self.status.push_str(&format!(
                        " | 카탈로그 ID 후보 {}개 · 병합 전 원본 CNMT 검증 대기 {}개",
                        batch.catalog_hint_count(),
                        batch.pending_catalog_count()
                    ));
                }
                if batch.kind == update_batch::BatchKind::Update {
                    self.status.push_str(&format!(
                        " | 카탈로그 ID 후보 {}개 · 병합 전 원본 CNMT 검증 대기 {}개",
                        batch.catalog_hint_count(),
                        batch.pending_catalog_count()
                    ));
                }
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        }
        let progress_index = BatchProgressIndex::new(&self.torrent_progress);
        for (index, row) in batch.rows.iter_mut().enumerate() {
            let Some(job) = row.job.as_mut() else {
                continue;
            };
            if matches!(
                job.status,
                update_batch::UpdateBatchJobStatus::Queued
                    | update_batch::UpdateBatchJobStatus::Downloading
            ) || (matches!(job.status, update_batch::UpdateBatchJobStatus::Failed(_))
                && !job.transfer_finished)
            {
                if job.transfer_finished {
                    verify_rows.push(index);
                } else if let Some((key, progress)) = progress_index.find(job) {
                    if job.key != *key {
                        job.key = key.clone();
                        changed = true;
                    }
                    job.recovering_since = None;
                    if let Some(error) = &progress.error {
                        let next = update_batch::UpdateBatchJobStatus::Failed(error.clone());
                        if job.status != next {
                            job.status = next;
                            changed = true;
                        }
                    } else if progress.finished {
                        // A 100% progress snapshot is published BEFORE the
                        // engine pauses the torrent and releases file locks.
                        // Wait for its actual successful Download notice,
                        // which durably marks transfer_finished. Otherwise
                        // Windows can reject the merge with a sharing error.
                        if job.status != update_batch::UpdateBatchJobStatus::Downloading {
                            job.status = update_batch::UpdateBatchJobStatus::Downloading;
                            changed = true;
                        }
                    } else {
                        // A previously failed download can resume. A paused
                        // torrent is queued, not a failed post-download merge.
                        let next = if progress.paused {
                            update_batch::UpdateBatchJobStatus::Queued
                        } else {
                            update_batch::UpdateBatchJobStatus::Downloading
                        };
                        if job.status != next {
                            job.status = next;
                            changed = true;
                        }
                    }
                } else if job
                    .recovering_since
                    .is_some_and(|started| started.elapsed() > std::time::Duration::from_secs(60))
                    && !matches!(job.status, update_batch::UpdateBatchJobStatus::Failed(_))
                {
                    job.status = update_batch::UpdateBatchJobStatus::Failed(
                        "재시작 후 다운로드 세션을 복구할 수 없습니다. 다운로드 목록을 확인하세요"
                            .into(),
                    );
                    changed = true;
                }
            }
            if let Some(receiver) = &job.verifying {
                match receiver.try_recv() {
                    Ok(Ok(output)) => {
                        job.verifying = None;
                        job.merge_control = None;
                        changed = true;
                        if let Some(output) = output {
                            self.batch_index_paths.insert(output.clone());
                            job.status = update_batch::UpdateBatchJobStatus::Merged(output);
                            self.status = format!(
                                "{} 병합 완료: {}",
                                if row.dlc_id.is_some() {
                                    "DLC"
                                } else {
                                    "업데이트"
                                },
                                row.name
                            );
                            let _ = self.log_sender.send(format!("✅ {}", self.status));
                        } else {
                            job.status = update_batch::UpdateBatchJobStatus::Verified;
                            self.status =
                                format!("업데이트 검증 완료 · 압축 병합 대기: {}", row.name);
                        }
                    }
                    Ok(Err(error)) => {
                        job.verifying = None;
                        job.merge_control = None;
                        job.status = update_batch::UpdateBatchJobStatus::Failed(error);
                        changed = true;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        job.verifying = None;
                        job.merge_control = None;
                        job.status = update_batch::UpdateBatchJobStatus::Failed(
                            "패키지 검증 작업이 예기치 않게 종료됨".into(),
                        );
                        changed = true;
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        ctx.request_repaint_after(std::time::Duration::from_millis(100));
                    }
                }
            }
        }
        let active_merges = batch
            .rows
            .iter()
            .chain(self.dlc_batch.iter().flat_map(|other| other.rows.iter()))
            .filter(|row| row.job.as_ref().is_some_and(|job| job.verifying.is_some()))
            .count();
        let mut available = MAX_PARALLEL_UPDATE_MERGES
            .saturating_sub(active_merges + usize::from(self.local_merge_group.is_some()));
        // A corrupt/locked journal may not admit a second local merge.
        // Persist completion before the next worker consumes its output.
        if changed || (available > 0 && !verify_rows.is_empty()) || self.batch_journal_dirty {
            if self
                .batch_journal_retry_at
                .is_some_and(|at| at > std::time::Instant::now())
            {
                self.batch_journal_dirty = true;
                ctx.request_repaint_after(std::time::Duration::from_millis(500));
                return;
            }
            let saved = if let Some(other) = self.dlc_batch.as_ref() {
                update_manifest::save_pair(&self.base_dir, batch, other)
            } else {
                update_manifest::save(&self.base_dir, batch)
            };
            self.batch_journal_dirty = saved.is_err();
            self.batch_journal_retry_at = saved
                .is_err()
                .then(|| std::time::Instant::now() + std::time::Duration::from_millis(500));
            if let Err(error) = saved {
                self.status = format!("일괄 작업 복구 기록 저장 실패 · 병합 대기: {error}");
                ctx.request_repaint_after(std::time::Duration::from_millis(500));
                return;
            }
        }
        for index in verify_rows {
            if available == 0 {
                break;
            }
            let job = batch.rows[index].job.as_mut().unwrap();
            if self
                .pending_download_removals
                .values()
                .any(|folder| folder == &job.directory)
            {
                continue;
            }
            if let Some(engine) = &self.torrent_engine {
                match engine.prepare_merge(&job.directory) {
                    Ok(true) => {}
                    Ok(false) => {
                        ctx.request_repaint_after(std::time::Duration::from_millis(100));
                        continue;
                    }
                    Err(error) => {
                        job.status = update_batch::UpdateBatchJobStatus::Failed(error);
                        changed = true;
                        continue;
                    }
                }
            }
            let predecessors =
                match local_merge_predecessors(batch, index, None, self.dlc_batch.as_ref()) {
                    Ok(Some(paths)) => paths,
                    Ok(None) => continue,
                    Err(error) => {
                        if let Some(job) = batch.rows[index].job.as_mut() {
                            job.status =
                                update_batch::UpdateBatchJobStatus::Failed(error.to_string());
                            changed = true;
                        }
                        continue;
                    }
                };
            let required = completed_prior_requirements(batch, index, self.dlc_batch.as_ref());
            spawn_batch_merge(
                self.base_dir.clone(),
                &mut batch.rows[index],
                predecessors,
                required,
            );
            changed = true;
            available -= 1;
        }
        if changed {
            self.persist_batch_jobs();
        }
        // Preserve published siblings and their journal references. A filename
        // or row order does not prove that NSL owns a file or may delete it.
    }

    /// Called only for a matching job key, after the torrent engine's actual
    /// completion notice (not merely a progress bar reaching 100 percent).
    fn handle_missing_update_completion_active(
        &mut self,
        key: &str,
        result: &Result<(), String>,
        snapshot: &[(String, torrent::TorrentProgress)],
    ) -> bool {
        let Some(batch) = self.update_batch.as_mut() else {
            return false;
        };
        let mut changed = false;
        for row in &mut batch.rows {
            let Some(job) = row.job.as_mut() else {
                continue;
            };
            if job.transfer_finished
                || !matches!(
                    job.status,
                    update_batch::UpdateBatchJobStatus::Queued
                        | update_batch::UpdateBatchJobStatus::Downloading
                        | update_batch::UpdateBatchJobStatus::Failed(_)
                )
            {
                continue;
            }
            // An rNN restored completion may arrive before the next frame's
            // poll; an old tNN may also be reused by an unrelated transfer.
            // Resolved output directory is authoritative, never a stale key.
            let folder = snapshot
                .iter()
                .find(|(id, _)| id == key)
                .and_then(|(_, progress)| progress.output_folder.as_deref());
            if let Some(folder) = folder {
                if folder != job.directory.as_path() {
                    continue;
                }
                job.key = key.to_owned();
                job.recovering_since = None;
            } else if job.recovering_since.is_some() || job.key != key {
                continue;
            }
            if let Err(error) = result {
                job.status = update_batch::UpdateBatchJobStatus::Failed(error.clone());
            } else {
                // Multiple DLC files from this torrent share one key. All of
                // them become durable transfer-completed jobs together.
                job.transfer_finished = true;
                job.status = update_batch::UpdateBatchJobStatus::Queued;
            }
            changed = true;
        }
        changed
    }

    pub(crate) fn queue_missing_updates(&mut self) {
        if self.torrent_engine.is_none() {
            self.status = "토렌트 엔진을 사용할 수 없습니다".into();
            return;
        }
        if self.update_batch.is_none() {
            return;
        }
        let download_root = self.base_dir.join("downloads");
        let available_bytes = match fs2::available_space(&download_root) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.status = format!("다운로드 드라이브의 여유 공간 확인 실패: {error}");
                return;
            }
        };
        self.queue_missing_updates_with_capacity(available_bytes);
    }

    /// Accept the physical free-space reading as an explicit input, allowing
    /// isolated QA to exercise insufficient-capacity rejection without ever
    /// filling a user's disk or altering the real filesystem quota.
    pub(crate) fn queue_missing_updates_with_capacity(&mut self, available_bytes: u64) {
        self.reconcile_missing_batch_inputs();
        if self.batch_journal_dirty && !self.persist_batch_jobs() {
            return;
        }
        let Some(engine) = self.torrent_engine.as_deref() else {
            self.status = "토렌트 엔진을 사용할 수 없습니다".into();
            return;
        };
        let other_rows = self.dlc_batch.iter().flat_map(|other| other.rows.iter());
        let Some(batch) = self.update_batch.as_mut() else {
            return;
        };
        if batch.running {
            self.status = "카탈로그 대조가 완료된 뒤 일괄 다운로드를 시작하세요".into();
            return;
        }
        batch.confirm_queue = false;
        let download_root = self.base_dir.join("downloads");
        // Reserve remaining bytes of active downloads before admitting any
        // new batch. Count recovered jobs without an attached runtime row as
        // well; otherwise a second queue click could overcommit the drive.
        let live_folders = self
            .torrent_progress
            .iter()
            .filter_map(|(_, progress)| progress.output_folder.clone())
            .collect::<std::collections::HashSet<_>>();
        let mut reserved_bytes = self
            .torrent_progress
            .iter()
            .filter(|(_, progress)| !progress.finished)
            .fold(0u64, |bytes, (_, progress)| {
                bytes.saturating_add(progress.total_bytes.saturating_sub(progress.progress_bytes))
            });
        for row in batch.rows.iter().chain(other_rows) {
            if let Some(job) = row.job.as_ref().filter(|job| {
                !job.transfer_finished
                    && !live_folders.contains(&job.directory)
                    && matches!(
                        job.status,
                        update_batch::UpdateBatchJobStatus::Queued
                            | update_batch::UpdateBatchJobStatus::Downloading
                    )
            }) {
                reserved_bytes = reserved_bytes.saturating_add(job.expected_file_size);
            }
        }
        let mut queued = 0;
        let mut failed = 0;
        let mut torrent_jobs = 0;
        let mut space_rejections = 0;
        for mut indices in grouped_batch_downloads(batch) {
            indices.retain(|&index| {
                let row = &mut batch.rows[index];
                if self.dlc_batch.iter().flat_map(|other| &other.rows)
                    .any(|other| local_target_conflict(row, other)) {
                    row.failure = Some("같은 게임의 다른 원본 파일을 사용하는 병합 작업이 있습니다. 동일한 병합 원본을 선택하세요".into());
                    failed += 1;
                    false
                } else { true }
            });
            if indices.is_empty() {
                continue;
            }
            let first = &batch.rows[indices[0]];
            let first_found = first
                .found
                .as_ref()
                .expect("a selected DLC must have a match");
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos().to_string())
                .unwrap_or_default();
            let destination = update_batch::safe_update_output(
                &self.base_dir,
                &first_found.release.topic_id,
                &first.title_id,
                &timestamp,
            );
            let sub_folder = match destination.strip_prefix(&download_root) {
                Ok(path) => path.to_path_buf(),
                Err(_) => {
                    for index in indices {
                        batch.rows[index].failure = Some("다운로드 경로 검증 실패".into());
                        failed += 1;
                    }
                    continue;
                }
            };
            if destination.exists() {
                for index in indices {
                    batch.rows[index].failure = Some("일괄 다운로드 폴더가 이미 존재함".into());
                    failed += 1;
                }
                continue;
            }
            let mut ready = Vec::new();
            for index in indices {
                let row = &mut batch.rows[index];
                match std::fs::metadata(&row.original_path) {
                    Ok(meta) if meta.is_file() && meta.len() > 0 => {
                        ready.push((index, meta.len()));
                    }
                    _ => {
                        row.failure = Some("원본 게임 파일을 확인할 수 없어 큐 등록 중단".into());
                        failed += 1;
                    }
                }
            }
            if ready.is_empty() {
                continue;
            }
            let (only_files, requested_bytes) = match checked_group_selection(batch, &ready) {
                Ok(selection) => selection,
                Err(error) => {
                    // Reject every row in this torrent rather than partially
                    // downloading metadata with conflicting file indices.
                    for (index, _) in ready {
                        batch.rows[index].failure = Some(error.clone());
                        failed += 1;
                    }
                    continue;
                }
            };
            let proposed_reservation = match update_batch::reserve_batch_download_space(
                available_bytes,
                reserved_bytes,
                requested_bytes,
            ) {
                Ok(bytes) => bytes,
                Err(error) => {
                    for (index, _) in ready {
                        batch.rows[index].failure = Some(error.clone());
                        failed += 1;
                        space_rejections += 1;
                    }
                    continue;
                }
            };
            let first_index = ready[0].0;
            let found = batch.rows[first_index].found.as_ref().unwrap();
            let label = format!(
                "{} · {}{}",
                if batch.kind == update_batch::BatchKind::Dlc {
                    "DLC"
                } else {
                    "업데이트"
                },
                batch.rows[first_index].name,
                if ready.len() > 1 {
                    format!(" 외 {}개", ready.len() - 1)
                } else {
                    String::new()
                }
            );
            let result = engine.start_download_selected(
                &label,
                &found.release.magnet,
                sub_folder,
                Some((*found.torrent_bytes).clone()),
                Some(only_files),
            );
            match result {
                Ok(key) => {
                    reserved_bytes = proposed_reservation;
                    torrent_jobs += 1;
                    for (index, original_size) in ready {
                        let row = &mut batch.rows[index];
                        let found = row.found.as_ref().unwrap();
                        row.job = Some(update_batch::UpdateBatchJob {
                            key: key.clone(),
                            directory: destination.clone(),
                            output: destination.join(&found.file.path),
                            expected_version: found.version,
                            expected_file_size: found.file.size,
                            original_size,
                            transfer_finished: false,
                            download_dismissed: false,
                            download_modified: None,
                            recovering_since: None,
                            status: update_batch::UpdateBatchJobStatus::Queued,
                            verifying: None,
                            merge_control: None,
                        });
                        queued += 1;
                    }
                }
                Err(error) => {
                    for (index, _) in ready {
                        batch.rows[index].failure = Some(format!("큐 등록 실패: {error}"));
                        failed += 1;
                    }
                }
            }
        }
        self.status = format!(
            "{} 다운로드 큐 등록: {queued}개 · 토렌트 {torrent_jobs}건 · 실패 {failed}개{}",
            if batch.kind == update_batch::BatchKind::Dlc {
                "DLC"
            } else {
                "업데이트"
            },
            if space_rejections > 0 {
                format!(" · 저장 공간 부족 {space_rejections}개")
            } else {
                String::new()
            }
        );
        let _ = self
            .log_sender
            .send(format!("ℹ 일괄 업데이트 · {}", self.status));
        self.persist_batch_jobs();
    }

    /// Rendered exclusively in the Missing Updates view. No changes to
    /// the global menu bar or other tabs.
    fn missing_update_toolbar_active(&mut self, ui: &mut egui::Ui) {
        let desired_kind = if self.folder_filter == "MISSING_DLCS" {
            update_batch::BatchKind::Dlc
        } else {
            update_batch::BatchKind::Update
        };
        let ongoing = self.update_batch.as_ref().is_some_and(|batch| {
            batch.rows.iter().any(|row| {
                row.job.as_ref().is_some_and(|job| {
                    !matches!(
                        job.status,
                        update_batch::UpdateBatchJobStatus::Failed(_)
                            | update_batch::UpdateBatchJobStatus::Verified
                            | update_batch::UpdateBatchJobStatus::Merged(_)
                    )
                })
            })
        });
        let mut scan = false;
        let mut queue = false;
        let mut stop = false;
        let mut retry = false;
        let mut cancel_merge = false;
        ui.horizontal_wrapped(|ui| {
            scan = ui
                .add_enabled(
                    !ongoing
                        && !self
                            .update_batch
                            .as_ref()
                            .is_some_and(|batch| batch.running),
                    egui::Button::new("카탈로그 전체 대조"),
                )
                .clicked();
            if let Some(batch) = self.update_batch.as_ref() {
                let (done, total) = batch.progress();
                let jobs = batch.rows.iter().filter(|row| row.job.is_some()).count();
                if jobs > 0 {
                    let merged = batch
                        .rows
                        .iter()
                        .filter(|row| {
                            row.job.as_ref().is_some_and(|job| {
                                matches!(job.status, update_batch::UpdateBatchJobStatus::Merged(_))
                            })
                        })
                        .count();
                    ui.label(format!(
                        "다운로드·병합 작업 {jobs}개 · 병합 완료 {merged}개"
                    ));
                } else {
                    ui.label(format!(
                        "대조 {done}/{total} · {} 확인 {}개",
                        if desired_kind == update_batch::BatchKind::Dlc {
                            "DLC"
                        } else {
                            "업데이트"
                        },
                        batch.eligible()
                    ));
                    ui.label(format!(
                        "다운로드 파일 후보 {}개 · 병합 전 원본 CNMT 검증 필요 {}개",
                        batch.file_candidate_count(),
                        batch.unverified_file_candidate_count()
                    )).on_hover_text("토렌트 파일명에 나온 ID·버전은 탐색 정보입니다. 실제 패키지 CNMT 검증 전에는 업데이트 가능으로 확정하지 않습니다.");
                    if desired_kind == update_batch::BatchKind::Dlc {
                        ui.label(format!(
                            "카탈로그 본편 일치 게임 {}개 · 검증 대기 DLC {}개",
                            batch.pending_catalog_count(),
                            batch.pending_dlc_id_count()
                        ));
                    }
                    if desired_kind == update_batch::BatchKind::Update {
                        ui.label(format!(
                            " | 카탈로그 ID 후보 {}개 · 병합 전 원본 CNMT 검증 대기 {}개",
                            batch.catalog_hint_count(),
                            batch.pending_catalog_count()
                        )).on_hover_text("카탈로그의 게임 ID가 일치하는 후보입니다. 실제 업데이트 패키지 존재와 호환성은 아직 검증하지 않았습니다.");
                    }
                }
                let retryable = batch
                    .rows
                    .iter()
                    .filter(|row| {
                        row.job.as_ref().is_some_and(|job| {
                            job.transfer_finished
                                && matches!(
                                    job.status,
                                    update_batch::UpdateBatchJobStatus::Failed(_)
                                )
                        })
                    })
                    .count();
                if retryable > 0 {
                    retry = ui
                        .button(format!("실패한 병합 재시도 {retryable}개"))
                        .clicked();
                }
                if let Some(control) = batch
                    .rows
                    .iter()
                    .filter_map(|row| row.job.as_ref())
                    .find_map(|job| job.merge_control.as_ref())
                {
                    cancel_merge = ui
                        .add_enabled(
                            !control.is_cancel_requested(),
                            egui::Button::new(if control.is_cancel_requested() {
                                "병합 중단 처리 중"
                            } else {
                                "병합 중단"
                            }),
                        )
                        .clicked();
                }
                if batch.running {
                    stop = ui.button("대조 중단").clicked();
                } else {
                    queue = ui
                        .add_enabled(
                            batch.chosen() > 0,
                            egui::Button::new(format!(
                                "선택 {}개 다운로드 큐에 등록",
                                batch.chosen()
                            )),
                        )
                        .clicked();
                }
            } else {
                ui.label(if desired_kind == update_batch::BatchKind::Dlc {
                    "카탈로그에서 미보유 DLC의 Title ID를 대조하고 확인된 파일만 선택합니다"
                } else {
                    "버튼을 누르면 모든 미보유 게임의 토렌트 업데이트를 확인합니다"
                });
            }
        });
        #[cfg(test)]
        ui.ctx().data_mut(|data| {
            data.insert_temp(
                egui::Id::new("nsl_test_update_batch_toolbar"),
                ui.min_rect(),
            )
        });
        if stop {
            if let Some(batch) = self.update_batch.as_mut() {
                batch.stop();
                self.status = "카탈로그 대조 중단 · 이미 확인한 후보는 유지됨".into();
            }
        }
        if scan {
            self.start_missing_update_audit_active();
        }
        if retry {
            self.retry_failed_batch_merges();
        }
        if cancel_merge {
            if let Some(batch) = self.update_batch.as_ref() {
                for job in batch.rows.iter().filter_map(|row| row.job.as_ref()) {
                    if let Some(control) = &job.merge_control {
                        control.request_cancel();
                    }
                }
            }
            self.status = "병합 중단 요청 · 안전하게 작업을 끝내고 임시 파일을 정리하는 중".into();
        }
        if queue {
            if let Some(batch) = self.update_batch.as_mut() {
                batch.confirm_queue = true;
            }
        }
        let Some(batch) = self.update_batch.as_mut() else {
            return;
        };
        if batch.confirm_queue {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "확인된 {}개 {}를 다운로드 큐에 추가할까요?",
                    batch.chosen(),
                    if desired_kind == update_batch::BatchKind::Dlc {
                        "DLC"
                    } else {
                        "업데이트"
                    }
                ));
                if ui.button("큐 추가 확인").clicked() {
                    queue = true;
                }
                if ui.button("취소").clicked() {
                    batch.confirm_queue = false;
                }
            });
            if queue {
                self.queue_missing_updates();
            }
        }
        let Some(batch) = self.update_batch.as_mut() else {
            return;
        };
        if batch.rows.is_empty() {
            return;
        }
        let mut retry_row = None;
        egui::CollapsingHeader::new(format!(
            "대조 상세 · 확인됨 {}개 / 총 {}개",
            batch.eligible(),
            batch.rows.len()
        ))
        .default_open(false)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                if ui.button("전체 선택").clicked() {
                    for row in &mut batch.rows {
                        if row.found.is_some() && row.job.is_none() {
                            row.checked = true;
                        }
                    }
                }
                if ui.button("전체 해제").clicked() {
                    for row in &mut batch.rows {
                        row.checked = false;
                    }
                }
            });
            egui::ScrollArea::vertical()
                .id_salt("update_audit_detail_scroll")
                .max_height(180.0)
                .show(ui, |ui| {
                    for (index, row) in batch.rows.iter_mut().enumerate() {
                        ui.horizontal(|ui| {
                            let has_update = row.found.is_some();
                            ui.add_enabled_ui(has_update && row.job.is_none(), |ui| {
                                ui.checkbox(&mut row.checked, "");
                            });
                            let status = if let Some(job) = &row.job {
                                match &job.status {
                                    update_batch::UpdateBatchJobStatus::Queued => "큐 대기".into(),
                                    update_batch::UpdateBatchJobStatus::Downloading => {
                                        "다운로드 중".into()
                                    }
                                    update_batch::UpdateBatchJobStatus::Verifying => {
                                        job.merge_control.as_ref().map_or_else(
                                            || "패키지 검증 중".into(),
                                            |control| {
                                                if control.is_cancel_requested() {
                                                    "병합 중단 요청 중".into()
                                                } else {
                                                    let progress = control.progress.snapshot();
                                                    match progress.total {
                                                        Some(total) => format!(
                                                            "{} · {}%",
                                                            progress.label,
                                                            progress.completed.min(total) * 100
                                                                / total.max(1)
                                                        ),
                                                        None => progress.label,
                                                    }
                                                }
                                            },
                                        )
                                    }
                                    update_batch::UpdateBatchJobStatus::Verified => {
                                        "패키지 검증 완료 · 병합 대기".into()
                                    }
                                    update_batch::UpdateBatchJobStatus::Merged(path) => {
                                        format!("병합 완료: {}", path.display())
                                    }
                                    update_batch::UpdateBatchJobStatus::Failed(error) => {
                                        format!("실패: {error}")
                                    }
                                }
                            } else if let Some(found) = &row.found {
                                if !row.merge_permitted {
                                    format!(
                                        "다운로드 가능 후보 v{} · 병합 전 원본 CNMT 검증 필요",
                                        found.version
                                    )
                                } else if row.dlc_id.is_some() {
                                    format!("DLC 파일 확인 · v{}", found.version)
                                } else {
                                    format!("다운로드 가능 v{}", found.version)
                                }
                            } else if batch.running && row.failure.is_none() {
                                "조회 대기".into()
                            } else {
                                row.failure
                                    .clone()
                                    .unwrap_or_else(|| "대조 결과 없음".into())
                            };
                            ui.label(&row.name).on_hover_text(format!(
                                "{} · {} 원본: {}",
                                row.title_id,
                                row.original_type.to_ascii_uppercase(),
                                row.original_path.display()
                            ));
                            ui.label(egui::RichText::new(status).small().color(if has_update {
                                ui.visuals().hyperlink_color
                            } else {
                                ui.visuals().weak_text_color()
                            }));
                            if row.job.as_ref().is_some_and(|job| {
                                job.transfer_finished
                                    && matches!(
                                        job.status,
                                        update_batch::UpdateBatchJobStatus::Failed(_)
                                    )
                                    && job.verifying.is_none()
                            }) && ui.small_button("재시도").clicked()
                            {
                                retry_row = Some(index);
                            }
                        });
                    }
                });
        });
        if let Some(index) = retry_row {
            self.retry_failed_batch_merge_row(index);
        }
    }
}
