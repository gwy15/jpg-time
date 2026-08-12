use std::fs;
use std::path::{Path, PathBuf};
use std::process::{exit, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use clap::Parser;
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;

#[derive(Parser)]
#[command(
    name = "jpg-time",
    version,
    about = "递归按 EXIF 拍摄时间修正 JPG 的文件系统时间和已有 IPTC 拍摄时间",
    help_template = "{about}\n\n用法: {usage}\n\n{all-args}"
)]
struct Cli {
    /// 要处理的目录，默认当前目录
    directory: Option<String>,

    /// 并发线程数，默认 CPU 核心数
    #[arg(short = 'j', long = "jobs", value_name = "N", value_parser = parse_positive_usize)]
    jobs: Option<usize>,
}

fn parse_positive_usize(s: &str) -> Result<usize, String> {
    match s.parse::<usize>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err("并发数必须是大于 0 的整数".to_string()),
    }
}

fn exiftool_available() -> bool {
    Command::new("exiftool")
        .arg("-ver")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn is_jpg(path: &Path) -> bool {
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => {
            let e = ext.to_ascii_lowercase();
            e == "jpg" || e == "jpeg"
        }
        None => false,
    }
}

/// Run a read-only exiftool invocation, returning stdout (empty on any error).
fn exif_read(file: &Path, args: &[&str]) -> String {
    let output = Command::new("exiftool")
        .args(["-q", "-q", "-m"])
        .args(args)
        .arg("--")
        .arg(file)
        .output();
    match output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => String::new(),
    }
}

/// Parse an epoch like "1699936496.789" into (seconds, nanoseconds).
/// Accepts an optional leading `-` and an optional fractional part.
fn parse_epoch(s: &str) -> Option<(i64, u32)> {
    let s = s.trim();
    let bytes = s.as_bytes();
    let (negative, rest) = match bytes.first() {
        Some(b'-') => (true, &bytes[1..]),
        _ => (false, bytes),
    };
    let dot = rest.iter().position(|&b| b == b'.');
    let (int_part, frac_part) = match dot {
        Some(i) => (&rest[..i], Some(&rest[i + 1..])),
        None => (rest, None),
    };
    if int_part.is_empty() || !int_part.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if let Some(f) = frac_part {
        if f.is_empty() || !f.iter().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    let int_str = std::str::from_utf8(int_part).ok()?;
    let mut seconds: i64 = int_str.parse().ok()?;
    if negative {
        seconds = -seconds;
    }
    let nanos = match frac_part {
        Some(f) => {
            let fstr = std::str::from_utf8(f).ok()?;
            let mut digits = fstr.to_string();
            digits.truncate(9);
            while digits.len() < 9 {
                digits.push('0');
            }
            digits.parse::<u32>().ok()?
        }
        None => 0,
    };
    Some((seconds, nanos))
}

fn set_file_times(path: &Path, seconds: i64, nanos: u32) -> std::io::Result<()> {
    let mtime = filetime::FileTime::from_unix_time(seconds, nanos);
    filetime::set_file_mtime(path, mtime)?;
    #[cfg(target_os = "macos")]
    macos::set_creation_time(path, seconds, nanos as i64)?;
    Ok(())
}

#[cfg(target_os = "macos")]
mod macos {
    use std::io;
    use std::os::raw::{c_char, c_int, c_long, c_ulong, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_CMN_CRTIME: u32 = 0x0000_0200;

    #[repr(C)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    #[repr(C)]
    struct Timespec {
        tv_sec: c_long,
        tv_nsec: c_long,
    }

    extern "C" {
        fn setattrlist(
            path: *const c_char,
            attr_list: *const AttrList,
            attr_buf: *const c_void,
            attr_buf_size: usize,
            options: c_ulong,
        ) -> c_int;
    }

    pub fn set_creation_time(path: &Path, sec: i64, nsec: i64) -> io::Result<()> {
        let attrs = AttrList {
            bitmapcount: ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: ATTR_CMN_CRTIME,
            volattr: 0,
            dirattr: 0,
            fileattr: 0,
            forkattr: 0,
        };
        let ts = Timespec {
            tv_sec: sec as c_long,
            tv_nsec: nsec as c_long,
        };
        let cpath = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))?;
        let rc = unsafe {
            setattrlist(
                cpath.as_ptr(),
                &attrs,
                &ts as *const Timespec as *const c_void,
                std::mem::size_of::<Timespec>(),
                0,
            )
        };
        if rc != 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

struct Counters {
    updated: AtomicU64,
    skipped: AtomicU64,
    failed: AtomicU64,
    iptc_fixed: AtomicU64,
}

impl Counters {
    fn new() -> Self {
        Counters {
            updated: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            iptc_fixed: AtomicU64::new(0),
        }
    }
}

struct ProgressGuard<'a>(&'a ProgressBar);

impl Drop for ProgressGuard<'_> {
    fn drop(&mut self) {
        self.0.inc(1);
    }
}

