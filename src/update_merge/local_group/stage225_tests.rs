//! Generated local package data only: synthetic header key and no real games.
use super::*;
use nsrp_core::{
    crypto::nca_xts_transform,
    formats::{
        nca::NCA_XTS_HEADER_SIZE,
        ncz::{self, NczSection, ENC_NONE, NCZ_HEADER_SIZE},
        pfs0::{build_from_paths, Pfs0Index},
    },
};

const BASE: u64 = 0x0100_1111_2222_0000;

fn package(root: &Path, id: u64, kind: u8, version: u32) -> Result<PathBuf> {
    let dir = root.join(format!("{id:016x}"));
    fs::create_dir_all(&dir)?;
    let body = vec![id as u8; 512];
    let raw_header = vec![0x53; NCZ_HEADER_SIZE];
    let mut hash = Sha256::new();
    hash.update(&raw_header);
    hash.update(&body);
    let payload = ncz::build_streaming(
        &raw_header,
        &body,
        &[NczSection {
            offset: NCZ_HEADER_SIZE as u64,
            size: body.len() as u64,
            crypto_type: ENC_NONE,
            crypto_key: [0; 16],
            crypto_counter: [0; 16],
        }],
        3,
    )?;
    let payload_path = dir.join("data.ncz");
    fs::write(&payload_path, payload)?;
    let content_id = u128::from(id).to_be_bytes();
    let mut cnmt = vec![0u8; 0x20 + 0x38];
    cnmt[..8].copy_from_slice(&id.to_le_bytes());
    cnmt[8..12].copy_from_slice(&version.to_le_bytes());
    cnmt[0x0c] = kind;
    cnmt[0x10..0x12].copy_from_slice(&1u16.to_le_bytes());
    cnmt[0x20..0x40].copy_from_slice(&hash.finalize());
    cnmt[0x40..0x50].copy_from_slice(&content_id);
    cnmt[0x50..0x56].copy_from_slice(&((NCZ_HEADER_SIZE + body.len()) as u64).to_le_bytes()[..6]);
    cnmt[0x56] = 1;
    let cnmt_path = dir.join("synthetic.cnmt");
    fs::write(&cnmt_path, cnmt)?;
    let pfs_path = dir.join("meta.pfs0");
    build_from_paths(&[("synthetic.cnmt".into(), cnmt_path)], &pfs_path)?;
    let pfs = fs::read(pfs_path)?;
    let section_size = pfs.len().div_ceil(0x200) * 0x200;
    let mut header = [0u8; NCA_XTS_HEADER_SIZE];
    header[0x200..0x204].copy_from_slice(b"NCA3");
    header[0x240..0x244].copy_from_slice(&((NCZ_HEADER_SIZE / 0x200) as u32).to_le_bytes());
    header[0x244..0x248]
        .copy_from_slice(&(((NCZ_HEADER_SIZE + section_size) / 0x200) as u32).to_le_bytes());
    header[0x404] = 1; // Plain synthetic section, encrypted synthetic header.
    nca_xts_transform(&mut header, &(0..32u8).collect::<Vec<_>>(), true)?;
    let mut meta = vec![0u8; NCZ_HEADER_SIZE + section_size];
    meta[..NCA_XTS_HEADER_SIZE].copy_from_slice(&header);
    meta[NCZ_HEADER_SIZE..NCZ_HEADER_SIZE + pfs.len()].copy_from_slice(&pfs);
    let meta_path = dir.join("meta.nca");
    fs::write(&meta_path, meta)?;
    let output = root.join(format!("{id:016x}.nsz"));
    build_from_paths(
        &[
            (
                format!("{:032x}.cnmt.nca", u128::from(id) | (1u128 << 80)),
                meta_path,
            ),
            (format!("{id:032x}.ncz"), payload_path),
        ],
        &output,
    )?;
    Ok(output)
}

#[test]
fn native_core_scans_synthetic_package_without_writing() -> Result<()> {
    use nsrp_core::{keys::KeySet, ops::cnmt::scan_native_cnmts};
    let root = tempfile::tempdir()?;
    let key_path = root.path().join("prod.keys");
    fs::write(
        &key_path,
        format!(
            "header_key = {}\n",
            (0..32u8).map(|b| format!("{b:02x}")).collect::<String>()
        ),
    )?;
    let path = package(root.path(), BASE, 0x80, 42)?;
    let original = fs::read(&path)?;
    let keys = KeySet::load(&key_path, None)?;
    let results = scan_native_cnmts(&path, &keys, &std::sync::atomic::AtomicBool::new(false))?;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].title_id, format!("{BASE:016X}"));
    assert_eq!(results[0].version, 42);
    assert_eq!(fs::read(&path)?, original);
    Ok(())
}

