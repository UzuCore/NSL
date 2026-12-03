//! Crash-safe batch update journal. Stores file paths and job identities,
//! never torrent metadata, API keys, downloaded payloads or decrypted NCAs.

use crate::update_batch::{
    BatchKind, UpdateBatch, UpdateBatchJob, UpdateBatchJobStatus, UpdateBatchRow,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};

const SCHEMA_VERSION: u32 = 2;
const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
const MAX_JOBS: usize = 5000;

#[derive(Serialize, Deserialize)]
struct Manifest {
    version: u32,
    jobs: Vec<SavedJob>,
}

#[derive(Serialize, Deserialize)]
struct SavedJob {
    #[serde(default)]
    kind: BatchKind,
    library_id: i64,
    title_id: String,
    #[serde(default)]
    dlc_id: Option<String>,
    name: String,
    installed_version: i64,
    latest_version: i64,
    original_path: PathBuf,
    original_type: String,
    engine_key: String,
    download_folder: PathBuf,
    download_file: PathBuf,
    expected_version: i64,
    expected_file_size: u64,
    original_size: u64,
    transfer_finished: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    download_dismissed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    download_modified: Option<std::time::SystemTime>,
    status: UpdateBatchJobStatus,
}

fn manifest_file(base_dir: &Path) -> PathBuf {
    base_dir.join("batch-updates.json")
}