fn process_file(file: &Path, pb: &ProgressBar, counters: &Counters) {
    let _guard = ProgressGuard(pb);

    let capture_epoch = exif_read(file, &["-s3", "-d", "%s%f", "-Composite:SubSecDateTimeOriginal"]);
    let (capture_second, capture_nanos) = match parse_epoch(&capture_epoch) {
        Some(v) => v,
        None => {
            pb.suspend(|| {
                eprintln!("jpg-time: 跳过（没有有效拍摄时间）: {}", file.display());
            });
            counters.skipped.fetch_add(1, Ordering::Relaxed);
            return;
        }
    };

    let iptc_values = exif_read(file, &["-T", "-IPTC:DateCreated", "-IPTC:TimeCreated"]);
    let iptc_epoch = exif_read(file, &["-s3", "-d", "%s", "-Composite:DateTimeCreated"]);

    let iptc_values = iptc_values.trim();
    let iptc_epoch = iptc_epoch.trim();
    let capture_second_str = capture_second.to_string();

    let mut file_failed = false;

    // 只修正图片中原本已有、且与拍摄时间不一致的 IPTC 日期。
    if iptc_values != "-\t-" && (iptc_epoch.is_empty() || iptc_epoch != capture_second_str) {
        let ok = Command::new("exiftool")
            .args([
                "-q",
                "-q",
                "-m",
                "-overwrite_original_in_place",
                "-IPTC:DateCreated<Composite:SubSecDateTimeOriginal",
                "-IPTC:TimeCreated<Composite:SubSecDateTimeOriginal",
                "-Photoshop:IPTCDigest=new",
                "--",
            ])
            .arg(file)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            counters.iptc_fixed.fetch_add(1, Ordering::Relaxed);
        } else {
            pb.suspend(|| {
                eprintln!("jpg-time: IPTC 拍摄时间修复失败: {}", file.display());
            });
            file_failed = true;
        }
    }

    if let Err(e) = set_file_times(file, capture_second, capture_nanos) {
        pb.suspend(|| {
            eprintln!(
                "jpg-time: 文件系统时间修复失败: {} ({})",
                file.display(),
                e
            );
        });
        file_failed = true;
    }

    if file_failed {
        counters.failed.fetch_add(1, Ordering::Relaxed);
    } else {
        counters.updated.fetch_add(1, Ordering::Relaxed);
    }
}

