use std::{
    collections::HashMap,
    ffi::OsString,
    fs::File,
    io,
    os::windows::io::AsRawHandle,
    path::{Component, Path, Prefix},
    ptr,
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

use ntfs_reader::{
    Mft, MftScan, NtfsAttributeType, NtfsFile, ROOT_RECORD, Volume,
    internals::{DataRun, nonresident_data_runs},
};
use rayon::prelude::*;
use windows_sys::Win32::System::{
    IO::DeviceIoControl,
    Ioctl::{FSCTL_GET_NTFS_VOLUME_DATA, NTFS_VOLUME_DATA_BUFFER},
    SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
};

use super::{Id, Phase, Progress, Tree, check_cancel};

mod pipeline;

struct Link {
    name: OsString,
    reference: u64,
    folder: bool,
    junction: bool,
    shared: bool,
    parent_sequence: u16,
    logical: u64,
    allocated: u64,
    next: u32,
}

const RECORD_NUMBER_MASK: u64 = (1 << 48) - 1;
const NO_LINK: u32 = u32::MAX;

#[derive(Default)]
pub(super) struct Timing {
    mode: &'static str,
    load: Duration,
    decode: Duration,
    index: Duration,
    build_tree: Duration,
}

impl std::fmt::Display for Timing {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.mode == "parallel" {
            return write!(
                out,
                "MFT parallel | Read, validate and decode {:.3} s | Index links {:.3} s | Build tree {:.3} s",
                self.load.as_secs_f64(),
                self.index.as_secs_f64(),
                self.build_tree.as_secs_f64()
            );
        }
        write!(
            out,
            "MFT {} | Read and validate {:.3} s | Decode {:.3} s | Index links {:.3} s | Build tree {:.3} s",
            self.mode,
            self.load.as_secs_f64(),
            self.decode.as_secs_f64(),
            self.index.as_secs_f64(),
            self.build_tree.as_secs_f64(),
        )
    }
}

pub(super) fn read(root: &Path, cancel: &AtomicBool, progress: &Progress) -> io::Result<Tree> {
    let mut components = root.components();
    let drive = match (components.next(), components.next(), components.next()) {
        (Some(Component::Prefix(prefix)), Some(Component::RootDir), None) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => letter,
            _ => return Err(io::ErrorKind::Unsupported.into()),
        },
        _ => return Err(io::ErrorKind::Unsupported.into()),
    };
    let volume = Volume::new(format!(r"\\.\{}:", char::from(drive))).map_err(io::Error::other)?;
    let workers = std::thread::available_parallelism().map_or(1, |count| count.get().min(8));
    check_cancel(cancel)?;
    let mut timing = Timing::default();
    let load_start = Instant::now();
    let (index, root_reference, corrupt) =
        match pipeline::read(&volume, cancel, workers, &mut timing, progress) {
            Ok((index, reference)) => {
                timing.mode = "parallel";
                timing.load = load_start.elapsed().saturating_sub(timing.index);
                (index, reference, 0)
            }
            Err(error) => {
                check_cancel(cancel)?;
                eprintln!("Parallel MFT reader unavailable: {error}");
                timing = Timing::default();
                read_standard(volume, cancel, workers, &mut timing, load_start, progress)?
            }
        };
    let build_start = Instant::now();
    let mut tree = index.into_tree(root, root_reference, cancel, progress)?;
    timing.build_tree = build_start.elapsed();
    tree.ntfs_timing = Some(timing);
    tree.skipped += corrupt;
    Ok(tree)
}

