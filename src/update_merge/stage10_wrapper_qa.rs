//! Opt-in production-wrapper QA using *actual* isolated Switch content and an
//! unsigned synthetic gamecard. Not a retail XCI or Eden boot qualification.
use super::*;
use nsrp_core::formats::{hfs0, pfs0::Pfs0Index};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom, Write};
use std::time::Instant;

fn digest_file(path: &Path) -> Result<[u8; 32]> {
    let mut source = File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let bytes = source.read(&mut buffer)?;
        if bytes == 0 {
            break;
        }
        digest.update(&buffer[..bytes]);
    }
    Ok(digest.finalize().into())
}

fn synthetic_gamecard_with_original_cnmts(
    decoded_base: &Path,
    gamecard: &Path,
    cancel: &AtomicBool,
) -> Result<()> {
    let index = Pfs0Index::parse(decoded_base)?;
    let names = index
        .entries
        .iter()
        .map(|entry| entry.name.clone())
        .collect::<Vec<_>>();
    anyhow::ensure!(names.iter().any(|name| name.ends_with(".cnmt.nca")));
    let mut out = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(gamecard)?;
    let mut head = [0u8; 0x400];
    head[0x100..0x104].copy_from_slice(b"HEAD");
    head[0x130..0x138].copy_from_slice(&0x400u64.to_le_bytes());
    out.write_all(&head)?;
    let mut buf = vec![0u8; 2 * 1024 * 1024];
    hfs0::build_to_stream(
        &["secure".into(), "normal".into()],
        &mut out,
        0x200,
        0x200,
        cancel,
        |partition, root| {
            if partition == 0 {
                hfs0::build_to_stream(&names, root, 0x200, 0x200, cancel, |position, target| {
                    let entry = &index.entries[position];
                    let at = index
                        .data_start
                        .checked_add(entry.offset)
                        .context("NSP offset overflow")?;
                    let mut input = File::open(decoded_base)?;
                    input.seek(SeekFrom::Start(at))?;
                    let mut remaining = entry.size;
                    while remaining > 0 {
                        anyhow::ensure!(
                            !cancel.load(std::sync::atomic::Ordering::Relaxed),
                            "QA gamecard builder cancelled"
                        );
                        let take = remaining.min(buf.len() as u64) as usize;
                        input.read_exact(&mut buf[..take])?;
                        target.write_all(&buf[..take])?;
                        remaining -= take as u64;
                    }
                    Ok(())
                })?;
            } else {
                root.write_all(&[0x77u8; 0x400])?;
            }
            Ok(())
        },
    )?;
    out.sync_all()?;
    Ok(())
}

#[test]
#[ignore = "requires NSL_QA_ROOT, NSL_QA_BASE (.nsz), NSL_QA_PATCH (.nsp), and read-only prod.keys"]
fn isolated_native_xci_update_wrapper_end_to_end() -> Result<()> {
    let root = std::fs::canonicalize(std::env::var("NSL_QA_ROOT")?)?;
    let base = std::fs::canonicalize(std::env::var("NSL_QA_BASE")?)?;
    let patch = std::fs::canonicalize(std::env::var("NSL_QA_PATCH")?)?;
    anyhow::ensure!(base.starts_with(&root) && patch.starts_with(&root));
    anyhow::ensure!(base
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("nsz")));
    anyhow::ensure!(patch
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("nsp")));
    anyhow::ensure!(std::fs::metadata(&base)?.len() < (1u64 << 30));
    anyhow::ensure!(std::fs::metadata(&patch)?.len() < (1u64 << 30));
    anyhow::ensure!(fs2::available_space(&root)? >= 5 * (1u64 << 30));
    anyhow::ensure!(fs2::available_space(std::env::temp_dir())? >= 5 * (1u64 << 30));
    let private = tempfile::Builder::new()
        .prefix("stage10-wrapper-xci-")
        .tempdir_in(&root)?;
    let decoded = private.path().join("decoded_qa_base.nsp");
    let cancel = AtomicBool::new(false);
    compress::decompress_nsz(&base, &decoded, &cancel, &mut |_| {}, &mut |_| {})?;
    let original = private.path().join("unsigned_original.xci");
    synthetic_gamecard_with_original_cnmts(&decoded, &original, &cancel)?;
    let original_sha = digest_file(&original)?;
    let prod_keys = scanner::prod_keys().context("read-only prod.keys unavailable")?;
    let disabled_tool = private.path().join("_external_tool_disabled.exe");
    let (_, original_cnmts, _) = cnmt::discover_game_metadata(
        &original,
        &private.path().join("source_meta"),
        &disabled_tool,
        &prod_keys,
        &cancel,
    )?;
    anyhow::ensure!(original_cnmts
        .iter()
        .any(|c| c.meta_type == ContentMetaType::Base));
    let start = Instant::now();
    let published = merge_verified_package(&original, &patch, "0100F7301AAB6000", 65536)?;
    let elapsed = start.elapsed().as_secs_f64();
    anyhow::ensure!(published.is_file() && published.parent() == Some(private.path()));
    let (_, result_cnmts, _) = cnmt::discover_game_metadata(
        &published,
        &private.path().join("output_meta"),
        &disabled_tool,
        &prod_keys,
        &cancel,
    )?;
    validate_selected_cnmts(&result_cnmts, "0100F7301AAB6000", 65536)?;
    let leaves = hfs0::collect_leaf_entries(&published, false)?;
    anyhow::ensure!(
        leaves
            .iter()
            .filter(|(name, _, _)| name.ends_with(".nca"))
            .count()
            >= 2
    );
    let published_sha = digest_file(&published)?;
    anyhow::ensure!(
        merge_verified_package(&original, &patch, "0100F7301AAB6000", 65536).is_err(),
        "duplicate publication must reject a preexisting result"
    );
    anyhow::ensure!(published_sha == digest_file(&published)?);
    anyhow::ensure!(original_sha == digest_file(&original)?);
    println!(
        "STAGE10_NSL_XCI_WRAPPER_REAL_CONTENT_PASS output_bytes={} nca_ticket_entries={} merge_seconds={elapsed:.3}",
        std::fs::metadata(&published)?.len(),
        leaves.len()
    );
    Ok(())
}

