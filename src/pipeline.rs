use crate::bs_read::ByteStreamReadBuffer;
use crate::cv_section::CompressedVectorSectionHeader;
use crate::error::Converter;
use crate::packet::PacketHeader;
use crate::point_assembler::{ColumnData, ColumnKind, PointAssembler};
use crate::{Error, Point, PointCloud, RecordDataType, Result};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{available_parallelism, Builder, JoinHandle};

#[cfg(not(feature = "crc32c"))]
use crate::crc32::Crc32;

const CHECKSUM_SIZE: u64 = 4;
const ALIGNMENT_SIZE: u64 = 4;

/// Number of pages that are read, checked and forwarded as single unit.
/// Bigger values reduce the channel overhead and increase the memory usage.
/// Smaller values keep the data in the CPU caches between the stages.
const PAGES_PER_CHUNK: u64 = 64;

/// Number of points that are decoded and assembled as single work item.
const POINTS_PER_BATCH: usize = 8192;

/// Limits for the number of parallel decoding and assembling workers.
const MIN_WORKERS: usize = 1;
const MAX_WORKERS: usize = 8;

/// Number of threads used by the other pipeline stages.
const OTHER_THREADS: usize = 4;

/// Capacities of the channels between the different pipeline stages.
const CHUNK_QUEUE_SIZE: usize = 8;
const PACKET_QUEUE_SIZE: usize = 16;
const WORK_QUEUE_SIZE: usize = 1;
const BATCH_QUEUE_SIZE: usize = 1;

/// Helper trait for owned data sources that can be moved into the reader thread.
pub trait Source: Read + Seek + Send {}
impl<T: Read + Seek + Send> Source for T {}

/// Raw pages including their CRC checksums as read from disk.
struct Chunk {
    first_page: u64,
    data: Vec<u8>,
}

/// The byte stream buffers of a single data packet.
struct Packet {
    sizes: Vec<usize>,
    data: Vec<u8>,
}

/// Undecoded data of a single byte stream for one batch of points.
struct Column {
    data: Vec<u8>,
    start_bit: usize,
}

/// A batch of byte stream data that can be decoded independently of all other batches.
struct Work {
    columns: Vec<Column>,
    count: usize,
}

/// Recycles the big buffers to avoid repeated allocations of fresh memory.
///
/// Without this the operating system has to map and zero new pages for every
/// buffer, which can be more expensive than the actual work of the stages.
struct Pool<T> {
    items: Arc<Mutex<Vec<Vec<T>>>>,
    limit: usize,
}

impl<T> Clone for Pool<T> {
    fn clone(&self) -> Self {
        Self {
            items: self.items.clone(),
            limit: self.limit,
        }
    }
}

impl<T> Pool<T> {
    fn new(limit: usize) -> Self {
        Self {
            items: Arc::new(Mutex::new(Vec::new())),
            limit,
        }
    }

    /// Returns an empty buffer with at least the requested capacity.
    fn take(&self, capacity: usize) -> Vec<T> {
        if let Ok(mut items) = self.items.lock() {
            if let Some(mut item) = items.pop() {
                item.clear();
                item.reserve(capacity);
                return item;
            }
        }
        Vec::with_capacity(capacity)
    }

    /// Returns a recycled buffer with its previous content and length.
    /// Allows resizing buffers without zeroing the memory again.
    fn take_dirty(&self) -> Vec<T> {
        if let Ok(mut items) = self.items.lock() {
            if let Some(item) = items.pop() {
                return item;
            }
        }
        Vec::new()
    }

    /// Returns a buffer for reuse without dropping or clearing its content.
    fn give(&self, item: Vec<T>) {
        if let Ok(mut items) = self.items.lock() {
            if items.len() < self.limit {
                items.push(item);
            }
        }
    }
}

