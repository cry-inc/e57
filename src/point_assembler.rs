use crate::error::Converter;
use crate::{
    CartesianCoordinate, Color, ColorLimits, Error, Point, PointCloud, Record, RecordDataType,
    RecordName, RecordValue, Result, SphericalCoordinate, Transform, Translation,
};

/// User configurable options of the parallel simple point cloud reader.
#[derive(Clone, Copy)]
pub struct Options {
    /// Apply pose to coordinates?
    pub transform: bool,
    /// Convert spherical to Cartesian coordinates?
    pub s2c: bool,
    /// Convert Cartesian to spherical coordinates?
    pub c2s: bool,
    /// Use intensity as color fallback?
    pub i2c: bool,
    /// Normalize intensity?
    pub ni: bool,
    /// Normalize color?
    pub nc: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            transform: true,
            s2c: true,
            c2s: false,
            i2c: true,
            ni: true,
            nc: true,
        }
    }
}

struct Indices {
    cartesian: Option<(usize, usize, usize)>,
    cartesian_invalid: Option<usize>,
    spherical: Option<(usize, usize, usize)>,
    spherical_invalid: Option<usize>,
    color: Option<(usize, usize, usize)>,
    color_invalid: Option<usize>,
    intensity: Option<usize>,
    intensity_invalid: Option<usize>,
    row: Option<usize>,
    column: Option<usize>,
}

/// Describes how the values of a single prototype record must be decoded.
#[derive(Clone, Copy, PartialEq)]
pub enum ColumnKind {
    /// The record is not required to assemble the points.
    Unused,
    /// The values are needed as floating point numbers.
    Float,
    /// The values are needed as integers.
    Int,
}

/// Decoded values of a single prototype record for one batch of points.
#[derive(Default)]
pub struct ColumnData {
    pub floats: Vec<f64>,
    pub ints: Vec<i64>,
}

/// Converts raw point values into normalized and post-processed points.
///
/// This is a stateless copy of the point extraction logic of the
/// single threaded simple reader that can be moved between threads.
pub struct PointAssembler {
    prototype: Vec<Record>,
    indices: Indices,
    options: Options,
    rotation: [f64; 9],
    translation: Translation,
    intensity_range: Option<Range>,
    red_range: Option<Range>,
    green_range: Option<Range>,
    blue_range: Option<Range>,
}

impl PointAssembler {
    pub fn new(pc: &PointCloud, options: Options) -> Result<Self> {
        let (rotation, translation) = Self::prepare_transform(pc);
        Ok(Self {
            prototype: pc.prototype.clone(),
            indices: Self::prepare_indices(pc),
            options,
            rotation,
            translation,
            intensity_range: Range::intensity_from_pointcloud(pc)?,
            red_range: Range::red_from_pointcloud(pc)?,
            green_range: Range::green_from_pointcloud(pc)?,
            blue_range: Range::blue_from_pointcloud(pc)?,
        })
    }

    fn prepare_transform(pc: &PointCloud) -> ([f64; 9], Translation) {
        let t = if let Some(t) = &pc.transform {
            t.clone()
        } else {
            Transform::default()
        };
        let q = &t.rotation;
        (
            [
                q.w * q.w + q.x * q.x - q.y * q.y - q.z * q.z,
                2.0 * (q.x * q.y + q.w * q.z),
                2.0 * (q.x * q.z - q.w * q.y),
                2.0 * (q.x * q.y - q.w * q.z),
                q.w * q.w + q.y * q.y - q.x * q.x - q.z * q.z,
                2.0 * (q.y * q.z + q.w * q.x),
                2.0 * (q.x * q.z + q.w * q.y),
                2.0 * (q.y * q.z - q.w * q.x),
                q.w * q.w + q.z * q.z - q.x * q.x - q.y * q.y,
            ],
            t.translation,
        )
    }

