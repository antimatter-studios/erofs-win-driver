//! A stop sent as soon as the volume is ready runs the dismount policy, and a
//! mount that cannot listen for a stop is refused (#100).
//!
//! `Mount::run` announced the volume first and installed its Ctrl-C handler
//! second. A stop in between ended the process, and the staged changes were
//! lost. A handler that could not be installed dismounted the volume at once,
//! and `run` returned `Ok`.
//!
//! These mount through WinFsp, so they are compiled only on Windows with the
//! `mount` feature. CI's Windows job runs them.
#![cfg(all(windows, feature = "mount"))]

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use erofs_win_driver::mount::{DismountPolicy, Mount};
use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE, DEFAULT_FILE_MODE};

const BEFORE: &[u8] = b"as it was on the image";
const STAGED: &[u8] = b"AS CHANGED IN THE MOUNT";

/// Set for the child process that mounts: the directory it works in.
const CHILD_DIR: &str = "EROFS_EARLY_STOP_DIR";
/// How long the mount may take to appear, and to stop.
const LIMIT: Duration = Duration::from_secs(30);
/// How long a stop has to end a process that does not handle it.
const UNHANDLED: Duration = Duration::from_secs(5);

const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
const CTRL_BREAK_EVENT: u32 = 1;

#[link(name = "kernel32")]
extern "system" {
    fn GenerateConsoleCtrlEvent(event: u32, process_group: u32) -> i32;
}

fn write_image(dir: &Path) {
    let file = Node::File {
        mode: DEFAULT_FILE_MODE,
        data: BEFORE.to_vec(),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    };
    let root = Node::Dir {
        mode: DEFAULT_DIR_MODE,
        entries: BTreeMap::from([("a.txt".to_string(), file)]),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    };
    let image = build_image(root, 12).expect("build the image");
    fs::write(dir.join("disk.img"), image).expect("write the image");
}

fn output(dir: &Path) -> PathBuf {
    dir.join("rebuilt.img")
}

/// The image in `dir`, with a change staged that the dismount must write.
fn open(dir: &Path) -> Mount {
    let mount = Mount::open_direct(&dir.join("disk.img"))
        .expect("open the image")
        .with_dismount_policy(DismountPolicy::Rebuild(output(dir)));
    mount
        .write_path("/a.txt", 0, STAGED)
        .expect("stage a change");
    mount
}

/// Kills the child when an assertion fails before it has stopped.
struct Mounted(Child);

impl Mounted {
    fn exited(&mut self) -> Option<ExitStatus> {
        self.0.try_wait().expect("state of the mount process")
    }

    fn exits_within(&mut self, limit: Duration) -> Option<ExitStatus> {
        let start = Instant::now();
        loop {
            let status = self.exited();
            if status.is_some() || start.elapsed() > limit {
                return status;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The child's side: mount, with stdout locked until the parent writes a byte
/// to stdin. `run` prints its ready line once the volume is up, so it waits
/// there, and the parent's stop always arrives before that line is out.
fn mount_with_the_ready_line_held(dir: &Path) {
    let mount = open(dir);
    let (locked, is_locked) = mpsc::channel();
    let holder = thread::spawn(move || {
        let _stdout = std::io::stdout().lock();
        locked.send(()).expect("say that stdout is locked");
        let mut byte = [0];
        std::io::stdin()
            .read_exact(&mut byte)
            .expect("wait for the parent");
    });
    is_locked.recv().expect("stdout is locked");
    mount.run("W:").expect("mount, serve and dismount");
    holder.join().expect("the thread that held stdout");
}

#[test]
fn a_stop_at_the_ready_line_runs_the_dismount_policy() {
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        mount_with_the_ready_line_held(Path::new(&dir));
        return;
    }

    let served = Path::new("W:\\a.txt");
    assert!(!Path::new("W:\\").exists(), "W: is already in use");
    let dir = tempfile::tempdir().expect("a scratch directory");
    write_image(dir.path());
    // A process group of its own: the Ctrl-Break must not reach cargo.
    // `--nocapture`: a captured `println!` does not wait for stdout's lock.
    let mut child = Mounted(
        Command::new(std::env::current_exe().expect("this test's path"))
            .args([
                "--exact",
                "a_stop_at_the_ready_line_runs_the_dismount_policy",
                "--nocapture",
            ])
            .env(CHILD_DIR, dir.path())
            .stdin(Stdio::piped())
            .creation_flags(CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .expect("start the mount process"),
    );

    let start = Instant::now();
    while !served.exists() {
        if let Some(status) = child.exited() {
            panic!("the mount ended before the volume appeared: {status}");
        }
        assert!(start.elapsed() < LIMIT, "the volume did not appear");
        thread::sleep(Duration::from_millis(50));
    }

    // SAFETY: takes two integers; the group is the child started above.
    let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.0.id()) };
    assert_ne!(sent, 0, "Ctrl-Break: {}", std::io::Error::last_os_error());

    // `run` cannot return while its ready line is held back, so a process
    // that ends here was ended by the stop.
    if let Some(status) = child.exits_within(UNHANDLED) {
        panic!(
            "a stop at the ready line ended the process ({status}); \
             the dismount policy wrote its output: {}",
            output(dir.path()).exists()
        );
    }
    let mut stdin = child.0.stdin.take().expect("the child's stdin");
    stdin.write_all(b"\n").expect("release the ready line");

    let status = child
        .exits_within(LIMIT)
        .expect("the mount did not stop after the stop it was sent");
    assert!(status.success(), "the mount failed: {status}");
    let rebuilt = Mount::open_direct(&output(dir.path())).expect("open the rebuilt image");
    assert_eq!(rebuilt.read_path("/a.txt").as_deref(), Ok(STAGED));
}

/// `ctrlc` takes one handler per process, so a second one is refused. No
/// other test here installs one in this process: the mount above has its own.
#[test]
fn a_mount_that_cannot_listen_for_a_stop_is_an_error() {
    let dir = tempfile::tempdir().expect("a scratch directory");
    write_image(dir.path());
    let mount = open(dir.path());
    ctrlc::set_handler(|| {}).expect("take the only handler");

    let result = mount.run("V:");

    assert!(
        result.is_err(),
        "the stop handler was not installed, and the mount returned Ok"
    );
    assert!(
        !output(dir.path()).exists(),
        "a mount that was refused ran its dismount policy"
    );
}