/// Cover the production XCZ branch with real content and an unsigned source
/// gamecard. This is not a Nintendo-signed retail loader test.
#[test]
#[ignore = "requires NSL_QA_ROOT, NSL_QA_BASE (.nsz), NSL_QA_PATCH (.nsp), and read-only prod.keys"]
fn isolated_native_xcz_update_wrapper_end_to_end() -> Result<()> {
    let root = std::fs::canonicalize(std::env::var("NSL_QA_ROOT")?)?;
    let base = std::fs::canonicalize(std::env::var("NSL_QA_BASE")?)?;
    let patch = std::fs::canonicalize(std::env::var("NSL_QA_PATCH")?)?;
    anyhow::ensure!(base.starts_with(&root) && patch.starts_with(&root));
    anyhow::ensure!(base
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("nsz")));
    anyhow::ensure!(patch
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("nsp")));
    anyhow::ensure!(std::fs::metadata(&base)?.len() < (1u64 << 30));
    anyhow::ensure!(std::fs::metadata(&patch)?.len() < (1u64 << 30));
    anyhow::ensure!(fs2::available_space(&root)? >= 5 * (1u64 << 30));
    anyhow::ensure!(fs2::available_space(std::env::temp_dir())? >= 5 * (1u64 << 30));

    let private = tempfile::Builder::new()
        .prefix("stage10-wrapper-xcz-")
        .tempdir_in(&root)?;
    let cancel = AtomicBool::new(false);
    let decoded_base = private.path().join("decoded_base.nsp");
    compress::decompress_nsz(&base, &decoded_base, &cancel, &mut |_| {}, &mut |_| {})?;
    let unsigned_xci = private.path().join("unsigned_original.xci");
    synthetic_gamecard_with_original_cnmts(&decoded_base, &unsigned_xci, &cancel)?;
    let prod_keys = scanner::prod_keys().context("read-only prod.keys unavailable")?;
    let mut keys = KeySet::load_with_local_title_keys(&prod_keys)?;
    let original = private.path().join("unsigned_original.xcz");
    let compression = compression_options();
    let compressed = xcz::compress_xci(
        &unsigned_xci,
        &original,
        &mut keys,
        &XczOptions {
            level: compression.level,
            threads: compression.threads,
            block_mode: compression.block_mode,
            long_mode: compression.long_mode,
        },
        &cancel,
        &mut |_| {},
        &mut |_| {},
    )?;
    anyhow::ensure!(
        compressed.ncz_count > 0,
        "XCZ fixture contains no compressed NCAs"
    );
    let original_sha = digest_file(&original)?;

    let started = Instant::now();
    let published = merge_verified_package(&original, &patch, "0100F7301AAB6000", 65536)?;
    let elapsed = started.elapsed().as_secs_f64();
    anyhow::ensure!(published.is_file() && published.parent() == Some(private.path()));
    anyhow::ensure!(published
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("xcz")));
    let disabled_tool = private.path().join("_external_tool_disabled.exe");
    let (_, output_cnmts, _) = cnmt::discover_game_metadata(
        &published,
        &private.path().join("output_meta"),
        &disabled_tool,
        &prod_keys,
        &cancel,
    )?;
    validate_selected_cnmts(&output_cnmts, "0100F7301AAB6000", 65536)?;
    let compressed_leaves = hfs0::collect_leaf_entries(&published, false)?;
    anyhow::ensure!(
        compressed_leaves
            .iter()
            .any(|(name, _, _)| name.ends_with(".ncz")),
        "published XCZ contains no compressed NCA"
    );

    let restored_xci = private.path().join("restored_merged.xci");
    let restored =
        xcz::decompress_xcz(&published, &restored_xci, &cancel, &mut |_| {}, &mut |_| {})?;
    anyhow::ensure!(restored.ncz_count > 0);
    let (_, restored_cnmts, _) = cnmt::discover_game_metadata(
        &restored_xci,
        &private.path().join("restored_meta"),
        &disabled_tool,
        &prod_keys,
        &cancel,
    )?;
    validate_selected_cnmts(&restored_cnmts, "0100F7301AAB6000", 65536)?;
    let published_sha = digest_file(&published)?;
    anyhow::ensure!(
        merge_verified_package(&original, &patch, "0100F7301AAB6000", 65536).is_err(),
        "duplicate XCZ publication must reject a preexisting result"
    );
    anyhow::ensure!(
        merge_or_recover_existing(&original, &patch, "0100F7301AAB6000", 65536)? == published
    );
    anyhow::ensure!(published_sha == digest_file(&published)?);
    anyhow::ensure!(original_sha == digest_file(&original)?);
    println!(
        "STAGE10_NSL_XCZ_WRAPPER_REAL_CONTENT_PASS output_bytes={} compressed_entries={} merge_seconds={elapsed:.3}",
        std::fs::metadata(&published)?.len(),
        compressed_leaves.iter().filter(|(name, _, _)| name.ends_with(".ncz")).count()
    );
    Ok(())
}