/// Multithreaded pipeline that converts raw file pages into finished points.
///
/// Each stage runs in its own thread and is connected to the next stage
/// with a bounded channel that also provides the required back pressure.
/// The last stage with the expensive decoding and point assembly is
/// executed by multiple workers that are fed in a round-robin fashion.
pub struct Pipeline {
    receivers: Vec<Receiver<Result<Vec<Point>>>>,
    threads: Vec<JoinHandle<()>>,
    point_pool: Pool<Point>,
    next: usize,
    done: bool,
}

impl Pipeline {
    pub fn start(
        source: Box<dyn Source>,
        page_size: u64,
        pc: &PointCloud,
        assembler: PointAssembler,
    ) -> Result<Self> {
        if page_size <= CHECKSUM_SIZE {
            Error::invalid("Page size must be bigger than the checksum size")?
        }

        let file_offset = pc.file_offset;
        let start_page = file_offset / page_size;
        let streams = pc.prototype.len();

        let (chunk_tx, chunk_rx) = sync_channel::<Result<Chunk>>(CHUNK_QUEUE_SIZE);
        let (logical_tx, logical_rx) = sync_channel::<Result<Vec<u8>>>(CHUNK_QUEUE_SIZE);
        let (packet_tx, packet_rx) = sync_channel::<Result<Packet>>(PACKET_QUEUE_SIZE);

        let workers = worker_count();
        let mut work_senders = Vec::with_capacity(workers);
        let mut receivers = Vec::with_capacity(workers);
        let mut threads = Vec::with_capacity(workers + OTHER_THREADS);

        let chunk_pool = Pool::<u8>::new(CHUNK_QUEUE_SIZE + 4);
        let packet_pool = Pool::<u8>::new(PACKET_QUEUE_SIZE + 4);
        let column_pool = Pool::<u8>::new(streams * (workers + 4));
        let point_pool = Pool::<Point>::new(workers * (WORK_QUEUE_SIZE + BATCH_QUEUE_SIZE + 2));

        let pc = Arc::new(pc.clone());
        let assembler = Arc::new(assembler);
        for i in 0..workers {
            let (work_tx, work_rx) = sync_channel::<Result<Work>>(WORK_QUEUE_SIZE);
            let (point_tx, point_rx) = sync_channel::<Result<Vec<Point>>>(BATCH_QUEUE_SIZE);
            let pc = pc.clone();
            let assembler = assembler.clone();
            let point_pool = point_pool.clone();
            let column_pool = column_pool.clone();
            let name = format!("e57-worker-{i}");
            threads.push(spawn(&name, move || {
                report(
                    decode_and_assemble(
                        &work_rx,
                        &point_tx,
                        &pc,
                        &assembler,
                        &point_pool,
                        &column_pool,
                    ),
                    &point_tx,
                );
            })?);
            work_senders.push(work_tx);
            receivers.push(point_rx);
        }

        let read_pool = chunk_pool.clone();
        threads.push(spawn("e57-pages", move || {
            report(
                read_pages(source, page_size, start_page, &chunk_tx, &read_pool),
                &chunk_tx,
            );
        })?);

        threads.push(spawn("e57-crc", move || {
            report(
                check_crc(&chunk_rx, &logical_tx, page_size, start_page),
                &logical_tx,
            );
        })?);

        let section_pool = packet_pool.clone();
        threads.push(spawn("e57-sections", move || {
            report(
                read_packets(
                    logical_rx,
                    &packet_tx,
                    page_size,
                    file_offset,
                    streams,
                    &chunk_pool,
                    &section_pool,
                ),
                &packet_tx,
            );
        })?);

        let split_pc = pc.clone();
        threads.push(spawn("e57-split", move || {
            let mut dispatcher = Dispatcher {
                senders: work_senders,
                next: 0,
            };
            let result = split_packets(
                &packet_rx,
                &mut dispatcher,
                &split_pc,
                &packet_pool,
                &column_pool,
            );
            if let Err(err) = result {
                dispatcher.fail(err);
            }
        })?);

        Ok(Self {
            receivers,
            threads,
            point_pool,
            next: 0,
            done: false,
        })
    }

