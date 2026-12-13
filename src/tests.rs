//! Integration tests for `async-xpty`.
//!
//! These tests require a Unix environment and `/bin/sh`.

#![cfg(test)]
#![cfg(unix)]

use std::mem::MaybeUninit;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{CommandBuilder, PtySize};

#[test]
fn rejected_spawn_releases_pty_descriptors() {
    const PROBE_ENV: &str = "ASYNC_XPTY_REJECTED_SPAWN_PROBE";
    const PROBE_OK: &str = "Rejected spawn descriptor probe completed";
    if std::env::var_os(PROBE_ENV).is_none() {
        // Count descriptors in a subprocess so parallel tests cannot change them.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::rejected_spawn_releases_pty_descriptors",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains(PROBE_OK),
            "isolated spawn probe failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let rejected = [
        ("program", CommandBuilder::new("bad\0program")),
        (
            "argument",
            CommandBuilder::new("/bin/sh").arg("bad\0argument"),
        ),
        (
            "environment key",
            CommandBuilder::new("/bin/sh").env("bad\0key", "value"),
        ),
        (
            "environment value",
            CommandBuilder::new("/bin/sh").env("KEY", "bad\0value"),
        ),
        (
            "working directory",
            CommandBuilder::new("/bin/sh").current_dir("bad\0directory"),
        ),
    ];
    let mut leaks = Vec::new();
    for (field, command) in rejected {
        let before = std::fs::read_dir("/dev/fd").unwrap().count();
        let error = runtime
            .block_on(command.spawn())
            .err()
            .unwrap_or_else(|| panic!("accepted a NUL in the {field}"));
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{field}");
        let after = std::fs::read_dir("/dev/fd").unwrap().count();
        if after != before {
            leaks.push((field, before, after));
        }
    }
    assert!(
        leaks.is_empty(),
        "rejected spawn retained PTY descriptors: {leaks:?}"
    );

    // Limit only the isolated test process. Filling the remaining slots makes
    // pipe creation fail after openpty has acquired both PTY descriptors.
    let mut limit = MaybeUninit::<libc::rlimit>::uninit();
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) },
        0
    );
    let mut limit = unsafe { limit.assume_init() };
    limit.rlim_cur = limit.rlim_cur.min(128);
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    let mut filler = Vec::new();
    loop {
        match std::fs::File::open("/dev/null") {
            Ok(file) => filler.push(file),
            Err(error) => {
                assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
                break;
            }
        }
    }

    let spawn = || runtime.block_on(CommandBuilder::new("/bin/sh").arg("-c").arg("exit").spawn());
    assert_eq!(spawn().err().unwrap().raw_os_error(), Some(libc::EMFILE));
    drop(filler.pop().expect("need one slot for each PTY descriptor"));
    drop(filler.pop().expect("need two free slots"));
    drop(nix::pty::openpty(None, None).expect("two slots must be enough to open a PTY"));
    for _ in 0..3 {
        let error = spawn().err().expect("spawn should report a full fd table");
        assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
        let first = std::fs::File::open("/dev/null").expect("first PTY descriptor leaked");
        let second = std::fs::File::open("/dev/null").expect("second PTY descriptor leaked");
        drop((first, second));
    }
    println!("{PROBE_OK}");
}

/// SC-01: Basic PTY spawn returns a valid PID.
#[tokio::test]
async fn test_spawn_pty() {
    let pty = CommandBuilder::new("/bin/sh").spawn().await.unwrap();
    assert!(pty.pid() > 0, "expected non-zero PID");
    pty.kill().ok();
}

/// SC-02: Read PTY output from a one-shot command.
#[tokio::test]
async fn test_read_output() {
    let pty = CommandBuilder::new("/bin/sh")
        .arg("-c")
        .arg("echo hello")
        .spawn()
        .await
        .unwrap();

    let mut reader = pty.reader();
    let mut output = String::new();

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        reader.read_to_string(&mut output),
    )
    .await
    .expect("read timed out")
    .expect("read error");

    assert!(output.contains("hello"), "expected 'hello' in {:?}", output);
}

/// SC-03: Write to PTY stdin and read the echoed output back.
#[tokio::test]
async fn test_write_input() {
    let pty = CommandBuilder::new("/bin/sh").spawn().await.unwrap();

    let mut writer = pty.writer();
    writer.shutdown().await.unwrap();
    writer.write_all(b"echo test123\n").await.unwrap();

    // Give the shell time to execute and echo
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let mut reader = pty.reader();
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(std::time::Duration::from_secs(5), reader.read(&mut buf))
        .await
        .expect("read timed out")
        .expect("read error");

    let output = String::from_utf8_lossy(&buf[..n]);
    assert!(
        output.contains("test123"),
        "expected 'test123' in {:?}",
        output
    );

    pty.kill().ok();
}

