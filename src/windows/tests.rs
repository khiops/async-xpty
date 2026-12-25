use std::fs::File;
use std::future::Future;
use std::io;
use std::io::{Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, watch};

use super::{
    create_process_with_attributes, duplicate_handle, start_io_pumps, wait_for_published_exit,
    CreatePipe, CreatePseudoConsole, OutputState, SendHandle, SendHpcon, SharedExit,
    SuspendedChild, WaitForSingleObject, WinPtyProcess, WinPtyReader, WinPtyWriter, COORD,
    CREATE_SUSPENDED, EXTENDED_STARTUPINFO_PRESENT, HPCON, S_OK,
};

struct ControlledProcess(WinPtyProcess);

impl ControlledProcess {
    fn reader(&self) -> WinPtyReader {
        self.0.reader()
    }
}

impl Drop for ControlledProcess {
    fn drop(&mut self) {
        self.0.kill_tree().ok();
    }
}

async fn controlled_process() -> (ControlledProcess, mpsc::Sender<io::Result<Vec<u8>>>) {
    let mut process = super::spawn(crate::CommandBuilder::new("cmd.exe").arg("/k"))
        .await
        .expect("spawn test shell");
    let (sender, receiver) = mpsc::channel(4);
    process.output_rx = Arc::new(tokio::sync::Mutex::new(OutputState {
        rx: receiver,
        leftover: Vec::new(),
        leftover_offset: 0,
    }));
    (ControlledProcess(process), sender)
}

#[test]
fn reader_handles_remain_send() {
    fn assert_send<T: Send>() {}
    assert_send::<WinPtyReader>();
    assert_send::<crate::PtyReader>();
}

#[tokio::test]
async fn replacing_reader_preserves_known_chunk_once() {
    let (process, sender) = controlled_process().await;
    sender.send(Ok(b"XPTY_READER_TAIL".to_vec())).await.unwrap();
    drop(sender);

    let mut first = process.reader();
    let mut prefix = [0u8; 1];
    first.read_exact(&mut prefix).await.unwrap();
    assert_eq!(&prefix, b"X");
    drop(first);

    let mut replacement = process.reader();
    let mut remainder = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(2),
        replacement.read_to_end(&mut remainder),
    )
    .await
    .expect("replacement reader timed out")
    .expect("replacement reader failed");
    assert_eq!(remainder, b"PTY_READER_TAIL");
}

#[tokio::test]
async fn retained_reader_drains_known_chunk_without_replay() {
    let (process, sender) = controlled_process().await;
    sender.send(Ok(b"ABCDE".to_vec())).await.unwrap();
    drop(sender);

    let mut reader = process.reader();
    let mut first = [0u8; 1];
    reader.read_exact(&mut first).await.unwrap();
    assert_eq!(&first, b"A");
    let mut second = [0u8; 1];
    reader.read_exact(&mut second).await.unwrap();
    assert_eq!(&second, b"B");
    let mut third = [0u8; 2];
    reader.read_exact(&mut third).await.unwrap();
    assert_eq!(&third, b"CD");
    let mut fourth = [0u8; 1];
    reader.read_exact(&mut fourth).await.unwrap();
    assert_eq!(&fourth, b"E");
    let mut next = [0u8; 1];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), reader.read(&mut next))
            .await
            .expect("EOF timed out")
            .expect("EOF failed"),
        0
    );
}

#[tokio::test]
async fn live_readers_share_tail_before_next_chunk() {
    let (process, sender) = controlled_process().await;
    sender.send(Ok(b"A\x1b[3".to_vec())).await.unwrap();
    sender.send(Ok(b"1m\xff".to_vec())).await.unwrap();

    let mut first = process.reader();
    let mut second = process.reader();
    let mut byte = [0u8; 1];
    first.read_exact(&mut byte).await.unwrap();
    assert_eq!(&byte, b"A");
    second.read_exact(&mut byte).await.unwrap();
    assert_eq!(&byte, b"\x1b");
    first.read_exact(&mut byte).await.unwrap();
    assert_eq!(&byte, b"[");
    second.read_exact(&mut byte).await.unwrap();
    assert_eq!(&byte, b"3");
    let mut next = [0u8; 3];
    first.read_exact(&mut next).await.unwrap();
    assert_eq!(&next, b"1m\xff");
    drop(sender);
    assert_eq!(second.read(&mut byte).await.unwrap(), 0);
    assert_eq!(first.read(&mut byte).await.unwrap(), 0);
}