    /// Returns the next batch of finished points or None if the pipeline is done.
    pub fn next_batch(&mut self) -> Option<Result<Vec<Point>>> {
        if self.done {
            return None;
        }

        // The work is distributed round-robin, so the results
        // must be collected in exactly the same order.
        let receiver = self.receivers.get(self.next)?;
        self.next = (self.next + 1) % self.receivers.len();
        match receiver.recv() {
            Ok(batch) => Some(batch),
            Err(_) => {
                self.done = true;
                None
            }
        }
    }

    /// Returns a fully consumed batch buffer for reuse by the workers.
    pub fn recycle(&self, buffer: Vec<Point>) {
        self.point_pool.give(buffer);
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // Dropping the receivers will make the workers fail to send,
        // which will terminate all stages one after another.
        self.receivers.clear();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// Number of worker threads for the decoding and point assembly.
fn worker_count() -> usize {
    let cores = available_parallelism().map(|c| c.get()).unwrap_or(1);
    cores
        .saturating_sub(OTHER_THREADS)
        .clamp(MIN_WORKERS, MAX_WORKERS)
}

/// Distributes the work items round-robin over all workers.
struct Dispatcher {
    senders: Vec<SyncSender<Result<Work>>>,
    next: usize,
}

impl Dispatcher {
    /// Sends a work item to the next worker and returns false if the pipeline was stopped.
    fn send(&mut self, work: Work) -> bool {
        let sender = &self.senders[self.next];
        self.next = (self.next + 1) % self.senders.len();
        sender.send(Ok(work)).is_ok()
    }

    /// Sends an error to the worker that would have received the next work item.
    fn fail(&mut self, err: Error) {
        let _ = self.senders[self.next].send(Err(err));
    }
}

fn spawn(name: &str, task: impl FnOnce() + Send + 'static) -> Result<JoinHandle<()>> {
    Builder::new()
        .name(name.to_string())
        .spawn(task)
        .read_err("Failed to start pipeline thread")
}

/// Forwards the error of a failed stage to the next stage.
fn report<T>(result: Result<()>, sender: &SyncSender<Result<T>>) {
    if let Err(err) = result {
        let _ = sender.send(Err(err));
    }
}

/// Converts a physical file offset into a logical offset without the checksum bytes.
fn logical_offset(physical: u64, page_size: u64) -> u64 {
    physical - (physical / page_size) * CHECKSUM_SIZE
}

/// First stage: Reads the raw pages of the file from disk.
fn read_pages(
    mut source: Box<dyn Source>,
    page_size: u64,
    start_page: u64,
    sender: &SyncSender<Result<Chunk>>,
    pool: &Pool<u8>,
) -> Result<()> {
    let start_offset = start_page * page_size;
    source
        .seek(SeekFrom::Start(start_offset))
        .read_err("Failed to seek to the point cloud data of the file")?;

    let chunk_size = (page_size * PAGES_PER_CHUNK) as usize;
    let mut page = start_page;
    loop {
        let mut data = pool.take_dirty();
        data.resize(chunk_size, 0);
        let read = read_full(&mut source, &mut data)?;
        if read == 0 {
            return Ok(());
        }
        if !(read as u64).is_multiple_of(page_size) {
            Error::invalid("File appears to be truncated: found incomplete last page")?
        }
        data.truncate(read);
        let pages = read as u64 / page_size;
        let chunk = Chunk {
            first_page: page,
            data,
        };
        if sender.send(Ok(chunk)).is_err() {
            return Ok(());
        }
        page += pages;
    }
}

/// Reads as much data as possible and returns the number of read bytes.
fn read_full(source: &mut impl Read, buffer: &mut [u8]) -> Result<usize> {
    let mut read = 0;
    while read < buffer.len() {
        match source.read(&mut buffer[read..]) {
            Ok(0) => break,
            Ok(size) => read += size,
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => Err(err).read_err("Failed to read pages from file")?,
        }
    }
    Ok(read)
}

/// Second stage: Validates the checksums and strips them from the pages.
fn check_crc(
    receiver: &Receiver<Result<Chunk>>,
    sender: &SyncSender<Result<Vec<u8>>>,
    page_size: u64,
    start_page: u64,
) -> Result<()> {
    let page_size = page_size as usize;
    let data_size = page_size - CHECKSUM_SIZE as usize;

    #[cfg(not(feature = "crc32c"))]
    let mut crc = Crc32::new();

    // Only used to detect gaps in the incoming page numbers
    let mut expected_page = start_page;

    while let Ok(chunk) = receiver.recv() {
        let chunk = chunk?;
        if chunk.first_page != expected_page {
            Error::internal("Received pages in unexpected order")?
        }
        let pages = chunk.data.len() / page_size;
        let mut data = chunk.data;
        for i in 0..pages {
            let start = i * page_size;
            let page = &data[start..start + data_size];
            let expected_checksum = &data[start + data_size..start + page_size];

            // Simple & slower default included SW implementation
            #[cfg(not(feature = "crc32c"))]
            let checksum = crc.calculate(page);

            // Optional faster external crate with HW support
            #[cfg(feature = "crc32c")]
            let checksum = crc32c::crc32c(page);

            // The standard says all binary values are stored as little endian,
            // but for some reason E57 files contain the checksum in big endian order.
            let calculated_checksum = checksum.to_be_bytes();

            if expected_checksum != calculated_checksum {
                let page = chunk.first_page + i as u64;
                Error::invalid(format!(
                    "Detected invalid checksum (expected: {expected_checksum:?}, actual: {calculated_checksum:?}) for page {page}"
                ))?
            }

            // Remove the checksum bytes by compacting the pages in place
            data.copy_within(start..start + data_size, i * data_size);
        }
        data.truncate(pages * data_size);
        expected_page += pages as u64;
        if sender.send(Ok(data)).is_err() {
            return Ok(());
        }
    }
    Ok(())
}

/// Provides a logical byte stream on top of the validated pages of the CRC stage.
struct PageStream {
    receiver: Receiver<Result<Vec<u8>>>,
    pool: Pool<u8>,
    buffer: Vec<u8>,
    offset: usize,
    logical_pos: u64,
    error: Option<Error>,
}

impl PageStream {
    fn new(
        receiver: Receiver<Result<Vec<u8>>>,
        pool: Pool<u8>,
        page_size: u64,
        start_page: u64,
    ) -> Self {
        Self {
            receiver,
            pool,
            buffer: Vec::new(),
            offset: 0,
            logical_pos: start_page * (page_size - CHECKSUM_SIZE),
            error: None,
        }
    }

    fn logical_pos(&self) -> u64 {
        self.logical_pos
    }

    /// Receives the next chunk of logical data and returns false at the end of the stream.
    fn fetch(&mut self) -> Result<bool> {
        match self.receiver.recv() {
            Ok(Ok(data)) => {
                let old = std::mem::replace(&mut self.buffer, data);
                self.pool.give(old);
                self.offset = 0;
                Ok(true)
            }
            Ok(Err(err)) => Err(err),
            Err(_) => Ok(false),
        }
    }

    /// Skips the requested number of logical bytes.
    fn skip(&mut self, bytes: u64) -> Result<()> {
        let mut remaining = bytes;
        while remaining > 0 {
            while self.offset >= self.buffer.len() {
                if !self.fetch()? {
                    Error::invalid("File appears to be truncated: cannot skip requested bytes")?
                }
            }
            let available = (self.buffer.len() - self.offset) as u64;
            let skipped = available.min(remaining);
            self.offset += skipped as usize;
            self.logical_pos += skipped;
            remaining -= skipped;
        }
        Ok(())
    }

    /// Skips forward to the requested logical offset.
    fn skip_to(&mut self, logical_offset: u64) -> Result<()> {
        if logical_offset < self.logical_pos {
            Error::internal("Cannot seek backwards in the parallel reader pipeline")?
        }
        self.skip(logical_offset - self.logical_pos)
    }

    /// Replaces generic IO errors with the original error of an earlier pipeline stage.
    fn resolve<T>(&mut self, result: Result<T>) -> Result<T> {
        match result {
            Ok(value) => Ok(value),
            Err(err) => Err(self.error.take().unwrap_or(err)),
        }
    }
}

impl Read for PageStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.offset >= self.buffer.len() {
            match self.fetch() {
                Ok(true) => {}
                Ok(false) => return Ok(0),
                Err(err) => {
                    self.error = Some(err);
                    return Err(std::io::Error::other("Failed to receive validated pages"));
                }
            }
        }
        let available = self.buffer.len() - self.offset;
        let size = available.min(buf.len());
        buf[..size].copy_from_slice(&self.buffer[self.offset..self.offset + size]);
        self.offset += size;
        self.logical_pos += size as u64;
        Ok(size)
    }
}