    fn prepare_indices(pc: &PointCloud) -> Indices {
        let fi = |name: RecordName| -> Option<usize> {
            pc.prototype.iter().position(|r| r.name == name)
        };
        let cx = fi(RecordName::CartesianX);
        let cy = fi(RecordName::CartesianY);
        let cz = fi(RecordName::CartesianZ);
        let cartesian = match (cx, cy, cz) {
            (Some(cx), Some(cy), Some(cz)) => Some((cx, cy, cz)),
            _ => None,
        };
        let sr = fi(RecordName::SphericalRange);
        let sa = fi(RecordName::SphericalAzimuth);
        let se = fi(RecordName::SphericalElevation);
        let spherical = match (sr, sa, se) {
            (Some(sr), Some(sa), Some(se)) => Some((sr, sa, se)),
            _ => None,
        };
        let red = fi(RecordName::ColorRed);
        let green = fi(RecordName::ColorGreen);
        let blue = fi(RecordName::ColorBlue);
        let color = match (red, green, blue) {
            (Some(red), Some(green), Some(blue)) => Some((red, green, blue)),
            _ => None,
        };
        Indices {
            cartesian,
            cartesian_invalid: fi(RecordName::CartesianInvalidState),
            spherical,
            spherical_invalid: fi(RecordName::SphericalInvalidState),
            color,
            color_invalid: fi(RecordName::IsColorInvalid),
            intensity: fi(RecordName::Intensity),
            intensity_invalid: fi(RecordName::IsIntensityInvalid),
            row: fi(RecordName::RowIndex),
            column: fi(RecordName::ColumnIndex),
        }
    }

    #[inline]
    fn normalize_value(&self, enabled: bool, value: f64, range: &Option<Range>) -> f32 {
        if enabled {
            if let Some(range) = range {
                range.normalize(value)
            } else {
                // Return zero for point clouds without proper range
                0.0
            }
        } else {
            value as f32
        }
    }

    /// Applies all enabled conversions and the pose to an assembled point.
    pub fn post_process(&self, p: &mut Point) {
        if self.options.s2c {
            convert_to_cartesian(p);
        }
        if self.options.c2s {
            convert_to_spherical(p);
        }
        if self.options.i2c {
            convert_intensity(p);
        }
        if self.options.transform {
            transform_point(p, &self.rotation, &self.translation);
        }
    }

    /// Returns for each prototype record how its values need to be decoded.
    pub fn column_kinds(&self) -> Vec<ColumnKind> {
        let mut kinds = vec![ColumnKind::Unused; self.prototype.len()];
        let ind = &self.indices;
        for triple in [ind.cartesian, ind.spherical, ind.color]
            .into_iter()
            .flatten()
        {
            kinds[triple.0] = ColumnKind::Float;
            kinds[triple.1] = ColumnKind::Float;
            kinds[triple.2] = ColumnKind::Float;
        }
        if let Some(i) = ind.intensity {
            kinds[i] = ColumnKind::Float;
        }
        let ints = [
            ind.cartesian_invalid,
            ind.spherical_invalid,
            ind.color_invalid,
            ind.intensity_invalid,
            ind.row,
            ind.column,
        ];
        for i in ints.into_iter().flatten() {
            kinds[i] = ColumnKind::Int;
        }
        kinds
    }

    /// Converts a batch of already decoded values into normalized and post-processed points.
    ///
    /// This is the columnar equivalent of [`PointAssembler::assemble`] that avoids
    /// the repeated data type dispatching and validation for each single value.
    pub fn assemble_batch(
        &self,
        columns: &[ColumnData],
        count: usize,
        output: &mut Vec<Point>,
    ) -> Result<()> {
        let ind = &self.indices;
        let cartesian = float_triple(columns, ind.cartesian, count)?;
        let spherical = float_triple(columns, ind.spherical, count)?;
        let color = float_triple(columns, ind.color, count)?;
        let intensity = floats(columns, ind.intensity, count)?;
        let cartesian_invalid = ints(columns, ind.cartesian_invalid, count)?;
        let spherical_invalid = ints(columns, ind.spherical_invalid, count)?;
        let color_invalid = ints(columns, ind.color_invalid, count)?;
        let intensity_invalid = ints(columns, ind.intensity_invalid, count)?;
        let rows = ints(columns, ind.row, count)?;
        let columns_ind = ints(columns, ind.column, count)?;

        output.reserve(count);
        for i in 0..count {
            let mut point = Point {
                cartesian: assemble_cartesian(cartesian, cartesian_invalid, i)?,
                spherical: assemble_spherical(spherical, spherical_invalid, i)?,
                color: self.assemble_color(color, color_invalid, i)?,
                intensity: self.assemble_intensity(intensity, intensity_invalid, i)?,
                row: rows.map(|v| v[i]).unwrap_or(-1),
                column: columns_ind.map(|v| v[i]).unwrap_or(-1),
            };
            self.post_process(&mut point);
            output.push(point);
        }
        Ok(())
    }