#[tokio::test]
async fn replacement_drains_tail_before_native_error_and_eof() {
    for code in [5, 109] {
        for replacement_reads_eof_first in [false, true] {
            let (process, sender) = controlled_process().await;
            sender.send(Ok(b"AB".to_vec())).await.unwrap();
            sender
                .send(Err(io::Error::from_raw_os_error(code)))
                .await
                .unwrap();
            drop(sender);

            let mut first = process.reader();
            let mut byte = [0u8; 1];
            first.read_exact(&mut byte).await.unwrap();
            assert_eq!(&byte, b"A");
            drop(first);
            let mut replacement = process.reader();
            replacement.read_exact(&mut byte).await.unwrap();
            assert_eq!(&byte, b"B");
            assert_eq!(
                replacement
                    .read(&mut byte)
                    .await
                    .unwrap_err()
                    .raw_os_error(),
                Some(code)
            );
            let mut third = process.reader();
            if replacement_reads_eof_first {
                assert_eq!(third.read(&mut byte).await.unwrap(), 0);
                assert_eq!(replacement.read(&mut byte).await.unwrap(), 0);
            } else {
                assert_eq!(replacement.read(&mut byte).await.unwrap(), 0);
                assert_eq!(third.read(&mut byte).await.unwrap(), 0);
            }
        }
    }
}

#[tokio::test]
async fn reader_drains_accepted_bytes_after_process_owner_drops() {
    for close_before_drop in [false, true] {
        let (process, sender) = controlled_process().await;
        sender.send(Ok(b"AB".to_vec())).await.unwrap();
        sender.send(Ok(b"CD".to_vec())).await.unwrap();

        let mut reader = process.reader();
        let mut first = [0u8; 1];
        reader.read_exact(&mut first).await.unwrap();
        assert_eq!(&first, b"A");
        let sender = if close_before_drop {
            drop(sender);
            None
        } else {
            Some(sender)
        };
        drop(process);
        let mut rest = [0u8; 3];
        tokio::time::timeout(Duration::from_secs(2), reader.read_exact(&mut rest))
            .await
            .expect("reader outlived process but did not finish")
            .expect("reader failed after process dropped");
        assert_eq!(&rest, b"BCD");
        drop(sender);
        assert_eq!(reader.read(&mut first).await.unwrap(), 0);
    }
}

