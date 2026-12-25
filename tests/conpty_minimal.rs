#[cfg(windows)]
#[tokio::test]
async fn conpty_cmd_survives_3s() {
    use async_xpty::CommandBuilder;
    use tokio::io::AsyncReadExt;
    use tokio::time::{timeout, Duration};
    let cmd = CommandBuilder::new("cmd.exe").arg("/k").size(80, 24);
    let mut proc = cmd.spawn().await.expect("spawn failed");
    let mut reader = proc.reader();
    let mut all_output = Vec::new();
    let mut buf = vec![0u8; 4096];
    let result = timeout(Duration::from_secs(3), async {
        loop {
            match reader.read(&mut buf).await {
                Ok(0) => return "EOF",
                Err(e) => return Box::leak(format!("Error: {}", e).into_boxed_str()),
                Ok(n) => all_output.extend_from_slice(&buf[..n]),
            }
        }
    })
    .await;
    let s: String = all_output
        .iter()
        .map(|&b| {
            if (0x20..0x7f).contains(&b) {
                b as char
            } else {
                '.'
            }
        })
        .collect();
    println!("Output ({} bytes): {}", all_output.len(), s);
    match result {
        Err(_) => println!("PASS: cmd.exe survived 3 seconds"),
        Ok(reason) => {
            if let Ok(status) = proc.wait().await {
                println!(
                    "Exit code: {} (0x{:08x})",
                    status.code().unwrap_or(-1),
                    status.code().unwrap_or(-1) as u32
                );
            }
            panic!("FAIL: cmd.exe did not survive - {}", reason);
        }
    }
}
#[cfg(not(windows))]
#[test]
fn conpty_cmd_survives_3s() {
    println!("Skipped");
}

#[cfg(windows)]
#[tokio::test]
async fn conpty_writer_reaches_shell() {
    use async_xpty::CommandBuilder;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::{timeout, Duration};

    let cmd = CommandBuilder::new("cmd.exe").arg("/k").size(80, 24);
    let mut proc = cmd.spawn().await.expect("spawn failed");
    let mut reader = proc.reader();
    let mut writer = proc.writer();
    let acknowledgement = b"\r\nXPTY_WRITER_ACK_3";
    let mut output = Vec::new();

    let result = timeout(Duration::from_secs(8), async {
        writer.write_all(b"echo XPTY_WRITER_ACK_3\r\n").await?;
        let mut chunk = [0; 4096];
        loop {
            let count = reader.read(&mut chunk).await?;
            if count == 0 {
                return Err(std::io::Error::other(
                    "ConPTY output closed before acknowledgement",
                ));
            }
            output.extend_from_slice(&chunk[..count]);
            if output
                .windows(acknowledgement.len())
                .any(|part| part == acknowledgement)
            {
                return Ok(());
            }
        }
    })
    .await;

    proc.kill_tree().expect("failed to stop test shell");
    timeout(Duration::from_secs(5), proc.wait())
        .await
        .expect("test shell did not exit")
        .expect("failed to wait for test shell");
    assert!(
        matches!(result, Ok(Ok(()))),
        "writer did not reach shell: {result:?}; output: {:?}",
        String::from_utf8_lossy(&output)
    );
}

