// SPDX-License-Identifier: GPL-3.0-or-later
//! Taking a plain copy of an app's config folder, and checking one against its
//! checksums before it's restored.

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{CopySpec, collect_files, copy_file, payload_rules, payload_summary, rel_str, skipped, under, zip_layout};
use crate::error::{Error, Result};
use crate::store::sha256;

/// The plain copy of an app's config folder, as its manifest entry records it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    pub path: String,
    pub files: u64,
    pub bytes: u64,
    pub skipped: u64,
    pub checksums: String,
    /// Left out against our will: the backup reports it.
    pub unreadable: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
}

fn io_reason(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => "Permission denied".into(),
        _ => e.to_string(),
    }
}

/// A consistent copy of the SQLite database `src`, made by SQLite while the app
/// may be writing to it: what its `-wal` holds is in the copy, which needs none.
fn sqlite_copy(src: &Path, dst: &Path) -> Result<()> {
    use rusqlite::{Connection, OpenFlags};
    let target = dst.to_str().ok_or_else(|| Error::invalid("the backup path isn't UTF-8"))?;
    // read-write: SQLite needs the -shm of a database in WAL mode
    let c = Connection::open_with_flags(src, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    c.busy_timeout(std::time::Duration::from_secs(30))?;
    c.execute("VACUUM INTO ?1", [target])?;
    drop(c);
    fs::set_permissions(dst, fs::metadata(src)?.permissions())?;
    Ok(())
}

/// `path` with its links resolved, for a path that may not exist yet: its nearest
/// existing ancestor, resolved, plus the rest.
fn resolved(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path)?;
    let mut rest = vec![];
    for a in path.ancestors() {
        if let Ok(r) = fs::canonicalize(a) {
            if rest.iter().any(|c: &Component| !matches!(c, Component::Normal(_))) {
                return Err(Error::invalid(format!("{}: unsafe backup path", path.display())));
            }
            return Ok(rest.iter().rev().fold(r, |p, c| p.join(c)));
        }
        rest.extend(a.components().next_back());
    }
    Err(Error::invalid(format!("{}: no such folder", path.display())))
}

/// A short reason the name of `rel` can't go into a backup, if it can't: the
/// checksums would record a path a restore refuses to check.
fn uncheckable(rel: &Path) -> Option<&'static str> {
    match rel.to_str() {
        None => Some("its name isn't UTF-8"),
        Some(s) if !crate::store::safe_relative(s) => Some("its name has a backslash or a control character"),
        Some(_) => None,
    }
}

