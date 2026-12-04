use e57::{E57Reader, E57Writer, RawValues, Record, RecordDataType, RecordName, RecordValue};
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

const HISTORY_FILE: &str = "history.csv";
const TEMP_DIR: &str = "./bench_temp";
const FILE_GUID: &str = "{FILE}";
const PC_GUID: &str = "{PC}";
const COUNT: usize = 10_000_000;
const MIN_COORD: f64 = -1_000.0;
const MAX_COORD: f64 = 1_000.0;
const SCALE: f64 = 0.001;

fn main() {
    prepare_dir();
    benchmark(COUNT);
    cleanup_dir();
}

/// Delete and recreate the temporary benchmark folder
fn prepare_dir() {
    let temp_dir = Path::new(TEMP_DIR);
    if temp_dir.exists() {
        std::fs::remove_dir_all(temp_dir).unwrap();
    }
    std::fs::create_dir(temp_dir).unwrap();
}

/// Delete the temporary benchmark folder
fn cleanup_dir() {
    let temp_dir = Path::new(TEMP_DIR);
    if temp_dir.exists() {
        std::fs::remove_dir_all(temp_dir).unwrap();
    }
}

/// Benchmark the writer with different point clouds
fn benchmark(count: usize) {
    let (prototype, points, name) = gen_f32_xyz_8u_rgb_16u_int(count);
    let r1 = single_benchmark(prototype, points, name);

    let (prototype, points, name) = gen_f64_xyz_f32_rgb_16u_int(count);
    let r2 = single_benchmark(prototype, points, name);

    let (prototype, points, name) = gen_si_xyz_u8_rgb_12u_int(count);
    let r3 = single_benchmark(prototype, points, name);

    let results = vec![r1, r2, r3];
    add_result_to_history(results);
}

/// Benchamrk result for an individual file
struct BenchmarkResult {
    name: String,
    point_count: usize,
    write_dur: f64,
    write_mpts: f64,
    read_raw_dur: f64,
    read_raw_mpts: f64,
    read_simple_dur: f64,
    read_simple_mpts: f64,
    read_simple_mt_dur: f64,
    read_simple_mt_mpts: f64,
}

/// Runs a benchmark to write and then read the collected data.
fn single_benchmark(
    prototype: Vec<Record>,
    points: Vec<RawValues>,
    name: String,
) -> BenchmarkResult {
    let count = points.len();

    let start = std::time::Instant::now();
    let path = write_single_file(&name, prototype, points);
    let write_dur = start.elapsed().as_secs_f64();
    let write_mpts = (count as f64) / write_dur / 1_000_000.0;
    println!("Wrote {count} points for {name} in {write_dur:.3} seconds ({write_mpts:.3} Mpts/s)");

    let start = std::time::Instant::now();
    read_single_raw(&path);
    let read_raw_dur = start.elapsed().as_secs_f64();
    let read_raw_mpts = (count as f64) / read_raw_dur / 1_000_000.0;
    println!(
        "Read {count} raw points for {name} in {read_raw_dur:.3} seconds ({read_raw_mpts:.3} Mpts/s)"
    );

    let start = std::time::Instant::now();
    read_single_simple(&path);
    let read_simple_dur = start.elapsed().as_secs_f64();
    let read_simple_mpts = (count as f64) / read_simple_dur / 1_000_000.0;
    println!(
        "Read {count} simple points for {name} in {read_simple_dur:.3} seconds ({read_simple_mpts:.3} Mpts/s)"
    );

    let start = std::time::Instant::now();
    read_single_simple_mt(&path);
    let read_simple_mt_dur = start.elapsed().as_secs_f64();
    let read_simple_mt_mpts = (count as f64) / read_simple_mt_dur / 1_000_000.0;
    println!(
        "Read {count} simple MT points for {name} in {read_simple_mt_dur:.3} seconds ({read_simple_mt_mpts:.3} Mpts/s)"
    );

    std::fs::remove_file(path).unwrap();

    BenchmarkResult {
        name,
        point_count: count,
        write_dur,
        write_mpts,
        read_raw_dur,
        read_raw_mpts,
        read_simple_dur,
        read_simple_mpts,
        read_simple_mt_dur,
        read_simple_mt_mpts,
    }
}

