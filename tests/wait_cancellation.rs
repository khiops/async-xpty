//! Keep the resource-count check in its own test process: other ConPTY tests
//! create handles concurrently when they share an integration-test binary.

#[cfg(windows)]
#[test]
fn cancelled_wait_releases_resources_and_keeps_pty_usable() {
    use async_xpty::CommandBuilder;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::runtime::Builder;
    use tokio::time::{timeout, Duration};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

    fn handle_count() -> u32 {
        let mut count = 0;
        // SAFETY: the pseudo-handle names this process and `count` is writable.
        let ok = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
        assert_ne!(ok, 0, "GetProcessHandleCount failed");
        count
    }

    let runtime = Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(8)
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let mut process = CommandBuilder::new("cmd.exe")
            .arg("/k")
            .spawn()
            .await
            .expect("spawn test shell");

        let baseline = handle_count();
        let mut cancelled = 0;
        for _ in 0..5 {
            cancelled += usize::from(
                timeout(Duration::from_millis(40), process.wait())
                    .await
                    .is_err(),
            );
        }
        let started_waits = handle_count();
        for _ in 0..7 {
            cancelled += usize::from(
                timeout(Duration::from_millis(40), process.wait())
                    .await
                    .is_err(),
            );
        }
        let queued_waits = handle_count();
        let unrelated = timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking(|| 17),
        )
        .await;

        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut reader = process.reader();
        let mut writer = process.writer();
        let mut output = Vec::new();
        let io_result = timeout(Duration::from_secs(3), async {
            writer.write_all(b"set /a 6*7\r\n").await?;
            let mut chunk = [0; 1024];
            loop {
                let count = reader.read(&mut chunk).await?;
                if count == 0 {
                    return Err(std::io::Error::other("PTY closed before command response"));
                }
                output.extend_from_slice(&chunk[..count]);
                if output.windows(4).any(|part| part == b"42\r\n") {
                    return Ok::<(), std::io::Error>(());
                }
            }
        })
        .await;

        let exit_writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            writer.write_all(b"exit 23\r\n").await
        });
        let waited = timeout(Duration::from_secs(5), process.wait()).await;
        let exit_sent = timeout(Duration::from_secs(2), exit_writer).await;
        let exit_code = match &waited {
            Ok(Ok(status)) => status.code(),
            _ => None,
        };
        if exit_code != Some(23) {
            process.kill_tree().ok();
            timeout(Duration::from_secs(5), process.wait()).await.ok();
        }

        assert_eq!(cancelled, 12, "test shell exited during cancellation");
        assert!(
            queued_waits <= baseline + 4,
            "cancelled waits retained handles: baseline={baseline}, after first five={started_waits}, after twelve={queued_waits}"
        );
        assert!(
            queued_waits <= started_waits + 4,
            "queued cancelled waits retained handles: after first five={started_waits}, after twelve={queued_waits}"
        );
        assert!(
            matches!(unrelated, Ok(Ok(17))),
            "cancelled waits retained the blocking pool: {unrelated:?}"
        );
        assert!(
            matches!(io_result, Ok(Ok(()))),
            "PTY stopped responding after cancellation: {io_result:?}; output={:?}",
            String::from_utf8_lossy(&output)
        );
        assert!(
            matches!(exit_sent, Ok(Ok(Ok(())))),
            "could not send delayed exit command: {exit_sent:?}"
        );
        assert_eq!(exit_code, Some(23), "wait lost the child exit: {waited:?}");

        drop(reader);
        drop(process);
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Fill the five spare slots left by the ConPTY watcher and I/O pumps.
        // A queued per-call waiter must not retain a duplicated handle while
        // these blockers are still running.
        let mut queued_process = CommandBuilder::new("cmd.exe")
            .arg("/k")
            .spawn()
            .await
            .expect("spawn queued-wait shell");
        tokio::time::sleep(Duration::from_millis(100)).await;
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let started = Arc::new(AtomicUsize::new(0));
        let mut blockers = Vec::new();
        for _ in 0..5 {
            let gate = Arc::clone(&gate);
            let started = Arc::clone(&started);
            blockers.push(tokio::task::spawn_blocking(move || {
                started.fetch_add(1, Ordering::SeqCst);
                let (lock, condvar) = &*gate;
                let mut released = lock.lock().expect("lock blocker gate");
                while !*released {
                    released = condvar.wait(released).expect("wait on blocker gate");
                }
            }));
        }
        let blockers_started = timeout(Duration::from_secs(2), async {
            while started.load(Ordering::SeqCst) != 5 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok();
        let queued_baseline = handle_count();
        let mut queued_cancelled = 0;
        if blockers_started {
            for _ in 0..7 {
                queued_cancelled += usize::from(
                    timeout(Duration::from_millis(40), queued_process.wait())
                        .await
                        .is_err(),
                );
            }
        }
        let queued_after = handle_count();

        {
            let (lock, condvar) = &*gate;
            *lock.lock().expect("release blocker gate") = true;
            condvar.notify_all();
        }
        let blockers_done = timeout(Duration::from_secs(5), async {
            for blocker in blockers {
                blocker.await?;
            }
            Ok::<(), tokio::task::JoinError>(())
        })
        .await;
        queued_process.kill_tree().ok();
        let cleanup = timeout(Duration::from_secs(5), queued_process.wait()).await;

        assert!(
            blockers_started,
            "only {} of five pool blockers started",
            started.load(Ordering::SeqCst)
        );
        assert_eq!(queued_cancelled, 7, "queued shell exited during waits");
        assert!(
            queued_after <= queued_baseline + 4,
            "queued cancelled waits retained handles: baseline={queued_baseline}, after={queued_after}"
        );
        assert!(matches!(blockers_done, Ok(Ok(()))), "blockers did not finish");
        assert!(matches!(cleanup, Ok(Ok(_))), "queued shell cleanup failed");
    });
}
