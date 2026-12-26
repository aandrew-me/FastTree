use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    time::{Duration, Instant},
};

#[cfg(windows)]
mod ntfs;

pub(crate) type Id = u32;

pub(crate) struct Entry {
    name: OsString,
    parent: Id,
    directory: bool,
    removed: bool,
    logical: u64,
    allocated: u64,
}

impl Entry {
    fn extension(&self) -> &str {
        Path::new(&self.name)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
    }

    pub(crate) fn name(&self) -> &std::ffi::OsStr {
        &self.name
    }

    pub(crate) fn is_dir(&self) -> bool {
        self.directory
    }

    pub(crate) fn bytes(&self, allocated: bool) -> u64 {
        if allocated {
            self.allocated
        } else {
            self.logical
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Phase {
    Starting = 0,
    ReadingMft = 1,
    BuildingTree = 2,
    SummingSizes = 3,
    Sorting = 4,
    Walking = 5,
}

impl Phase {
    fn label(self) -> &'static str {
        match self {
            Self::Starting => "Preparing scan",
            Self::ReadingMft => "Reading MFT",
            Self::BuildingTree => "Building folder tree",
            Self::SummingSizes => "Summing sizes",
            Self::Sorting => "Sorting folders",
            Self::Walking => "Walking folders",
        }
    }
}

/// Live scan progress shared between the scan worker and the UI.
pub(crate) struct Progress {
    phase: AtomicU8,
    done: AtomicU64,
    total: AtomicU64,
}

impl Progress {
    pub(crate) fn new() -> Self {
        Self {
            phase: AtomicU8::new(Phase::Starting as u8),
            done: AtomicU64::new(0),
            total: AtomicU64::new(0),
        }
    }

    pub(crate) fn start(&self, phase: Phase) {
        self.phase.store(phase as u8, Ordering::Relaxed);
        self.done.store(0, Ordering::Relaxed);
        self.total.store(0, Ordering::Relaxed);
    }

    pub(crate) fn set_total(&self, total: u64) {
        self.total.store(total, Ordering::Relaxed);
    }

    pub(crate) fn set_done(&self, done: u64) {
        self.done.store(done, Ordering::Relaxed);
    }

    pub(crate) fn add_done(&self, done: u64) {
        self.done.fetch_add(done, Ordering::Relaxed);
    }

    pub(crate) fn label(&self) -> &'static str {
        match self.phase.load(Ordering::Relaxed) {
            1 => Phase::ReadingMft,
            2 => Phase::BuildingTree,
            3 => Phase::SummingSizes,
            4 => Phase::Sorting,
            5 => Phase::Walking,
            _ => Phase::Starting,
        }
        .label()
    }

    /// Percent complete, or None when the total is unknown (indeterminate).
    pub(crate) fn fraction(&self) -> Option<f32> {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            return None;
        }
        let done = self.done.load(Ordering::Relaxed).min(total);
        Some(done as f32 / total as f32 * 100.0)
    }
}

#[derive(Default)]
pub(crate) struct FileType {
    pub extension: String,
    pub files: usize,
    pub bytes: u64,
}

pub(crate) struct Tree {
    root: PathBuf,
    entries: Vec<Entry>,
    offsets: Vec<u32>,
    children: Vec<Id>,
    allocated_children: Option<Vec<Id>>,
    skipped: u64,
    estimated: u64,
    directories: usize,
    removed: usize,
    next_link: HashMap<Id, Id>,
    mft: bool,
    elapsed: Duration,
    inventory_elapsed: Duration,
    #[cfg(windows)]
    ntfs_timing: Option<ntfs::Timing>,
}

impl Tree {
    fn new(root: PathBuf) -> Self {
        let name = root.as_os_str().to_owned();
        let mut tree = Self {
            root,
            entries: Vec::new(),
            offsets: Vec::new(),
            children: Vec::new(),
            allocated_children: None,
            skipped: 0,
            estimated: 0,
            directories: 0,
            removed: 0,
            next_link: HashMap::new(),
            mft: false,
            elapsed: Duration::ZERO,
            inventory_elapsed: Duration::ZERO,
            #[cfg(windows)]
            ntfs_timing: None,
        };
        tree.add(0, name, true, 0, 0);
        tree
    }