    fn assemble_color(
        &self,
        color: Option<Triple>,
        invalid: Option<&[i64]>,
        i: usize,
    ) -> Result<Option<Color>> {
        let Some((red, green, blue)) = color else {
            return Ok(None);
        };
        let state = invalid.map(|v| v[i]).unwrap_or(0);
        if state == 0 {
            Ok(Some(Color {
                red: self.normalize_value(self.options.nc, red[i], &self.red_range),
                green: self.normalize_value(self.options.nc, green[i], &self.green_range),
                blue: self.normalize_value(self.options.nc, blue[i], &self.blue_range),
            }))
        } else if state == 1 {
            Ok(None)
        } else {
            Error::invalid(format!(
                "Color invalid state contains invalid value: {state}"
            ))
        }
    }

    fn assemble_intensity(
        &self,
        intensity: Option<&[f64]>,
        invalid: Option<&[i64]>,
        i: usize,
    ) -> Result<Option<f32>> {
        let Some(intensity) = intensity else {
            return Ok(None);
        };
        let state = invalid.map(|v| v[i]).unwrap_or(0);
        if state == 0 {
            let value = self.normalize_value(self.options.ni, intensity[i], &self.intensity_range);
            Ok(Some(value))
        } else if state == 1 {
            Ok(None)
        } else {
            Error::invalid(format!(
                "Intensity invalid state contains invalid value: {state}"
            ))
        }
    }
}

type Triple<'a> = (&'a [f64], &'a [f64], &'a [f64]);

fn floats(columns: &[ColumnData], index: Option<usize>, count: usize) -> Result<Option<&[f64]>> {
    let Some(index) = index else {
        return Ok(None);
    };
    let column = columns.get(index).internal_err("Found missing column")?;
    if column.floats.len() < count {
        Error::internal("Found incomplete column")?
    }
    Ok(Some(&column.floats[..count]))
}

fn ints(columns: &[ColumnData], index: Option<usize>, count: usize) -> Result<Option<&[i64]>> {
    let Some(index) = index else {
        return Ok(None);
    };
    let column = columns.get(index).internal_err("Found missing column")?;
    if column.ints.len() < count {
        Error::internal("Found incomplete column")?
    }
    Ok(Some(&column.ints[..count]))
}

fn float_triple(
    columns: &[ColumnData],
    indices: Option<(usize, usize, usize)>,
    count: usize,
) -> Result<Option<Triple<'_>>> {
    let Some((first, second, third)) = indices else {
        return Ok(None);
    };
    let first = floats(columns, Some(first), count)?;
    let second = floats(columns, Some(second), count)?;
    let third = floats(columns, Some(third), count)?;
    match (first, second, third) {
        (Some(first), Some(second), Some(third)) => Ok(Some((first, second, third))),
        _ => Error::internal("Found missing column"),
    }
}

fn assemble_cartesian(
    cartesian: Option<Triple>,
    invalid: Option<&[i64]>,
    i: usize,
) -> Result<CartesianCoordinate> {
    let Some((x, y, z)) = cartesian else {
        return Ok(CartesianCoordinate::Invalid);
    };
    let state = invalid.map(|v| v[i]).unwrap_or(0);
    if state == 0 {
        Ok(CartesianCoordinate::Valid {
            x: x[i],
            y: y[i],
            z: z[i],
        })
    } else if state == 1 {
        Ok(CartesianCoordinate::Direction {
            x: x[i],
            y: y[i],
            z: z[i],
        })
    } else if state == 2 {
        Ok(CartesianCoordinate::Invalid)
    } else {
        Error::invalid(format!(
            "Cartesian invalid state contains invalid value: {state}"
        ))
    }
}