/// Writes a new E57 file with the provided in-memory data and returns the new file path.
fn write_single_file(base_name: &str, prototype: Vec<Record>, points: Vec<RawValues>) -> PathBuf {
    let file_path = Path::new(TEMP_DIR).join(format!("{base_name}.e57"));
    let mut writer = E57Writer::from_file(&file_path, FILE_GUID).unwrap();
    let mut pc_writer = writer.add_pointcloud(PC_GUID, prototype).unwrap();
    for p in points {
        pc_writer.add_point(p).unwrap();
    }
    pc_writer.finalize().unwrap();
    writer.finalize().unwrap();
    file_path
}

/// Reads an E57 file with all raw point values
fn read_single_raw(file: &Path) {
    let mut reader = E57Reader::from_file(file).unwrap();
    let pcs = reader.pointclouds();
    for pc in pcs {
        let pc_reader = reader.pointcloud_raw(&pc).unwrap();
        for p in pc_reader {
            let p = p.unwrap();
            std::hint::black_box(p);
        }
    }
}

/// Reads an E57 file with all simple point values
fn read_single_simple(file: &Path) {
    let mut reader = E57Reader::from_file(file).unwrap();
    let pcs = reader.pointclouds();
    for pc in pcs {
        let pc_reader = reader.pointcloud_simple(&pc).unwrap();
        for p in pc_reader {
            let p = p.unwrap();
            std::hint::black_box(p);
        }
    }
}

/// Reads an E57 file with all simple point values from the MT reader
fn read_single_simple_mt(file: &Path) {
    let reader = E57Reader::from_file(file).unwrap();
    let pcs = reader.pointclouds();
    for pc in pcs {
        let pc_reader = reader.pointcloud_simple_mt(&pc).unwrap();
        for p in pc_reader {
            let p = p.unwrap();
            std::hint::black_box(p);
        }
    }
}

/// Gets the current git commit hash and whether the checkout is dirty and has uncommitted changes.
fn git_info() -> (String, bool) {
    let hash = std::process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|hash| hash.trim().to_owned())
        .unwrap_or_else(|| "unknown".to_owned());

    let is_dirty = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .output()
        .map(|output| output.status.success() && !output.stdout.is_empty())
        .unwrap_or(false);

    (hash, is_dirty)
}

/// Resolve the history file when run from either the repository root or benchmark directory.
fn history_path() -> PathBuf {
    let benchmark_dir = Path::new("benchmark");
    if benchmark_dir.is_dir() {
        benchmark_dir.join(HISTORY_FILE)
    } else {
        PathBuf::from(HISTORY_FILE)
    }
}

/// Add benchmark result to history CSV file
fn add_result_to_history(results: Vec<BenchmarkResult>) {
    let path = history_path();

    // Ensure file exists with header
    if !path.exists() {
        let header = "ts,commit,name,point_count,write_dur,write_mpts,read_raw_dur,read_raw_mpts,read_simple_dur,read_simple_mpts,read_simple_mt_dur,read_simple_mt_mpts\n";
        std::fs::write(&path, header).unwrap();
    }

    // Get current Unix timestamp in seconds.
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock is before the Unix epoch")
        .as_secs();

    // Mark commits with uncommitted changes in the history.
    let (commit, is_dirty) = git_info();
    let commit = if is_dirty {
        format!("{commit}-dirty-{ts}")
    } else {
        commit
    };
    println!("Git Info: {commit}");

    // Append new data to file
    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    for result in results {
        writeln!(
            file,
            "{ts},{commit},{},{},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6}",
            result.name,
            result.point_count,
            result.write_dur,
            result.write_mpts,
            result.read_raw_dur,
            result.read_raw_mpts,
            result.read_simple_dur,
            result.read_simple_mpts,
            result.read_simple_mt_dur,
            result.read_simple_mt_mpts,
        )
        .unwrap();
    }
}