fn read_standard(
    volume: Volume,
    cancel: &AtomicBool,
    workers: usize,
    timing: &mut Timing,
    load_start: Instant,
    progress: &Progress,
) -> io::Result<(LinkIndex, u64, u64)> {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .map_err(io::Error::other)?;
    let mut index = LinkIndex::default();
    let (root_reference, corrupt) = if fits_in_memory(&volume).unwrap_or(false)
        && let Ok(mft) = Mft::new(volume.clone())
    {
        timing.mode = "in memory";
        timing.load = load_start.elapsed();
        progress.start(Phase::ReadingMft);
        progress.set_total(mft.record_count());
        index.prepare(mft.record_count())?;
        index.collect(mft.files(), mft.volume(), cancel, &pool, timing, progress)?;
        (
            mft.record(ROOT_RECORD).map(|file| file.reference()),
            mft.corrupt_records(),
        )
    } else {
        let mut scan = MftScan::with_chunk_records(volume, 16_384).map_err(io::Error::other)?;
        timing.mode = "streamed";
        timing.load = load_start.elapsed();
        progress.start(Phase::ReadingMft);
        progress.set_total(scan.record_count());
        index.prepare(scan.record_count())?;
        let mut root_reference = None;
        loop {
            check_cancel(cancel)?;
            let read_start = Instant::now();
            let chunk = scan.next_chunk().map_err(io::Error::other)?;
            timing.load += read_start.elapsed();
            let Some(chunk) = chunk else { break };
            let chunk_end = chunk.records().end;
            root_reference =
                root_reference.or_else(|| chunk.record(ROOT_RECORD).map(|file| file.reference()));
            index.collect(
                chunk.files(),
                chunk.volume(),
                cancel,
                &pool,
                timing,
                progress,
            )?;
            progress.set_done(chunk_end);
        }
        (root_reference, scan.corrupt_records())
    };
    let root_reference =
        root_reference.ok_or_else(|| io::Error::other("NTFS root record is missing"))?;
    Ok((index, root_reference, corrupt))
}

fn fits_in_memory(volume: &Volume) -> io::Result<bool> {
    let mut memory = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // Both Win32 calls receive initialized output storage for the documented structure.
    if unsafe { GlobalMemoryStatusEx(&mut memory) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let handle = File::open(volume.path())?;
    let mut data = NTFS_VOLUME_DATA_BUFFER::default();
    let size = size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32;
    let mut returned = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle.as_raw_handle(),
            FSCTL_GET_NTFS_VOLUME_DATA,
            ptr::null(),
            0,
            ptr::from_mut(&mut data).cast(),
            size,
            &mut returned,
            ptr::null_mut(),
        )
    };
    if ok == 0 || returned < size {
        return Ok(false);
    }
    // Keep headroom for the tree and for other processes while the raw table is resident.
    Ok(u64::try_from(data.MftValidDataLength).is_ok_and(|bytes| {
        bytes > 0 && bytes <= memory.ullAvailPhys / 2 && bytes <= memory.ullAvailPageFile / 2
    }))
}

#[derive(Default)]
struct LinkIndex {
    links: Vec<Link>,
    heads: Vec<u32>,
    estimated: u64,
    skipped: u64,
}

impl LinkIndex {
    fn prepare(&mut self, count: u64) -> io::Result<()> {
        let count = usize::try_from(count).map_err(io::Error::other)?;
        self.heads
            .try_reserve_exact(count)
            .map_err(io::Error::other)?;
        self.heads.resize(count, NO_LINK);
        Ok(())
    }

