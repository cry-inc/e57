use crate::error::Converter;
use crate::pipeline::{Pipeline, Source};
use crate::point_assembler::{Options, PointAssembler};
use crate::{Error, Header, Point, PointCloud, Result};
use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::path::Path;

/// Parallel version of the simple iterator over all normalized points of a point cloud.
///
/// It provides the same points and options as [`PointCloudReaderSimple`](crate::PointCloudReaderSimple),
/// but uses a multithreaded pipeline internally to speed up reading bigger point clouds.
/// Because of the required threads it cannot borrow the reader of an [`E57Reader`](crate::E57Reader)
/// and needs its own data source, which is typically a second handle for the same file.
///
/// All options must be set before the first point is read, later changes are ignored.
pub struct PointCloudReaderParallelSimple {
    pc: PointCloud,
    page_size: u64,
    options: Options,
    source: Option<Box<dyn Source>>,
    pipeline: Option<Pipeline>,
    points: Vec<Point>,
    consumed: usize,
    read: u64,
    done: bool,
}

impl PointCloudReaderParallelSimple {
    /// Creates a new parallel reader for the supplied point cloud.
    ///
    /// The reader must provide the data of the same E57 file that
    /// was used to obtain the supplied point cloud descriptor.
    pub fn new<T: Read + Seek + Send + 'static>(mut reader: T, pc: &PointCloud) -> Result<Self> {
        reader
            .rewind()
            .read_err("Failed to seek to the start of the file")?;
        let header = Header::read(&mut reader)?;
        Ok(Self {
            pc: pc.clone(),
            page_size: header.page_size,
            options: Options::default(),
            source: Some(Box::new(reader)),
            pipeline: None,
            points: Vec::new(),
            consumed: 0,
            read: 0,
            done: false,
        })
    }

    /// Creates a new parallel reader for the supplied point cloud of an E57 file.
    pub fn from_file(path: impl AsRef<Path>, pc: &PointCloud) -> Result<Self> {
        let file = File::open(path).read_err("Unable to open file")?;

        // Use a bigger buffer than the 8 KB default to reduce
        // the number of syscalls when reading big files sequentially.
        let reader = BufReader::with_capacity(256 * 1024, file);

        Self::new(reader, pc)
    }

    /// If enabled, the iterator will automatically convert spherical to Cartesian coordinates.
    /// Will only replace fully invalid Cartesian coordinates and do nothing otherwise.
    /// Default setting is enabled.
    pub fn spherical_to_cartesian(&mut self, enable: bool) {
        self.options.s2c = enable;
    }

    /// If enabled, the iterator will automatically convert Cartesian to spherical coordinates.
    /// Will only replace fully invalid spherical coordinates and do nothing otherwise.
    /// Default setting is disabled.
    pub fn cartesian_to_spherical(&mut self, enable: bool) {
        self.options.c2s = enable;
    }

    /// If enabled, the iterator will automatically convert intensity to grey colors.
    /// Will only replace fully invalid color values and do nothing otherwise.
    /// Default setting is enabled.
    pub fn intensity_to_color(&mut self, enable: bool) {
        self.options.i2c = enable;
    }

    /// If enabled, the iterator will automatically normalize intensity to a range between 0 and 1.
    /// Default setting is enabled. If disabled, the original intensity value is returned as f32.
    /// See also [`PointCloud::intensity_limits`] and [`Point::intensity`] for more information.
    pub fn normalize_intensity(&mut self, enable: bool) {
        self.options.ni = enable;
    }

    /// If enabled, the iterator will automatically normalize color values to a range between 0 and 1.
    /// Default setting is enabled. If disabled, the original color values are returned as f32.
    /// See also [`PointCloud::color_limits`] and [`Color`](crate::Color) for more information.
    pub fn normalize_color(&mut self, enable: bool) {
        self.options.nc = enable;
    }

    /// If enabled, the iterator will apply the point cloud pose to the Cartesian coordinates.
    /// Default setting is enabled.
    pub fn apply_pose(&mut self, enable: bool) {
        self.options.transform = enable;
    }

    /// Starts the pipeline threads with the currently configured options.
    fn start(&mut self) -> Result<()> {
        let source = self
            .source
            .take()
            .internal_err("Cannot start the reader pipeline twice")?;
        let assembler = PointAssembler::new(&self.pc, self.options)?;
        let pipeline = Pipeline::start(source, self.page_size, &self.pc, assembler)?;
        self.pipeline = Some(pipeline);
        Ok(())
    }

    fn next_point(&mut self) -> Result<Point> {
        loop {
            if let Some(point) = self.points.get(self.consumed) {
                // Moving the point out of the buffer is not possible,
                // but cloning is just as cheap as it contains no heap data.
                let point = point.clone();
                self.consumed += 1;
                return Ok(point);
            }
            let pipeline = self
                .pipeline
                .as_mut()
                .internal_err("Cannot read points before the pipeline was started")?;
            match pipeline.next_batch() {
                Some(Ok(points)) => {
                    let old = std::mem::replace(&mut self.points, points);
                    self.consumed = 0;
                    pipeline.recycle(old);
                }
                Some(Err(err)) => return Err(err),
                None => Error::invalid(
                    "File appears to be truncated: point cloud data ended before the last point",
                )?,
            }
        }
    }
}

impl Iterator for PointCloudReaderParallelSimple {
    /// Each iterator item is a result for an extracted point.
    type Item = Result<Point>;

    /// Returns the next available point or None if the end was reached.
    fn next(&mut self) -> Option<Self::Item> {
        // Already read all points or aborted because of an error?
        if self.read >= self.pc.records || self.done {
            return None;
        }

        // Start the pipeline threads when the first point is requested
        if self.pipeline.is_none() {
            if let Err(err) = self.start() {
                self.done = true;
                return Some(Err(err));
            }
        }

        match self.next_point() {
            Ok(point) => {
                self.read += 1;
                Some(Ok(point))
            }
            Err(err) => {
                self.done = true;
                Some(Err(err))
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let overall = self.pc.records;
        let remaining = overall - self.read;
        (remaining as usize, Some(remaining as usize))
    }
}