fn valid_download_location(base_dir: &Path, folder: &Path, file: &Path) -> bool {
    let root = base_dir.join("downloads");
    let Ok(folder_rel) = folder.strip_prefix(&root) else {
        return false;
    };
    let Ok(file_rel) = file.strip_prefix(folder) else {
        return false;
    };
    !folder_rel.as_os_str().is_empty()
        && folder_rel.components().count() == 1
        && folder_rel
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        && !file_rel.as_os_str().is_empty()
        && file_rel.components().count() <= 64
        && file_rel
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

/// Refuse stale or untrusted batch records that could resume an unrelated
/// Title ID, a non-newer update, or a zero-length file after restart.
fn validate_job_identity(job: &SavedJob) -> Result<()> {
    anyhow::ensure!(
        job.title_id.len() == 16 && job.title_id.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "일괄 작업 기록의 게임 Title ID가 올바르지 않습니다"
    );
    let base = u64::from_str_radix(&job.title_id, 16)?;
    anyhow::ensure!(base & 0x1fff == 0, "기본 게임 Title ID가 아닙니다");
    anyhow::ensure!(
        job.name.chars().count() <= 512
            && job.expected_file_size > 0
            && job.original_size > 0
            && (0..=i64::from(u32::MAX)).contains(&job.expected_version)
            && !job.engine_key.is_empty()
            && job.engine_key.len() <= 256,
        "일괄 작업 기록의 파일 크기 또는 작업 정보가 올바르지 않습니다"
    );
    if job.kind == BatchKind::Dlc {
        let id = job.dlc_id.as_deref().context("DLC 작업 ID가 없습니다")?;
        let dlc = u64::from_str_radix(id, 16)?;
        anyhow::ensure!(
            id.len() == 16
                && dlc & !0x1fff == base
                && dlc & 0x1fff >= 0x1000
                && job.expected_version >= 0,
            "DLC 작업 기록의 Title ID 또는 버전이 일치하지 않습니다"
        );
    } else {
        anyhow::ensure!(
            job.dlc_id.is_none()
                && job.expected_version > 0
                && job.expected_version > job.installed_version,
            "업데이트 작업 기록의 Title ID 또는 설치 버전이 올바르지 않습니다"
        );
    }
    Ok(())
}

fn snapshot_jobs(batch: &UpdateBatch) -> Vec<SavedJob> {
    batch
        .rows
        .iter()
        .filter_map(|row| {
            row.job.as_ref().map(|job| SavedJob {
                kind: batch.kind,
                library_id: row.library_id,
                title_id: row.title_id.clone(),
                dlc_id: row.dlc_id.clone(),
                name: row.name.clone(),
                installed_version: row.installed_version,
                latest_version: row.latest_version,
                original_path: row.original_path.clone(),
                original_type: row.original_type.clone(),
                engine_key: job.key.clone(),
                download_folder: job.directory.clone(),
                download_file: job.output.clone(),
                expected_version: job.expected_version,
                expected_file_size: job.expected_file_size,
                original_size: job.original_size,
                transfer_finished: job.transfer_finished,
                download_dismissed: job.download_dismissed,
                download_modified: job.download_modified,
                status: job.status.clone(),
            })
        })
        .collect()
}

pub(crate) fn save(base_dir: &Path, batch: &UpdateBatch) -> Result<()> {
    let mut jobs = snapshot_jobs(batch);
    // Every UI mutation replaces only its own kind; keep the other kind's
    // recovery entries in the same atomic journal. Fail closed if the old
    // journal is corrupt rather than silently losing pending downloads.
    if let Some(previous) = read_manifest(base_dir)? {
        jobs.extend(
            previous
                .jobs
                .into_iter()
                .filter(|job| job.kind != batch.kind),
        );
    }
    write_jobs(base_dir, jobs)
}

/// One atomic checkpoint when two local batch views change together.
/// A shared completion must not leave one kind committed and the other
/// stale. The previous journal must still be readable before replacing it.
pub(crate) fn save_pair(base_dir: &Path, first: &UpdateBatch, second: &UpdateBatch) -> Result<()> {
    anyhow::ensure!(
        first.kind != second.kind,
        "Batch checkpoint kinds must differ"
    );
    read_manifest(base_dir)?;
    let mut jobs = snapshot_jobs(first);
    jobs.extend(snapshot_jobs(second));
    write_jobs(base_dir, jobs)
}

fn write_jobs(base_dir: &Path, mut jobs: Vec<SavedJob>) -> Result<()> {
    // Stable ordering avoids rewriting the same content merely because the
    // DLC tab temporarily swaps the active view.
    jobs.sort_by_key(|job| job.kind == BatchKind::Dlc);
    let file = manifest_file(base_dir);
    if jobs.is_empty() {
        if let Err(error) = fs::remove_file(&file) {
            anyhow::ensure!(
                error.kind() == std::io::ErrorKind::NotFound,
                "일괄 업데이트 기록 정리 실패: {error}"
            );
        }
        return Ok(());
    }
    anyhow::ensure!(
        jobs.len() <= MAX_JOBS,
        "저장할 일괄 업데이트 작업 수 한도 초과"
    );
    for job in &jobs {
        validate_job_identity(job)?;
        anyhow::ensure!(
            valid_download_location(base_dir, &job.download_folder, &job.download_file),
            "저장할 일괄 다운로드 경로가 안전하지 않습니다"
        );
    }
    let bytes = serde_json::to_vec_pretty(&Manifest {
        version: if jobs.iter().any(|job| job.kind == BatchKind::Update)
            && jobs.iter().any(|job| job.kind == BatchKind::Dlc)
        {
            SCHEMA_VERSION
        } else {
            1
        },
        jobs,
    })?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_MANIFEST_BYTES,
        "일괄 업데이트 기록이 너무 큽니다"
    );
    if let Ok(existing) = fs::File::open(&file) {
        let mut old = Vec::new();
        if existing
            .take(MAX_MANIFEST_BYTES + 1)
            .read_to_end(&mut old)
            .is_ok()
            && old == bytes
        {
            return Ok(());
        }
    }
    let mut staged = tempfile::Builder::new()
        .prefix(".nsl-batch-")
        .suffix(".json.tmp")
        .tempfile_in(base_dir)?;
    staged.write_all(&bytes)?;
    staged.as_file_mut().sync_all()?;
    staged.persist(&file).map_err(|error| {
        anyhow::anyhow!(
            "일괄 업데이트 기록을 안전하게 저장하지 못했습니다: {}",
            error.error
        )
    })?;
    Ok(())
}