    fn collect<'a>(
        &mut self,
        mut files: impl Iterator<Item = NtfsFile<'a>>,
        volume: &Volume,
        cancel: &AtomicBool,
        pool: &rayon::ThreadPool,
        timing: &mut Timing,
        progress: &Progress,
    ) -> io::Result<()> {
        loop {
            check_cancel(cancel)?;
            let decode_start = Instant::now();
            // Bound temporary memory and retain MFT record order across workers.
            let records: Vec<_> = files.by_ref().take(65_536).collect();
            let Some(last) = records.last() else {
                break;
            };
            progress.set_done((last.reference() & RECORD_NUMBER_MASK) + 1);
            let batches = pool.install(|| {
                records
                    .par_chunks(2048)
                    .map(|records| DecodedBatch::decode(records, volume, cancel))
                    .collect::<Vec<_>>()
            });
            timing.decode += decode_start.elapsed();
            let index_start = Instant::now();
            for batch in batches {
                self.append(batch?, cancel)?;
            }
            timing.index += index_start.elapsed();
        }
        Ok(())
    }

    fn append(&mut self, batch: DecodedBatch, cancel: &AtomicBool) -> io::Result<()> {
        check_cancel(cancel)?;
        self.skipped += batch.skipped;
        self.estimated += batch.estimated;
        for (parent, mut link) in batch.links {
            let Some(head) = usize::try_from(parent)
                .ok()
                .and_then(|id| self.heads.get_mut(id))
            else {
                self.skipped += 1;
                continue;
            };
            let index = u32::try_from(self.links.len()).map_err(io::Error::other)?;
            if index == NO_LINK {
                return Err(io::Error::other("Too many NTFS directory entries"));
            }
            link.next = std::mem::replace(head, index);
            self.links.push(link);
        }
        Ok(())
    }

    fn into_tree(
        mut self,
        root: &Path,
        root_reference: u64,
        cancel: &AtomicBool,
        progress: &Progress,
    ) -> io::Result<Tree> {
        progress.start(Phase::BuildingTree);
        let total_links = self.links.len() as u64;
        progress.set_total(total_links);
        let mut tree = Tree::new(root.to_owned());
        tree.entries
            .try_reserve_exact(self.links.len())
            .map_err(io::Error::other)?;
        let mut last_link = HashMap::new();
        let mut pending = vec![(root_reference, 0 as Id)];
        let mut done = 0u64;
        while let Some((reference, parent)) = pending.pop() {
            check_cancel(cancel)?;
            let number = (reference & RECORD_NUMBER_MASK) as usize;
            let sequence = (reference >> 48) as u16;
            let mut next = std::mem::replace(&mut self.heads[number], NO_LINK);
            while next != NO_LINK {
                let link = &mut self.links[next as usize];
                next = link.next;
                done += 1;
                if done.is_multiple_of(4096) {
                    progress.set_done(done);
                }
                if link.parent_sequence != sequence {
                    continue;
                }
                let count = !link.shared || !last_link.contains_key(&link.reference);
                let id = tree.add(
                    parent,
                    std::mem::take(&mut link.name),
                    link.folder,
                    if count { link.logical } else { 0 },
                    if count { link.allocated } else { 0 },
                );
                if link.shared
                    && let Some(previous) = last_link.insert(link.reference, id)
                {
                    tree.next_link.insert(previous, id);
                }
                if link.folder && !link.junction {
                    pending.push((link.reference, id));
                }
            }
        }
        progress.set_done(total_links);
        tree.skipped = self.skipped + self.links.len() as u64 - (tree.entries.len() - 1) as u64;
        tree.estimated = self.estimated;
        Ok(tree)
    }
}

#[derive(Default)]
struct DecodedBatch {
    links: Vec<(u64, Link)>,
    estimated: u64,
    skipped: u64,
}