/// Stage 11: request cancellation during real CNMT/NCA selection rather
/// than before the worker starts. All outputs are RAII-cleaned QA fixtures.
#[test]
#[ignore = "requires NSL_QA_ROOT, NSL_QA_BASE (.nsz), NSL_QA_PATCH (.nsp), and read-only prod.keys"]
fn isolated_native_xci_update_cancel_during_merge() -> Result<()> {
    let root = std::fs::canonicalize(std::env::var("NSL_QA_ROOT")?)?;
    let base = std::fs::canonicalize(std::env::var("NSL_QA_BASE")?)?;
    let patch = std::fs::canonicalize(std::env::var("NSL_QA_PATCH")?)?;
    anyhow::ensure!(base.starts_with(&root) && patch.starts_with(&root));
    anyhow::ensure!(base
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("nsz")));
    anyhow::ensure!(patch
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("nsp")));
    anyhow::ensure!(std::fs::metadata(&base)?.len() < (1u64 << 30));
    anyhow::ensure!(std::fs::metadata(&patch)?.len() < (1u64 << 30));
    anyhow::ensure!(fs2::available_space(&root)? >= 5 * (1u64 << 30));
    let private = tempfile::Builder::new()
        .prefix("stage11-cancel-xci-")
        .tempdir_in(&root)?;
    let cancel = AtomicBool::new(false);
    let decoded = private.path().join("decoded_base.nsp");
    compress::decompress_nsz(&base, &decoded, &cancel, &mut |_| {}, &mut |_| {})?;
    let original = private.path().join("unsigned_original.xci");
    synthetic_gamecard_with_original_cnmts(&decoded, &original, &cancel)?;
    let source_hash = digest_file(&original)?;
    let patch_hash = digest_file(&patch)?;
    let result_path = output_for_game(&original, "0100F7301AAB6000", 65536)?.0;
    let source_for_check = original.clone();
    let patch_for_check = patch.clone();
    let control = std::sync::Arc::new(MergeControl::default());
    let worker_control = std::sync::Arc::clone(&control);
    let worker = std::thread::spawn(move || {
        merge_verified_package_controlled(
            &original,
            &patch,
            "0100F7301AAB6000",
            65536,
            &worker_control,
        )
    });
    let deadline = Instant::now() + std::time::Duration::from_secs(90);
    let mut reached = false;
    while Instant::now() < deadline && !worker.is_finished() {
        if control.progress.snapshot().label == "XCI 콘텐츠 선택·병합" {
            reached = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    control.request_cancel();
    let outcome = worker
        .join()
        .map_err(|_| anyhow::anyhow!("Stage 11 worker panicked"))?;
    anyhow::ensure!(reached, "merge did not enter cancellable selection stage");
    anyhow::ensure!(outcome.is_err(), "cancelled merge unexpectedly succeeded");
    anyhow::ensure!(!result_path.exists(), "cancelled merge published an output");
    anyhow::ensure!(source_hash == digest_file(&source_for_check)?);
    anyhow::ensure!(patch_hash == digest_file(&patch_for_check)?);
    println!("STAGE11_REAL_XCI_CANCEL_DURING_SELECTION_PASS no_output=true inputs_unchanged=true");
    Ok(())
}

/// The same three valid local patch inputs through each native output
/// format. Only disposable copies supplied by the QA harness are read.
#[test]
#[ignore = "requires private local mixed package copies and read-only prod.keys"]
fn stage183_185_real_multi_input_native_formats() -> Result<()> {
    let root = fs::canonicalize(std::env::var("NSL_MIXED_QA_ROOT")?)?;
    let get_path = |key: &str| -> Result<PathBuf> {
        let p = fs::canonicalize(std::env::var(key)?)?;
        anyhow::ensure!(p.starts_with(&root) && p.is_file());
        Ok(p)
    };
    let base = get_path("NSL_MIXED_QA_BASE")?;
    let base_id = std::env::var("NSL_MIXED_QA_ID")?;
    let patches = [
        LocalPatchInput {
            path: get_path("NSL_MIXED_QA_PATCH")?,
            dlc_id: None,
            version: std::env::var("NSL_MIXED_QA_VERSION")?.parse()?,
        },
        LocalPatchInput {
            path: get_path("NSL_MIXED_QA_DLC")?,
            dlc_id: Some(std::env::var("NSL_MIXED_QA_DLC_ID")?),
            version: std::env::var("NSL_MIXED_QA_DLC_VERSION")?.parse()?,
        },
        LocalPatchInput {
            path: get_path("NSL_MIXED_QA_DLC2")?,
            dlc_id: Some(std::env::var("NSL_MIXED_QA_DLC2_ID")?),
            version: std::env::var("NSL_MIXED_QA_DLC2_VERSION")?.parse()?,
        },
    ];
    let required = patches
        .iter()
        .map(|p| (base_id.clone(), p.dlc_id.clone(), p.version))
        .collect::<Vec<_>>();
    let private = tempfile::Builder::new()
        .prefix("stage183-185-formats-")
        .tempdir_in(&root)?;
    let cancel = AtomicBool::new(false);
    let decoded = private.path().join("base.nsp");
    compress::decompress_nsz(&base, &decoded, &cancel, &mut |_| {}, &mut |_| {})?;
    let keys_path = scanner::prod_keys().context("prod.keys unavailable")?;
    let mut keys = KeySet::load_with_local_title_keys(&keys_path)?;
    let card = private.path().join("base.xci");
    synthetic_gamecard_with_original_cnmts(&decoded, &card, &cancel)?;
    let compressed = private.path().join("base.xcz");
    let opts = compression_options();
    let stats = xcz::compress_xci(
        &card,
        &compressed,
        &mut keys,
        &XczOptions {
            level: opts.level,
            threads: opts.threads,
            block_mode: opts.block_mode,
            long_mode: opts.long_mode,
        },
        &cancel,
        &mut |_| {},
        &mut |_| {},
    )?;
    anyhow::ensure!(stats.ncz_count > 0);
    for original in [&decoded, &card, &compressed] {
        let ext = original.extension().unwrap().to_str().unwrap();
        let old_hash = digest_file(original)?;
        let started = Instant::now();
        let output =
            merge_local_package_group(original, &base_id, &patches, &MergeControl::default())?
                .context("native group unsupported")?;
        let elapsed = started.elapsed().as_secs_f64();
        assert_eq!(output.extension(), original.extension());
        assert_eq!(
            cumulative_merge_source(
                original,
                std::slice::from_ref(&output),
                &required,
                &MergeControl::default()
            )?,
            output
        );
        let output_stamp = fs::metadata(&output)?.modified()?;
        let recovery = Instant::now();
        assert_eq!(
            merge_local_package_group(original, &base_id, &patches, &MergeControl::default())?,
            Some(output.clone())
        );
        assert_eq!(fs::metadata(&output)?.modified()?, output_stamp);
        assert_eq!(digest_file(original)?, old_hash);
        println!("STAGE183_185_LOCAL_GROUP_PASS format={ext} inputs=3 bytes={} merge_s={elapsed:.3} recovery_s={:.3}",fs::metadata(&output)?.len(),recovery.elapsed().as_secs_f64());
        fs::remove_file(output)?;
        // Only our own disposable format fixture is removed.
        fs::remove_file(original)?;
    }
    Ok(())
}