/// Copy `src` -> `app_dir/config` (natural layout) and write `app_dir/config.sha256`.
pub fn snapshot_config(
    name: &str,
    spec: &CopySpec,
    src: &Path,
    app_dir: &Path,
    zip_overlay: Option<&Path>,
) -> Result<Snapshot> {
    let rules = payload_rules(spec.payload.as_ref(), src);
    if !fs::symlink_metadata(src).is_ok_and(|m| m.is_dir()) {
        return Err(Error::invalid(format!(
            "{name}: config dir {} is not a directory (mount the app's /config into wranglarr)",
            src.display()
        )));
    }
    let dest = app_dir.join("config");
    if fs::symlink_metadata(&dest).is_ok_and(|m| m.is_symlink()) {
        return Err(Error::invalid("symlinks are not allowed in backup paths"));
    }
    // the copy inside the folder it copies would copy itself on each run, and the
    // folder inside the copy would be deleted with the old copy
    let (s, d) = (resolved(src)?, resolved(&dest)?);
    if d.starts_with(&s) || s.starts_with(&d) {
        return Err(Error::invalid(format!(
            "{name}: the backup folder {} and the config folder {} overlap; keep backups outside the app's config",
            dest.display(),
            src.display()
        )));
    }
    if dest.exists() {
        fs::remove_dir_all(&dest)?;
    }
    fs::create_dir_all(&dest)?;
    let mut skipped_n = 0u64;
    let mut unreadable = vec![];

    // depth-first walk like os.walk (top-down), pruning skipped directories
    let mut stack = vec![PathBuf::new()];
    while let Some(rroot) = stack.pop() {
        let root = src.join(&rroot);
        let rd = match fs::read_dir(&root) {
            Ok(rd) => rd,
            Err(e) => {
                unreadable.push(format!("{}/ ({})", rel_str(&rroot), io_reason(&e)));
                continue;
            }
        };
        let mut entries = Vec::new();
        for entry in rd {
            match entry {
                Ok(entry) => entries.push(entry),
                Err(e) => unreadable.push(format!("{}/ ({})", rel_str(&rroot), io_reason(&e))),
            }
        }
        entries.sort_by_key(|e| e.file_name());
        let mut subdirs = vec![];
        for e in entries {
            let rel = rroot.join(e.file_name());
            let sp = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if let Some(why) = uncheckable(&rel) {
                let slash = if ft.is_dir() { "/" } else { "" };
                unreadable.push(format!("{}{slash} ({why})", rel_str(&rel).escape_debug()));
                continue;
            }
            if ft.is_dir() {
                let rs = rel_str(&rel);
                if skipped(&rel, true, &spec.rules) || under(&rs, &rules.skip).is_some() {
                    skipped_n += 1;
                } else {
                    fs::create_dir_all(dest.join(&rel))?;
                    subdirs.push(rel);
                }
                continue;
            }
            let rs = rel_str(&rel);
            let admin_only = under(&rs, &rules.admin_only).is_some() && !rs.split('/').any(|p| p == "__ADMIN__");
            if ft.is_symlink() || !ft.is_file() || skipped(&rel, false, &spec.rules) || admin_only {
                skipped_n += 1;
                continue;
            }
            if rroot.as_os_str().is_empty() && spec.rules.sqlite_online.contains(&rs.as_str()) {
                if let Err(e) = sqlite_copy(&sp, &dest.join(&rel)) {
                    tracing::warn!("{name}: couldn't copy the database {rs}: {e}");
                    unreadable.push(format!("{rs} ({e})"));
                }
                continue;
            }
            match copy_file(&sp, &dest.join(&rel)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => skipped_n += 1, // vanished mid-copy
                Err(e) => {
                    tracing::warn!("{name}: couldn't copy {rs}: {e}");
                    unreadable.push(format!("{rs} ({})", io_reason(&e)));
                }
            }
        }
        // os.walk visits subdirectories in order; a stack reverses, so push backwards
        stack.extend(subdirs.into_iter().rev());
    }

    if let Some(zp) = zip_overlay {
        let f = fs::File::open(zp)?;
        let mut z = zip::ZipArchive::new(f).map_err(|e| Error::invalid(format!("{}: {e}", zp.display())))?;
        for i in 0..z.len() {
            let mut m = z.by_index(i).map_err(|e| Error::invalid(format!("{}: {e}", zp.display())))?;
            let fname = m.name().map_err(|e| Error::invalid(format!("{}: {e}", zp.display())))?.to_string();
            if m.is_dir() || m.is_symlink() || !crate::store::safe_relative(&fname) {
                continue;
            }
            let target = dest.join(zip_layout(&spec.rules, &fname));
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut out = fs::File::create(&target)?;
            std::io::copy(&mut m, &mut out)?;
        }
    }

    let mut all = vec![];
    collect_files(&dest, &mut all);
    // pathlib sorts by path parts, not by the whole string
    all.sort_by_key(|p| p.components().map(|c| c.as_os_str().to_os_string()).collect::<Vec<_>>());
    let app_name = app_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (mut files, mut total, mut lines) = (0u64, 0u64, String::new());
    for p in &all {
        let relp = p.strip_prefix(&dest).unwrap_or(p);
        if let Some(why) = uncheckable(relp) {
            // what the walk and the overlay let in must be what verify_snapshot accepts
            return Err(Error::internal(format!("{name}: {} in the copy: {why}", rel_str(relp).escape_debug())));
        }
        files += 1;
        total += fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        let rel = rel_str(relp);
        // paths relative to the version folder: `sha256sum -c */config.sha256` from there
        lines.push_str(&format!("{}  {app_name}/config/{rel}\n", sha256(p)?));
    }
    fs::write(app_dir.join("config.sha256"), lines)?;
    let payload = spec.payload.map(|p| payload_summary(&p, &dest, &rules));
    Ok(Snapshot {
        path: format!("{app_name}/config"),
        files,
        bytes: total,
        skipped: skipped_n,
        checksums: format!("{app_name}/config.sha256"),
        unreadable,
        payload,
    })
}