fn read_manifest(base_dir: &Path) -> Result<Option<Manifest>> {
    let path = manifest_file(base_dir);
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    anyhow::ensure!(
        metadata.is_file() && metadata.len() <= MAX_MANIFEST_BYTES,
        "일괄 작업 기록 크기가 안전 한도를 초과했습니다"
    );
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_MANIFEST_BYTES,
        "일괄 작업 기록 읽기 한도 초과"
    );
    let manifest: Manifest = serde_json::from_slice(&bytes)
        .context("일괄 업데이트 작업 기록 형식이 올바르지 않습니다")?;
    anyhow::ensure!(
        matches!(manifest.version, 1 | SCHEMA_VERSION),
        "지원하지 않는 일괄 업데이트 기록 버전"
    );
    anyhow::ensure!(
        manifest.jobs.len() <= MAX_JOBS,
        "일괄 업데이트 작업 기록 수가 너무 많습니다"
    );
    if manifest.version == 1 {
        if let Some(first) = manifest.jobs.first() {
            anyhow::ensure!(
                manifest.jobs.iter().all(|job| job.kind == first.kind),
                "버전 1 작업 기록에 업데이트와 DLC가 섞여 있습니다"
            );
        }
    }
    for job in &manifest.jobs {
        validate_job_identity(job)?;
        anyhow::ensure!(
            valid_download_location(base_dir, &job.download_folder, &job.download_file),
            "안전하지 않은 일괄 업데이트 다운로드 경로"
        );
    }
    Ok(Some(manifest))
}

pub(crate) fn load_all(base_dir: &Path) -> Result<(Option<UpdateBatch>, Option<UpdateBatch>)> {
    let Some(manifest) = read_manifest(base_dir)? else {
        return Ok((None, None));
    };
    let (updates, dlcs): (Vec<_>, Vec<_>) = manifest
        .jobs
        .into_iter()
        .partition(|job| job.kind == BatchKind::Update);
    Ok((
        restore_batch(BatchKind::Update, updates),
        restore_batch(BatchKind::Dlc, dlcs),
    ))
}

pub(crate) fn restored_publication_paths(
    first: Option<&UpdateBatch>,
    second: Option<&UpdateBatch>,
) -> std::collections::HashSet<PathBuf> {
    let rows = first
        .into_iter()
        .chain(second)
        .flat_map(|batch| &batch.rows);
    let mut published = std::collections::HashSet::new();
    for row in rows {
        let Some(job) = &row.job else {
            continue;
        };
        let UpdateBatchJobStatus::Merged(path) = &job.status else {
            continue;
        };
        let exact = if let Some(id) = &row.dlc_id {
            crate::update_merge::expected_dlc_output(
                &row.original_path,
                &row.title_id,
                id,
                job.expected_version,
            )
        } else {
            crate::update_merge::expected_update_output(
                &row.original_path,
                &row.title_id,
                job.expected_version,
            )
        };
        // A shared group result must have at least one completed anchor row
        // that actually references its own deterministic publication path.
        // A different row's merely expected path is not a publication proof.
        if exact.as_ref().is_ok_and(|exact| exact == path) {
            published.insert(path.clone());
        }
    }
    published
}

#[cfg(test)]
pub(crate) fn load(base_dir: &Path) -> Result<Option<UpdateBatch>> {
    let (updates, dlcs) = load_all(base_dir)?;
    anyhow::ensure!(
        updates.is_none() || dlcs.is_none(),
        "use load_all for mixed batches"
    );
    Ok(updates.or(dlcs))
}