impl DecodedBatch {
    fn decode(records: &[NtfsFile<'_>], volume: &Volume, cancel: &AtomicBool) -> io::Result<Self> {
        let mut batch = Self {
            links: Vec::with_capacity(records.len()),
            estimated: 0,
            skipped: 0,
        };
        for (index, file) in records.iter().enumerate() {
            if index % 256 == 0 {
                check_cancel(cancel)?;
            }
            batch.push(file, file.reference(), volume, true);
        }
        Ok(batch)
    }

    fn push(&mut self, file: &NtfsFile<'_>, reference: u64, volume: &Volume, extensions: bool) {
        let attributes = || {
            if extensions {
                rayon::iter::Either::Left(file.attributes())
            } else {
                rayon::iter::Either::Right(file.record_attributes())
            }
        };
        let mut names = attributes()
            .filter_map(|a| a.file_name())
            .filter(|n| !n.is_dos_alias())
            .peekable();
        let Some(first) = names.next() else {
            self.skipped += 1;
            return;
        };
        let shared = names.peek().is_some();
        let (logical, allocated, estimated) = sizes(file, volume, attributes());
        self.estimated += u64::from(estimated);
        let folder = file.is_directory();

        for name in std::iter::once(first).chain(names) {
            self.links.push((
                name.parent_number(),
                Link {
                    name: name.to_os_string(),
                    reference,
                    folder,
                    junction: folder && name.is_reparse_point(),
                    shared,
                    parent_sequence: (name.parent_reference() >> 48) as u16,
                    logical,
                    allocated,
                    next: NO_LINK,
                },
            ));
        }
    }
}

fn sizes<'a>(
    file: &NtfsFile<'_>,
    volume: &Volume,
    attributes: impl Iterator<Item = ntfs_reader::NtfsAttribute<'a>>,
) -> (u64, u64, bool) {
    let mut logical: u64 = 0;
    let mut allocated: u64 = 0;
    let mut estimated = false;
    for attribute in attributes {
        if attribute.attribute_type() != Some(NtfsAttributeType::Data) {
            continue;
        }
        let Some(size) = attribute.value_size() else {
            // The first extent carries the size of the whole stream.
            continue;
        };
        logical = logical.saturating_add(size);
        if attribute.is_resident() {
            continue;
        }
        let bytes = match nonresident_data_runs(&attribute, volume) {
            Ok((_, runs)) => runs.into_iter().fold(0u64, |total, run| match run {
                DataRun::Data { length, .. } => total.saturating_add(length),
                DataRun::Sparse { .. } => total,
            }),
            Err(_) => {
                let name = attribute.name();
                if let Ok(stream) = file.open_stream(name.as_deref()) {
                    stream
                        .extents()
                        .iter()
                        .filter_map(|extent| {
                            matches!(extent.location, ntfs_reader::ExtentLocation::Volume { .. })
                                .then_some(extent.length)
                        })
                        .fold(0u64, u64::saturating_add)
                } else {
                    estimated = true;
                    size.div_ceil(volume.cluster_size())
                        .saturating_mul(volume.cluster_size())
                }
            }
        };
        allocated = allocated.saturating_add(bytes);
    }
    (logical, allocated, estimated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_batches_preserve_skip_counts_and_account_for_hard_links_once() {
        let root_sequence = 1u16;
        let file_ref = (1 << 48) | 24;
        let make_link = |name: &str, parent_sequence| Link {
            name: name.into(),
            reference: file_ref,
            folder: false,
            junction: false,
            shared: true,
            parent_sequence,
            logical: 40,
            allocated: 512,
            next: NO_LINK,
        };
        let mut index = LinkIndex::default();
        index.prepare(25).unwrap();
        let cancel = AtomicBool::new(false);
        index
            .append(
                DecodedBatch {
                    links: vec![(ROOT_RECORD, make_link("file", root_sequence))],
                    estimated: 0,
                    skipped: 0,
                },
                &cancel,
            )
            .unwrap();
        index
            .append(
                DecodedBatch {
                    links: vec![
                        (ROOT_RECORD, make_link("alias", root_sequence)),
                        (ROOT_RECORD, make_link("stale", root_sequence + 1)),
                        (25, make_link("out-of-range", root_sequence)),
                    ],
                    estimated: 0,
                    skipped: 0,
                },
                &cancel,
            )
            .unwrap();
        let root_reference = (u64::from(root_sequence) << 48) | ROOT_RECORD;
        let progress = Progress::new();
        let mut tree = index
            .into_tree(Path::new("root"), root_reference, &cancel, &progress)
            .unwrap();
        tree.roll_up_sizes(&cancel, &progress).unwrap();
        assert_eq!(tree.counts(), (2, 0));
        assert_eq!(tree.skipped(), 2);
        assert_eq!(tree.entry(0).bytes(false), 40);
        assert_eq!(tree.entry(0).bytes(true), 512);
        tree.prepare_children(&cancel, &progress).unwrap();
        let counted = tree.children(0, false)[0];
        tree.remove(counted);
        assert_eq!(tree.counts(), (1, 0));
        assert_eq!(tree.entry(0).bytes(true), 512);
        let survivor = tree.children(0, false)[0];
        assert_eq!(tree.entry(survivor).bytes(false), 40);
        tree.remove(survivor);
        assert_eq!(tree.entry(0).bytes(true), 0);
    }
}