/// SC-04: The child observes both requested dimensions after a resize.
#[tokio::test]
async fn test_resize() {
    let mut pty = CommandBuilder::new("/bin/sh")
        .arg("-c")
        .arg("stty size; read line; stty size")
        .size(80, 24)
        .spawn()
        .await
        .unwrap();
    let mut reader = pty.reader();
    let mut output = Vec::new();
    let mut buf = [0_u8; 128];
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !output
            .windows(b"24 80\r\n".len())
            .any(|part| part == b"24 80\r\n")
        {
            let read = reader.read(&mut buf).await?;
            if read == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
            }
            output.extend_from_slice(&buf[..read]);
        }
        Ok::<(), std::io::Error>(())
    })
    .await
    .expect("initial PTY size timed out")
    .expect("initial PTY size failed");
    pty.resize(PtySize {
        cols: 101,
        rows: 39,
    })
    .await
    .unwrap();
    pty.writer().write_all(b"\n").await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        reader.read_to_end(&mut output),
    )
    .await
    .expect("resized PTY output timed out")
    .expect("resized PTY output failed");
    assert!(
        output.ends_with(b"39 101\r\n"),
        "child did not observe both resized dimensions: {:?}",
        String::from_utf8_lossy(&output)
    );
    assert_eq!(pty.wait().await.unwrap().code(), Some(0));
}

/// SC-05: Exit code is propagated correctly.
#[tokio::test]
async fn test_exit_code() {
    let mut pty = CommandBuilder::new("/bin/sh")
        .arg("-c")
        .arg("exit 42")
        .spawn()
        .await
        .unwrap();

    let status = tokio::time::timeout(std::time::Duration::from_secs(10), pty.wait())
        .await
        .expect("wait timed out")
        .expect("wait error");

    assert_eq!(
        status.code(),
        Some(42),
        "expected exit code 42, got {:?}",
        status
    );
}

/// SC-06: Env and cwd are set in the child.
#[tokio::test]
async fn test_env_and_cwd() {
    let pty = CommandBuilder::new("/bin/sh")
        .arg("-c")
        .arg("echo $FOO && pwd")
        .env("FOO", "bar")
        .current_dir("/tmp")
        .spawn()
        .await
        .unwrap();

    let mut reader = pty.reader();
    let mut output = String::new();

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        reader.read_to_string(&mut output),
    )
    .await
    .expect("read timed out")
    .expect("read error");

    assert!(output.contains("bar"), "expected 'bar' in {:?}", output);
    assert!(output.contains("/tmp"), "expected '/tmp' in {:?}", output);
}

#[tokio::test]
async fn test_builder_argument_environment_and_initial_size() {
    let command = "printf 'A=%s|%s|%s;E=%s|%s|%s;S=' \"$1\" \"$2\" \"$3\" \"$XPTY_BUILDER_ONE\" \"$XPTY_BUILDER_TWO\" \"$XPTY_BUILDER_THREE\"; stty size";
    let mut pty = CommandBuilder::new("/bin/sh")
        .arg("-c")
        .args([command, "_", "first", "second", "third"])
        .env("XPTY_BUILDER_ONE", "one")
        .envs([("XPTY_BUILDER_TWO", "two"), ("XPTY_BUILDER_THREE", "three")])
        .size(103, 37)
        .spawn()
        .await
        .expect("spawn builder fixture");
    let mut output = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        pty.reader().read_to_end(&mut output),
    )
    .await
    .expect("builder fixture output timed out")
    .expect("builder fixture output failed");
    let status = pty.wait().await.expect("builder fixture wait failed");
    assert_eq!(status.code(), Some(0));
    assert_eq!(output, b"A=first|second|third;E=one|two|three;S=37 103\r\n");
}

#[tokio::test]
async fn test_missing_working_directory_returns_enoent() {
    let missing = std::env::temp_dir().join(format!(
        "async-xpty-missing-directory-{}",
        std::process::id()
    ));
    assert!(!missing.exists(), "fixture directory unexpectedly exists");
    let error = CommandBuilder::new("/bin/sh")
        .current_dir(missing)
        .spawn()
        .await
        .err()
        .expect("spawn should refuse a missing working directory");
    assert_eq!(error.raw_os_error(), Some(libc::ENOENT));
}