/// Third stage: Extracts the byte stream buffers of all data packets of the section.
fn read_packets(
    receiver: Receiver<Result<Vec<u8>>>,
    sender: &SyncSender<Result<Packet>>,
    page_size: u64,
    file_offset: u64,
    streams: usize,
    chunk_pool: &Pool<u8>,
    packet_pool: &Pool<u8>,
) -> Result<()> {
    let start_page = file_offset / page_size;
    let mut stream = PageStream::new(receiver, chunk_pool.clone(), page_size, start_page);

    // Read the header of the compressed vector section
    let section_start = logical_offset(file_offset, page_size);
    stream.skip_to(section_start)?;
    let result = CompressedVectorSectionHeader::read(&mut stream);
    let header = stream.resolve(result)?;
    let section_end = section_start + header.section_length;
    stream.skip_to(logical_offset(header.data_offset, page_size))?;

    let mut sizes = vec![0_usize; streams];
    loop {
        // Skip to the next 4-byte-aligned offset and stop at the end of the section
        let aligned = stream.logical_pos().next_multiple_of(ALIGNMENT_SIZE);
        if aligned >= section_end {
            return Ok(());
        }
        stream.skip_to(aligned)?;

        let result = PacketHeader::read(&mut stream);
        match stream.resolve(result)? {
            // Just skip over index and ignored packets
            PacketHeader::Index(header) => stream.skip(header.packet_length)?,
            PacketHeader::Ignored(header) => stream.skip(header.packet_length)?,
            PacketHeader::Data(header) => {
                if header.bytestream_count as usize != streams {
                    Error::invalid("Bytestream count does not match prototype size")?
                }

                // Read byte stream sizes
                let mut total = 0;
                for size in sizes.iter_mut() {
                    let mut buf = [0_u8; 2];
                    let result = stream
                        .read_exact(&mut buf)
                        .read_err("Failed to read data packet buffer sizes");
                    stream.resolve(result)?;
                    *size = u16::from_le_bytes(buf) as usize;
                    total += *size;
                }

                // Read the data of all byte stream buffers
                let mut data = packet_pool.take_dirty();
                data.resize(total, 0);
                let result = stream
                    .read_exact(&mut data)
                    .read_err("Failed to read data packet buffers");
                stream.resolve(result)?;

                let packet = Packet {
                    sizes: sizes.clone(),
                    data,
                };
                if sender.send(Ok(packet)).is_err() {
                    return Ok(());
                }
            }
        }
    }
}