    fn add(
        &mut self,
        parent: Id,
        name: OsString,
        directory: bool,
        logical: u64,
        allocated: u64,
    ) -> Id {
        let id = self.entries.len().try_into().expect("too many entries");
        self.entries.push(Entry {
            name,
            parent,
            directory,
            removed: false,
            logical,
            allocated,
        });
        self.directories += usize::from(directory);
        id
    }

    fn roll_up_sizes(&mut self, cancel: &AtomicBool, progress: &Progress) -> io::Result<()> {
        progress.start(Phase::SummingSizes);
        let len = self.entries.len();
        progress.set_total(len as u64);
        self.offsets = vec![0; len + 1];
        for id in (1..len).rev() {
            if id % 4096 == 0 {
                check_cancel(cancel)?;
                progress.set_done((len - id) as u64);
            }
            let Entry {
                parent,
                logical,
                allocated,
                ..
            } = self.entries[id];
            let parent = parent as usize;
            self.offsets[parent + 1] += 1;
            self.entries[parent].logical = self.entries[parent].logical.saturating_add(logical);
            self.entries[parent].allocated =
                self.entries[parent].allocated.saturating_add(allocated);
        }
        progress.set_done(len as u64);
        check_cancel(cancel)
    }

    fn prepare_children(&mut self, cancel: &AtomicBool, progress: &Progress) -> io::Result<()> {
        progress.start(Phase::Sorting);
        let len = self.entries.len();
        let total = len as u64 * 3;
        let mut done = 0u64;
        progress.set_total(total);
        // Store each parent's write cursor one slot to the right. Filling
        // its children advances that cursor to the final end offset.
        let mut start = 0;
        for id in 1..self.offsets.len() {
            let count = self.offsets[id];
            self.offsets[id] = start;
            start += count;
            done += 1;
            if id % 4096 == 0 {
                progress.set_done(done);
            }
        }
        self.children = vec![0; len - 1];
        for id in 1..len {
            let slot = &mut self.offsets[self.entries[id].parent as usize + 1];
            self.children[*slot as usize] = id as Id;
            *slot += 1;
            done += 1;
            if id % 4096 == 0 {
                progress.set_done(done);
            }
        }
        if self.mft {
            self.allocated_children = Some(self.children.clone());
        }
        for (index, range) in self.offsets.windows(2).enumerate() {
            if index % 4096 == 0 {
                check_cancel(cancel)?;
                progress.set_done(done);
            }
            done += 1;
            if range[1] - range[0] < 2 {
                continue;
            }
            let range = range[0] as usize..range[1] as usize;
            self.children[range.clone()]
                .sort_unstable_by_key(|&id| std::cmp::Reverse(self.entries[id as usize].logical));
            if let Some(children) = &mut self.allocated_children {
                children[range].sort_unstable_by_key(|&id| {
                    std::cmp::Reverse(self.entries[id as usize].allocated)
                });
            }
        }
        progress.set_done(total);
        check_cancel(cancel)
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn entry(&self, id: Id) -> &Entry {
        &self.entries[id as usize]
    }

    pub(crate) fn parent(&self, id: Id) -> Id {
        self.entry(id).parent
    }

    pub(crate) fn children(&self, id: Id, allocated: bool) -> &[Id] {
        let id = id as usize;
        let children = if allocated {
            self.allocated_children.as_deref().unwrap_or(&self.children)
        } else {
            &self.children
        };
        let rows = &children[self.offsets[id] as usize..self.offsets[id + 1] as usize];
        // Edited lists keep removed entries at the end so IDs and offsets stay stable.
        if self.removed > 0 && rows.last().is_some_and(|&id| self.is_removed(id)) {
            &rows[..rows.partition_point(|&id| !self.is_removed(id))]
        } else {
            rows
        }
    }

    pub(crate) fn is_removed(&self, id: Id) -> bool {
        self.entry(id).removed
    }

    pub(crate) fn contains_path(&self, id: Id, path: &Path) -> bool {
        (id as usize) < self.entries.len() && !self.is_removed(id) && self.path(id) == path
    }

    /// Apply a successful shell operation to this snapshot without touching the disk.
    pub(crate) fn remove(&mut self, id: Id) {
        if id == 0 || self.is_removed(id) {
            return;
        }
        let mut changed = HashSet::new();
        let removed = (self.entry(id).logical, self.entry(id).allocated);
        let mut ancestor = self.parent(id);
        loop {
            changed.insert(ancestor);
            let entry = &mut self.entries[ancestor as usize];
            entry.logical = entry.logical.saturating_sub(removed.0);
            entry.allocated = entry.allocated.saturating_sub(removed.1);
            if ancestor == 0 {
                break;
            }
            ancestor = entry.parent;
        }

        let mut pending = vec![id];
        let mut transfers = Vec::new();
        while let Some(current) = pending.pop() {
            if self.entry(current).directory {
                self.directories -= 1;
                pending.extend_from_slice(self.children(current, false));
            } else if self.next_link.contains_key(&current)
                && (self.entry(current).logical != 0 || self.entry(current).allocated != 0)
            {
                transfers.push(current);
            }
            self.entries[current as usize].removed = true;
            self.removed += 1;
        }

        // NTFS attributes the bytes to one name. Keep counting them if a link survives.
        for source in transfers {
            let mut link = source;
            while let Some(&next) = self.next_link.get(&link) {
                link = next;
                if self.is_removed(link) {
                    continue;
                }
                let bytes = (self.entry(source).logical, self.entry(source).allocated);
                loop {
                    let entry = &mut self.entries[link as usize];
                    entry.logical = entry.logical.saturating_add(bytes.0);
                    entry.allocated = entry.allocated.saturating_add(bytes.1);
                    if link == 0 {
                        break;
                    }
                    link = entry.parent;
                    changed.insert(link);
                }
                break;
            }
        }
        for parent in changed {
            let i = parent as usize;
            let range = self.offsets[i] as usize..self.offsets[i + 1] as usize;
            let key = |id: &Id, allocated| {
                let entry = &self.entries[*id as usize];
                (entry.removed, std::cmp::Reverse(entry.bytes(allocated)))
            };
            self.children[range.clone()].sort_by_key(|id| key(id, false));
            if let Some(children) = &mut self.allocated_children {
                children[range].sort_by_key(|id| key(id, true));
            }
        }
    }

    pub(crate) fn path(&self, mut id: Id) -> PathBuf {
        let mut names = Vec::new();
        while id != 0 {
            let entry = self.entry(id);
            names.push(&entry.name);
            id = entry.parent;
        }
        let mut path = self.root.clone();
        path.extend(names.into_iter().rev());
        path
    }

    pub(crate) fn mft(&self) -> bool {
        self.mft
    }

    pub(crate) fn elapsed(&self) -> Duration {
        self.elapsed
    }

    pub(crate) fn inventory_elapsed(&self) -> Duration {
        self.inventory_elapsed
    }

    #[cfg(windows)]
    pub(crate) fn ntfs_timing(&self) -> Option<impl std::fmt::Display> {
        self.ntfs_timing.as_ref()
    }

    pub(crate) fn skipped(&self) -> u64 {
        self.skipped
    }

    pub(crate) fn estimated(&self) -> u64 {
        self.estimated
    }

    pub(crate) fn counts(&self) -> (usize, usize) {
        (
            self.entries.len() - self.removed - self.directories,
            self.directories - 1,
        )
    }

    pub(crate) fn method(&self) -> &'static str {
        if self.mft {
            "NTFS MFT"
        } else {
            "Directory scan"
        }
    }