fn run(cli: Cli) -> i32 {
    if !exiftool_available() {
        eprintln!("jpg-time: 未找到 exiftool，请先安装");
        return 127;
    }

    let directory = cli.directory.unwrap_or_else(|| ".".to_string());
    if !Path::new(&directory).is_dir() {
        eprintln!("jpg-time: 目录不存在: {}", directory);
        return 2;
    }

    let directory = match fs::canonicalize(&directory) {
        Ok(d) => d,
        Err(_) => {
            eprintln!("jpg-time: 无法解析目录: {}", directory);
            return 2;
        }
    };

    let mut files: Vec<PathBuf> = walkdir::WalkDir::new(&directory)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file() && is_jpg(e.path()))
        .map(|e| e.path().to_path_buf())
        .collect();
    files.sort();

    if files.is_empty() {
        println!("jpg-time: {} 及其子目录中没有 JPG 文件", directory.display());
        return 0;
    }

    let counters = Counters::new();
    let pb = ProgressBar::new(files.len() as u64);
    pb.set_style(
        ProgressStyle::with_template(
            "{prefix} [{bar:40.cyan/blue}] {pos}/{len} ({percent}%) eta {eta}",
        )
        .unwrap()
        .progress_chars("=>-"),
    );
    pb.set_prefix("jpg-time");

    println!("jpg-time: 正在递归处理 {} 个 JPG 文件...", files.len());

    let run_in_parallel = |pool: Option<rayon::ThreadPool>| {
        match pool {
            Some(p) => p.install(|| {
                files.par_iter().for_each(|file| process_file(file, &pb, &counters));
            }),
            None => files.par_iter().for_each(|file| process_file(file, &pb, &counters)),
        }
    };
    match cli.jobs {
        Some(n) => match rayon::ThreadPoolBuilder::new().num_threads(n).build() {
            Ok(pool) => run_in_parallel(Some(pool)),
            Err(e) => {
                eprintln!("jpg-time: 无法创建线程池: {}", e);
                return 1;
            }
        },
        None => run_in_parallel(None),
    }

    pb.finish_and_clear();

    let updated = counters.updated.load(Ordering::Relaxed);
    let skipped = counters.skipped.load(Ordering::Relaxed);
    let failed = counters.failed.load(Ordering::Relaxed);
    let iptc_fixed = counters.iptc_fixed.load(Ordering::Relaxed);

    println!(
        "jpg-time: 完成：{} 个已校正，{} 个同时修复了 IPTC，{} 个跳过，{} 个失败",
        updated, iptc_fixed, skipped, failed
    );
    if failed == 0 {
        0
    } else {
        1
    }
}

fn main() {
    let cli = Cli::parse();
    exit(run(cli));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_epoch_full_precision() {
        assert_eq!(parse_epoch("1699936496.789"), Some((1699936496, 789_000_000)));
    }

    #[test]
    fn parse_epoch_no_fraction() {
        assert_eq!(parse_epoch("1699936496"), Some((1699936496, 0)));
    }

    #[test]
    fn parse_epoch_single_digit_fraction() {
        assert_eq!(parse_epoch("1699936496.7"), Some((1699936496, 700_000_000)));
    }

    #[test]
    fn parse_epoch_fraction_truncated_to_nine() {
        assert_eq!(parse_epoch("1.123456789012"), Some((1, 123_456_789)));
    }

    #[test]
    fn parse_epoch_negative() {
        assert_eq!(parse_epoch("-5.5"), Some((-5, 500_000_000)));
    }

    #[test]
    fn parse_epoch_trailing_newline() {
        assert_eq!(parse_epoch("1699936496.789\n"), Some((1699936496, 789_000_000)));
    }

    #[test]
    fn parse_epoch_invalid() {
        assert_eq!(parse_epoch(""), None);
        assert_eq!(parse_epoch("abc"), None);
        assert_eq!(parse_epoch("12."), None);
        assert_eq!(parse_epoch(".5"), None);
        assert_eq!(parse_epoch("12.abc"), None);
        assert_eq!(parse_epoch("12..5"), None);
    }

    #[test]
    fn is_jpg_case_insensitive() {
        assert!(is_jpg(Path::new("a.jpg")));
        assert!(is_jpg(Path::new("a.JPG")));
        assert!(is_jpg(Path::new("a.JpG")));
        assert!(is_jpg(Path::new("a.jpeg")));
        assert!(!is_jpg(Path::new("a.png")));
        assert!(!is_jpg(Path::new("a")));
        assert!(!is_jpg(Path::new(".jpg")));
    }
}