/// SC-08: Spawning a non-existent program returns an error.
#[tokio::test]
async fn test_spawn_nonexistent() {
    let result = CommandBuilder::new("/nonexistent/shell").spawn().await;
    assert!(result.is_err(), "expected error for non-existent program");
}

/// SC-07: Ctrl+C (SIGINT via ETX byte) terminates the foreground child.
///
/// Validates that `TIOCSCTTY` was called so the PTY master is the controlling
/// terminal of the child's process group. Without it, `\x03` would be passed
/// as literal data rather than generating SIGINT.
#[tokio::test]
async fn test_ctrl_c_signal() {
    let mut pty = CommandBuilder::new("/bin/sleep")
        .arg("60")
        .spawn()
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let mut writer = pty.writer();
    writer.write_all(b"\x03").await.unwrap();

    let result = tokio::time::timeout(std::time::Duration::from_secs(5), pty.wait()).await;
    if result.is_err() {
        pty.kill_tree().ok();
        tokio::time::timeout(std::time::Duration::from_secs(2), pty.wait())
            .await
            .ok();
    }
    let status = result
        .expect("wait timed out after Ctrl+C")
        .expect("wait error");

    assert_eq!(status.signal(), Some(libc::SIGINT));
}

/// Verify `env_clear` strips inherited environment variables.
#[tokio::test]
async fn test_env_clear() {
    // We know HOME is set in the test process environment. After env_clear it
    // should not be visible in the child (unless we re-export it, which we
    // don't here).
    let pty = CommandBuilder::new("/bin/sh")
        .arg("-c")
        .arg("echo HOME=${HOME}")
        .env_clear()
        .spawn()
        .await
        .unwrap();

    let mut reader = pty.reader();
    let mut output = String::new();

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        reader.read_to_string(&mut output),
    )
    .await
    .expect("read timed out")
    .expect("read error");

    // HOME should be unset → "HOME=" with empty value
    assert!(
        output.contains("HOME=\r") || output.contains("HOME=\n"),
        "expected empty HOME in {:?}",
        output
    );
}

/// Run a one-shot PTY command to its end: everything it printed, then how it
/// ended.
async fn output_and_status(pty: &mut crate::PtyProcess) -> (String, crate::ExitStatus) {
    let mut output = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        pty.reader().read_to_end(&mut output),
    )
    .await
    .expect("read timed out")
    .expect("read error");

    let status = tokio::time::timeout(std::time::Duration::from_secs(5), pty.wait())
        .await
        .expect("wait timed out")
        .expect("wait error");

    (String::from_utf8_lossy(&output).into_owned(), status)
}

/// Blocks one signal in the calling thread until dropped.
struct BlockedInThisThread {
    previous: libc::sigset_t,
}

impl BlockedInThisThread {
    fn new(signal: libc::c_int) -> Self {
        // SAFETY: both sets are initialised before use, by `sigemptyset` and
        // by `pthread_sigmask` writing the previous mask.
        unsafe {
            let mut set = MaybeUninit::<libc::sigset_t>::uninit();
            libc::sigemptyset(set.as_mut_ptr());
            libc::sigaddset(set.as_mut_ptr(), signal);
            let mut previous = MaybeUninit::<libc::sigset_t>::uninit();
            let rc = libc::pthread_sigmask(libc::SIG_BLOCK, set.as_ptr(), previous.as_mut_ptr());
            assert_eq!(rc, 0, "pthread_sigmask(SIG_BLOCK) failed");
            Self {
                previous: previous.assume_init(),
            }
        }
    }
}

impl Drop for BlockedInThisThread {
    fn drop(&mut self) {
        // SAFETY: restores the mask saved by `new`. The tests drop the guard
        // on the thread that created it.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &self.previous, std::ptr::null_mut()) };
    }
}

/// The child does not inherit the parent's ignored `SIGPIPE` (lasterm#597).
///
/// With it, `yes | head -1` in the terminal printed a write error instead of
/// `yes` dying quietly. Here the shell sends itself `SIGPIPE`: it must die of
/// it, not go on to print `alive`.
#[tokio::test]
async fn test_child_does_not_inherit_ignored_sigpipe() {
    // The Rust runtime already ignores SIGPIPE; ignoring it again keeps the
    // test independent of that and changes nothing for this process.
    // SAFETY: SIG_IGN installs no handler.
    let previous = unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    assert_ne!(previous, libc::SIG_ERR, "could not ignore SIGPIPE");

    let mut pty = CommandBuilder::new("/bin/sh")
        .arg("-c")
        .arg("kill -PIPE $$; echo alive")
        .spawn()
        .await
        .unwrap();
    let (output, status) = output_and_status(&mut pty).await;

    assert_eq!(
        status.signal(),
        Some(libc::SIGPIPE),
        "expected the shell to die of SIGPIPE, got {status}, output {output:?}"
    );
    assert!(!output.contains("alive"), "SIGPIPE was ignored: {output:?}");
}

