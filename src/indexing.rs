use std::{
    env,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
};

use walkdir::WalkDir;

use crate::indexing_ntfs::{run_ntfs_live_index_job, try_index_ntfs_volume};
use crate::storage::{load_scope_snapshot, persist_scope_snapshot_async};
use crate::{
    debug_log, IndexBackend, IndexEvent, SearchItem, SearchItemKind, SearchScope, UNKNOWN_TS,
};

pub(crate) fn run_index_job(
    scope: SearchScope,
    job_id: u64,
    tx: mpsc::Sender<IndexEvent>,
    cancel: Arc<AtomicBool>,
) {
    debug_log(&format!(
        "run_index_job start job_id={} scope={}",
        job_id,
        scope.label()
    ));

    if cancel.load(Ordering::Relaxed) {
        return;
    }
    let roots = scope_roots(&scope);
    if cancel.load(Ordering::Relaxed) {
        return;
    }

    #[cfg(target_os = "windows")]
    {
        if run_ntfs_live_index_job(scope.clone(), &roots, job_id, &tx, &cancel) {
            debug_log(&format!(
                "run_index_job live index active job_id={} scope={}",
                job_id,
                scope.label()
            ));
            return;
        }

        debug_log(&format!(
            "run_index_job live index unavailable job_id={} scope={}",
            job_id,
            scope.label()
        ));
    }

    run_fallback_index_job(scope, roots, job_id, tx, cancel);
}

pub(crate) fn run_fallback_index_job(
    scope: SearchScope,
    roots: Vec<String>,
    job_id: u64,
    tx: mpsc::Sender<IndexEvent>,
    cancel: Arc<AtomicBool>,
) {
    let _ = tx.send(IndexEvent::Progress {
        job_id,
        current: 0,
        total: 1,
        phase: "snapshot",
    });

    if let Some(items) = load_scope_snapshot(&scope, &roots) {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let _ = tx.send(IndexEvent::SnapshotLoaded { job_id, items });
    }

    if cancel.load(Ordering::Relaxed) {
        return;
    }
    let (scan, backend) = index_files_for_scope_with_progress(&scope, &roots, job_id, &tx, &cancel);
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    if scan.unavailable_roots.is_empty() {
        persist_scope_snapshot_async(scope.clone(), roots, scan.items.clone(), cancel.clone());
    }
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    debug_log(&format!(
        "run_index_job finished job_id={} items={} backend= {}",
        job_id,
        scan.items.len(),
        backend.label()
    ));
    let _ = tx.send(IndexEvent::Done {
        job_id,
        items: scan.items,
        backend,
        unavailable_roots: scan.unavailable_roots.len(),
    });
}

fn index_files_for_scope_with_progress(
    scope: &SearchScope,
    roots: &[String],
    job_id: u64,
    tx: &mpsc::Sender<IndexEvent>,
    cancel: &AtomicBool,
) -> (Scan, IndexBackend) {
    let mut scan = Scan::default();
    let mut used_ntfs = false;
    let mut used_walkdir = false;

    for root in roots {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let items = drive_letter_from_root_str(root)
            .and_then(|letter| try_index_ntfs_volume(&format!("{letter}:\\"), job_id, tx, cancel));
        if let Some(mut items) = items {
            used_ntfs = true;
            if matches!(scope, SearchScope::CurrentFolder) {
                let prefix = normalized_folder_prefix(root);
                items.retain(|item| path_starts_with_folder(item.path.as_ref(), &prefix));
            }
            scan.items.extend(items);
        } else {
            used_walkdir = true;
            scan.walk_root(root, job_id, tx, cancel);
        }
    }
    scan.restore_unavailable_roots(scope, roots, cancel);
    let scanned = scan.items.len();
    let _ = tx.send(IndexEvent::Progress {
        job_id,
        current: scanned,
        total: scanned.max(1),
        phase: "index",
    });
    let backend = if used_ntfs && used_walkdir {
        IndexBackend::Mixed
    } else if used_ntfs {
        IndexBackend::NtfsMft
    } else if used_walkdir {
        IndexBackend::WalkDir
    } else {
        IndexBackend::Detecting
    };
    (scan, backend)
}

#[derive(Default)]
pub(crate) struct Scan {
    pub(crate) items: Vec<SearchItem>,
    pub(crate) unavailable_roots: Vec<String>,
}

impl Scan {
    pub(crate) fn walk_root(
        &mut self,
        root: &str,
        job_id: u64,
        tx: &mpsc::Sender<IndexEvent>,
        cancel: &AtomicBool,
    ) {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        match walk_root_with_progress(root, job_id, tx, cancel) {
            Ok(items) => self.items.extend(items),
            Err(error) => {
                debug_log(&format!("Cannot scan {root}: {error}"));
                self.unavailable_roots.push(normalized_folder_prefix(root));
            }
        }
    }

