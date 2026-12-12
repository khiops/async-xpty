#[cfg(windows)]
#[tokio::test]
async fn conpty_cmd_survives_3s() {
    use async_xpty::CommandBuilder;
    use tokio::io::AsyncReadExt;
    use tokio::time::{timeout, Duration};
    let cmd = CommandBuilder::new("cmd.exe").arg("/k").size(80, 24);
    let mut proc = cmd.spawn().await.expect("spawn failed");
    assert!(proc.pid() > 0, "spawn must expose the child's process ID");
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
    writer
        .shutdown()
        .await
        .expect("PTY writer shutdown must leave the input stream usable");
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
async fn builder_applies_arguments_environment_and_initial_size() {
    use async_xpty::CommandBuilder;
    use tokio::io::AsyncReadExt;
    use tokio::time::{timeout, Duration};

    let mut process = CommandBuilder::new("cmd.exe")
        .arg("/d")
        .args([
            "/q",
            "/c",
            "echo XPTY_BUILDER_first_%XPTY_BUILDER_ONE%_%XPTY_BUILDER_TWO%_%XPTY_BUILDER_THREE%&mode con",
        ])
        .env("XPTY_BUILDER_ONE", "one")
        .envs([
            ("XPTY_BUILDER_TWO", "two"),
            ("XPTY_BUILDER_THREE", "three"),
        ])
        .size(103, 37)
        .spawn()
        .await
        .expect("spawn builder fixture");
    let mut output = Vec::new();
    let result = timeout(Duration::from_secs(8), async {
        let mut reader = process.reader();
        let mut chunk = [0u8; 1024];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) => return Ok::<(), std::io::Error>(()),
                Ok(count) => output.extend_from_slice(&chunk[..count]),
                Err(error) if error.raw_os_error() == Some(109) => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    })
    .await;
    if result.is_err() {
        process.kill_tree().ok();
    }
    result
        .expect("builder fixture output timed out")
        .expect("builder fixture output failed");
    let status = timeout(Duration::from_secs(5), process.wait())
        .await
        .expect("builder fixture did not exit")
        .expect("builder fixture wait failed");
    assert_eq!(status.code(), Some(0));
    let text = String::from_utf8_lossy(&output);
    assert!(text.contains("XPTY_BUILDER_first_one_two_three"), "{text}");
    let dimensions: Vec<u16> = text
        .lines()
        .filter_map(|line| line.split_once(':')?.1.trim().parse().ok())
        .collect();
    assert!(dimensions.starts_with(&[37, 103]), "{text}");
}

#[cfg(windows)]
#[tokio::test]
async fn cleared_environment_still_launches_with_explicit_values() {
    use async_xpty::CommandBuilder;
    use tokio::io::AsyncReadExt;
    use tokio::time::{timeout, Duration};

    let mut process = CommandBuilder::new("cmd.exe")
        .args([
            "/d",
            "/q",
            "/c",
            "if defined USERNAME (echo XPTY_INHERITED) else echo XPTY_CLEARED&echo %XPTY_EXPLICIT%&echo %PATH%",
        ])
        .env_clear()
        .env("XPTY_EXPLICIT", "XPTY_PRESENT")
        .env("PATH", "XPTY_CUSTOM_PATH")
        .spawn()
        .await
        .expect("launch with a cleared environment");
    let mut output = Vec::new();
    let read_result = timeout(
        Duration::from_secs(8),
        process.reader().read_to_end(&mut output),
    )
    .await;
    let read_ok = matches!(&read_result, Ok(Ok(_)))
        || matches!(&read_result, Ok(Err(error)) if error.raw_os_error() == Some(109));
    if !read_ok {
        process.kill_tree().ok();
    }
    assert!(read_ok, "cleared-environment read failed: {read_result:?}");
    let status = process
        .wait()
        .await
        .expect("wait for cleared-environment child");
    assert_eq!(status.code(), Some(0));
    let text = String::from_utf8_lossy(&output);
    assert!(text.contains("XPTY_CLEARED"), "{text}");
    assert!(text.contains("XPTY_PRESENT"), "{text}");
    assert!(text.contains("XPTY_CUSTOM_PATH"), "{text}");
    assert!(text.to_ascii_lowercase().contains("system32"), "{text}");
    assert!(!text.contains("XPTY_INHERITED"), "{text}");
}

