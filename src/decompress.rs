use anyhow::{Context, Result};
use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Explicit, user-confirmed cleanup only. Never called on startup.
/// Preserves recent conversion outputs and unknown names. The timestamp is
/// embedded in our own workspace names so opening files does not reset age.
pub fn cleanup_workspaces(work_root: &Path, min_age: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(work_root) else {
        return 0;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let min_age_ms = min_age.as_millis();
    let mut removed = 0;
    for entry in entries.filter_map(|e| e.ok()) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(stamp) = name
            .strip_prefix("NSL_Workspace_")
            .and_then(|value| value.parse::<u128>().ok())
        else {
            continue;
        };
        if now.saturating_sub(stamp) < min_age_ms {
            continue;
        }
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() && std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// NSZ/XCZ -> NSP/XCI entirely in Rust, without invoking external binaries.
/// The source stays read-only. A complete output is published atomically.
#[cfg(test)]
pub fn decompress(src: &Path, work_root: &Path) -> Result<PathBuf> {
    decompress_with_keys(src, work_root, None)
}

pub fn decompress_with_keys(src: &Path, work_root: &Path, keys: Option<&Path>) -> Result<PathBuf> {
    let kind = src
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    anyhow::ensure!(
        kind == "nsz" || kind == "xcz",
        "NSZ 또는 XCZ 파일만 변환할 수 있습니다"
    );
    anyhow::ensure!(src.is_file(), "원본 파일을 찾을 수 없습니다");
    std::fs::create_dir_all(work_root)?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let workspace = (0..100u128)
        .find_map(|i| {
            let candidate = work_root.join(format!("NSL_Workspace_{}", stamp + i));
            match std::fs::create_dir(&candidate) {
                Ok(()) => Some(candidate),
                Err(_) => None,
            }
        })
        .context("새 변환 작업폴더를 생성할 수 없습니다")?;
    let extension = if kind == "nsz" { "nsp" } else { "xci" };
    let name = src
        .file_stem()
        .context("압축 파일 이름을 찾을 수 없습니다")?
        .to_string_lossy();
    let destination = workspace.join(format!("{name}.{extension}"));
    // NSRP's current native writers publish an atomically staged, verified
    // package. Keep NSL's private output workspace and do not launch helpers.
    let result = (|| -> Result<PathBuf> {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        if let Some(keys) = keys {
            if kind == "nsz" {
                nsrp_core::ops::compress::decompress_nsz_with_keys(
                    src,
                    &destination,
                    keys,
                    &cancel,
                    &mut |_| {},
                    &mut |_| {},
                )?;
            } else {
                nsrp_core::ops::xcz::decompress_xcz_with_keys(
                    src,
                    &destination,
                    keys,
                    &cancel,
                    &mut |_| {},
                    &mut |_| {},
                )?;
            }
        } else if kind == "nsz" {
            nsrp_core::ops::compress::decompress_nsz(
                src,
                &destination,
                &cancel,
                &mut |_| {},
                &mut |_| {},
            )?;
        } else {
            nsrp_core::ops::xcz::decompress_xcz(
                src,
                &destination,
                &cancel,
                &mut |_| {},
                &mut |_| {},
            )?;
        }
        Ok(destination)
    })();
    if result.is_err() {
        // Never recursively remove a directory that might now contain files
        // created by a different process; remove_dir succeeds only if empty.
        let _ = std::fs::remove_dir(&workspace);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::Write;

    #[test]
    fn native_nsz_roundtrip_preserves_source_and_member_bytes() -> anyhow::Result<()> {
        use nsrp_core::formats::{
            ncz::{self, NczSection, ENC_NONE, NCZ_HEADER_SIZE},
            pfs0::{build_from_paths, Pfs0Index},
        };
        let dir = tempfile::tempdir()?;
        let header = vec![0x53; NCZ_HEADER_SIZE];
        let body = vec![0x17; 32 * 1024];
        let packed = ncz::build_streaming(
            &header,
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
        let member = dir.path().join("member.ncz");
        std::fs::write(&member, packed)?;
        let source = dir.path().join("original.nsz");
        build_from_paths(&[("member.ncz".into(), member)], &source)?;
        let before = std::fs::read(&source)?;
        let restored = decompress(&source, &dir.path().join("outputs"))?;
        let index = Pfs0Index::parse(&restored)?;
        let entry = index.entry("member.nca").context("Missing restored NCA")?;
        assert_eq!(index.read_entry(&restored, entry)?, [header, body].concat());
        assert_eq!(std::fs::read(&source)?, before);
        Ok(())
    }

    #[test]
    fn failed_nsz_rebuild_removes_empty_workspace_and_preserves_source() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("corrupt.nsz");
        let work_root = dir.path().join("outputs");
        let names = b"plain.nca\0bad.ncz\0";
        let mut data = Vec::new();
        data.extend_from_slice(b"PFS0");
        data.extend_from_slice(&2u32.to_le_bytes());
        data.extend_from_slice(&(names.len() as u32).to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        let mut invalid_ncz = vec![0u8; 0x4000];
        invalid_ncz.extend_from_slice(b"NCZSECTN");
        invalid_ncz.extend_from_slice(&1u64.to_le_bytes());
        invalid_ncz.extend_from_slice(&0x4000u64.to_le_bytes());
        invalid_ncz.extend_from_slice(&0x100u64.to_le_bytes());
        invalid_ncz.extend_from_slice(&[0u8; 48]);
        invalid_ncz.extend_from_slice(b"bad-zstd");
        for (at, length, name_at) in [(0u64, 5u64, 0u32), (5, invalid_ncz.len() as u64, 10)] {
            data.extend_from_slice(&at.to_le_bytes());
            data.extend_from_slice(&length.to_le_bytes());
            data.extend_from_slice(&name_at.to_le_bytes());
            data.extend_from_slice(&0u32.to_le_bytes());
        }
        data.extend_from_slice(names);
        data.extend_from_slice(b"hello");
        data.write_all(&invalid_ncz).unwrap();
        std::fs::write(&source, &data).unwrap();

        assert!(decompress(&source, &work_root).is_err());
        assert!(work_root.is_dir());
        assert!(
            std::fs::read_dir(&work_root).unwrap().next().is_none(),
            "failed conversion should not leave empty workspaces or partial ROMs"
        );
        assert_eq!(std::fs::read(&source).unwrap(), data);
    }

    #[test]
    fn cleanup_never_removes_recent_or_unknown_conversion_outputs() {
        let root = tempfile::tempdir().unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let recent = root.path().join(format!("NSL_Workspace_{now}"));
        let stale = root.path().join("NSL_Workspace_1");
        let unrecognized = root.path().join("NSL_Workspace_recent");
        for path in [&recent, &stale, &unrecognized] {
            std::fs::create_dir_all(path).unwrap();
            std::fs::write(path.join("converted.xci"), b"test").unwrap();
        }
        assert_eq!(
            cleanup_workspaces(root.path(), Duration::from_secs(7 * 86400)),
            1
        );
        assert!(recent.exists());
        assert!(unrecognized.exists());
        assert!(!stale.exists());
    }
}