pub fn verify_snapshot(app_dir: &Path) -> Result<()> {
    if !fs::symlink_metadata(app_dir)?.is_dir() {
        return Err(Error::invalid("snapshot app folder must be a directory, not a symlink"));
    }
    let sums = crate::store::checked_path(app_dir, "config.sha256")?;
    if !fs::symlink_metadata(&sums)?.is_file() {
        return Err(Error::invalid("snapshot checksums must be a regular file"));
    }
    let config = crate::store::checked_path(app_dir, "config")?;
    let mut actual = std::collections::BTreeSet::new();
    snapshot_files(&config, &mut actual)?;
    let text = fs::read_to_string(&sums).map_err(|_| Error::invalid(format!("{} missing", sums.display())))?;
    let app_name = app_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut listed = std::collections::BTreeSet::new();
    for line in text.lines() {
        let (digest, rel) = line.split_once("  ").unwrap_or((line, ""));
        // current format is relative to the version folder; early ones to the app folder
        let relative = rel.strip_prefix(&format!("{app_name}/")).unwrap_or(rel);
        if !relative.starts_with("config/") || digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::invalid(format!("{rel}: checksum mismatch, refusing to restore")));
        }
        let p = crate::store::checked_path(app_dir, relative)?;
        if !listed.insert(p.clone()) || !actual.contains(&p) || sha256(&p).ok().as_deref() != Some(digest) {
            return Err(Error::invalid(format!("{rel}: checksum mismatch, refusing to restore")));
        }
    }
    if listed != actual {
        return Err(Error::invalid("snapshot contains files not covered by its checksums, refusing to restore"));
    }
    Ok(())
}