    pub(crate) fn file_types(&self, allocated: bool, cancel: &AtomicBool) -> Vec<FileType> {
        let mut groups = HashMap::<String, FileType>::new();
        for (index, entry) in self.entries.iter().enumerate() {
            if index % 4096 == 0 && cancel.load(Ordering::Relaxed) {
                return Vec::new();
            }
            if !entry.directory && !entry.removed {
                let group = groups.entry(entry.extension().to_lowercase()).or_default();
                group.files += 1;
                group.bytes = group.bytes.saturating_add(entry.bytes(allocated));
            }
        }
        let mut types: Vec<_> = groups
            .into_iter()
            .map(|(extension, group)| FileType { extension, ..group })
            .collect();
        types.sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then(a.extension.cmp(&b.extension)));
        types
    }

    pub(crate) fn find(
        &self,
        query: &str,
        files_only: bool,
        allocated: bool,
        cancel: &AtomicBool,
    ) -> Vec<Id> {
        let query = query.to_lowercase();
        let extension = query.strip_prefix("*.");
        let mut rows = Vec::new();
        for (id, entry) in self.entries.iter().enumerate().skip(1) {
            if id % 4096 == 0 && cancel.load(Ordering::Relaxed) {
                return Vec::new();
            }
            if entry.removed || (files_only && entry.directory) {
                continue;
            }
            let matches = match extension {
                Some(ext) => !entry.directory && entry.extension().to_lowercase() == ext,
                None => {
                    query.is_empty() || entry.name.to_string_lossy().to_lowercase().contains(&query)
                }
            };
            if matches {
                rows.push(id as Id);
            }
        }
        rows.sort_unstable_by_key(|&id| std::cmp::Reverse(self.entry(id).bytes(allocated)));
        rows
    }
}

fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::from(io::ErrorKind::Interrupted));
    }
    Ok(())
}

pub(crate) fn scan(
    path: &Path,
    cancel: &AtomicBool,
    directory_only: bool,
    progress: &Progress,
) -> io::Result<Tree> {
    let start = Instant::now();
    progress.start(Phase::Starting);
    let root = std::path::absolute(path)?;
    #[cfg(windows)]
    let mft = (!directory_only)
        .then(|| ntfs::read(&root, cancel, progress))
        .and_then(Result::ok);
    #[cfg(not(windows))]
    let mft = {
        let _ = directory_only;
        None::<Tree>
    };
    check_cancel(cancel)?;
    let mut tree = match mft {
        Some(mut tree) => {
            tree.mft = true;
            tree
        }
        None => walk(root, cancel, progress)?,
    };
    tree.roll_up_sizes(cancel, progress)?;
    tree.inventory_elapsed = start.elapsed();
    tree.prepare_children(cancel, progress)?;
    tree.elapsed = start.elapsed();
    Ok(tree)
}

fn walk(root: PathBuf, cancel: &AtomicBool, progress: &Progress) -> io::Result<Tree> {
    progress.start(Phase::Walking);
    let mut pending = vec![(0, root.clone())];
    let mut tree = Tree::new(root);
    while let Some((parent, path)) = pending.pop() {
        check_cancel(cancel)?;
        let entries = match fs::read_dir(path) {
            Ok(entries) => entries,
            Err(error) if parent == 0 => return Err(error),
            Err(_) => {
                tree.skipped += 1;
                continue;
            }
        };
        for item in entries {
            check_cancel(cancel)?;
            let item = match item {
                Ok(item) => item,
                Err(_) => {
                    tree.skipped += 1;
                    continue;
                }
            };
            let metadata = match item.metadata() {
                Ok(metadata) => metadata,
                Err(_) => {
                    tree.skipped += 1;
                    continue;
                }
            };
            #[cfg(windows)]
            let linked_directory = {
                use std::os::windows::fs::MetadataExt;
                metadata.is_dir() && metadata.file_attributes() & 0x400 != 0
            };
            #[cfg(not(windows))]
            let linked_directory = false;
            if metadata.is_symlink() || linked_directory {
                tree.skipped += 1;
                continue;
            }
            let directory = metadata.is_dir();
            let bytes = if metadata.is_file() {
                metadata.len()
            } else {
                0
            };
            let id = tree.add(parent, item.file_name(), directory, bytes, 0);
            if directory {
                pending.push((id, item.path()));
            }
        }
    }
    Ok(tree)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deletion_only_updates_the_scanned_snapshot() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "fasttree-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root)?;
        let folder = root.join("sub");
        fs::create_dir(&folder)?;
        fs::write(folder.join("big.zip"), [0; 20])?;
        fs::write(folder.join("keep.ZIP"), [0; 2])?;
        fs::write(root.join("base"), [0; 5])?;
        let cancel = AtomicBool::new(false);
        let mut tree = scan(&root, &cancel, true, &Progress::new())?;
        let dir = tree.children(0, false)[0];
        let big = tree.children(dir, false)[0];
        let base = tree.children(0, false)[1];
        assert_eq!(tree.find("*.Zip", true, false, &cancel).len(), 2);
        assert_eq!(tree.file_types(false, &cancel)[0].bytes, 22);
        fs::write(root.join("new"), [0; 10])?;
        fs::remove_file(folder.join("big.zip"))?;
        tree.remove(big);
        assert_eq!(tree.children(0, false), &[base, dir]);
        assert_eq!(tree.counts(), (2, 1));
        assert_eq!(tree.entry(0).bytes(false), 7);
        assert_eq!(tree.find("*.", true, false, &cancel), [base]);
        assert_eq!(tree.find("*.zip", true, false, &cancel).len(), 1);
        fs::remove_file(folder.join("keep.ZIP"))?;
        fs::remove_dir(&folder)?;
        tree.remove(dir);
        tree.remove(dir);
        assert_eq!(tree.counts(), (1, 0));
        assert_eq!(tree.entry(0).bytes(false), 5);
        assert_eq!(tree.children(0, false), &[base]);
        assert_eq!(tree.find("", false, false, &cancel), [base]);
        assert_eq!(tree.file_types(false, &cancel).len(), 1);
        fs::remove_file(root.join("new"))?;
        fs::remove_file(root.join("base"))?;
        fs::remove_dir(root)
    }

    #[test]
    fn removed_folders_update_both_size_orders_and_type_totals() {
        let cancel = AtomicBool::new(false);
        let progress = Progress::new();
        let mut tree = Tree::new("root".into());
        tree.mft = true;
        let parent = tree.add(0, "data".into(), true, 0, 0);
        let child = tree.add(parent, "folder.zip".into(), true, 0, 0);
        tree.add(child, "old.zip".into(), false, 100, 100);
        let kept = tree.add(parent, "kept.ZIP".into(), false, 50, 1);
        let other = tree.add(0, "other.zip.bak".into(), false, 25, 30);
        tree.roll_up_sizes(&cancel, &progress).unwrap();
        tree.prepare_children(&cancel, &progress).unwrap();
        tree.remove(child);
        assert_eq!(tree.children(0, true), &[other, parent]);
        assert_eq!(tree.children(0, false), &[parent, other]);
        assert_eq!(tree.entry(0).bytes(true), 31);
        assert_eq!(tree.entry(0).bytes(false), 75);
        assert_eq!(tree.find("*.zip", false, true, &cancel), [kept]);
        let types = tree.file_types(true, &cancel);
        assert_eq!(types[0].extension, "bak");
        assert_eq!(types[1].files, 1);
        assert_eq!(types[1].bytes, 1);
    }

    #[test]
    fn child_ranges_preserve_empty_and_single_child_folders() {
        let mut tree = Tree::new("root".into());
        let empty = tree.add(0, "empty".into(), true, 0, 0);
        let first = tree.add(0, "first".into(), true, 0, 0);
        let second = tree.add(0, "second".into(), true, 0, 0);
        let b = tree.add(second, "b".into(), false, 2, 2);
        let a = tree.add(first, "a".into(), false, 1, 1);
        let cancel = AtomicBool::new(false);
        let progress = Progress::new();
        tree.roll_up_sizes(&cancel, &progress).unwrap();
        tree.prepare_children(&cancel, &progress).unwrap();

        assert_eq!(tree.children(0, false), &[second, first, empty]);
        assert!(tree.children(empty, false).is_empty());
        assert_eq!(tree.children(first, false), &[a]);
        assert_eq!(tree.children(second, false), &[b]);
        assert!(tree.children(a, false).is_empty());
    }

    #[test]
    fn progress_reports_phase_and_percent() {
        let progress = Progress::new();
        assert_eq!(progress.fraction(), None);
        progress.start(Phase::ReadingMft);
        assert_eq!(progress.label(), "Reading MFT");
        progress.set_total(200);
        progress.set_done(50);
        assert_eq!(progress.fraction(), Some(25.0));
        progress.set_done(500);
        assert_eq!(progress.fraction(), Some(100.0));
    }

    #[test]
    fn rolls_up_sizes_and_orders_children_by_each_metric() {
        let mut tree = Tree::new(PathBuf::from("root"));
        tree.mft = true;
        let folder = tree.add(0, "nested".into(), true, 0, 0);
        let large_logically = tree.add(folder, "sparse".into(), false, 8192, 0);
        let large_on_disk = tree.add(folder, "allocated".into(), false, 400, 4096);
        let root_file = tree.add(0, "plain".into(), false, 150, 100);
        let cancel = AtomicBool::new(false);
        let progress = Progress::new();
        tree.roll_up_sizes(&cancel, &progress).unwrap();
        tree.prepare_children(&cancel, &progress).unwrap();

        assert_eq!(
            tree.children(folder, false),
            &[large_logically, large_on_disk]
        );
        assert_eq!(
            tree.children(folder, true),
            &[large_on_disk, large_logically]
        );
        assert_eq!(tree.children(0, true), &[folder, root_file]);
        assert_eq!(tree.entry(0).bytes(false), 8742);
        assert_eq!(tree.entry(0).bytes(true), 4196);
        assert_eq!(
            tree.path(large_on_disk),
            PathBuf::from("root").join("nested").join("allocated")
        );
        assert_eq!(tree.counts(), (3, 1));
    }
}