/// The child starts with an empty signal mask, whatever the spawning thread
/// blocks: a shell that sends itself a signal blocked in the parent dies.
// current_thread: the spawn, and so the fork, runs on this thread.
#[tokio::test(flavor = "current_thread")]
async fn test_child_does_not_inherit_blocked_signals() {
    let blocked = BlockedInThisThread::new(libc::SIGUSR1);
    let spawned = CommandBuilder::new("/bin/sh")
        .arg("-c")
        .arg("kill -USR1 $$; echo alive")
        .spawn()
        .await;
    drop(blocked);
    let mut pty = spawned.unwrap();
    let (output, status) = output_and_status(&mut pty).await;

    assert_eq!(
        status.signal(),
        Some(libc::SIGUSR1),
        "expected the shell to die of SIGUSR1, got {status}, output {output:?}"
    );
    assert!(
        !output.contains("alive"),
        "SIGUSR1 stayed blocked: {output:?}"
    );
}

/// Every disposition is reset, not only `SIGPIPE`, and the mask is empty: the
/// program the child runs reports no ignored and no blocked signal.
#[cfg(target_os = "linux")]
// current_thread: the spawn, and so the fork, runs on this thread.
#[tokio::test(flavor = "current_thread")]
async fn test_child_starts_with_no_ignored_or_blocked_signal() {
    // SIGURG's default action is to ignore it, so ignoring it explicitly
    // changes nothing for this process, yet shows in SigIgn if inherited.
    // SAFETY: SIG_IGN installs no handler.
    let previous = unsafe { libc::signal(libc::SIGURG, libc::SIG_IGN) };
    assert_ne!(previous, libc::SIG_ERR, "could not ignore SIGURG");
    let blocked = BlockedInThisThread::new(libc::SIGUSR2);

    let spawned = CommandBuilder::new("cat")
        .arg("/proc/self/status")
        .spawn()
        .await;
    drop(blocked);
    // SAFETY: puts back the disposition read above.
    unsafe { libc::signal(libc::SIGURG, previous) };
    let mut pty = spawned.unwrap();
    let (output, status) = output_and_status(&mut pty).await;

    assert!(status.success(), "cat failed: {status}, output {output:?}");
    for field in ["SigIgn:", "SigBlk:"] {
        let value = output
            .lines()
            .find_map(|line| line.trim().strip_prefix(field))
            .map(str::trim)
            .unwrap_or_else(|| panic!("no {field} line in {output:?}"));
        assert_eq!(
            u64::from_str_radix(value, 16),
            Ok(0),
            "{field} {value} in the child, expected none"
        );
    }
}

/// The PTY starts with `IUTF8` (lasterm#601). Without it, Backspace over a
/// multibyte character in canonical mode erases only its last byte.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
#[tokio::test]
async fn test_pty_starts_with_iutf8() {
    let mut pty = CommandBuilder::new("stty").arg("-a").spawn().await.unwrap();
    let (output, status) = output_and_status(&mut pty).await;

    assert!(
        status.success(),
        "stty -a failed: {status}, output {output:?}"
    );
    let flags: Vec<&str> = output.split_whitespace().collect();
    assert!(
        !flags.contains(&"-iutf8"),
        "the PTY started without IUTF8: {output:?}"
    );
    assert!(flags.contains(&"iutf8"), "no iutf8 in stty -a: {output:?}");
}

/// Verify `ExitStatus` convenience methods.
#[test]
fn test_exit_status_api() {
    let s = crate::ExitStatus::from_code(0);
    assert!(s.success());
    assert_eq!(s.code(), Some(0));
    assert_eq!(s.signal(), None);
    assert_eq!(s.to_string(), "exit code 0");

    let s = crate::ExitStatus::from_code(1);
    assert!(!s.success());

    let s = crate::ExitStatus::from_signal(9);
    assert_eq!(s.code(), None);
    assert_eq!(s.signal(), Some(9));
    assert!(!s.success());
    assert_eq!(s.to_string(), "signal 9");
}

/// Verify `PtySize` default.
#[test]
fn test_pty_size_default() {
    let sz = PtySize::default();
    assert_eq!(sz.cols, 80);
    assert_eq!(sz.rows, 24);
}