#[cfg(windows)]
#[tokio::test]
async fn dropping_a_pending_reader_still_wakes_the_other_reader() {
    use async_xpty::CommandBuilder;
    use std::{
        io,
        pin::Pin,
        sync::Arc,
        task::{Context, Poll, Wake, Waker},
    };
    use tokio::{
        io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf},
        sync::Notify,
        time::{timeout, Duration},
    };

    #[derive(Default)]
    struct ReadWake(Notify);

    impl Wake for ReadWake {
        fn wake(self: Arc<Self>) {
            self.0.notify_one();
        }
    }

    let mut process = CommandBuilder::new("cmd.exe")
        .args(["/d", "/q", "/k", "prompt XPTY_READERS_READY$S"])
        .spawn()
        .await
        .expect("spawn test shell");
    let result: io::Result<bool> = async {
        let mut first = process.reader();
        let mut second = process.reader();
        let mut writer = process.writer();
        let mut bytes = [0; 1024];
        let mut output = Vec::new();
        timeout(Duration::from_secs(5), async {
            let marker = b"XPTY_READERS_READY ";
            while !output.windows(marker.len()).any(|window| window == marker) {
                let count = first.read(&mut bytes).await?;
                if count == 0 {
                    return Err(io::Error::other("shell exited during setup"));
                }
                output.extend_from_slice(&bytes[..count]);
            }
            Ok(())
        })
        .await
        .map_err(io::Error::other)??;

        let first_wake = Arc::new(ReadWake::default());
        let first_waker = Waker::from(Arc::clone(&first_wake));
        let last_waker = Waker::from(Arc::new(ReadWake::default()));
        // Arm both readers before typing. Reject any wake already delivered
        // before input, then check the next wake and the response separately.
        for (reader, waker) in [(&mut first, &first_waker), (&mut second, &last_waker)] {
            loop {
                let mut buf = ReadBuf::new(&mut bytes);
                match Pin::new(&mut *reader).poll_read(&mut Context::from_waker(waker), &mut buf) {
                    Poll::Pending => break,
                    Poll::Ready(Ok(())) if !buf.filled().is_empty() => {}
                    Poll::Ready(Ok(())) => {
                        return Err(io::Error::other(
                            "shell exited before both reads were pending",
                        ))
                    }
                    Poll::Ready(Err(error)) => return Err(error),
                }
            }
        }
        drop(second);
        tokio::select! {
            biased;
            _ = first_wake.0.notified() => {
                return Err(io::Error::other("setup woke the first reader"));
            }
            _ = std::future::ready(()) => {}
        }

        writer.write_all(b"set /a 6*7\r\n").await?;
        let woke = timeout(Duration::from_secs(2), first_wake.0.notified())
            .await
            .is_ok();
        output.clear();
        timeout(Duration::from_secs(5), async {
            while !output
                .split_inclusive(|&byte| byte == b'\n')
                .any(|line| line == b"42\r\n")
            {
                let count = first.read(&mut bytes).await?;
                if count == 0 {
                    return Err(io::Error::other("shell exited before producing the result"));
                }
                output.extend_from_slice(&bytes[..count]);
            }
            Ok(())
        })
        .await
        .map_err(io::Error::other)??;
        Ok(woke)
    }
    .await;
    process.kill_tree().expect("stop test shell");
    timeout(Duration::from_secs(5), process.wait())
        .await
        .expect("test shell exit")
        .expect("wait for test shell");
    assert!(
        result.expect("shell produced output"),
        "the reader still pending was never woken"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn replacing_reader_preserves_unread_output() {
    use async_xpty::CommandBuilder;
    use std::io;
    use tokio::io::AsyncReadExt;
    use tokio::time::{timeout, Duration};

    let mut process = CommandBuilder::new("cmd.exe")
        .args(["/d", "/q", "/c", "echo BEGIN_XPTY_READER_REPLACEMENT_24"])
        .spawn()
        .await
        .expect("spawn test shell");
    let outcome: io::Result<(Vec<u8>, Vec<u8>)> = async {
        let mut first = process.reader();
        let mut prefix = Vec::new();
        timeout(Duration::from_secs(5), async {
            loop {
                let mut byte = [0u8; 1];
                let count = first.read(&mut byte).await?;
                if count == 0 {
                    return Err(io::Error::other("output ended before the marker"));
                }
                prefix.push(byte[0]);
                if prefix.ends_with(b"BEGIN_X") {
                    return Ok::<(), io::Error>(());
                }
            }
        })
        .await
        .map_err(io::Error::other)??;
        drop(first);

        let mut replacement = process.reader();
        let mut remaining = Vec::new();
        timeout(Duration::from_secs(5), async {
            let mut chunk = [0u8; 1024];
            loop {
                match replacement.read(&mut chunk).await {
                    Ok(0) => return Ok::<(), io::Error>(()),
                    Ok(count) => remaining.extend_from_slice(&chunk[..count]),
                    Err(error) if error.raw_os_error() == Some(109) => return Ok(()),
                    Err(error) => return Err(error),
                }
            }
        })
        .await
        .map_err(io::Error::other)??;
        timeout(Duration::from_secs(5), process.wait())
            .await
            .map_err(io::Error::other)??;
        Ok((prefix, remaining))
    }
    .await;
    if outcome.is_err() {
        process.kill_tree().ok();
        timeout(Duration::from_secs(5), process.wait()).await.ok();
    }
    let (prefix, remaining) = outcome.expect("reader replacement fixture failed");

    let mut combined = prefix;
    combined.extend_from_slice(&remaining);
    assert!(
        remaining.starts_with(b"PTY_READER_REPLACEMENT_24"),
        "replacement reader lost the marker suffix: {:?}",
        String::from_utf8_lossy(&combined)
    );
    assert_eq!(
        combined
            .windows(b"BEGIN_XPTY_READER_REPLACEMENT_24".len())
            .filter(|part| *part == b"BEGIN_XPTY_READER_REPLACEMENT_24")
            .count(),
        1,
        "replacement reader replayed or lost the marker"
    );
    assert_eq!(
        remaining
            .windows(b"PTY_READER_REPLACEMENT_24".len())
            .filter(|part| *part == b"PTY_READER_REPLACEMENT_24")
            .count(),
        1,
        "replacement reader replayed the marker suffix"
    );
}

#[cfg(windows)]
async fn exit_before_first_wait(cancel_first: bool) {
    use async_xpty::CommandBuilder;
    use std::io;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::{timeout, Duration};

    let mut process = CommandBuilder::new("cmd.exe")
        .arg("/k")
        .spawn()
        .await
        .expect("spawn test shell");
    let outcome: io::Result<_> = async {
        if cancel_first
            && timeout(Duration::from_millis(40), process.wait())
                .await
                .is_ok()
        {
            return Err(io::Error::other("test shell exited before cancellation"));
        }

        let mut writer = process.writer();
        timeout(Duration::from_secs(2), writer.write_all(b"exit 23\r\n"))
            .await
            .map_err(io::Error::other)??;
        let mut reader = process.reader();
        timeout(Duration::from_secs(5), async {
            let mut chunk = [0; 1024];
            loop {
                match reader.read(&mut chunk).await {
                    Ok(0) => return Ok::<(), io::Error>(()),
                    Err(error) if error.raw_os_error() == Some(109) => {
                        // Closing ConPTY can end the output pipe with ERROR_BROKEN_PIPE.
                        return Ok(());
                    }
                    Ok(_) => {}
                    Err(error) => return Err(error),
                }
            }
        })
        .await
        .map_err(io::Error::other)??;

        timeout(Duration::from_secs(1), process.wait())
            .await
            .map_err(io::Error::other)?
    }
    .await;
    if outcome.is_err() {
        process.kill_tree().ok();
        timeout(Duration::from_secs(5), process.wait()).await.ok();
    }
    let status = outcome.expect("first wait after exit failed");
    assert_eq!(status.code(), Some(23));
}

#[cfg(windows)]
#[tokio::test]
async fn first_wait_after_exit_observes_status() {
    exit_before_first_wait(false).await;
}

#[cfg(windows)]
#[tokio::test]
async fn first_wait_after_cancel_and_exit_observes_status() {
    exit_before_first_wait(true).await;
}

#[cfg(windows)]
#[tokio::test]
async fn missing_program_returns_the_native_error() {
    let error = async_xpty::CommandBuilder::new("async-xpty-no-such-program.exe")
        .spawn()
        .await
        .err()
        .expect("a missing program must not spawn");
    assert_eq!(error.raw_os_error(), Some(2)); // ERROR_FILE_NOT_FOUND
}

#[cfg(windows)]
const ARGUMENTS_FILE_ENV: &str = "ASYNC_XPTY_ARGUMENTS_FILE";

/// Child of `spawned_program_receives_each_argument_as_given`: reports the
/// arguments it received. A file keeps them apart from terminal rendering.
#[cfg(windows)]
#[test]
fn arguments_fixture() {
    let Some(path) = std::env::var_os(ARGUMENTS_FILE_ENV) else {
        return;
    };
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    std::fs::write(path, arguments.join("\0")).expect("report the arguments");
}

#[cfg(windows)]
#[tokio::test]
async fn spawned_program_receives_each_argument_as_given() {
    use async_xpty::CommandBuilder;
    use tokio::time::{timeout, Duration};

    // The test harness reads the extra arguments as more test names to run.
    let fixture = ["--exact", "arguments_fixture"];
    let cases: &[&[&str]] = &[
        // Backslashes before the closing quote.
        &[r"C:\My Dir\", "next"],
        &[r"C:\My Dir\\\", "next"],
        &["tab\there\\", "next"],
        &[r"C:\My Dir\", r"C:\Other Dir\", "next"],
        &[r"C:\My Dir\ ", r"C:\Other Dir\"],
        // Backslashes before an inner quote.
        &[r#"say \"hi"#, "next"],
        &[r#"say \\\"hi\\"#, "next"],
        &[r#"\"""#, "next"],
        &[r#"a\\"b\"c\"#, "next"],
        // Backslashes that stand before no quote.
        &[r"C:\My Dir", "next"],
        &[r"\\server\My Share\\file", "next"],
        &[r"C:\Dir\", "next"],
        // No backslash.
        &["", "next"],
        &[r#"say "hi""#, "next"],
        &["plain", "next"],
    ];
    let report = std::env::temp_dir().join(format!("async-xpty-arguments-{}", std::process::id()));

    let mut failures = Vec::new();
    for case in cases {
        let mut command =
            CommandBuilder::new(std::env::current_exe().unwrap().to_string_lossy()).args(fixture);
        for argument in *case {
            command = command.arg(*argument);
        }
        let mut process = command
            .env(ARGUMENTS_FILE_ENV, report.to_string_lossy())
            .spawn()
            .await
            .expect("spawn the fixture");
        let exit = timeout(Duration::from_secs(60), process.wait()).await;
        if exit.is_err() {
            process.kill_tree().ok();
        }
        let received = std::fs::read_to_string(&report);
        std::fs::remove_file(&report).ok();
        let status = exit
            .expect("the fixture did not exit")
            .expect("wait for the fixture");
        assert!(status.success(), "the fixture failed: {status:?}");

        let received = received.expect("the fixture reported no arguments");
        let received: Vec<&str> = received.split('\0').skip(fixture.len()).collect();
        if received != *case {
            failures.push(format!("given {case:?}, received {received:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
