//! 설정에서 지운 드라이브의 로컬 캐시 정리

use crate::{Error, Result};
use std::io::ErrorKind;
use std::path::Path;

/// 드라이브 `id`의 캐시(블록, 파일 이름 목록, 연결 변경 때 보관한 이전 캐시)를 지웁니다.
///
/// 업로드를 기다리는 파일이 있으면 되살릴 수 없으므로 그 파일과 업로드 저널은 남기고 `false`를 돌려줍니다.
pub fn remove_drive_cache(cache_root: &Path, id: &str) -> Result<bool> {
    // id를 경로에 붙여 통째로 지우므로 다른 폴더를 가리킬 수 없게 확인합니다.
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(Error::Config(format!(
            "드라이브 id {id:?}가 올바르지 않습니다"
        )));
    }
    let previous = format!("{id}.previous-");
    match std::fs::read_dir(cache_root) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                if entry.file_name().to_string_lossy().starts_with(&previous) {
                    remove_dir(&entry.path())?;
                }
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e.into()),
    }
    let dir = cache_root.join(id);
    let pending = match std::fs::read_dir(dir.join("staging")) {
        Ok(mut files) => files.next().transpose()?.is_some(),
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    if pending {
        remove_dir(&dir.join("blocks"))?;
        return Ok(false);
    }
    remove_dir(&dir)?;
    Ok(true)
}

fn remove_dir(dir: &Path) -> Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
    }

    #[test]
    fn removes_only_the_named_drive() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for f in [
            "gd/meta.db",
            "gd/blocks/index.db",
            "gd.previous-1/meta.db",
            "gd2/meta.db",
            "gd2.previous-1/meta.db",
        ] {
            touch(&root.join(f));
        }
        std::fs::create_dir_all(root.join("gd/staging")).unwrap();
        assert!(remove_drive_cache(root, "gd").unwrap());
        assert!(!root.join("gd").exists() && !root.join("gd.previous-1").exists());
        assert!(root.join("gd2/meta.db").exists() && root.join("gd2.previous-1/meta.db").exists());
        // 이미 지웠거나 캐시 폴더가 없어도 성공입니다.
        assert!(remove_drive_cache(root, "gd").unwrap());
        assert!(remove_drive_cache(&root.join("none"), "gd").unwrap());
    }

    #[test]
    fn keeps_files_waiting_for_upload() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for f in ["gd/meta.db", "gd/blocks/index.db", "gd/staging/a"] {
            touch(&root.join(f));
        }
        assert!(!remove_drive_cache(root, "gd").unwrap());
        assert!(root.join("gd/staging/a").exists() && root.join("gd/meta.db").exists());
        assert!(!root.join("gd/blocks").exists());
    }

    #[test]
    fn rejects_ids_that_point_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir.path().join("keep/meta.db"));
        for id in ["", ".", "..", "a/b", r"a\b", "C:"] {
            assert!(
                remove_drive_cache(&dir.path().join("keep"), id).is_err(),
                "{id}"
            );
        }
        assert!(dir.path().join("keep/meta.db").exists());
    }
}