fn gen_f32_xyz_8u_rgb_16u_int(count: usize) -> (Vec<Record>, Vec<RawValues>, String) {
    let prototype = vec![
        Record::CARTESIAN_X_F32,
        Record::CARTESIAN_Y_F32,
        Record::CARTESIAN_Z_F32,
        Record::COLOR_RED_U8,
        Record::COLOR_GREEN_U8,
        Record::COLOR_BLUE_U8,
        Record::INTENSITY_U16,
    ];

    let mut rng = StdRng::seed_from_u64(0);
    let points = (0..count)
        .map(|_| {
            vec![
                RecordValue::Single(rng.random_range(MIN_COORD as f32..=MAX_COORD as f32)),
                RecordValue::Single(rng.random_range(MIN_COORD as f32..=MAX_COORD as f32)),
                RecordValue::Single(rng.random_range(MIN_COORD as f32..=MAX_COORD as f32)),
                RecordValue::Integer(rng.random_range(0..=255)),
                RecordValue::Integer(rng.random_range(0..=255)),
                RecordValue::Integer(rng.random_range(0..=255)),
                RecordValue::Integer(rng.random_range(0..=65535)),
            ]
        })
        .collect();

    (prototype, points, format!("f32_xyz_8u_rgb_16u_int_{count}"))
}

fn gen_f64_xyz_f32_rgb_16u_int(count: usize) -> (Vec<Record>, Vec<RawValues>, String) {
    let prototype = vec![
        Record::CARTESIAN_X_F64,
        Record::CARTESIAN_Y_F64,
        Record::CARTESIAN_Z_F64,
        Record::COLOR_RED_UNIT_F32,
        Record::COLOR_GREEN_UNIT_F32,
        Record::COLOR_BLUE_UNIT_F32,
        Record::INTENSITY_U16,
    ];

    let mut rng = StdRng::seed_from_u64(0);
    let points = (0..count)
        .map(|_| {
            vec![
                RecordValue::Double(rng.random_range(MIN_COORD..=MAX_COORD)),
                RecordValue::Double(rng.random_range(MIN_COORD..=MAX_COORD)),
                RecordValue::Double(rng.random_range(MIN_COORD..=MAX_COORD)),
                RecordValue::Single(rng.random_range(0.0..=1.0)),
                RecordValue::Single(rng.random_range(0.0..=1.0)),
                RecordValue::Single(rng.random_range(0.0..=1.0)),
                RecordValue::Integer(rng.random_range(0..=65535)),
            ]
        })
        .collect();

    (
        prototype,
        points,
        format!("f64_xyz_f32_rgb_16u_int_{count}"),
    )
}

fn gen_si_xyz_u8_rgb_12u_int(count: usize) -> (Vec<Record>, Vec<RawValues>, String) {
    const MIN_COOR_SCALED: i64 = (MIN_COORD / SCALE) as i64;
    const MAX_COOR_SCALED: i64 = (MAX_COORD / SCALE) as i64;

    let prototype = vec![
        Record {
            name: RecordName::CartesianX,
            data_type: RecordDataType::ScaledInteger {
                min: MIN_COOR_SCALED,
                max: MAX_COOR_SCALED,
                scale: SCALE,
                offset: 0.0,
            },
        },
        Record {
            name: RecordName::CartesianY,
            data_type: RecordDataType::ScaledInteger {
                min: MIN_COOR_SCALED,
                max: MAX_COOR_SCALED,
                scale: SCALE,
                offset: 0.0,
            },
        },
        Record {
            name: RecordName::CartesianZ,
            data_type: RecordDataType::ScaledInteger {
                min: MIN_COOR_SCALED,
                max: MAX_COOR_SCALED,
                scale: SCALE,
                offset: 0.0,
            },
        },
        Record::COLOR_RED_U8,
        Record::COLOR_GREEN_U8,
        Record::COLOR_BLUE_U8,
        Record {
            name: RecordName::Intensity,
            data_type: RecordDataType::Integer { min: 0, max: 4095 },
        },
    ];

    let mut rng = StdRng::seed_from_u64(0);
    let points = (0..count)
        .map(|_| {
            vec![
                RecordValue::ScaledInteger(rng.random_range(MIN_COOR_SCALED..=MAX_COOR_SCALED)),
                RecordValue::ScaledInteger(rng.random_range(MIN_COOR_SCALED..=MAX_COOR_SCALED)),
                RecordValue::ScaledInteger(rng.random_range(MIN_COOR_SCALED..=MAX_COOR_SCALED)),
                RecordValue::Integer(rng.random_range(0..=255)),
                RecordValue::Integer(rng.random_range(0..=255)),
                RecordValue::Integer(rng.random_range(0..=255)),
                RecordValue::Integer(rng.random_range(0..=4095)),
            ]
        })
        .collect();

    (prototype, points, format!("si_xyz_u8_rgb_12u_int_{count}"))
}