fn restore_batch(kind: BatchKind, jobs: Vec<SavedJob>) -> Option<UpdateBatch> {
    if jobs.is_empty() {
        return None;
    }
    let mut rows = Vec::with_capacity(jobs.len());
    for saved in jobs {
        let retry_legacy_handoff = saved.transfer_finished
            && saved.download_file.is_file()
            && matches!(&saved.status, UpdateBatchJobStatus::Failed(error) if error == "업데이트 CNMT를 읽을 수 없어 병합을 중단합니다" || error.contains("(os error 32)") || error.contains("(os error 33)"));
        let status =
            if matches!(saved.status, UpdateBatchJobStatus::Verifying) || retry_legacy_handoff {
                // The worker did not survive exit. A recorded completed transfer
                // is safe to verify/merge again; a partial transfer must wait for
                // the restored librqbit session to report actual completion.
                UpdateBatchJobStatus::Queued
            } else {
                saved.status
            };
        let job = UpdateBatchJob {
            key: saved.engine_key,
            directory: saved.download_folder,
            output: saved.download_file,
            expected_version: saved.expected_version,
            expected_file_size: saved.expected_file_size,
            original_size: saved.original_size,
            transfer_finished: saved.transfer_finished,
            download_dismissed: saved.download_dismissed,
            download_modified: saved.download_modified,
            recovering_since: Some(std::time::Instant::now()),
            status,
            verifying: None,
            merge_control: None,
        };
        rows.push(UpdateBatchRow {
            library_id: saved.library_id,
            merge_permitted: false,
            title_id: saved.title_id,
            dlc_id: saved.dlc_id,
            name: saved.name,
            installed_version: saved.installed_version,
            latest_version: saved.latest_version,
            original_path: saved.original_path,
            original_type: saved.original_type,
            candidates: Vec::new(),
            next_candidate: 0,
            found: None,
            checked: false,
            failure: None,
            job: Some(job),
        });
    }
    let count = rows.len();
    Some(UpdateBatch {
        kind,
        rows,
        running: false,
        cursor: count,
        active: None,
        parallel_active: Vec::new(),
        retry_rows: std::collections::VecDeque::new(),
        confirm_queue: false,
        preview_cache: Default::default(),
        failed_previews: std::collections::HashMap::new(),
        preview_cache_bytes: 0,
        pending_catalog_hints: Default::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update_batch::UpdateBatchJobStatus;

    fn example_batch(root: &Path) -> UpdateBatch {
        let folder = root.join("downloads").join("batch-safe-123");
        UpdateBatch {
            kind: BatchKind::Update,
            rows: vec![UpdateBatchRow {
                library_id: 42,
                merge_permitted: true,
                title_id: "0100D2C0115B6000".into(),
                dlc_id: None,
                name: "Game".into(),
                installed_version: 65536,
                latest_version: 196608,
                original_path: root.join("original.nsz"),
                original_type: "nsz".into(),
                candidates: vec![],
                next_candidate: 0,
                found: None,
                checked: false,
                failure: None,
                job: Some(UpdateBatchJob {
                    key: "t14".into(),
                    directory: folder.clone(),
                    output: folder.join("nested/update.nsz"),
                    expected_version: 196608,
                    expected_file_size: 8192,
                    original_size: 900,
                    transfer_finished: true,
                    download_dismissed: false,
                    download_modified: None,
                    recovering_since: None,
                    status: UpdateBatchJobStatus::Verifying,
                    verifying: None,
                    merge_control: None,
                }),
            }],
            running: false,
            cursor: 1,
            active: None,
            parallel_active: Vec::new(),
            retry_rows: std::collections::VecDeque::new(),
            confirm_queue: false,
            preview_cache: Default::default(),
            failed_previews: std::collections::HashMap::new(),
            preview_cache_bytes: 0,
            pending_catalog_hints: Default::default(),
        }
    }

    #[test]
    fn stage50_mixed_journal_preserves_other_kind_and_legacy_v1() {
        let dir = tempfile::tempdir().unwrap();
        let mut update = example_batch(dir.path());
        let mut dlc = example_batch(dir.path());
        dlc.kind = BatchKind::Dlc;
        dlc.rows[0].dlc_id = Some("0100D2C0115B7001".into());
        dlc.rows[0].job.as_mut().unwrap().expected_version = 0;
        dlc.rows[0].job.as_mut().unwrap().key = "t15".into();
        save(dir.path(), &update).unwrap();
        assert_eq!(read_manifest(dir.path()).unwrap().unwrap().version, 1);
        save(dir.path(), &dlc).unwrap();
        assert_eq!(read_manifest(dir.path()).unwrap().unwrap().version, 2);
        let (u, d) = load_all(dir.path()).unwrap();
        assert_eq!(u.unwrap().rows[0].job.as_ref().unwrap().key, "t14");
        assert_eq!(d.unwrap().rows[0].job.as_ref().unwrap().key, "t15");
        update.rows.clear();
        save(dir.path(), &update).unwrap();
        let (u, d) = load_all(dir.path()).unwrap();
        assert!(u.is_none());
        assert_eq!(d.unwrap().rows.len(), 1);
        assert_eq!(read_manifest(dir.path()).unwrap().unwrap().version, 1);
    }

    #[test]
    fn journal_round_trip_restores_metadata_without_resuming_stale_worker() {
        let dir = tempfile::tempdir().unwrap();
        let mut example = example_batch(dir.path());
        let control = std::sync::Arc::new(crate::update_merge::MergeControl::default());
        control.request_cancel();
        example.rows[0].job.as_mut().unwrap().merge_control = Some(control);
        save(dir.path(), &example).unwrap();
        let recovered = load(dir.path()).unwrap().unwrap();
        let row = &recovered.rows[0];
        let job = row.job.as_ref().unwrap();
        assert_eq!(job.key, "t14");
        assert_eq!(job.expected_version, 196608);
        assert!(job.transfer_finished);
        assert_eq!(job.status, UpdateBatchJobStatus::Queued);
        assert!(
            job.merge_control.is_none(),
            "stale cancellation must not survive restart"
        );
        assert!(job.recovering_since.is_some());
        assert!(job.output.ends_with("nested/update.nsz"));
        assert!(!recovered.running);
    }

    #[test]
    fn stage44_intermediate_patch_is_valid_when_newer_than_installed() {
        let dir = tempfile::tempdir().unwrap();
        let mut batch = example_batch(dir.path());
        batch.rows[0].latest_version = 262_144;
        batch.rows[0].job.as_mut().unwrap().expected_version = 196_608;
        save(dir.path(), &batch).unwrap();
        let recovered = load(dir.path()).unwrap().unwrap();
        assert_eq!(recovered.rows[0].latest_version, 262_144);
        assert_eq!(
            recovered.rows[0].job.as_ref().unwrap().expected_version,
            196_608
        );
    }

    #[test]
    fn dlc_journal_preserves_id_and_zero_version_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let mut batch = example_batch(dir.path());
        batch.kind = BatchKind::Dlc;
        batch.rows[0].dlc_id = Some("0100D2C0115B7001".into());
        batch.rows[0].job.as_mut().unwrap().expected_version = 0;
        save(dir.path(), &batch).unwrap();
        let restored = load(dir.path()).unwrap().unwrap();
        assert_eq!(restored.kind, BatchKind::Dlc);
        assert_eq!(restored.rows[0].dlc_id.as_deref(), Some("0100D2C0115B7001"));
        assert_eq!(restored.rows[0].job.as_ref().unwrap().expected_version, 0);
        assert_eq!(
            restored.rows[0].job.as_ref().unwrap().status,
            UpdateBatchJobStatus::Queued
        );
        assert!(restored.rows[0]
            .job
            .as_ref()
            .unwrap()
            .merge_control
            .is_none());
        let mut corrupt: serde_json::Value =
            serde_json::from_slice(&fs::read(manifest_file(dir.path())).unwrap()).unwrap();
        corrupt["jobs"][0]["dlc_id"] = serde_json::json!("0100D2C0115B7002BAD");
        fs::write(
            manifest_file(dir.path()),
            serde_json::to_vec(&corrupt).unwrap(),
        )
        .unwrap();
        assert!(load(dir.path()).is_err());
    }

    #[test]
    fn journal_rejects_path_traversal_and_preserves_previous_version() {
        let dir = tempfile::tempdir().unwrap();
        let mut example = example_batch(dir.path());
        save(dir.path(), &example).unwrap();
        let previous = fs::read(manifest_file(dir.path())).unwrap();
        example.rows[0].job.as_mut().unwrap().output = dir.path().join("other/place.nsp");
        assert!(save(dir.path(), &example).is_err());
        assert_eq!(fs::read(manifest_file(dir.path())).unwrap(), previous);
        let mut value: serde_json::Value = serde_json::from_slice(&previous).unwrap();
        value["jobs"][0]["download_file"] = serde_json::json!("C:\\Other\\malicious.nsp");
        fs::write(
            manifest_file(dir.path()),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
        assert!(load(dir.path()).is_err());
    }

    #[test]
    fn stage25_corrupt_batch_identity_and_lengths_fail_closed_without_original_loss() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("original.nsz");
        std::fs::write(&source, b"stage25 untouched original").unwrap();
        let example = example_batch(dir.path());
        save(dir.path(), &example).unwrap();
        let trusted_bytes = fs::read(manifest_file(dir.path())).unwrap();
        let baseline: serde_json::Value = serde_json::from_slice(&trusted_bytes).unwrap();
        let corrupt = [
            ("title_id", serde_json::json!("0100D2C0115B6800")),
            ("title_id", serde_json::json!("0100D2C0115B7001")),
            ("expected_version", serde_json::json!(65536)),
            ("expected_version", serde_json::json!(0)),
            ("expected_file_size", serde_json::json!(0)),
            ("original_size", serde_json::json!(0)),
            ("engine_key", serde_json::json!("")),
            ("dlc_id", serde_json::json!("0100D2C0115B7001")),
        ];
        for (field, value) in corrupt {
            let mut entry = baseline.clone();
            entry["jobs"][0][field] = value;
            let payload = serde_json::to_vec(&entry).unwrap();
            fs::write(manifest_file(dir.path()), &payload).unwrap();
            let error = load(dir.path())
                .err()
                .expect("corrupted batch journal must not be restored");
            assert!(!error.to_string().is_empty());
            assert_eq!(fs::read(manifest_file(dir.path())).unwrap(), payload);
            assert_eq!(fs::read(&source).unwrap(), b"stage25 untouched original");
        }
        fs::write(manifest_file(dir.path()), &trusted_bytes).unwrap();
        assert!(load(dir.path()).unwrap().is_some());
        let mut invalid_save = example_batch(dir.path());
        invalid_save.rows[0]
            .job
            .as_mut()
            .unwrap()
            .expected_file_size = 0;
        assert!(save(dir.path(), &invalid_save).is_err());
        assert_eq!(fs::read(manifest_file(dir.path())).unwrap(), trusted_bytes);
        assert_eq!(fs::read(&source).unwrap(), b"stage25 untouched original");
    }
    #[test]
    fn stage80_manifest_rejects_unrepresentable_version_without_replacing_valid_record() {
        let dir = tempfile::tempdir().unwrap();
        let mut batch = example_batch(dir.path());
        save(dir.path(), &batch).unwrap();
        let path = manifest_file(dir.path());
        let bytes = fs::read(&path).unwrap();
        let before = fs::metadata(&path).unwrap().modified().unwrap();
        save(dir.path(), &batch).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), before);
        batch.rows[0].job.as_mut().unwrap().expected_version = i64::from(u32::MAX) + 1;
        assert!(save(dir.path(), &batch).is_err());
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn stage84_local_predecessors_wait_for_update_and_reject_forged_result_paths() {
        let dir = tempfile::tempdir().unwrap();
        let mut updates = example_batch(dir.path());
        let mut dlcs = example_batch(dir.path());
        dlcs.kind = BatchKind::Dlc;
        dlcs.rows[0].dlc_id = Some("0100D2C0115B7001".into());
        dlcs.rows[0].job.as_mut().unwrap().expected_version = 0;
        let original = updates.rows[0].original_path.clone();
        let title = updates.rows[0].title_id.clone();
        let version = updates.rows[0].job.as_ref().unwrap().expected_version;
        let update = updates.rows[0].job.as_mut().unwrap();
        update.transfer_finished = true;
        update.status = UpdateBatchJobStatus::Queued;
        assert!(
            crate::app::update_batch::local_merge_predecessors(&dlcs, 0, None, Some(&updates))
                .unwrap()
                .is_none()
        );
        let exact =
            crate::update_merge::expected_update_output(&original, &title, version).unwrap();
        updates.rows[0].job.as_mut().unwrap().status = UpdateBatchJobStatus::Merged(exact.clone());
        assert_eq!(
            crate::app::update_batch::local_merge_predecessors(&dlcs, 0, None, Some(&updates))
                .unwrap(),
            Some(vec![exact])
        );
        updates.rows[0].job.as_mut().unwrap().status =
            UpdateBatchJobStatus::Merged(dir.path().join("arbitrary.nsz"));
        assert!(
            crate::app::update_batch::local_merge_predecessors(&dlcs, 0, None, Some(&updates))
                .is_err()
        );
        let exact =
            crate::update_merge::expected_dlc_output(&original, &title, "0100D2C0115B7001", 0)
                .unwrap();
        dlcs.rows[0].job.as_mut().unwrap().status = UpdateBatchJobStatus::Merged(exact.clone());
        assert_eq!(
            crate::app::update_batch::local_merge_predecessors(&updates, 0, None, Some(&dlcs))
                .unwrap(),
            Some(vec![exact])
        );
    }
    #[test]
    fn stage126_same_game_cross_kind_local_target_is_not_an_exclusive_lock() {
        use crate::app::update_batch::{local_merge_predecessors, local_target_conflict};
        let dir = tempfile::tempdir().unwrap();
        let mut updates = example_batch(dir.path());
        let mut dlcs = example_batch(dir.path());
        dlcs.kind = BatchKind::Dlc;
        dlcs.rows[0].dlc_id = Some("0100D2C0115B7001".into());
        dlcs.rows[0].job.as_mut().unwrap().expected_version = 0;
        updates.rows[0].job.as_mut().unwrap().status = UpdateBatchJobStatus::Queued;
        assert!(!local_target_conflict(&dlcs.rows[0], &updates.rows[0]));
        assert!(!local_target_conflict(&updates.rows[0], &dlcs.rows[0]));
        let original = dlcs.rows[0].original_path.clone();
        dlcs.rows[0].original_path = dir.path().join("different-copy.nsz");
        assert!(local_target_conflict(&dlcs.rows[0], &updates.rows[0]));
        let exact = crate::update_merge::expected_update_output(
            &original,
            &updates.rows[0].title_id,
            updates.rows[0].job.as_ref().unwrap().expected_version,
        )
        .unwrap();
        updates.rows[0].job.as_mut().unwrap().status = UpdateBatchJobStatus::Merged(exact.clone());
        dlcs.rows[0].original_path = exact;
        assert!(!local_target_conflict(&dlcs.rows[0], &updates.rows[0]));
        assert_eq!(
            local_merge_predecessors(&dlcs, 0, None, Some(&updates)).unwrap(),
            Some(Vec::new()),
            "the current source already is the predecessor; worker must validate its contents"
        );
    }
    #[test]
    fn stage135_shared_completion_checkpoint_is_atomic_and_order_independent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut updates = example_batch(dir.path());
        let mut dlcs = example_batch(dir.path());
        dlcs.kind = BatchKind::Dlc;
        dlcs.rows[0].dlc_id = Some("0100D2C0115B7001".into());
        dlcs.rows[0].job.as_mut().unwrap().expected_version = 0;
        let update = updates.rows[0].job.as_mut().unwrap();
        update.transfer_finished = true;
        update.status = UpdateBatchJobStatus::Queued;
        let dlc = dlcs.rows[0].job.as_mut().unwrap();
        dlc.transfer_finished = true;
        dlc.status = UpdateBatchJobStatus::Queued;
        // Both completion records may reference a shared existing session.
        // No transport admission or remote metadata resolution is performed.
        dlc.key = update.key.clone();
        dlc.directory = update.directory.clone();
        dlc.output = dlc.directory.join("other-local-payload.nsp");
        save_pair(dir.path(), &updates, &dlcs)?;
        let path = manifest_file(dir.path());
        let first = fs::read(&path)?;
        save_pair(dir.path(), &dlcs, &updates)?;
        assert_eq!(
            fs::read(&path)?,
            first,
            "tab swaps must not rewrite the journal"
        );
        let (u, d) = load_all(dir.path())?;
        let u = u.unwrap();
        let d = d.unwrap();
        assert!(u.rows[0].job.as_ref().unwrap().transfer_finished);
        assert!(d.rows[0].job.as_ref().unwrap().transfer_finished);
        assert_eq!(
            u.rows[0].job.as_ref().unwrap().key,
            d.rows[0].job.as_ref().unwrap().key
        );
        fs::write(&path, b"corrupt checkpoint")?;
        assert!(save_pair(dir.path(), &updates, &dlcs).is_err());
        assert_eq!(fs::read(&path)?, b"corrupt checkpoint");
        Ok(())
    }

    #[test]
    fn stage134_replay_only_exact_published_sibling_paths() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut updates = example_batch(dir.path());
        let mut dlcs = example_batch(dir.path());
        dlcs.kind = BatchKind::Dlc;
        dlcs.rows[0].dlc_id = Some("0100D2C0115B7001".into());
        dlcs.rows[0].job.as_mut().unwrap().expected_version = 0;
        let row = &updates.rows[0];
        let exact = crate::update_merge::expected_update_output(
            &row.original_path,
            &row.title_id,
            row.job.as_ref().unwrap().expected_version,
        )?;
        updates.rows[0].job.as_mut().unwrap().status = UpdateBatchJobStatus::Merged(exact.clone());
        dlcs.rows[0].job.as_mut().unwrap().status =
            UpdateBatchJobStatus::Merged(dir.path().join("user-original.nsz"));
        assert_eq!(
            restored_publication_paths(Some(&updates), Some(&dlcs)),
            std::collections::HashSet::from([exact])
        );
        Ok(())
    }

    #[test]
    fn stage136_later_completed_dlc_is_a_predecessor_for_earlier_failed_retry() -> Result<()> {
        use crate::app::update_batch::local_merge_predecessors;
        let dir = tempfile::tempdir()?;
        let mut dlcs = example_batch(dir.path());
        dlcs.kind = BatchKind::Dlc;
        dlcs.rows[0].dlc_id = Some("0100D2C0115B7001".into());
        dlcs.rows[0].job.as_mut().unwrap().expected_version = 0;
        dlcs.rows[0].job.as_mut().unwrap().status =
            UpdateBatchJobStatus::Failed("missing local input".into());
        let mut other = example_batch(dir.path());
        let mut row = other.rows.remove(0);
        row.dlc_id = Some("0100D2C0115B7002".into());
        row.job.as_mut().unwrap().expected_version = 0;
        let exact = crate::update_merge::expected_dlc_output(
            &row.original_path,
            &row.title_id,
            row.dlc_id.as_deref().unwrap(),
            0,
        )?;
        row.job.as_mut().unwrap().status = UpdateBatchJobStatus::Merged(exact.clone());
        dlcs.rows.push(row);
        assert_eq!(
            local_merge_predecessors(&dlcs, 0, None, None)?,
            Some(vec![exact])
        );
        assert_eq!(
            local_merge_predecessors(&dlcs, 1, None, None)?,
            Some(Vec::new())
        );
        Ok(())
    }
}