#[cfg(windows)]
#[tokio::test]
async fn nonexistent_working_directory_returns_native_launch_error() {
    use async_xpty::CommandBuilder;

    let missing = std::env::temp_dir().join(format!(
        "async-xpty-missing-directory-{}",
        std::process::id()
    ));
    assert!(!missing.exists(), "fixture directory unexpectedly exists");
    let error = CommandBuilder::new("cmd.exe")
        .args(["/d", "/c", "exit 0"])
        .current_dir(missing)
        .spawn()
        .await
        .err()
        .expect("spawn should refuse a missing working directory");
    assert_eq!(error.raw_os_error(), Some(267));
}

#[cfg(windows)]
#[tokio::test]
async fn resize_changes_child_console_columns_and_rows() {
    use async_xpty::{CommandBuilder, PtyReader, PtySize};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::{timeout, Duration};

    async fn reported_dimensions(reader: &mut PtyReader, marker: &[u8]) -> Vec<u16> {
        let mut output = Vec::new();
        timeout(Duration::from_secs(8), async {
            let mut chunk = [0u8; 1024];
            loop {
                let count = reader.read(&mut chunk).await.expect("read mode output");
                assert!(count > 0, "mode output ended before marker");
                output.extend_from_slice(&chunk[..count]);
                if output
                    .windows(marker.len())
                    .filter(|part| *part == marker)
                    .count()
                    >= 2
                {
                    break;
                }
            }
        })
        .await
        .expect("mode output timed out");
        let text = String::from_utf8_lossy(&output);
        text.lines()
            .filter_map(|line| {
                let digits: String = line
                    .rsplit_once(':')?
                    .1
                    .trim_start()
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect();
                digits.parse().ok()
            })
            .collect()
    }

    let mut process = CommandBuilder::new("cmd.exe")
        .args(["/d", "/q", "/k"])
        .size(80, 24)
        .spawn()
        .await
        .expect("spawn test shell");
    let mut reader = process.reader();
    let mut writer = process.writer();
    writer
        .write_all(b"echo XPTY_MODE_BEGIN_1&mode con&echo XPTY_MODE_END_1\r\n")
        .await
        .expect("request initial dimensions");
    let initial = reported_dimensions(&mut reader, b"XPTY_MODE_END_1").await;
    process
        .resize(PtySize {
            cols: 103,
            rows: 37,
        })
        .await
        .expect("resize test PTY");
    writer
        .write_all(b"echo XPTY_MODE_BEGIN_2&mode con&echo XPTY_MODE_END_2\r\n")
        .await
        .expect("request resized dimensions");
    let resized = reported_dimensions(&mut reader, b"XPTY_MODE_END_2").await;
    process.kill_tree().expect("stop test shell");
    timeout(Duration::from_secs(5), process.wait())
        .await
        .expect("test shell did not exit")
        .expect("test shell wait failed");
    assert!(initial.starts_with(&[24, 80]), "initial: {initial:?}");
    assert!(
        resized.windows(2).any(|pair| pair == [37, 103]),
        "resized: {resized:?}"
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
#[test]
fn exit_status_reports_code_and_signal() {
    use async_xpty::ExitStatus;

    let success = ExitStatus::from_code(0);
    assert_eq!(success.code(), Some(0));
    assert_eq!(success.signal(), None);
    assert!(success.success());
    assert_eq!(success.to_string(), "exit code 0");

    let failure = ExitStatus::from_code(23);
    assert_eq!(failure.code(), Some(23));
    assert!(!failure.success());
    assert_eq!(failure.to_string(), "exit code 23");

    let signal = ExitStatus::from_signal(9);
    assert_eq!(signal.code(), None);
    assert_eq!(signal.signal(), Some(9));
    assert!(!signal.success());
    assert_eq!(signal.to_string(), "signal 9");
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