/// Accumulates the undecoded data of a single byte stream over multiple packets.
struct StreamBuffer {
    data: Vec<u8>,
    bit_offset: usize,
    bit_size: usize,
}

impl StreamBuffer {
    /// Number of complete values that can be decoded from the buffered data.
    /// Returns `usize::MAX` for records that are generated without any data.
    fn available(&self) -> usize {
        let bits = self.data.len() * 8 - self.bit_offset;
        bits.checked_div(self.bit_size).unwrap_or(usize::MAX)
    }

    /// Splits off the data of the requested number of values and keeps the rest.
    fn split(&mut self, count: usize, pool: &Pool<u8>) -> Column {
        if self.bit_size == 0 {
            return Column {
                data: Vec::new(),
                start_bit: 0,
            };
        }
        let start_bit = self.bit_offset;
        let end_bit = start_bit + count * self.bit_size;
        let keep = end_bit / 8;
        self.bit_offset = end_bit % 8;

        // The remaining data is usually very small and moved into a recycled buffer
        let mut rest = pool.take(self.data.len() - keep);
        rest.extend_from_slice(&self.data[keep..]);
        let mut data = std::mem::replace(&mut self.data, rest);

        // Keep the byte that contains the last bits of this batch
        data.truncate(end_bit.div_ceil(8));
        Column { data, start_bit }
    }
}

