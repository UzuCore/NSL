//! Bounded one-pass composition of already present, individually validated
//! local patches. No network discovery or transfer admission.
use super::*;

#[cfg(test)]
mod stage225_tests;

pub(crate) const MAX_LOCAL_GROUP: usize = 8;

#[derive(Debug, Clone)]
pub(crate) struct LocalPatchInput {
    pub(crate) path: PathBuf,
    pub(crate) dlc_id: Option<String>,
    pub(crate) version: i64,
}

pub(crate) fn merge_local_package_group(
    original: &Path,
    base_id: &str,
    inputs: &[LocalPatchInput],
    control: &MergeControl,
) -> Result<Option<PathBuf>> {
    let keys_path = scanner::prod_keys().context("Local group metadata keys unavailable")?;
    merge_local_package_group_with_keys(original, base_id, inputs, control, &keys_path)
}

fn merge_local_package_group_with_keys(
    original: &Path,
    base_id: &str,
    inputs: &[LocalPatchInput],
    control: &MergeControl,
    keys_path: &Path,
) -> Result<Option<PathBuf>> {
    control.ensure_running()?;
    if !(2..=MAX_LOCAL_GROUP).contains(&inputs.len()) {
        return Ok(None);
    }
    let Some(last) = inputs
        .iter()
        .filter(|p| p.dlc_id.is_some())
        .max_by_key(|p| (p.dlc_id.as_deref().unwrap().to_ascii_uppercase(), p.version))
    else {
        return Ok(None);
    };
    let (destination, output_kind) = output_for_dlc(
        original,
        base_id,
        last.dlc_id.as_deref().unwrap(),
        last.version,
    )?;
    let parent = destination
        .parent()
        .context("Missing local output parent")?;
    let original_stamp = input_stamp(original)?;
    let mut seen = std::collections::HashSet::from([original_stamp.0.clone()]);
    let mut ids = std::collections::HashSet::new();
    let mut stamps = Vec::with_capacity(inputs.len());
    let mut physical_bytes = original_stamp.1;
    let mut needed = original_stamp
        .1
        .saturating_mul(2)
        .saturating_add(512 * 1024 * 1024);
    for input in inputs {
        control.ensure_running()?;
        let format = OutputKind::from_path(&input.path)?;
        if !matches!(format, OutputKind::Nsp | OutputKind::Nsz) {
            return Ok(None);
        }
        if !ids.insert(input.dlc_id.as_ref().map(|id| id.to_ascii_uppercase())) {
            return Ok(None);
        }
        let stamp = input_stamp(&input.path)?;
        anyhow::ensure!(
            fs::symlink_metadata(&input.path)?.file_type().is_file()
                && seen.insert(stamp.0.clone()),
            "Duplicate or linked local input"
        );
        physical_bytes = physical_bytes.saturating_add(stamp.1);
        needed = needed.saturating_add(stamp.1.saturating_mul(if format == OutputKind::Nsz {
            2
        } else {
            3
        }));
        stamps.push(stamp);
    }
    control.stage("로컬 통합 병합 CNMT 검사");
    // Read and validate all inputs before creating any large scratch output.
    let meta = tempfile::Builder::new()
        .prefix("nsl-local-group-meta-")
        .tempdir()?;
    let disabled = meta.path().join("_nsl_external_tool_disabled.exe");
    let (base_entries, prior, _) = cnmt::discover_game_metadata(
        original,
        &meta.path().join("base"),
        &disabled,
        keys_path,
        &control.cancelled,
    )?;
    if prior.iter().any(|entry| {
        matches!(
            entry.meta_type,
            ContentMetaType::Base | ContentMetaType::Update | ContentMetaType::Dlc
        ) && !cnmt::base_title_id(&entry.title_id)
            .is_ok_and(|base| base.eq_ignore_ascii_case(base_id))
    }) {
        return Ok(None);
    }
    validate_package_inventory(original, &base_entries, &prior, control)?;
    let mut incoming = Vec::with_capacity(inputs.len());
    for (i, input) in inputs.iter().enumerate() {
        control.ensure_running()?;
        let (entries, cnmts, _) = cnmt::discover_game_metadata(
            &input.path,
            &meta.path().join(format!("patch-{i}")),
            &disabled,
            keys_path,
            &control.cancelled,
        )?;
        validate_input_cnmts(
            &prior,
            &cnmts,
            base_id,
            input.dlc_id.as_deref(),
            input.version,
        )?;
        validate_package_inventory(&input.path, &entries, &cnmts, control)?;
        incoming.push(cnmts);
    }
    let mut declared = std::collections::HashMap::new();
    for entry in prior
        .iter()
        .chain(incoming.iter().flatten())
        .flat_map(|cnmt| &cnmt.contents)
        .filter(|c| c.content_type != 6)
    {
        let value = (entry.hash, entry.size, entry.content_type);
        if let Some(previous) = declared.insert(entry.nca_id.to_ascii_lowercase(), value) {
            anyhow::ensure!(
                previous == value,
                "Conflicting shared local content identity"
            );
        }
    }
    let validate = |path: &Path, verify_dir: &Path| -> Result<()> {
        control.ensure_running()?;
        let stamp = input_stamp(path)?;
        anyhow::ensure!(
            fs::symlink_metadata(path)?.file_type().is_file(),
            "Invalid local group output type"
        );
        let (entries, cnmts, _) = cnmt::discover_game_metadata(
            path,
            verify_dir,
            &disabled,
            keys_path,
            &control.cancelled,
        )?;
        for (input, metadata) in inputs.iter().zip(&incoming) {
            if let Some(id) = &input.dlc_id {
                validate_dlc_cnmts(&cnmts, base_id, id, input.version)?;
            } else {
                validate_selected_cnmts(&cnmts, base_id, input.version)?;
            }
            ensure_existing_content_preserved(metadata, &cnmts)?;
        }
        ensure_existing_content_preserved(&prior, &cnmts)?;
        validate_package_inventory(path, &entries, &cnmts, control)?;
        anyhow::ensure!(
            input_stamp(path)? == stamp && input_stamp(original)? == original_stamp,
            "Local group file changed during validation"
        );
        for (input, stamp) in inputs.iter().zip(&stamps) {
            anyhow::ensure!(
                input_stamp(&input.path)? == *stamp,
                "Local group input changed during validation"
            );
        }
        control.ensure_running()
    };
    // Restart recovery uses the identical deterministic sibling path and
    // revalidates every selected patch; an existing file is never replaced.
    if fs::symlink_metadata(&destination).is_ok() {
        anyhow::ensure!(
            destination.canonicalize()?.parent() == Some(parent.canonicalize()?.as_path())
                && !seen.contains(&destination.canonicalize()?),
            "Invalid group destination"
        );
        validate(&destination, &meta.path().join("recover"))?;
        reap_dead_merge_workspaces(parent, &destination)?;
        return Ok(Some(destination));
    }
    reap_dead_merge_workspaces(parent, &destination)?;
    if output_kind != OutputKind::Nsz {
        let mut logical = physical_bytes;
        for item in prior
            .iter()
            .chain(incoming.iter().flatten())
            .flat_map(|cnmt| &cnmt.contents)
        {
            logical = logical.saturating_add(item.size);
        }
        // Conservative headroom on both the destination and NativeWork
        // volume. These estimates are not reservations; I/O still fails closed.
        needed = logical.saturating_mul(3).saturating_add(512 * 1024 * 1024);
        let scratch = nsrp_core::workspace::temp_workspace("nsl_group_space_")?;
        anyhow::ensure!(
            fs2::available_space(scratch.path())?
                >= logical.saturating_mul(2).saturating_add(256 * 1024 * 1024),
            "Insufficient native group workspace space"
        );
    }
    anyhow::ensure!(
        fs2::available_space(parent)? >= needed,
        "Insufficient space for local group merge"
    );
    let work = tempfile::Builder::new()
        .prefix(".nsl-merge-")
        .tempdir_in(parent)?;
    let _lock = hold_merge_workspace_lock(work.path(), &destination)?;
    let mut keys = KeySet::load_with_local_title_keys(keys_path)?;
    let produced = if output_kind == OutputKind::Nsz {
        let Some(produced) = fast_nsz::compose_local_group(
            original,
            inputs,
            &prior,
            &incoming,
            work.path(),
            &mut keys,
            control,
        )?
        else {
            return Ok(None);
        };
        produced
    } else {
        let sources = std::iter::once(original.to_path_buf())
            .chain(inputs.iter().map(|p| p.path.clone()))
            .collect::<Vec<_>>();
        compose_native_sources(
            &sources,
            output_kind,
            work.path(),
            &disabled,
            keys_path,
            &mut keys,
            control,
        )?
    };
    control.stage("로컬 통합 병합 최종 검증");
    validate(&produced, &meta.path().join("verify"))?;
    publish_without_overwrite(&produced, &destination, &control.cancelled)?;
    Ok(Some(destination))
}
