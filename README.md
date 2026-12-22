# async-xpty

[![CI](https://github.com/khiops/async-xpty/actions/workflows/ci.yml/badge.svg)](https://github.com/khiops/async-xpty/actions/workflows/ci.yml)

Run a shell or another interactive program in a pseudo-terminal (PTY) from a
Rust application using [Tokio](https://tokio.rs/). `async-xpty` powers the
terminal agent in [Lasterm](https://github.com/khiops/lasterm).

- Read and write terminal data through Tokio `AsyncRead` and `AsyncWrite`.
- Resize the terminal, wait for the child, or terminate it. Use
  `kill_tree_scope()` to check which processes `kill_tree()` can reach.
- Use `openpty` on Linux and macOS, and ConPTY on Windows 10 version 1809 or
  later. CI covers Linux, macOS, and Windows.

## Install

If version 1.0.0 is listed on [crates.io](https://crates.io/crates/async-xpty),
use the published crate:

```toml
[dependencies]
async-xpty = "=1.0.0"
tokio = { version = "1", features = ["io-util", "macros", "rt-multi-thread"] }
```

Until then, or when using a specific Git revision, pin a commit:

```toml
[dependencies]
async-xpty = { git = "https://github.com/khiops/async-xpty", rev = "5e781ea5e25b2103cddf15df2ece55535bde432e" }
tokio = { version = "1", features = ["io-util", "macros", "rt-multi-thread"] }
```

## Quick start

Start a short command in a PTY, read a chunk of its output, and wait for its exit.

```rust,no_run
use async_xpty::CommandBuilder;
use tokio::io::AsyncReadExt;

#[tokio::main]
async fn main() -> std::io::Result<()> {
    #[cfg(unix)]
    let command = CommandBuilder::new("/bin/sh")
        .arg("-c")
        .arg("echo hello");
    #[cfg(windows)]
    let command = CommandBuilder::new("cmd.exe")
        .arg("/d")
        .arg("/c")
        .arg("echo hello");

    let mut pty = command.size(80, 24).spawn().await?;

    let mut buf = [0; 1024];
    let n = pty.reader().read(&mut buf).await?;
    println!("{}", String::from_utf8_lossy(&buf[..n]));

    let status = pty.wait().await?;
    println!("exited: {:?}", status.code());
    Ok(())
}
```

## API overview

- `CommandBuilder` configures and spawns a process attached to a PTY.
- `PtyProcess` exposes `reader()`, `writer()`, `resize()`, `wait()`, `pid()`,
  `kill()`, `kill_tree()`, and `kill_tree_scope()`.
- `PtyReader` and `PtyWriter` implement Tokio's `AsyncRead` and `AsyncWrite`.
- `PtySize` holds the number of columns and rows.
- `ExitStatus` gives the child exit code or terminating signal.

Run `cargo doc --no-deps --open` from a checkout for the full API reference.

## Platform notes

- **Resize** sends `SIGWINCH` to the process group on Unix; calls `ResizePseudoConsole` on Windows.
- **Signals** on Unix: the child starts with every signal at its default
  disposition and an empty signal mask, whatever the spawning process ignores
  or blocks. The Rust runtime ignores `SIGPIPE`; the program in the PTY does not.
- **UTF-8 input** on Linux and macOS: the PTY starts with `IUTF8` set, as in a
  UTF-8 terminal emulator, so Backspace in canonical mode (`read`, a password
  prompt) erases a whole multibyte character, not its last byte. If the flag
  cannot be set, the spawn goes on without it.
- **`kill_tree_scope()`** reports whether `kill_tree()` reaches a Windows job's
  whole tree, the child's Unix process group, or only a direct Windows child.
  The whole-tree scope remains valid after `wait()` and is torn down when its
  `PtyProcess` is dropped, unless the workload retained a handle to its job.
- **`kill()` / `kill_tree()`** on Unix reject signalling after this instance's
  `wait()` has observed exit, including `ECHILD`; this is not protection
  against PID reuse. A successful group signal does not mean every member is
  gone, and descendants that call `setsid()` escape it. On Windows, `kill()`
  fails for an exited process.
- **Windows launch diagnostics** use the `async_xpty::windows::spawn` tracing
  target. A warning records a child process that could not be created or
  started. When Windows refuses the job, the launch goes on without it and the
  refusal is logged at debug level. The events include the failing step and its
  Windows error code.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in this crate by you, as defined in the Apache-2.0 license, shall
be dual licensed as above, without any additional terms or conditions.

## History

`async-xpty` was originally developed inside the
[lasterm](https://github.com/khiops/lasterm) monorepo and extracted to its own
repository (with history) to live as a standalone, independently-versioned library.