/// Fourth stage: Splits the packet data into independent batches of byte streams.
fn split_packets(
    receiver: &Receiver<Result<Packet>>,
    dispatcher: &mut Dispatcher,
    pc: &PointCloud,
    packet_pool: &Pool<u8>,
    column_pool: &Pool<u8>,
) -> Result<()> {
    let mut buffers: Vec<StreamBuffer> = pc
        .prototype
        .iter()
        .map(|r| StreamBuffer {
            data: Vec::new(),
            bit_offset: 0,
            bit_size: r.data_type.bit_size(),
        })
        .collect();
    let mut extracted = 0_u64;

    while let Ok(packet) = receiver.recv() {
        let packet = packet?;
        if packet.sizes.len() != buffers.len() {
            Error::internal("Received packet with unexpected number of byte streams")?
        }

        // Append the data of the packet to the buffers of the byte streams
        let mut offset = 0;
        for (buffer, size) in buffers.iter_mut().zip(packet.sizes.iter()) {
            buffer
                .data
                .extend_from_slice(&packet.data[offset..offset + size]);
            offset += size;
        }
        packet_pool.give(packet.data);

        // Dispatch as many full batches as possible
        while extracted < pc.records {
            let count = batch_size(&buffers, pc.records - extracted);
            if count < POINTS_PER_BATCH {
                break;
            }
            extracted += count as u64;
            let work = make_work(&mut buffers, count, column_pool);
            if !dispatcher.send(work) {
                return Ok(());
            }
        }
    }

    // Dispatch the remaining points at the end of the section
    while extracted < pc.records {
        let count = batch_size(&buffers, pc.records - extracted);
        if count == 0 {
            Error::invalid("File appears to be truncated: point cloud data ended too early")?
        }
        extracted += count as u64;
        let work = make_work(&mut buffers, count, column_pool);
        if !dispatcher.send(work) {
            return Ok(());
        }
    }
    Ok(())
}

/// Returns the number of points that can be extracted from the buffered data.
fn batch_size(buffers: &[StreamBuffer], remaining: u64) -> usize {
    let available = buffers
        .iter()
        .map(|b| b.available())
        .min()
        .unwrap_or(0)
        .min(POINTS_PER_BATCH);
    if available as u64 > remaining {
        remaining as usize
    } else {
        available
    }
}

fn make_work(buffers: &mut [StreamBuffer], count: usize, pool: &Pool<u8>) -> Work {
    let columns = buffers.iter_mut().map(|b| b.split(count, pool)).collect();
    Work { columns, count }
}

