//! Memory-growth regression tests (#123).
//!
//! Oite has no garbage collector: a value is freed when its owner goes away.
//! These programs allocate millions of short-lived objects. Each is dead by
//! the end of its loop iteration, so peak memory must stay bounded no matter
//! how many iterations run. Before #123 every temporary lived until exit
//! (about 1.1 GB for the loop below).
//!
//! Peak RSS is read from `wait4`'s `rusage` for the one child process, so it
//! measures the program and nothing else.

#![cfg(unix)]

use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const OITEC: &str = env!("CARGO_BIN_EXE_oitec");

/// Peak RSS allowed for a program whose live data is a few objects.
/// Generous: the runtime itself, the compiler (for `jit`) and allocator
/// slack all count. A leak of 3M objects is two orders of magnitude above.
const PEAK_LIMIT_BYTES: u64 = 64 * 1024 * 1024;

const TEMPORARIES: &str = "\
let n = 0;
for (let i = 0; i < 3000000; i++) {
  let o = { a: i, b: i };
  n = n + o.a;
}
console.log(n);
";

/// Expected stdout of `TEMPORARIES`: the sum 0 + 1 + ... + 2999999.
const TEMPORARIES_OUT: &str = "4499998500000\n";

/// A class instance is a literal of the properties its constructor always
/// sets: this one is dead at the end of each iteration, and the function it
/// is lent to only reads those properties. Before class instances were
/// freed, 1M iterations of either loop peaked at 70 MB.
const INSTANCES: &str = "\
class Point {
  constructor(x, y) {
    this.x = x;
    this.y = y;
  }
}

function dot(p) { return p.x * p.y; }

let n = 0;
for (let i = 0; i < 1000000; i++) {
  let p = new Point(i, 2);
  n = n + p.x + p.y;
}
for (let i = 0; i < 1000000; i++) {
  n = n + dot(new Point(i, 2));
}
console.log(n);
";

/// Expected stdout of `INSTANCES`: the first loop sums i + 2 and the second
/// sums 2i over 0..999999.
const INSTANCES_OUT: &str = "1500000500000\n";

struct Run {
    stdout: String,
    stderr: String,
    status: std::process::ExitStatus,
    peak_rss: u64,
}

/// Runs `cmd` to completion and reports its own peak RSS in bytes.
fn run_measured(mut cmd: Command) -> Run {
    let out_dir = scratch("io");
    let out_path = out_dir.join(format!("stdout-{}", unique()));
    let err_path = out_dir.join(format!("stderr-{}", unique()));
    let child = cmd
        .stdin(Stdio::null())
        .stdout(fs::File::create(&out_path).unwrap())
        .stderr(fs::File::create(&err_path).unwrap())
        .spawn()
        .expect("failed to spawn");

    let mut status: libc::c_int = 0;
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let pid = child.id() as libc::pid_t;
    let rc = unsafe { libc::wait4(pid, &mut status, 0, &mut usage) };
    assert_eq!(rc, pid, "wait4 failed: {}", std::io::Error::last_os_error());
    // The child was reaped by wait4; drop the handle without waiting again.
    std::mem::forget(child);

    // ru_maxrss is bytes on macOS and kilobytes on Linux.
    let maxrss = usage.ru_maxrss as u64;
    let peak_rss = if cfg!(target_os = "macos") {
        maxrss
    } else {
        maxrss * 1024
    };

    Run {
        stdout: fs::read_to_string(&out_path).unwrap_or_default(),
        stderr: fs::read_to_string(&err_path).unwrap_or_default(),
        status: std::process::ExitStatus::from_raw(status),
        peak_rss,
    }
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("memory")
        .join(name);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn unique() -> String {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

fn oitec(dir: &Path) -> Command {
    let mut cmd = Command::new(OITEC);
    cmd.current_dir(dir);
    cmd.env(
        "OITE_HOME",
        Path::new(env!("CARGO_TARGET_TMPDIR")).join("oite-home"),
    );
    cmd
}

fn write_program(name: &str, source: &str) -> (PathBuf, PathBuf) {
    let dir = scratch(name);
    let file = dir.join(format!("{name}.ot"));
    fs::write(&file, source).unwrap();
    (dir, file)
}

fn assert_bounded(backend: &str, run: &Run, expected_stdout: &str) {
    assert!(
        run.status.success(),
        "{backend}: exited with {:?}\nstderr:\n{}",
        run.status,
        run.stderr
    );
    assert_eq!(run.stdout, expected_stdout, "{backend}: wrong output");
    assert!(
        run.peak_rss <= PEAK_LIMIT_BYTES,
        "{backend}: peak RSS {} MB exceeds {} MB: short-lived objects are not freed (#123)",
        run.peak_rss / (1024 * 1024),
        PEAK_LIMIT_BYTES / (1024 * 1024)
    );
}

#[test]
#[ignore = "#123: the VM runs bytecode, and frees are inserted in the IR the native backends compile"]
fn vm_frees_loop_temporaries() {
    let (dir, file) = write_program("temporaries_vm", TEMPORARIES);
    let mut cmd = oitec(&dir);
    cmd.arg(&file);
    assert_bounded("vm", &run_measured(cmd), TEMPORARIES_OUT);
}

#[test]
fn jit_frees_loop_temporaries() {
    let (dir, file) = write_program("temporaries_jit", TEMPORARIES);
    let mut cmd = oitec(&dir);
    cmd.arg("jit").arg(&file);
    assert_bounded("jit", &run_measured(cmd), TEMPORARIES_OUT);
}

#[test]
fn aot_frees_loop_temporaries() {
    let (dir, file) = write_program("temporaries_aot", TEMPORARIES);
    let exe = dir.join("temporaries");
    let build = oitec(&dir)
        .arg("build")
        .arg(&file)
        .arg("--release")
        .arg("-o")
        .arg(&exe)
        .output()
        .expect("failed to spawn oitec build");
    assert!(
        build.status.success(),
        "aot: build failed\n{}",
        String::from_utf8_lossy(&build.stderr)
    );
    assert_bounded("aot", &run_measured(Command::new(&exe)), TEMPORARIES_OUT);
}

#[test]
#[ignore = "#123: the VM runs bytecode, and frees are inserted in the IR the native backends compile"]
fn vm_frees_loop_instances() {
    let (dir, file) = write_program("instances_vm", INSTANCES);
    let mut cmd = oitec(&dir);
    cmd.arg(&file);
    assert_bounded("vm", &run_measured(cmd), INSTANCES_OUT);
}

#[test]
fn jit_frees_loop_instances() {
    let (dir, file) = write_program("instances_jit", INSTANCES);
    let mut cmd = oitec(&dir);
    cmd.arg("jit").arg(&file);
    assert_bounded("jit", &run_measured(cmd), INSTANCES_OUT);
}

#[test]
fn aot_frees_loop_instances() {
    let (dir, file) = write_program("instances_aot", INSTANCES);
    let exe = dir.join("instances");
    let build = oitec(&dir)
        .arg("build")
        .arg(&file)
        .arg("--release")
        .arg("-o")
        .arg(&exe)
        .output()
        .expect("failed to spawn oitec build");
    assert!(
        build.status.success(),
        "aot: build failed\n{}",
        String::from_utf8_lossy(&build.stderr)
    );
    assert_bounded("aot", &run_measured(Command::new(&exe)), INSTANCES_OUT);
}