#[test]
fn stage205_group_boundaries_recover_preserve_and_reject_collision() -> Result<()> {
    let root = tempfile::tempdir()?;
    let key = root.path().join("prod.keys");
    // Deliberately non-secret synthetic test key, unrelated to user keys.
    fs::write(
        &key,
        format!(
            "header_key = {}\n",
            (0..32u8).map(|n| format!("{n:02x}")).collect::<String>()
        ),
    )?;
    let original = package(root.path(), BASE, 0x80, 0)?;
    let mut inputs = vec![LocalPatchInput {
        path: package(root.path(), BASE | 0x800, 0x81, 65536)?,
        dlc_id: None,
        version: 65536,
    }];
    for n in 1..=15 {
        let id = BASE | (0x1000 + n);
        inputs.push(LocalPatchInput {
            path: package(root.path(), id, 0x82, 0)?,
            dlc_id: Some(format!("{id:016X}")),
            version: 0,
        });
    }
    let sources = std::iter::once(&original)
        .chain(inputs.iter().map(|p| &p.path))
        .map(|p| Ok((p.clone(), fs::read(p)?)))
        .collect::<Result<Vec<_>>>()?;
    let base_id = format!("{BASE:016X}");
    let control = MergeControl::default();
    for (count, expected_chunks) in [(8, vec![8]), (9, vec![7, 2]), (16, vec![8, 8])] {
        let dir = root.path().join(format!("case-{count}"));
        fs::create_dir(&dir)?;
        let base = dir.join("base.nsz");
        fs::copy(&original, &base)?;
        let mut offset = 0;
        let mut chunks = Vec::new();
        let mut published = Vec::new();
        let mut required = Vec::new();
        while offset < count {
            let len = crate::app::update_batch::local_group_chunk_len(count - offset);
            chunks.push(len);
            let group = &inputs[offset..offset + len];
            let source = super::super::cumulative_merge_source_with_keys(
                &base, &published, &required, &control, &key,
            )?;
            let output =
                merge_local_package_group_with_keys(&source, &base_id, group, &control, &key)?
                    .context("Synthetic group did not publish")?;
            let before = fs::read(&output)?;
            let stamp = fs::metadata(&output)?.modified()?;
            assert_eq!(
                merge_local_package_group_with_keys(&source, &base_id, group, &control, &key)?,
                Some(output.clone()),
            );
            assert_eq!(fs::metadata(&output)?.modified()?, stamp);
            assert_eq!(fs::read(&output)?, before);
            for input in group {
                required.push((base_id.clone(), input.dlc_id.clone(), input.version));
            }
            published.push(output);
            offset += len;
        }
        assert_eq!(chunks, expected_chunks);
        let final_path = super::super::cumulative_merge_source_with_keys(
            &base, &published, &required, &control, &key,
        )?;
        assert_eq!(&final_path, published.last().unwrap());
        let index = Pfs0Index::parse(&final_path)?;
        assert_eq!(index.entries.len(), (count + 1) * 2);
        for (path, _) in &sources[..=count] {
            let src = Pfs0Index::parse(path)?;
            for entry in &src.entries {
                let present = index
                    .entry(&entry.name)
                    .context("Missing preserved member")?;
                assert_eq!(
                    index.read_entry(&final_path, present)?,
                    src.read_entry(path, entry)?
                );
            }
        }
        assert_eq!(fs::read(&base)?, sources[0].1);
        println!(
            "STAGE205_SYNTHETIC_GROUP inputs={count} chunks={chunks:?} entries={}",
            index.entries.len()
        );
    }
    let collision_dir = root.path().join("collision");
    fs::create_dir(&collision_dir)?;
    let base = collision_dir.join("base.nsz");
    fs::copy(&original, &base)?;
    let collision = expected_dlc_output(&base, &base_id, inputs[2].dlc_id.as_deref().unwrap(), 0)?;
    fs::write(&collision, b"existing user data")?;
    assert!(
        merge_local_package_group_with_keys(&base, &base_id, &inputs[..3], &control, &key).is_err()
    );
    assert_eq!(fs::read(collision)?, b"existing user data");
    let cancelled = MergeControl::default();
    cancelled.request_cancel();
    assert!(
        merge_local_package_group_with_keys(&base, &base_id, &inputs[..2], &cancelled, &key)
            .is_err()
    );
    for (path, data) in sources {
        assert_eq!(fs::read(path)?, data);
    }
    Ok(())
}