fn assemble_spherical(
    spherical: Option<Triple>,
    invalid: Option<&[i64]>,
    i: usize,
) -> Result<SphericalCoordinate> {
    let Some((range, azimuth, elevation)) = spherical else {
        return Ok(SphericalCoordinate::Invalid);
    };
    let state = invalid.map(|v| v[i]).unwrap_or(0);
    if state == 0 {
        Ok(SphericalCoordinate::Valid {
            range: range[i],
            azimuth: azimuth[i],
            elevation: elevation[i],
        })
    } else if state == 1 {
        Ok(SphericalCoordinate::Direction {
            azimuth: azimuth[i],
            elevation: elevation[i],
        })
    } else if state == 2 {
        Ok(SphericalCoordinate::Invalid)
    } else {
        Error::invalid(format!(
            "Spherical invalid state contains invalid value: {state}"
        ))
    }
}

fn transform_point(p: &mut Point, rotation: &[f64; 9], translation: &Translation) {
    if let CartesianCoordinate::Valid { x, y, z } = p.cartesian {
        let nx = rotation[0] * x + rotation[3] * y + rotation[6] * z;
        let ny = rotation[1] * x + rotation[4] * y + rotation[7] * z;
        let nz = rotation[2] * x + rotation[5] * y + rotation[8] * z;
        p.cartesian = CartesianCoordinate::Valid {
            x: nx + translation.x,
            y: ny + translation.y,
            z: nz + translation.z,
        };
    }
}

fn convert_to_cartesian(p: &mut Point) {
    if let CartesianCoordinate::Valid { .. } = p.cartesian {
        // Abort if there is already a valid coordinate
        return;
    } else if let SphericalCoordinate::Valid {
        range,
        azimuth,
        elevation,
    } = p.spherical
    {
        // Convert valid spherical coordinate to valid Cartesian coordinate
        let cos_ele = f64::cos(elevation);
        p.cartesian = CartesianCoordinate::Valid {
            x: range * cos_ele * f64::cos(azimuth),
            y: range * cos_ele * f64::sin(azimuth),
            z: range * f64::sin(elevation),
        };
        return;
    }

    if let CartesianCoordinate::Direction { .. } = p.cartesian {
        // Do nothing if there is already a valid direction
    } else if let SphericalCoordinate::Direction { azimuth, elevation } = p.spherical {
        // Convert spherical direction coordinate to Cartesian direction
        let cos_ele = f64::cos(elevation);
        p.cartesian = CartesianCoordinate::Direction {
            x: 1.0 * cos_ele * f64::cos(azimuth),
            y: 1.0 * cos_ele * f64::sin(azimuth),
            z: 1.0 * f64::sin(elevation),
        };
    }
}

fn convert_to_spherical(p: &mut Point) {
    if let SphericalCoordinate::Valid { .. } = p.spherical {
        // Abort if there is already a valid coordinate
        return;
    } else if let CartesianCoordinate::Valid { x, y, z } = p.cartesian {
        // Convert valid Cartesian coordinate to valid spherical coordinate
        let r = f64::sqrt(x * x + y * y + z * z);
        p.spherical = SphericalCoordinate::Valid {
            range: r,
            azimuth: f64::atan2(y, x),
            elevation: f64::asin(z / r),
        };
        return;
    }

    if let SphericalCoordinate::Direction { .. } = p.spherical {
        // Do nothing if there is already a valid direction
    } else if let CartesianCoordinate::Direction { x, y, z } = p.cartesian {
        // Convert Cartesian direction coordinate to spherical direction
        p.spherical = SphericalCoordinate::Direction {
            azimuth: f64::atan2(y, x),
            elevation: f64::asin(z / f64::sqrt(x * x + y * y + z * z)),
        };
    }
}

fn convert_intensity(p: &mut Point) {
    if p.color.is_some() {
        // Do nothing if there is already valid color
    } else if let Some(intensity) = p.intensity {
        p.color = Some(Color {
            red: intensity,
            green: intensity,
            blue: intensity,
        });
    }
}

struct Range {
    min: f64,
    max: f64,
    inv_range: f64,
}

impl Range {
    fn from_limits(min: &Option<RecordValue>, max: &Option<RecordValue>) -> Result<Option<Self>> {
        if let (Some(RecordValue::Double(min)), Some(RecordValue::Double(max))) = (&min, &max) {
            Ok(Some(Self::from_min_max(*min, *max)?))
        } else if let (Some(RecordValue::Single(min)), Some(RecordValue::Single(max))) =
            (&min, &max)
        {
            Ok(Some(Self::from_min_max(*min as f64, *max as f64)?))
        } else if let (Some(RecordValue::Integer(min)), Some(RecordValue::Integer(max))) =
            (&min, &max)
        {
            Ok(Some(Self::from_min_max(*min as f64, *max as f64)?))
        } else {
            Ok(None)
        }
    }