/// Enumerate exactly what a restore would copy, without following links or
/// silently skipping unreadable entries. An empty directory needs no checksum.
fn snapshot_files(dir: &Path, files: &mut std::collections::BTreeSet<PathBuf>) -> Result<()> {
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err(Error::invalid("snapshot contains a symlink or special file"));
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let kind = fs::symlink_metadata(&path)?.file_type();
        if kind.is_dir() {
            snapshot_files(&path, files)?;
        } else if kind.is_file() {
            files.insert(path);
        } else {
            return Err(Error::invalid("snapshot contains a symlink or special file"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::ARR_SPEC;
    use super::*;

    #[test]
    fn snapshot_copies_and_reports_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().expect("tmp");
        let src = t.path().join("cfg");
        fs::create_dir_all(src.join("sub")).expect("mkdir");
        fs::create_dir_all(src.join("logs")).expect("mkdir");
        fs::write(src.join("config.xml"), "x").expect("w");
        fs::write(src.join("logs/a.txt"), "x").expect("w");
        fs::write(src.join("secret.xml"), "y").expect("w");
        fs::write(src.join("sub/b"), "z").expect("w");
        fs::set_permissions(src.join("secret.xml"), fs::Permissions::from_mode(0o0)).expect("chmod");
        fs::set_permissions(src.join("sub"), fs::Permissions::from_mode(0o0)).expect("chmod");
        let snap = snapshot_config("radarr", &ARR_SPEC, &src, &t.path().join("snap/radarr"), None);
        fs::set_permissions(src.join("secret.xml"), fs::Permissions::from_mode(0o644)).expect("chmod");
        fs::set_permissions(src.join("sub"), fs::Permissions::from_mode(0o755)).expect("chmod");
        let snap = snap.expect("snapshot");
        if rustix::process::geteuid().is_root() {
            return; // root reads everything
        }
        assert_eq!(snap.files, 1, "{snap:?}");
        assert!(snap.unreadable.iter().any(|u| u.starts_with("secret.xml")), "{snap:?}");
        assert!(snap.unreadable.iter().any(|u| u.starts_with("sub/")), "{snap:?}");
        verify_snapshot(&t.path().join("snap/radarr")).expect("verifies");
    }

    #[test]
    fn a_database_in_use_is_copied_by_sqlite() {
        let t = tempfile::tempdir().expect("tmp");
        let src = t.path().join("cfg");
        fs::create_dir_all(&src).expect("mkdir");
        // the app: WAL mode, its last write still only in the -wal, connection open
        let live = rusqlite::Connection::open(src.join("app.db")).expect("open");
        live.pragma_update(None, "journal_mode", "WAL").expect("wal");
        live.pragma_update(None, "wal_autocheckpoint", 0).expect("no checkpoint");
        live.execute_batch("CREATE TABLE q(n TEXT); INSERT INTO q VALUES ('job');").expect("write");
        assert!(fs::metadata(src.join("app.db-wal")).is_ok_and(|m| m.len() > 0), "the write is in the -wal");
        fs::write(src.join("other.db"), "not copied by SQLite").expect("w");
        let spec = CopySpec {
            rules: super::super::CopyRules { sqlite_online: &["app.db"], skip_sqlite: false, ..ARR_SPEC.rules },
            payload: None,
        };
        let snap = snapshot_config("app", &spec, &src, &t.path().join("snap/app"), None).expect("snapshot");
        assert!(snap.unreadable.is_empty(), "{snap:?}");
        let dest = t.path().join("snap/app/config");
        assert!(!dest.join("app.db-wal").exists() && !dest.join("app.db-shm").exists());
        assert_eq!(fs::read_to_string(dest.join("other.db")).expect("plain copy"), "not copied by SQLite");
        let copy = rusqlite::Connection::open(dest.join("app.db")).expect("open copy");
        let n: String = copy.query_row("SELECT n FROM q", [], |r| r.get(0)).expect("row");
        assert_eq!(n, "job");
        verify_snapshot(&t.path().join("snap/app")).expect("verifies");
        drop(live);
    }

    #[test]
    fn snapshot_checksums_cover_exactly_the_files_restored() {
        let t = tempfile::tempdir().expect("tmp");
        let app = t.path().join("app");
        fs::create_dir_all(app.join("config/sub")).expect("mkdir");
        let settings = app.join("config/settings");
        fs::write(&settings, "settings").expect("write");
        let line = format!("{}  app/config/settings\n", sha256(&settings).expect("hash"));
        fs::write(app.join("config.sha256"), &line).expect("sums");
        verify_snapshot(&app).expect("complete checksums");

        fs::write(app.join("config/sub/injected"), "unverified").expect("extra");
        assert!(verify_snapshot(&app).is_err(), "an unlisted regular file must fail");
        fs::remove_file(app.join("config/sub/injected")).expect("remove");
        fs::write(app.join("config.sha256"), "").expect("sums");
        assert!(verify_snapshot(&app).is_err(), "empty checksums cannot cover existing files");
        fs::write(app.join("config.sha256"), format!("{line}{line}")).expect("sums");
        assert!(verify_snapshot(&app).is_err(), "duplicate entries must fail");

        fs::write(app.join("config.sha256"), line.replace("app/config/", "config/")).expect("sums");
        verify_snapshot(&app).expect("app-relative checksums");
        fs::remove_file(&settings).expect("remove");
        assert!(verify_snapshot(&app).is_err(), "missing listed file must fail");
        fs::write(app.join("config.sha256"), "").expect("sums");
        verify_snapshot(&app).expect("an actually empty snapshot is covered");
    }

    #[test]
    fn snapshot_checks_reject_unlisted_links_and_special_files() {
        let t = tempfile::tempdir().expect("tmp");
        let app = t.path().join("app");
        fs::create_dir_all(app.join("config")).expect("mkdir");
        fs::write(app.join("config.sha256"), "").expect("sums");
        std::os::unix::fs::symlink(t.path(), app.join("config/link")).expect("link");
        assert!(verify_snapshot(&app).is_err());
        fs::remove_file(app.join("config/link")).expect("remove");
        let socket = std::os::unix::net::UnixListener::bind(app.join("config/socket")).expect("socket");
        assert!(verify_snapshot(&app).is_err());
        drop(socket);
        fs::remove_file(app.join("config/socket")).expect("remove");
        fs::remove_file(app.join("config.sha256")).expect("remove");
        fs::write(t.path().join("sums"), "").expect("sums");
        std::os::unix::fs::symlink(t.path().join("sums"), app.join("config.sha256")).expect("link");
        assert!(verify_snapshot(&app).is_err(), "checksum sidecar cannot be a symlink");
    }

    #[test]
    fn checksum_paths_cannot_escape_or_follow_links() {
        let t = tempfile::tempdir().expect("tmp");
        let app = t.path().join("app");
        fs::create_dir_all(app.join("config")).expect("mkdir");
        let outside = t.path().join("outside");
        fs::write(&outside, "secret").expect("write");
        let digest = sha256(&outside).expect("hash");
        for path in ["../outside", "app/../outside", "/outside"] {
            fs::write(
                app.join("config.sha256"),
                format!(
                    "{digest}  {path}
"
                ),
            )
            .expect("sums");
            assert!(verify_snapshot(&app).is_err());
        }
        std::os::unix::fs::symlink(&outside, app.join("config/link")).expect("link");
        fs::write(
            app.join("config.sha256"),
            format!(
                "{digest}  app/config/link
"
            ),
        )
        .expect("sums");
        assert!(verify_snapshot(&app).is_err());
    }

    #[test]
    fn a_backup_folder_overlapping_the_config_folder_is_refused_before_anything_is_written() {
        let t = tempfile::tempdir().expect("tmp");
        let src = t.path().join("cfg");
        fs::create_dir_all(&src).expect("mkdir");
        fs::write(src.join("config.xml"), "x").expect("w");
        // the backups stored inside the folder they copy: each run would copy the last
        let inside = src.join("backups/v1/app");
        let e = snapshot_config("app", &ARR_SPEC, &src, &inside, None).expect_err("dest inside src");
        assert!(e.to_string().contains("overlap"), "{e}");
        assert!(!src.join("backups").exists(), "nothing created");
        // the same through a symlink to the config folder
        std::os::unix::fs::symlink(&src, t.path().join("link")).expect("link");
        let e = snapshot_config("app", &ARR_SPEC, &src, &t.path().join("link/b/app"), None).expect_err("via link");
        assert!(e.to_string().contains("overlap"), "{e}");
        assert!(!src.join("b").exists(), "nothing created");
        // the config folder inside the copy: clearing the old copy would delete it
        let app = t.path().join("snap/app");
        let live = app.join("config/live");
        fs::create_dir_all(&live).expect("mkdir");
        fs::write(live.join("settings.json"), "{}").expect("w");
        let e = snapshot_config("app", &ARR_SPEC, &live, &app, None).expect_err("src inside dest");
        assert!(e.to_string().contains("overlap"), "{e}");
        assert!(live.join("settings.json").is_file(), "the config folder is left alone");
        // the copy is the config folder itself
        let e = snapshot_config("app", &ARR_SPEC, &app.join("config"), &app, None).expect_err("same folder");
        assert!(e.to_string().contains("overlap"), "{e}");
        assert!(live.join("settings.json").is_file());
        // side by side is fine
        snapshot_config("app", &ARR_SPEC, &src, &t.path().join("other/app"), None).expect("separate folders");
    }

    #[test]
    fn a_name_a_restore_cannot_check_is_reported_and_the_snapshot_still_verifies() {
        use std::os::unix::ffi::OsStrExt;
        let t = tempfile::tempdir().expect("tmp");
        let src = t.path().join("cfg");
        fs::create_dir_all(src.join("dir\\x")).expect("mkdir");
        fs::write(src.join("config.xml"), "x").expect("w");
        fs::write(src.join("a\\b.txt"), "backslash").expect("w");
        fs::write(src.join("line\nbreak"), "control").expect("w");
        fs::write(src.join(std::ffi::OsStr::from_bytes(b"bad\xff")), "not UTF-8").expect("w");
        fs::write(src.join("dir\\x/inner"), "under a backslash folder").expect("w");
        let app = t.path().join("snap/app");
        let snap = snapshot_config("app", &ARR_SPEC, &src, &app, None).expect("snapshot");
        assert_eq!(snap.files, 1, "{snap:?}");
        assert_eq!(snap.unreadable.len(), 4, "{snap:?}");
        assert!(snap.unreadable.iter().all(|u| !u.contains('\n')), "{snap:?}");
        verify_snapshot(&app).expect("a snapshot taken without errors verifies");
    }

    #[test]
    fn zip_overlay_cannot_escape() {
        use std::io::Write;
        let t = tempfile::tempdir().expect("tmp");
        let src = t.path().join("src");
        fs::create_dir(&src).expect("mkdir");
        let zip = t.path().join("overlay.zip");
        let mut writer = zip::ZipWriter::new(fs::File::create(&zip).expect("zip"));
        for path in ["../../escape", "/absolute", "config.xml"] {
            writer.start_file(path, zip::write::SimpleFileOptions::default()).expect("entry");
            writer.write_all(b"data").expect("data");
        }
        writer.finish().expect("finish");
        let app = t.path().join("snap/app");
        snapshot_config("app", &ARR_SPEC, &src, &app, Some(&zip)).expect("snapshot");
        assert!(!t.path().join("snap/escape").exists());
        assert!(app.join("config/config.xml").is_file());
    }
}