#[tokio::test]
async fn abandoned_pending_reader_does_not_hold_output_state() {
    let (process, sender) = controlled_process().await;
    let mut first = process.reader();
    let mut second = process.reader();
    let mut abandoned = process.reader();
    let superseded_wakes = Arc::new(CountingWaker(AtomicUsize::new(0)));
    let first_wakes = Arc::new(CountingWaker(AtomicUsize::new(0)));
    let second_wakes = Arc::new(CountingWaker(AtomicUsize::new(0)));
    let abandoned_wakes = Arc::new(CountingWaker(AtomicUsize::new(0)));
    let first_waker = Waker::from(Arc::clone(&first_wakes));
    let second_waker = Waker::from(Arc::clone(&second_wakes));
    let mut first_context = Context::from_waker(&first_waker);
    let mut second_context = Context::from_waker(&second_waker);
    let mut first_byte = [0u8; 1];
    let mut second_byte = [0u8; 1];
    assert!(Pin::new(&mut first)
        .poll_read(
            &mut Context::from_waker(&Waker::from(Arc::clone(&superseded_wakes))),
            &mut ReadBuf::new(&mut first_byte),
        )
        .is_pending());
    assert!(Pin::new(&mut first)
        .poll_read(&mut first_context, &mut ReadBuf::new(&mut first_byte))
        .is_pending());
    assert!(Pin::new(&mut second)
        .poll_read(&mut second_context, &mut ReadBuf::new(&mut second_byte))
        .is_pending());
    assert!(Pin::new(&mut abandoned)
        .poll_read(
            &mut Context::from_waker(&Waker::from(Arc::clone(&abandoned_wakes))),
            &mut ReadBuf::new(&mut [0u8; 1]),
        )
        .is_pending());
    drop(abandoned);
    assert_eq!(Arc::strong_count(&abandoned_wakes), 1);
    assert_eq!(Arc::strong_count(&superseded_wakes), 1);
    assert_eq!(first_wakes.0.load(Ordering::SeqCst), 0);
    assert_eq!(second_wakes.0.load(Ordering::SeqCst), 0);
    sender.send(Ok(b"ZY".to_vec())).await.unwrap();
    assert_eq!(superseded_wakes.0.load(Ordering::SeqCst), 0);
    assert_eq!(first_wakes.0.load(Ordering::SeqCst), 1);
    assert_eq!(second_wakes.0.load(Ordering::SeqCst), 1);
    assert_eq!(abandoned_wakes.0.load(Ordering::SeqCst), 0);
    let mut read_buf = ReadBuf::new(&mut second_byte);
    assert!(matches!(
        Pin::new(&mut second).poll_read(&mut second_context, &mut read_buf),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(read_buf.filled(), b"Z");
    assert_eq!(Arc::strong_count(&second_wakes), 2);
    let mut read_buf = ReadBuf::new(&mut first_byte);
    assert!(matches!(
        Pin::new(&mut first).poll_read(&mut first_context, &mut read_buf),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(read_buf.filled(), b"Y");
}

#[tokio::test]
async fn cancelled_read_with_retained_reader_does_not_strand_the_other_reader() {
    let (process, sender) = controlled_process().await;
    let mut remaining = process.reader();
    let mut cancelled = process.reader();
    let remaining_wakes = Arc::new(CountingWaker(AtomicUsize::new(0)));
    let cancelled_wakes = Arc::new(CountingWaker(AtomicUsize::new(0)));
    let remaining_waker = Waker::from(Arc::clone(&remaining_wakes));
    let cancelled_waker = Waker::from(Arc::clone(&cancelled_wakes));
    let mut remaining_context = Context::from_waker(&remaining_waker);
    let mut cancelled_context = Context::from_waker(&cancelled_waker);
    let mut remaining_byte = [0];
    let mut cancelled_byte = [0];
    {
        let mut read = std::pin::pin!(remaining.read(&mut remaining_byte));
        assert!(read.as_mut().poll(&mut remaining_context).is_pending());
        {
            let mut read = std::pin::pin!(cancelled.read(&mut cancelled_byte));
            assert!(read.as_mut().poll(&mut cancelled_context).is_pending());
            assert!(read.as_mut().poll(&mut cancelled_context).is_pending());
            assert_eq!(Arc::strong_count(&cancelled_wakes), 3);
        }

        sender.try_send(Ok(vec![b'A'])).unwrap();
        assert_eq!(remaining_wakes.0.load(Ordering::SeqCst), 1);
        assert!(matches!(
            read.as_mut().poll(&mut remaining_context),
            Poll::Ready(Ok(1))
        ));
    }
    assert_eq!(remaining_byte, *b"A");
    assert!(cancelled_wakes.0.load(Ordering::SeqCst) <= 1);
    let cancelled_wake_count = cancelled_wakes.0.load(Ordering::SeqCst);
    let mut next = std::pin::pin!(remaining.read(&mut remaining_byte));
    assert!(next.as_mut().poll(&mut remaining_context).is_pending());
    sender.try_send(Ok(vec![b'B'])).unwrap();
    assert_eq!(remaining_wakes.0.load(Ordering::SeqCst), 2);
    assert_eq!(
        cancelled_wakes.0.load(Ordering::SeqCst),
        cancelled_wake_count
    );
    assert_eq!(cancelled.read(&mut cancelled_byte).await.unwrap(), 1);
    assert_eq!(cancelled_byte, *b"B");
}

#[tokio::test]
async fn contended_reader_repoll_discards_the_earlier_task_waker() {
    let (process, sender) = controlled_process().await;
    let mut reader = process.reader();
    let earlier = Arc::new(CountingWaker(AtomicUsize::new(0)));
    let current = Arc::new(CountingWaker(AtomicUsize::new(0)));
    let mut byte = [0u8; 1];
    assert!(Pin::new(&mut reader)
        .poll_read(
            &mut Context::from_waker(&Waker::from(Arc::clone(&earlier))),
            &mut ReadBuf::new(&mut byte),
        )
        .is_pending());

    let guard = process.0.output_rx.try_lock().unwrap();
    assert!(Pin::new(&mut reader)
        .poll_read(
            &mut Context::from_waker(&Waker::from(Arc::clone(&current))),
            &mut ReadBuf::new(&mut byte),
        )
        .is_pending());
    drop(guard);
    assert_eq!(current.0.load(Ordering::SeqCst), 1);
    sender.try_send(Ok(vec![b'Z'])).unwrap();
    assert_eq!(earlier.0.load(Ordering::SeqCst), 0);
    reader.read_exact(&mut byte).await.unwrap();
    assert_eq!(byte, *b"Z");
}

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

#[test]
fn child_dropped_before_it_resumes_is_terminated() {
    let (input, _input_writer) = anonymous_pipe();
    let (_output_reader, output) = anonymous_pipe();
    let mut hpc: HPCON = 0;
    // SAFETY: both pipe ends stay open during the call and `hpc` is writable.
    let created = unsafe {
        CreatePseudoConsole(
            COORD { X: 80, Y: 24 },
            input.as_raw_handle(),
            output.as_raw_handle(),
            0,
            &mut hpc,
        )
    };
    assert_eq!(created, S_OK);
    let hpc = SendHpcon::new(hpc);

    let mut cmdline: Vec<u16> = "cmd.exe /d /k\0".encode_utf16().collect();
    let info = create_process_with_attributes(
        hpc.val,
        &mut cmdline,
        std::ptr::null(),
        std::ptr::null(),
        EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED,
    )
    .unwrap_or_else(|failure| panic!("{}: {}", failure.stage, failure.error));
    let child = SuspendedChild::new(&info);
    let watcher = duplicate_handle(child.process()).unwrap();

    drop(child);

    // SAFETY: `watcher` is a valid process handle owned by this test.
    assert_eq!(unsafe { WaitForSingleObject(watcher.0, 5_000) }, 0);
}