    fn from_record_data_type(data_type: &RecordDataType) -> Result<Self> {
        match data_type {
            RecordDataType::Single { min, max } => {
                let min = min.unwrap_or(f32::MIN) as f64;
                let max = max.unwrap_or(f32::MAX) as f64;
                Self::from_min_max(min, max)
            }
            RecordDataType::Double { min, max } => {
                let min = min.unwrap_or(f64::MIN);
                let max = max.unwrap_or(f64::MAX);
                Self::from_min_max(min, max)
            }
            RecordDataType::ScaledInteger {
                min,
                max,
                scale,
                offset,
            } => Self::from_min_max(
                *min as f64 * *scale + *offset,
                *max as f64 * *scale + *offset,
            ),
            RecordDataType::Integer { min, max } => Self::from_min_max(*min as f64, *max as f64),
        }
    }

    fn from_min_max(min: f64, max: f64) -> Result<Self> {
        let range = max - min;
        if range < 0.0 {
            Error::invalid(format!("Found invalid range: min={min}, max={max}"))?;
        }
        let inv_range = 1.0 / range;
        Ok(Self {
            min,
            max,
            inv_range,
        })
    }

    fn intensity_from_pointcloud(pc: &PointCloud) -> Result<Option<Self>> {
        if let Some(limits) = &pc.intensity_limits {
            let range = Self::from_limits(&limits.intensity_min, &limits.intensity_max)?;
            if range.is_some() {
                return Ok(range);
            }
        }

        // Fallback to intensity data type range if intensity limits are not available
        if let Some(intensity) = pc
            .prototype
            .iter()
            .find(|p| p.name == RecordName::Intensity)
        {
            Ok(Some(Self::from_record_data_type(&intensity.data_type)?))
        } else {
            // No intensity field found!
            Ok(None)
        }
    }

    fn red_from_pointcloud(pc: &PointCloud) -> Result<Option<Self>> {
        if let Some(ColorLimits {
            red_min, red_max, ..
        }) = &pc.color_limits
        {
            let range = Self::from_limits(red_min, red_max)?;
            if range.is_some() {
                return Ok(range);
            }
        }

        // Fallback to data type range if color limits are not available
        if let Some(red) = pc.prototype.iter().find(|p| p.name == RecordName::ColorRed) {
            Ok(Some(Self::from_record_data_type(&red.data_type)?))
        } else {
            // No red field found!
            Ok(None)
        }
    }

    fn green_from_pointcloud(pc: &PointCloud) -> Result<Option<Self>> {
        if let Some(ColorLimits {
            green_min,
            green_max,
            ..
        }) = &pc.color_limits
        {
            let range = Self::from_limits(green_min, green_max)?;
            if range.is_some() {
                return Ok(range);
            }
        }

        // Fallback to data type range if color limits are not available
        if let Some(green) = pc
            .prototype
            .iter()
            .find(|p| p.name == RecordName::ColorGreen)
        {
            Ok(Some(Self::from_record_data_type(&green.data_type)?))
        } else {
            // No green field found!
            Ok(None)
        }
    }

    fn blue_from_pointcloud(pc: &PointCloud) -> Result<Option<Self>> {
        if let Some(ColorLimits {
            blue_min, blue_max, ..
        }) = &pc.color_limits
        {
            let range = Self::from_limits(blue_min, blue_max)?;
            if range.is_some() {
                return Ok(range);
            }
        }

        // Fallback to data type range if color limits are not available
        if let Some(blue) = pc
            .prototype
            .iter()
            .find(|p| p.name == RecordName::ColorBlue)
        {
            Ok(Some(Self::from_record_data_type(&blue.data_type)?))
        } else {
            // No blue field found!
            Ok(None)
        }
    }

    #[inline]
    fn normalize(&self, value: f64) -> f32 {
        let clamped = value.clamp(self.min, self.max);
        let normalized = (clamped - self.min) * self.inv_range;
        normalized as f32
    }
}
