//! One pass over the MFT. Each worker has its own synchronous volume handle.
//! Only records belonging to multi-record files survive the current window.
use super::*;
use ntfs_reader::{FIRST_NORMAL_RECORD, internals::test_records::build_from_parts};
use std::{
    collections::HashMap,
    io::{Read, Seek, SeekFrom},
};

struct Stream {
    size: u64,
    runs: Vec<DataRun>,
}

impl Stream {
    fn open(mft: &Mft, kind: NtfsAttributeType) -> io::Result<Self> {
        let file = mft.record(0).ok_or(io::ErrorKind::InvalidData)?;
        let attribute = file
            .record_attributes()
            .find(|a| a.attribute_type() == Some(kind) && a.name().is_none())
            .ok_or(io::ErrorKind::Unsupported)?;
        // A split run list requires the general reader's bootstrap logic.
        let (size, runs) =
            nonresident_data_runs(&attribute, mft.volume()).map_err(io::Error::other)?;
        if size == 0 || size > mft.volume().volume_size() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self { size, runs })
    }

    fn read(&self, file: &mut File, mut offset: u64, mut out: &mut [u8]) -> io::Result<()> {
        for run in &self.runs {
            let DataRun::Data {
                offset: start,
                length,
            } = *run
            else {
                return Err(io::ErrorKind::Unsupported.into());
            };
            if offset >= length {
                offset -= length;
                continue;
            }
            let take = (length - offset).min(out.len() as u64) as usize;
            file.seek(SeekFrom::Start(start + offset))?;
            file.read_exact(&mut out[..take])?;
            out = &mut out[take..];
            if out.is_empty() {
                return Ok(());
            }
            offset = 0;
        }
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

fn bitmap_stream(mft: &Mft, data: &Stream, file: &mut File) -> io::Result<Stream> {
    use NtfsAttributeType::{AttributeList, Bitmap};
    if let Ok(bits) = Stream::open(mft, Bitmap) {
        return Ok(bits);
    }
    let volume = mft.volume();
    let base = mft.record(0).ok_or(io::ErrorKind::InvalidData)?;
    let list = base
        .record_attributes()
        .find(|a| a.attribute_type() == Some(AttributeList))
        .ok_or_else(|| io::Error::other("missing bitmap and attribute list"))?;
    let entries = if let Some(value) = list.resident() {
        value.to_vec()
    } else {
        let stream = Stream::open(mft, AttributeList)?;
        if stream.size > 1024 * 1024 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = vec![0; stream.size.next_multiple_of(4096) as usize];
        stream.read(file, 0, &mut bytes)?;
        bytes.truncate(stream.size as usize);
        bytes
    };
    let mut rest = entries.as_slice();
    while rest.len() >= 26 {
        let length = u16::from_le_bytes([rest[4], rest[5]]) as usize;
        if !(26..=rest.len()).contains(&length) {
            break;
        }
        let (entry, next) = rest.split_at(length);
        rest = next;
        // Only the unnamed bitmap's first extent can describe the whole stream.
        if entry[..4] != (Bitmap as u32).to_le_bytes() || entry[6] != 0 || entry[8..16] != [0; 8] {
            continue;
        }
        let target = u64::from_le_bytes(entry[16..24].try_into().unwrap());
        let stride = volume.file_record_size();
        let number = target & RECORD_NUMBER_MASK;
        if number == 0 || number >= data.size / stride {
            continue;
        }
        let offset = number * stride;
        let mut page = vec![0; 4096];
        data.read(file, offset & !4095, &mut page)?;
        let start = (offset % 4096) as usize;
        let view = build_from_parts(
            volume.clone(),
            page[start..start + stride as usize].to_vec(),
            vec![1],
        );
        let record = view.record(0).ok_or(io::ErrorKind::InvalidData)?;
        if record.is_used()
            && record.base_reference() == Some(base.reference())
            && record.reference() >> 48 == target >> 48
        {
            return Stream::open(&view, Bitmap);
        }
    }
    Err(io::Error::other("missing or stale bitmap extension"))
}
const CHUNK: usize = 2 * 1024 * 1024;

// Skip long ranges of free records without turning individual free slots
// into separate I/O requests. All starts align to both bitmap bytes and pages.
fn allocated_spans(bitmap: &[u8], count: u64, stride: u64) -> Vec<(u64, usize)> {
    const BLOCK: usize = 64 * 1024;
    let mut spans: Vec<(u64, usize)> = Vec::new();
    let size = count * stride;
    for offset in (0..size).step_by(BLOCK) {
        let len = (size - offset).min(BLOCK as u64);
        let first = (offset / stride / 8) as usize;
        let end = ((offset + len) / stride).div_ceil(8) as usize;
        if bitmap[first..end].iter().all(|&b| b == 0) {
            continue;
        }
        if let Some((start, used)) = spans.last_mut()
            && *start + *used as u64 == offset
            && *used < CHUNK
        {
            *used += len as usize;
        } else {
            spans.push((offset, len as usize));
        }
    }
    spans
}

pub(super) fn read(
    volume: &Volume,
    cancel: &AtomicBool,
    workers: usize,
    timing: &mut Timing,
    progress: &Progress,
) -> io::Result<(LinkIndex, u64)> {
    check_cancel(cancel)?;
    let stride = volume.file_record_size();
    if !matches!(stride, 1024 | 4096) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let mut file = File::open(volume.path())?;
    file.seek(SeekFrom::Start(volume.mft_position()))?;
    let mut first = vec![0; 4096];
    file.read_exact(&mut first)?;
    first.truncate(stride as usize);
    let mft = build_from_parts(volume.clone(), first, vec![1]);
    let data = Stream::open(&mft, NtfsAttributeType::Data)?;
    let bits = bitmap_stream(&mft, &data, &mut file)?;
    let count = data.size / stride;
    let needed = count.div_ceil(8);
    if bits.size < needed || data.size % stride != 0 || count > u32::MAX as u64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bitmap = vec![0; needed.next_multiple_of(4096) as usize];
    bits.read(&mut file, 0, &mut bitmap)?;
    let mut index = LinkIndex::default();
    index.prepare(count)?;
    let mut extra = Extras::default();
    let spans = allocated_spans(&bitmap, count, stride);
    let allocated = bitmap[..needed as usize]
        .iter()
        .map(|b| b.count_ones() as usize)
        .sum();
    index
        .links
        .try_reserve_exact(allocated)
        .map_err(io::Error::other)?;
    progress.start(Phase::ReadingMft);
    let total_records: u64 = spans.iter().map(|&(_, len)| len as u64 / stride).sum();
    progress.set_total(total_records);
    // A bounded queue per reader keeps the next reads in flight while the
    // consumer links the preceding chunks in deterministic record order.
    std::thread::scope(|scope| -> io::Result<()> {
        let mut queues = Vec::new();
        for worker in 0..workers {
            let (send, recv) = std::sync::mpsc::sync_channel(2);
            queues.push(recv);
            let mut reader = File::open(volume.path())?;
            let (spans, data, bitmap) = (&spans, &data, &bitmap);
            scope.spawn(move || {
                let mut buffer = vec![0; CHUNK];
                for &(offset, len) in spans.iter().skip(worker).step_by(workers) {
                    let result = check_cancel(cancel)
                        .and_then(|_| data.read(&mut reader, offset, &mut buffer[..len]))
                        .and_then(|_| {
                            decode(&buffer[..len], offset / stride, bitmap, volume, cancel)
                        });
                    if send.send(result).is_err() {
                        break;
                    }
                }
            });
        }
        for i in 0..spans.len() {
            let part = queues[i % workers].recv().map_err(io::Error::other)??;
            let now = Instant::now();
            extra.merge(part, &mut index, cancel)?;
            progress.add_done(spans[i].1 as u64 / stride);
            timing.index += now.elapsed();
        }
        Ok(())
    })?;
    let root = extra.root.ok_or(io::ErrorKind::InvalidData)?;
    extra.finish(volume, &mut index, cancel)?;
    Ok((index, root))
}

#[derive(Default)]
struct Part {
    batch: DecodedBatch,
    extra: Extras,
}

#[derive(Default)]
struct Extras {
    root: Option<u64>,
    bases: Vec<(u64, Vec<u8>)>,
    extensions: Vec<(u64, Vec<u8>)>,
}

// ntfs-reader's byte-slice constructor validates sector fixups and the allocation
// bitmap. Local record numbers start at zero, even in the middle of the MFT.
fn decode(
    bytes: &[u8],
    start: u64,
    bitmap: &[u8],
    volume: &Volume,
    cancel: &AtomicBool,
) -> io::Result<Part> {
    let stride = volume.file_record_size() as usize;
    let count = bytes.len() / stride;
    debug_assert!(start.is_multiple_of(8));
    let bits = bitmap[start as usize / 8..][..count.div_ceil(8)].to_vec();
    let mft = build_from_parts(volume.clone(), bytes.to_vec(), bits);
    let mut part = Part::default();
    part.batch.skipped = mft.corrupt_records();
    part.batch.links.reserve(count);
    for (i, raw) in bytes.chunks_exact(stride).enumerate() {
        if i % 256 == 0 {
            check_cancel(cancel)?;
        }
        let local = i as u64;
        if !mft.is_allocated(local) {
            continue;
        }
        let Some(file) = mft.record(local).filter(|f| f.is_used()) else {
            continue;
        };
        let number = start + local;
        let reference = (file.reference() & !RECORD_NUMBER_MASK) | number;
        if number == ROOT_RECORD {
            part.extra.root = Some(reference);
        }
        if let Some(base) = file.base_reference() {
            if base & RECORD_NUMBER_MASK >= FIRST_NORMAL_RECORD {
                part.extra.extensions.push((base, raw.to_vec()));
            }
        } else if number >= FIRST_NORMAL_RECORD {
            if file
                .record_attributes()
                .any(|a| a.attribute_type() == Some(NtfsAttributeType::AttributeList))
            {
                part.extra.bases.push((reference, raw.to_vec()));
            } else {
                part.batch.push(&file, reference, volume, false);
            }
        }
    }
    Ok(part)
}

impl Extras {
    fn merge(&mut self, part: Part, index: &mut LinkIndex, cancel: &AtomicBool) -> io::Result<()> {
        self.root = self.root.or(part.extra.root);
        self.bases.extend(part.extra.bases);
        self.extensions.extend(part.extra.extensions);
        index.append(part.batch, cancel)
    }

    // Rebuild a compact view for files with attribute lists. Map full references
    // (including sequence) so stale extensions never attach to a reused slot.
    fn finish(self, volume: &Volume, index: &mut LinkIndex, cancel: &AtomicBool) -> io::Result<()> {
        let mut positions = HashMap::new();
        let stride = volume.file_record_size() as usize;
        let mut bytes = Vec::new();
        let mut references = Vec::new();
        for (reference, record) in self.bases {
            positions.insert(reference, references.len() as u64);
            references.push(reference);
            bytes.extend(record);
        }
        for (base, mut record) in self.extensions {
            let Some(&local) = positions.get(&base) else {
                continue;
            };
            let mapped = (base & !RECORD_NUMBER_MASK) | local;
            record[32..40].copy_from_slice(&mapped.to_le_bytes());
            bytes.extend(record);
        }
        let bits = vec![255; (bytes.len() / stride).div_ceil(8)];
        let mft = build_from_parts(volume.clone(), bytes, bits);
        let mut batch = DecodedBatch::default();
        for (i, reference) in references.into_iter().enumerate() {
            check_cancel(cancel)?;
            let file = mft.record(i as u64).ok_or(io::ErrorKind::InvalidData)?;
            batch.push(&file, reference, volume, true);
        }
        index.append(batch, cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ntfs_reader::internals::test_records::*;

    #[test]
    fn free_blocks_and_partial_tail() {
        let mut bitmap = [0; 17];
        bitmap[0] = 1;
        bitmap[16] = 1;
        assert_eq!(
            allocated_spans(&bitmap, 129, 1024),
            vec![(0, 65536), (131072, 1024)]
        );
        assert_eq!(
            allocated_spans(&[255; 512], 4096, 1024),
            vec![(0, CHUNK), (CHUNK as u64, CHUNK)]
        );
    }

    #[test]
    fn cancelled_scan_stops_before_opening_volume() {
        let result = read(
            &test_volume(),
            &AtomicBool::new(true),
            2,
            &mut Timing::default(),
            &Progress::new(),
        );
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn reads_fragmented_table_with_external_bitmap() {
        let path = std::env::temp_dir().join(format!("fasttree-{}-mft.img", std::process::id()));
        let mut bytes = vec![0; 10 * CLUSTER_SIZE];
        let mut put = |number: usize, mut record: Vec<u8>, end: usize| {
            let end = add_end_marker(&mut record, end);
            finish_record(&mut record, end);
            let offset = number * RECORD_SIZE + if number >= 16 { CLUSTER_SIZE } else { 0 };
            bytes[offset..offset + RECORD_SIZE].copy_from_slice(&record);
        };
        let mut base = new_record(0, 1, 0);
        let end = add_resident_attribute(
            &mut base,
            ATTRIBUTES_OFFSET,
            NtfsAttributeType::AttributeList,
            0,
            "",
            &list_entry(NtfsAttributeType::Bitmap, "", 0, 17),
        );
        let end = add_nonresident_data_runs(
            &mut base,
            end,
            NtfsAttributeType::Data,
            "",
            0,
            7,
            (8 * CLUSTER_SIZE) as u64,
            &[0x11, 4, 0, 0x11, 4, 5],
        );
        put(0, base, end);
        let mut bits = new_record(17, 1, reference(1, 0));
        let end = add_nonresident_data_runs(
            &mut bits,
            ATTRIBUTES_OFFSET,
            NtfsAttributeType::Bitmap,
            "",
            0,
            0,
            8,
            &[0x11, 1, 9],
        );
        put(17, bits, end);
        for n in 24..=25 {
            let mut file = new_record(n, 1, 0);
            let end = add_file_name(&mut file, ATTRIBUTES_OFFSET, "test", 0);
            put(n as usize, file, end);
        }
        bytes[5 * RECORD_SIZE..6 * RECORD_SIZE].copy_from_slice(&root_record());
        bytes[9 * CLUSTER_SIZE..9 * CLUSTER_SIZE + 4].copy_from_slice(&[33, 0, 2, 1]);
        std::fs::write(&path, &bytes).unwrap();
        let volume = Volume::synthetic(&path, 4096, bytes.len() as u64, 1024, 0);
        let result = read(
            &volume,
            &AtomicBool::new(false),
            2,
            &mut Timing::default(),
            &Progress::new(),
        );
        std::fs::remove_file(path).unwrap();
        let (index, root) = result.unwrap();
        assert_eq!(root, reference(ROOT_SEQUENCE, ROOT_RECORD));
        assert_eq!(index.links.len(), 1);
        assert_eq!(index.links[0].reference, reference(1, 24));
        assert_eq!(index.skipped, 0);
    }
    #[test]
    fn split_records_match_reference_reader() {
        let mut base = new_record(FIRST_RECORD, 3, 0);
        let start = add_resident_attribute(
            &mut base,
            ATTRIBUTES_OFFSET,
            NtfsAttributeType::AttributeList,
            0,
            "",
            &[0; 32],
        );
        let end = add_file_name(&mut base, start, "first", 0);
        let end = add_end_marker(&mut base, end);
        finish_record(&mut base, end);
        let mut extension = new_record(FIRST_RECORD + 8, 2, reference(3, FIRST_RECORD));
        let end = add_file_name(&mut extension, ATTRIBUTES_OFFSET, "second", 0);
        let end = add_nonresident_data(&mut extension, end, 100);
        let end = add_end_marker(&mut extension, end);
        finish_record(&mut extension, end);
        let (volume, bytes, bitmap) =
            raw_parts([vec![base], vec![vec![0; RECORD_SIZE]; 7], vec![extension]].concat());
        let mft = build_from_parts(volume.clone(), bytes.clone(), bitmap.clone());
        let cancel = AtomicBool::new(false);
        let expected =
            DecodedBatch::decode(&mft.files().collect::<Vec<_>>(), &volume, &cancel).unwrap();
        let mut index = LinkIndex::default();
        index.prepare(mft.record_count()).unwrap();
        let mut extra = Extras::default();
        for (i, record) in bytes.chunks(8 * RECORD_SIZE).enumerate() {
            let part = decode(record, 8 * i as u64, &bitmap, &volume, &cancel).unwrap();
            extra.merge(part, &mut index, &cancel).unwrap();
        }
        extra.finish(&volume, &mut index, &cancel).unwrap();
        assert_eq!(index.links.len(), 2);
        for (link, (_, original)) in index.links.iter().zip(expected.links) {
            assert_eq!(link.name, original.name);
            assert_eq!(link.reference, original.reference);
            assert_eq!(link.logical, original.logical);
            assert_eq!(link.allocated, original.allocated);
            assert!(link.shared);
        }
    }
}