    pub(crate) fn restore_unavailable_roots(
        &mut self,
        scope: &SearchScope,
        roots: &[String],
        cancel: &AtomicBool,
    ) {
        if self.unavailable_roots.is_empty() || cancel.load(Ordering::Relaxed) {
            return;
        }
        if let Some(cached) = load_scope_snapshot(scope, roots) {
            if self.unavailable_roots.len() == roots.len() {
                self.items = cached;
                return;
            }
            // A mixed scan may already have fresh entries for the other drives.
            self.items.extend(
                cached
                    .into_iter()
                    .take_while(|_| !cancel.load(Ordering::Relaxed))
                    .filter(|item| {
                        let path = normalized_folder_prefix(&item.path);
                        self.unavailable_roots
                            .iter()
                            .any(|root| path.starts_with(root))
                    }),
            );
        }
    }
}

fn walk_root_with_progress(
    root: &str,
    job_id: u64,
    tx: &mpsc::Sender<IndexEvent>,
    cancel: &AtomicBool,
) -> Result<Vec<SearchItem>, walkdir::Error> {
    let mut items = Vec::new();
    for entry in WalkDir::new(root).follow_links(false) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            // Protected descendants and files removed during a walk are expected.
            Err(err)
                if err.depth() > 0
                    && err.path().is_some()
                    && err.io_error().is_some_and(|e| {
                        matches!(
                            e.kind(),
                            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotFound
                        )
                    }) =>
            {
                continue
            }
            Err(err) => return Err(err),
        };
        if !entry.file_type().is_file() && !entry.file_type().is_dir() {
            continue;
        }
        items.push(search_item_from_walkdir_entry(&entry));
        if items.len().is_multiple_of(500) {
            let _ = tx.send(IndexEvent::Progress {
                job_id,
                current: items.len(),
                total: 0,
                phase: "index",
            });
        }
    }
    Ok(items)
}

fn search_item_from_walkdir_entry(entry: &walkdir::DirEntry) -> SearchItem {
    let modified_unix_secs = entry
        .metadata()
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(UNKNOWN_TS);

    SearchItem {
        path: entry.path().to_string_lossy().into_owned().into_boxed_str(),
        modified_unix_secs,
        kind: if entry.file_type().is_dir() {
            SearchItemKind::Folder
        } else {
            SearchItemKind::File
        },
    }
}

pub(crate) fn scope_roots(scope: &SearchScope) -> Vec<String> {
    match scope {
        SearchScope::CurrentFolder => vec![env::current_dir()
            .unwrap_or_else(|_| "C:\\".into())
            .to_string_lossy()
            .to_string()],
        SearchScope::EntireCurrentDrive => {
            let cwd = env::current_dir().unwrap_or_else(|_| "C:\\".into());
            let drive = drive_letter_from_path(&cwd).unwrap_or('C');
            vec![format!("{}:\\", drive.to_ascii_uppercase())]
        }
        SearchScope::AllLocalDrives => available_drive_roots(),
        SearchScope::Drive(letter) => vec![format!("{}:\\", letter.to_ascii_uppercase())],
    }
}

fn available_drive_roots() -> Vec<String> {
    let mut roots = Vec::new();

    for letter in 'A'..='Z' {
        let root = format!("{}:\\", letter);
        if std::path::Path::new(&root).exists() {
            roots.push(root);
        }
    }

    if roots.is_empty() {
        roots.push("C:\\".to_string());
    }

    roots
}

fn drive_letter_from_path(path: &std::path::Path) -> Option<char> {
    let raw = path.to_string_lossy();
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        Some(raw.chars().next()?.to_ascii_uppercase())
    } else {
        None
    }
}

fn drive_letter_from_root_str(root: &str) -> Option<char> {
    let bytes = root.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        Some((bytes[0] as char).to_ascii_uppercase())
    } else {
        None
    }
}

fn normalized_folder_prefix(path: &str) -> String {
    let mut normalized = path.replace('/', "\\").to_ascii_lowercase();
    if !normalized.ends_with('\\') {
        normalized.push('\\');
    }
    normalized
}

fn path_starts_with_folder(path: &str, folder_prefix: &str) -> bool {
    let normalized = path.replace('/', "\\").to_ascii_lowercase();
    normalized.starts_with(folder_prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_job_emits_no_events() {
        let (tx, rx) = mpsc::channel();
        run_index_job(
            SearchScope::CurrentFolder,
            1,
            tx,
            Arc::new(AtomicBool::new(true)),
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn cancelled_walk_returns_no_items() {
        let (tx, rx) = mpsc::channel();
        let items = walk_root_with_progress(".", 1, &tx, &AtomicBool::new(true)).unwrap();
        assert!(items.is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn directory_fallback_includes_files_and_folders() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "rustsearch-fallback-{}-{unique}",
            std::process::id()
        ));
        let folder = root.join("folder");
        let file = folder.join("file.txt");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(&file, "test").unwrap();
        let (tx, _rx) = mpsc::channel();
        let items =
            walk_root_with_progress(root.to_str().unwrap(), 1, &tx, &AtomicBool::new(false))
                .unwrap();
        assert!(items
            .iter()
            .any(|item| item.path.as_ref() == file.to_str().unwrap()
                && item.kind == SearchItemKind::File));
        assert!(items
            .iter()
            .any(|item| item.path.as_ref() == folder.to_str().unwrap()
                && item.kind == SearchItemKind::Folder));
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir(folder).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}
