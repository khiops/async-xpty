use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::io::{FromRawHandle, IntoRawHandle};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use tokio::io::AsyncWrite;
use tokio::sync::{mpsc, watch};

use super::{
    start_io_pumps, wait_for_published_exit, CreatePipe, SendHandle, SharedExit, WinPtyWriter,
};

#[tokio::test]
async fn closed_exit_channel_returns_error() {
    let (sender, mut receiver) = watch::channel(None::<SharedExit>);
    drop(sender);

    let error = tokio::time::timeout(
        Duration::from_secs(1),
        wait_for_published_exit(&mut receiver),
    )
    .await
    .expect("closed watcher channel did not stop waiting")
    .expect_err("closed watcher channel must fail");
    assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
}

#[tokio::test]
async fn published_native_wait_error_keeps_raw_code() {
    let (sender, mut receiver) = watch::channel(None::<SharedExit>);
    sender
        .send(Some(Arc::new(Err(std::io::Error::from_raw_os_error(5)))))
        .expect("receiver must remain open");

    let error = wait_for_published_exit(&mut receiver)
        .await
        .expect_err("published native error must fail");
    assert_eq!(error.raw_os_error(), Some(5));
}

fn anonymous_pipe() -> (File, File) {
    let mut reader = std::ptr::null_mut();
    let mut writer = std::ptr::null_mut();
    // SAFETY: CreatePipe initializes both distinct handles on success.
    let opened = unsafe { CreatePipe(&mut reader, &mut writer, std::ptr::null(), 0) };
    assert_ne!(opened, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: Each File takes ownership of one handle.
    unsafe { (File::from_raw_handle(reader), File::from_raw_handle(writer)) }
}

#[test]
fn output_pump_answers_after_input_pump_closes() {
    // Keep the entire test bounded, including blocking pipe calls and
    // runtime shutdown if a pump stops making progress.
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let (mut conpty_input, stdin) = anonymous_pipe();
                let (stdout, mut conpty_output) = anonymous_pipe();
                let (input, mut output, input_task) = start_io_pumps(
                    SendHandle(stdin.into_raw_handle()),
                    SendHandle(stdout.into_raw_handle()),
                );

                input.send(b"input".to_vec()).await.unwrap();
                let mut user_input = [0; 5];
                conpty_input.read_exact(&mut user_input).unwrap();
                assert_eq!(&user_input, b"input");
                drop(input);
                tokio::time::timeout(Duration::from_secs(2), input_task)
                    .await
                    .expect("input pump did not stop")
                    .unwrap();

                conpty_output.write_all(b"\x1b[6n").unwrap();
                let query = tokio::time::timeout(Duration::from_secs(2), output.recv())
                    .await
                    .expect("output pump stalled")
                    .unwrap()
                    .unwrap();
                assert_eq!(query, b"\x1b[6n");
                drop(conpty_output);
                let _ = tokio::time::timeout(Duration::from_secs(2), output.recv())
                    .await
                    .expect("output pump did not finish");
                assert!(tokio::time::timeout(Duration::from_secs(2), output.recv())
                    .await
                    .expect("output pump did not close the channel")
                    .is_none());

                let (response_tx, response_rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let mut response = Vec::new();
                    let _ =
                        response_tx.send(conpty_input.read_to_end(&mut response).map(|_| response));
                });
                let response = response_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("stdin handle remained open")
                    .unwrap();
                assert_eq!(response, b"\x1b[1;1R", "cursor response went missing");
            });
            runtime.shutdown_timeout(Duration::from_secs(2));
        });
        let _ = done_tx.send(result);
    });
    done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("pump test exceeded its deadline")
        .expect("pump test panicked");
}

/// Counts wake-ups. Each one asks the runtime to poll the task again.
struct CountingWaker(AtomicUsize);

impl Wake for CountingWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// A stdin channel holding one chunk the stdin thread has not taken yet.
/// ConPTY takes no input while its own output is blocked, so in practice
/// the channel stays full until somebody reads the output (#10).
fn full_channel() -> (WinPtyWriter, mpsc::Receiver<Vec<u8>>) {
    let (tx, rx) = mpsc::channel::<Vec<u8>>(1);
    tx.try_send(b"queued".to_vec()).unwrap();
    (WinPtyWriter::new(tx), rx)
}

#[test]
fn write_to_a_full_channel_waits_without_waking_itself() {
    let (mut writer, mut rx) = full_channel();
    let wakes = Arc::new(CountingWaker(AtomicUsize::new(0)));
    let waker = Waker::from(Arc::clone(&wakes));
    let mut cx = Context::from_waker(&waker);

    assert!(Pin::new(&mut writer)
        .poll_write(&mut cx, b"input")
        .is_pending());
    assert_eq!(
        wakes.0.load(Ordering::SeqCst),
        0,
        "a pending write must not ask to be polled again while the channel stays full"
    );

    // The stdin thread takes the queued chunk: a slot frees and the
    // writer is woken once.
    assert_eq!(rx.try_recv().unwrap(), b"queued");
    assert_eq!(wakes.0.load(Ordering::SeqCst), 1);

    match Pin::new(&mut writer).poll_write(&mut cx, b"input") {
        Poll::Ready(Ok(n)) => assert_eq!(n, b"input".len()),
        other => panic!("expected the write to complete, got {other:?}"),
    }
    assert_eq!(rx.try_recv().unwrap(), b"input");
}

#[tokio::test]
async fn write_task_is_not_polled_again_until_a_slot_frees() {
    let (mut writer, mut rx) = full_channel();
    let polls = Arc::new(AtomicUsize::new(0));
    let task_polls = Arc::clone(&polls);
    let task = tokio::spawn(std::future::poll_fn(move |cx| {
        task_polls.fetch_add(1, Ordering::SeqCst);
        Pin::new(&mut writer).poll_write(cx, b"input")
    }));

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        polls.load(Ordering::SeqCst),
        1,
        "the write task spun while the channel was full"
    );

    assert_eq!(rx.recv().await.unwrap(), b"queued");
    assert_eq!(task.await.unwrap().unwrap(), b"input".len());
    assert_eq!(polls.load(Ordering::SeqCst), 2);
    assert_eq!(rx.recv().await.unwrap(), b"input");
}