/// Fifth stage: Decodes the byte streams and assembles the finished points.
fn decode_and_assemble(
    receiver: &Receiver<Result<Work>>,
    sender: &SyncSender<Result<Vec<Point>>>,
    pc: &PointCloud,
    assembler: &PointAssembler,
    point_pool: &Pool<Point>,
    column_pool: &Pool<u8>,
) -> Result<()> {
    let streams = pc.prototype.len();
    let kinds = assembler.column_kinds();
    let mut columns: Vec<ColumnData> = (0..streams).map(|_| ColumnData::default()).collect();

    while let Ok(work) = receiver.recv() {
        let work = work?;
        if work.columns.len() != streams {
            Error::internal("Received work item with unexpected number of byte streams")?
        }

        for (i, column) in work.columns.into_iter().enumerate() {
            let data = unpack_column(
                column,
                &pc.prototype[i].data_type,
                work.count,
                kinds[i],
                &mut columns[i],
            )?;
            column_pool.give(data);
        }

        let mut points = point_pool.take(work.count);
        assembler.assemble_batch(&columns, work.count, &mut points)?;

        if sender.send(Ok(points)).is_err() {
            return Ok(());
        }
    }
    Ok(())
}

/// Decodes the requested number of values from the byte stream data of a single record.
/// Returns the byte stream buffer so it can be reused for the next batches.
fn unpack_column(
    column: Column,
    data_type: &RecordDataType,
    count: usize,
    kind: ColumnKind,
    output: &mut ColumnData,
) -> Result<Vec<u8>> {
    let bits = data_type.bit_size();
    let mut bs = ByteStreamReadBuffer::from_parts(column.data, column.start_bit);
    match kind {
        ColumnKind::Unused => {}
        ColumnKind::Float => {
            let values = &mut output.floats;
            values.clear();
            values.reserve(count);
            match *data_type {
                RecordDataType::Single { .. } => bs.extract_all(bits, |data| {
                    if values.len() < count {
                        values.push(f32::from_bits(data as u32) as f64);
                    }
                }),
                RecordDataType::Double { .. } => bs.extract_all(bits, |data| {
                    if values.len() < count {
                        values.push(f64::from_bits(data));
                    }
                }),
                RecordDataType::Integer { min, .. } => {
                    if bits == 0 {
                        // If the bit size of an record is zero, there is no data to unpack.
                        // Since this can only happen when min=max we know that min is the value.
                        values.resize(count, min as f64);
                    } else {
                        bs.extract_all(bits, |data| {
                            if values.len() < count {
                                values.push((data as i64).wrapping_add(min) as f64);
                            }
                        });
                    }
                }
                RecordDataType::ScaledInteger {
                    min, scale, offset, ..
                } => {
                    if bits == 0 {
                        // See comment above for integers!
                        values.resize(count, min as f64 * scale + offset);
                    } else {
                        bs.extract_all(bits, |data| {
                            if values.len() < count {
                                let int = (data as i64).wrapping_add(min);
                                values.push(int as f64 * scale + offset);
                            }
                        });
                    }
                }
            }
            if values.len() != count {
                Error::internal("Failed to decode the expected number of values")?
            }
        }
        ColumnKind::Int => {
            let values = &mut output.ints;
            values.clear();
            values.reserve(count);
            match *data_type {
                RecordDataType::Single { .. } => bs.extract_all(bits, |data| {
                    if values.len() < count {
                        values.push(f32::from_bits(data as u32) as i64);
                    }
                }),
                RecordDataType::Double { .. } => bs.extract_all(bits, |data| {
                    if values.len() < count {
                        values.push(f64::from_bits(data) as i64);
                    }
                }),
                RecordDataType::Integer { min, .. } => {
                    if bits == 0 {
                        values.resize(count, min);
                    } else {
                        bs.extract_all(bits, |data| {
                            if values.len() < count {
                                values.push((data as i64).wrapping_add(min));
                            }
                        });
                    }
                }
                RecordDataType::ScaledInteger {
                    min, scale, offset, ..
                } => {
                    if bits == 0 {
                        values.resize(count, (min as f64 * scale + offset) as i64);
                    } else {
                        bs.extract_all(bits, |data| {
                            if values.len() < count {
                                let int = (data as i64).wrapping_add(min);
                                values.push((int as f64 * scale + offset) as i64);
                            }
                        });
                    }
                }
            }
            if values.len() != count {
                Error::internal("Failed to decode the expected number of values")?
            }
        }
    }
    Ok(bs.into_buffer())
}
