//! Windows ConPTY backend for `async-xpty`.
//!
//! Uses the Windows Pseudo Console (ConPTY) API introduced in Windows 10 1809.
//!
//! # Architecture
//!
//! ```text
//! CreatePipe(stdin)  → hStdinRead  (child reads)  / hStdinWrite  (we write)
//! CreatePipe(stdout) → hStdoutWrite (child writes) / hStdoutRead  (we read)
//! CreatePseudoConsole(size, hStdinRead, hStdoutWrite) → hPC
//! CreateProcessW(shell, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE=hPC) → hProcess
//! ```
//!
//! Because anonymous pipes don't support overlapped I/O, all blocking
//! `ReadFile`/`WriteFile` calls are dispatched to `tokio::task::spawn_blocking`
//! so the async executor remains unblocked.
//!
//! # Cursor-position requests
//!
//! The reader detects `\x1b[6n` in output chunks and sends a static
//! `\x1b[1;1R` response on the input pipe. Standard ConPTY creation does not
//! request cursor inheritance.

use std::io;
use std::sync::Arc;

use tokio::task;

use windows_sys::Win32::Foundation::SetHandleInformation;
use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE, HANDLE_FLAG_INHERIT,
    INVALID_HANDLE_VALUE, S_OK,
};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::Console::{
    ClosePseudoConsole, CreatePseudoConsole, GetStdHandle, ResizePseudoConsole, COORD, HPCON,
    STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, IsProcessInJob, JobObjectExtendedLimitInformation, SetInformationJobObject,
    TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess, GetExitCodeProcess,
    InitializeProcThreadAttributeList, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject, EXTENDED_STARTUPINFO_PRESENT, INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTUPINFOEXW,
};

use crate::{CommandBuilder, ExitStatus, KillTreeScope, PtySize};

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE` attribute identifier.
///
/// Defined as `22 | 0x0002_0000` in the Windows SDK. We hard-code it here
/// rather than depending on a feature flag that may not be stable across
/// `windows-sys` versions.
const PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE: usize = 0x0002_0016;

/// `PROC_THREAD_ATTRIBUTE_JOB_LIST` attribute identifier.
const PROC_THREAD_ATTRIBUTE_JOB_LIST: usize = 0x0002_000D;

/// A cursor-position request in terminal output.
const DSR_QUERY: &[u8] = b"\x1b[6n";
/// A static cursor-position response.
const DSR_RESPONSE: &[u8] = b"\x1b[1;1R";

// ─────────────────────────────────────────────────────────────────────────────
// Send/Sync safety wrappers
// ─────────────────────────────────────────────────────────────────────────────

/// A HANDLE wrapper that is safe to send across threads.
///
/// Windows HANDLEs are `*mut _` which are not `Send` by default. ConPTY and
/// pipe handles are designed to be passed between threads via documented APIs.
#[derive(Debug)]
struct SendHandle(HANDLE);

// SAFETY: Windows HANDLE values represent kernel objects that are inherently
// reference-counted by the kernel and safe to use from any thread.
unsafe impl Send for SendHandle {}
unsafe impl Sync for SendHandle {}

impl SendHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for SendHandle {
    fn drop(&mut self) {
        if self.0 != INVALID_HANDLE_VALUE && !self.0.is_null() {
            // SAFETY: this wrapper exclusively owns a valid, closable HANDLE.
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// Duplicate a handle so a blocking waiter has an independently valid owner.
fn duplicate_handle(handle: HANDLE) -> io::Result<SendHandle> {
    let mut duplicate = INVALID_HANDLE_VALUE;
    // SAFETY: `handle` is a valid handle owned by this process, the current
    // process pseudo-handles are valid for DuplicateHandle, and `duplicate` is
    // writable for the duration of the call.
    let ok = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            handle,
            GetCurrentProcess(),
            &mut duplicate,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(SendHandle(duplicate))
    }
}

/// Wait for a process using an independently owned handle.
fn wait_for_exit(wait_handle: SendHandle) -> io::Result<ExitStatus> {
    let h = wait_handle.0;
    // SAFETY: `wait_handle` owns an independent duplicate that remains open
    // until this function returns.
    let wait_result = unsafe { WaitForSingleObject(h, INFINITE) };
    // WAIT_OBJECT_0 == 0; anything else is an error.
    if wait_result != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut exit_code: u32 = 0;
    // SAFETY: `wait_handle` remains open and `exit_code` is writable for the
    // duration of this call.
    let ok = unsafe { GetExitCodeProcess(h, &mut exit_code) };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ExitStatus::from_code(exit_code as i32))
    }
}

/// A `HPCON` wrapper that is safe to send across threads.
///
/// Supports idempotent `close()` — the watcher thread calls it when the child
/// exits, and `Drop` is a no-op if already closed.  This breaks the ConPTY
/// shutdown deadlock: without explicit close, conhost.exe keeps the stdout pipe
/// open until `ClosePseudoConsole` is called, but the pipe reader blocks the
/// task that would eventually drop the handle.
#[derive(Debug)]
struct SendHpcon {
    val: HPCON,
    closed: std::sync::atomic::AtomicBool,
}

impl SendHpcon {
    fn new(val: HPCON) -> Self {
        Self {
            val,
            closed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Close the pseudo-console.  Idempotent — safe to call from any thread,
    /// any number of times.  The first call closes; subsequent calls are no-ops.
    fn close(&self) {
        if !self.closed.swap(true, std::sync::atomic::Ordering::SeqCst) {
            unsafe { ClosePseudoConsole(self.val) };
        }
    }
}

// SAFETY: HPCON is a pseudo-console handle, which is kernel-managed and
// safe to use from any thread once created.  AtomicBool is inherently
// Send + Sync.
unsafe impl Send for SendHpcon {}
unsafe impl Sync for SendHpcon {}

impl Drop for SendHpcon {
    fn drop(&mut self) {
        // `get_mut` is safe — Drop guarantees exclusive access.
        if !*self.closed.get_mut() && self.val != 0 {
            unsafe { ClosePseudoConsole(self.val) };
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Public types
// ─────────────────────────────────────────────────────────────────────────────

/// Windows-specific PTY process, backed by ConPTY.
///
/// Obtained indirectly via [`CommandBuilder::spawn`].
///
/// Channel-backed I/O is initialized at spawn time so that
/// [`WinPtyProcess::reader`] and [`WinPtyProcess::writer`] return working async
/// types immediately, without any additional setup call.
pub struct WinPtyProcess {
    /// The pseudo-console handle.
    hpc: Arc<SendHpcon>,
    /// The child process handle.
    process_handle: SendHandle,
    /// The job that contains the child and all of its descendants when
    /// containment was available at spawn time.
    job_handle: Option<SendHandle>,
    /// What `kill_tree()` can actually terminate for this process.
    kill_tree_scope: KillTreeScope,
    /// The child process ID.
    process_id: u32,
    /// Shared receiver so `reader()` can be called multiple times.
    output_rx: Arc<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<io::Result<Vec<u8>>>>>,
    /// Cloneable sender for the stdin channel.
    input_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
}

impl WinPtyProcess {
    /// Returns an async reader that reads the child's output.
    ///
    /// Backed by a background `spawn_blocking` thread started at spawn time
    /// that pumps bytes from the ConPTY stdout pipe into a tokio mpsc channel.
    /// Multiple callers share the channel via `Arc<Mutex<Receiver>>`.
    pub fn reader(&self) -> WinPtyReader {
        WinPtyReader {
            rx: Arc::clone(&self.output_rx),
            leftover: Vec::new(),
            leftover_offset: 0,
        }
    }

    /// Returns an async writer that writes to the child's stdin.
    ///
    /// Backed by a background `spawn_blocking` thread started at spawn time
    /// that drains a tokio mpsc channel into the ConPTY stdin pipe.
    /// Each writer sends through its own clone of the `mpsc::Sender`, so
    /// multiple writers coexist safely.
    pub fn writer(&self) -> WinPtyWriter {
        WinPtyWriter::new(self.input_tx.clone())
    }

    /// Resize the ConPTY window.
    pub async fn resize(&self, size: PtySize) -> io::Result<()> {
        let coord = COORD {
            X: size.cols as i16,
            Y: size.rows as i16,
        };
        let hpc_raw = self.hpc.val;
        task::spawn_blocking(move || {
            let hr = unsafe { ResizePseudoConsole(hpc_raw, coord) };
            if hr >= S_OK {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(hr))
            }
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Wait for the child process to exit and return its [`ExitStatus`].
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        let wait_handle = duplicate_handle(self.process_handle.0)?;
        task::spawn_blocking(move || wait_for_exit(wait_handle))
            .await
            .map_err(io::Error::other)?
    }

    /// Returns the OS process ID of the child.
    pub fn pid(&self) -> u32 {
        self.process_id
    }

    /// Returns what [`Self::kill_tree`] can terminate for this process.
    pub fn kill_tree_scope(&self) -> KillTreeScope {
        self.kill_tree_scope
    }

    /// Forcefully terminate the child process.
    pub fn kill(&self) -> io::Result<()> {
        // SAFETY: `process_handle` is owned by this process and remains open
        // for the duration of this call.
        let ok = unsafe { TerminateProcess(self.process_handle.0, 1) };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Forcefully terminate the terminal workload.
    ///
    /// When [`Self::kill_tree_scope`] is [`KillTreeScope::WholeTree`], this
    /// terminates the job containing the child and its descendants. It remains
    /// valid after [`Self::wait`] because it targets an owned job handle; that
    /// job is also terminated if this process value is dropped, unless the
    /// workload has deliberately retained a handle to its own job.
    ///
    /// When the scope is [`KillTreeScope::DirectProcess`], containment was
    /// unavailable at spawn time, so this falls back to terminating only the
    /// direct child process.
    pub fn kill_tree(&self) -> io::Result<()> {
        if let Some(job_handle) = &self.job_handle {
            // SAFETY: `job_handle` is owned by this process and remains open
            // for the duration of this call.
            let ok = unsafe { TerminateJobObject(job_handle.0, 1) };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        } else {
            self.kill()
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Async I/O — reader
// ─────────────────────────────────────────────────────────────────────────────

/// Async reader for the ConPTY child's stdout.
///
/// Backed by a tokio mpsc channel pumped by a `spawn_blocking` thread.
/// The receiver is wrapped in `Arc<Mutex<...>>` so multiple `WinPtyReader`
/// instances share the same underlying channel.
pub struct WinPtyReader {
    rx: Arc<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<io::Result<Vec<u8>>>>>,
    /// Leftover bytes from a previous chunk that didn't fit in the caller's buf.
    leftover: Vec<u8>,
    /// Read cursor into `leftover`.
    leftover_offset: usize,
}

impl tokio::io::AsyncRead for WinPtyReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        // Drain leftover bytes from a previous large chunk first.
        if self.leftover_offset < self.leftover.len() {
            let available = &self.leftover[self.leftover_offset..];
            let n = available.len().min(buf.remaining());
            buf.put_slice(&available[..n]);
            self.leftover_offset += n;
            if self.leftover_offset >= self.leftover.len() {
                self.leftover.clear();
                self.leftover_offset = 0;
            }
            return std::task::Poll::Ready(Ok(()));
        }

        // Try to lock the shared receiver without blocking. If another
        // concurrent poll_read holds the lock, wake immediately and return Pending.
        let mut guard = match self.rx.try_lock() {
            Ok(g) => g,
            Err(_) => {
                cx.waker().wake_by_ref();
                return std::task::Poll::Pending;
            }
        };

        // Poll the channel for the next chunk.
        let poll_result = guard.poll_recv(cx);
        // Drop the guard before any mutation of `self` to avoid the
        // immutable-borrow-while-mutably-borrowed conflict on Pin<&mut Self>.
        drop(guard);

        match poll_result {
            std::task::Poll::Pending => std::task::Poll::Pending,
            std::task::Poll::Ready(None) => {
                // Channel closed — EOF.
                std::task::Poll::Ready(Ok(()))
            }
            std::task::Poll::Ready(Some(Err(e))) => std::task::Poll::Ready(Err(e)),
            std::task::Poll::Ready(Some(Ok(chunk))) => {
                let n = chunk.len().min(buf.remaining());
                buf.put_slice(&chunk[..n]);
                if n < chunk.len() {
                    // Store the excess bytes for the next poll_read call.
                    self.leftover = chunk;
                    self.leftover_offset = n;
                }
                std::task::Poll::Ready(Ok(()))
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Async I/O — writer
// ─────────────────────────────────────────────────────────────────────────────

/// Async writer for the ConPTY child's stdin.
///
/// Backed by a tokio mpsc channel drained by a `spawn_blocking` thread.
/// Each `WinPtyWriter` holds its own sender and reservation state, so
/// multiple instances coexist.
pub struct WinPtyWriter {
    tx: tokio_util::sync::PollSender<Vec<u8>>,
}

impl WinPtyWriter {
    fn new(tx: tokio::sync::mpsc::Sender<Vec<u8>>) -> Self {
        Self {
            tx: tokio_util::sync::PollSender::new(tx),
        }
    }
}

impl tokio::io::AsyncWrite for WinPtyWriter {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        // Reserve a slot first, then send. While the channel is full,
        // `poll_reserve` registers the waker and returns Pending, and the task
        // sleeps until the stdin thread frees a slot. The channel can stay full
        // for a long time: ConPTY takes no input while its own output is
        // blocked, so a consumer that stops reading the output also stops the
        // input (#10). Nothing is queued before Ready, so a write the caller
        // abandons sends nothing.
        let tx = &mut self.get_mut().tx;
        let closed = || io::Error::new(io::ErrorKind::BrokenPipe, "stdin channel closed");
        match tx.poll_reserve(cx) {
            std::task::Poll::Pending => std::task::Poll::Pending,
            std::task::Poll::Ready(Err(_)) => std::task::Poll::Ready(Err(closed())),
            std::task::Poll::Ready(Ok(())) => match tx.send_item(buf.to_vec()) {
                Ok(()) => std::task::Poll::Ready(Ok(buf.len())),
                Err(_) => std::task::Poll::Ready(Err(closed())),
            },
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Spawn
// ─────────────────────────────────────────────────────────────────────────────

/// Create a job that tears down its members when its last handle closes.
///
/// Job containment is best-effort: Windows hosts may prohibit assigning a
/// nested job. Callers can still use the PTY without it, with the resulting
/// [`KillTreeScope`] exposing the narrower teardown guarantee.
fn create_kill_on_close_job() -> Result<SendHandle, LaunchFailure> {
    // SAFETY: null security attributes and name request default security and an
    // unnamed job, as documented by CreateJobObjectW.
    let job_handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job_handle.is_null() {
        return Err(LaunchFailure::last_os_error("CreateJobObjectW"));
    }
    let job_handle = SendHandle(job_handle);
    // SAFETY: zero initialization is valid for this POD Win32 structure; we
    // set the one requested limit flag before passing it to Windows.
    let mut job_limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    job_limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: `job_handle` is valid and `job_limits` is initialized and lives
    // throughout this synchronous call.
    let ok = unsafe {
        SetInformationJobObject(
            job_handle.0,
            JobObjectExtendedLimitInformation,
            &job_limits as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(LaunchFailure::last_os_error("SetInformationJobObject"));
    }
    Ok(job_handle)
}

struct LaunchFailure {
    stage: &'static str,
    error: io::Error,
}

impl LaunchFailure {
    fn last_os_error(stage: &'static str) -> Self {
        Self {
            stage,
            error: io::Error::last_os_error(),
        }
    }
}

/// Create a process with its pseudoconsole and, when supplied, a job list.
///
/// The caller retries this without `job_handle` if the containment attempt
/// fails. This observes the actual host policy instead of predicting it.
fn create_process_with_attributes(
    hpc: HPCON,
    job_handle: Option<HANDLE>,
    cmdline: &mut [u16],
    cwd: *const u16,
    environment: *const u16,
    create_flags: PROCESS_CREATION_FLAGS,
) -> Result<PROCESS_INFORMATION, LaunchFailure> {
    let attribute_count = if job_handle.is_some() { 2 } else { 1 };
    // UpdateProcThreadAttribute retains job-list values until the attribute
    // list is destroyed, so this backing storage must outlive both
    // CreateProcessW and DeleteProcThreadAttributeList below.
    let job_handles: Option<[HANDLE; 1]> = job_handle.map(|handle| [handle]);
    let mut attr_list_size: usize = 0;
    // SAFETY: the documented sizing call accepts a null list pointer.
    unsafe {
        InitializeProcThreadAttributeList(
            std::ptr::null_mut(),
            attribute_count,
            0,
            &mut attr_list_size,
        )
    };
    let mut attr_list_buf: Vec<u8> = vec![0; attr_list_size];
    let attr_list = attr_list_buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
    // SAFETY: the buffer size comes from the documented sizing call. Its
    // alignment relies on the global allocator despite Vec<u8>'s alignment-1
    // request; that assumption is tracked in issue #2.
    let ok = unsafe {
        InitializeProcThreadAttributeList(attr_list, attribute_count, 0, &mut attr_list_size)
    };
    if ok == 0 {
        return Err(LaunchFailure::last_os_error(
            "InitializeProcThreadAttributeList",
        ));
    }

    // Pass the HPCON value as a pointer (not a pointer to its storage), as
    // required by PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE.
    // SAFETY: `attr_list` is initialized, and this documented attribute uses
    // the HPCON value itself as `lpValue` rather than dereferencing it.
    let pseudoconsole_ok = unsafe {
        UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
            hpc as *const _,
            std::mem::size_of::<HPCON>(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if pseudoconsole_ok == 0 {
        let error = LaunchFailure::last_os_error("UpdateProcThreadAttribute(pseudoconsole)");
        // SAFETY: `attr_list` was initialized successfully above.
        unsafe { DeleteProcThreadAttributeList(attr_list) };
        return Err(error);
    }

    if let Some(job_handles) = job_handles.as_ref() {
        // The job-list value is an array of job handles, not a pointer to one
        // handle. The function-scoped backing array remains alive until after
        // DeleteProcThreadAttributeList has consumed the attribute list.
        // SAFETY: `attr_list` is initialized, and `job_handles` remains valid
        // through DeleteProcThreadAttributeList below. It contains the valid
        // job handle supplied by the caller.
        let job_ok = unsafe {
            UpdateProcThreadAttribute(
                attr_list,
                0,
                PROC_THREAD_ATTRIBUTE_JOB_LIST,
                job_handles.as_ptr() as *const _,
                std::mem::size_of_val(job_handles),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if job_ok == 0 {
            let error = LaunchFailure::last_os_error("UpdateProcThreadAttribute(job_list)");
            // SAFETY: `attr_list` was initialized successfully above.
            unsafe { DeleteProcThreadAttributeList(attr_list) };
            return Err(error);
        }
    }

    // SAFETY: zero initialization is valid for STARTUPINFOEXW. `attr_list`
    // remains valid through CreateProcessW and is destroyed only afterward.
    let mut si_ex: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si_ex.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    si_ex.lpAttributeList = attr_list;
    // Set STARTF_USESTDHANDLES with INVALID_HANDLE_VALUE so the child does not
    // inherit the parent's standard handles; the pseudoconsole supplies them.
    si_ex.StartupInfo.dwFlags = 0x00000100; // STARTF_USESTDHANDLES
    si_ex.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
    si_ex.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
    si_ex.StartupInfo.hStdError = INVALID_HANDLE_VALUE;

    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the command line, environment, startup info, output process
    // information, and attribute-list backing values remain valid for this
    // call. The attribute list is destroyed after CreateProcessW returns.
    let ok = unsafe {
        CreateProcessW(
            std::ptr::null(),
            cmdline.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            create_flags,
            environment as *const _,
            cwd,
            &si_ex.StartupInfo,
            &mut pi,
        )
    };
    let result = if ok == 0 {
        Err(LaunchFailure::last_os_error("CreateProcessW"))
    } else {
        Ok(pi)
    };
    // SAFETY: `attr_list` was initialized successfully and CreateProcessW has
    // returned, so it is no longer used.
    unsafe { DeleteProcThreadAttributeList(attr_list) };
    result
}

fn report_retry(
    contained: LaunchFailure,
    retry: Result<PROCESS_INFORMATION, LaunchFailure>,
) -> io::Result<PROCESS_INFORMATION> {
    let contained_os_error = contained.error.raw_os_error();
    match retry {
        Ok(process) => {
            tracing::debug!(
                target: "async_xpty::windows::spawn",
                contained_stage = contained.stage,
                contained_os_error,
                "ConPTY process creation succeeded without a job"
            );
            Ok(process)
        }
        Err(fallback) => {
            // SAFETY: the pseudo-handle refers to this process, and the output
            // is writable. Query only after saving both launch errors.
            let mut in_job = 0;
            let queried =
                unsafe { IsProcessInJob(GetCurrentProcess(), std::ptr::null_mut(), &mut in_job) };
            tracing::warn!(
                target: "async_xpty::windows::spawn",
                contained_stage = contained.stage,
                contained_os_error,
                fallback_stage = fallback.stage,
                fallback_os_error = fallback.error.raw_os_error(),
                launcher_in_job = (queried != 0).then_some(in_job != 0),
                "ConPTY process creation failed after retry without a job"
            );
            Err(fallback.error)
        }
    }
}

/// Spawn a command in a new ConPTY. Called by [`CommandBuilder::spawn`].
pub async fn spawn(cmd: CommandBuilder) -> io::Result<WinPtyProcess> {
    task::spawn_blocking(move || spawn_sync(&cmd))
        .await
        .map_err(io::Error::other)?
}

/// Synchronous spawn — called from `spawn_blocking`.
///
/// After `CreateProcessW` succeeds, immediately starts background I/O threads
/// so [`WinPtyProcess::reader`] and [`WinPtyProcess::writer`] return working
/// async types without any additional setup by the caller.
fn spawn_sync(cmd: &CommandBuilder) -> io::Result<WinPtyProcess> {
    // ── 1. Create stdin pipe: parent writes, child reads ──────────────────────
    //   hStdinRead  → ConPTY input (owned by ConPTY)
    //   hStdinWrite → parent writes here
    let mut stdin_read: HANDLE = INVALID_HANDLE_VALUE;
    let mut stdin_write: HANDLE = INVALID_HANDLE_VALUE;
    let ok = unsafe { CreatePipe(&mut stdin_read, &mut stdin_write, std::ptr::null(), 0) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // Wrap early so they're closed on error paths via Drop.
    let stdin_read = SendHandle(stdin_read);
    let stdin_write = SendHandle(stdin_write);

    // ── 2. Create stdout pipe: child writes, parent reads ─────────────────────
    //   hStdoutRead  → parent reads here
    //   hStdoutWrite → ConPTY output (owned by ConPTY)
    let mut stdout_read: HANDLE = INVALID_HANDLE_VALUE;
    let mut stdout_write: HANDLE = INVALID_HANDLE_VALUE;
    let ok = unsafe { CreatePipe(&mut stdout_read, &mut stdout_write, std::ptr::null(), 0) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let stdout_read = SendHandle(stdout_read);
    let stdout_write = SendHandle(stdout_write);

    // ── 3. Prevent ConPTY stdout leak ─────────────────────────────────────────
    // Clear HANDLE_FLAG_INHERIT on the agent's own stdout/stderr BEFORE
    // CreatePseudoConsole. ConPTY internally spawns conhost.exe which inherits
    // all inheritable handles from the calling process. If the agent's stdout
    // pipe (connected to the hub) is inheritable, conhost passes it to the
    // child shell, causing shell output to leak to the hub's frame reader.
    unsafe {
        let h_stdout = GetStdHandle(STD_OUTPUT_HANDLE);
        if h_stdout != INVALID_HANDLE_VALUE && !h_stdout.is_null() {
            SetHandleInformation(h_stdout, HANDLE_FLAG_INHERIT, 0);
        }
        let h_stderr = GetStdHandle(STD_ERROR_HANDLE);
        if h_stderr != INVALID_HANDLE_VALUE && !h_stderr.is_null() {
            SetHandleInformation(h_stderr, HANDLE_FLAG_INHERIT, 0);
        }
    }

    // ── 4. CreatePseudoConsole ────────────────────────────────────────────────
    let size = COORD {
        X: cmd.size.cols as i16,
        Y: cmd.size.rows as i16,
    };
    let mut hpc: HPCON = 0;
    // Standard ConPTY creation. Cursor inheritance is not requested.
    let hr = unsafe { CreatePseudoConsole(size, stdin_read.0, stdout_write.0, 0, &mut hpc) };
    if hr < S_OK {
        return Err(io::Error::from_raw_os_error(hr));
    }
    let hpc = Arc::new(SendHpcon::new(hpc));

    // Close the ConPTY-side pipe ends. ConPTY has duplicated them internally
    // (per Microsoft sample: "Close handles to PTY after creating pseudoconsole").
    drop(stdin_read);
    drop(stdout_write);

    // ── 5. Build command line (UTF-16) ────────────────────────────────────────
    let cmdline = build_cmdline(&cmd.program, &cmd.args);

    // ── 8. Build current directory (UTF-16) ──────────────────────────────────
    // If no cwd provided, default to USERPROFILE or SYSTEMROOT to avoid
    // inheriting an invalid cwd (e.g. UNC path from WSL interop which causes
    // STATUS_DLL_NOT_FOUND / 0xC0000142 on cmd.exe).
    let effective_cwd: Option<String> = cmd
        .cwd
        .as_ref()
        .map(|p| p.to_string_lossy().to_string())
        .or_else(|| std::env::var("USERPROFILE").ok())
        .or_else(|| std::env::var("SYSTEMROOT").ok());
    let cwd_w: Option<Vec<u16>> = effective_cwd
        .as_ref()
        .map(|s| s.encode_utf16().chain(std::iter::once(0)).collect());
    let cwd_ptr = cwd_w
        .as_ref()
        .map(|v| v.as_ptr())
        .unwrap_or(std::ptr::null());

    // ── 9. Build environment block ───────────────────────────────────────────
    // ALWAYS build an explicit env block on Windows. When the agent runs under
    // WSL interop the inherited environment contains Linux-style PATH entries
    // that prevent child processes from finding system DLLs (STATUS_DLL_NOT_FOUND).
    let env_block: Vec<u16> = {
        let mut map: std::collections::HashMap<String, String> = if cmd.env_clear {
            std::collections::HashMap::new()
        } else {
            std::env::vars().collect()
        };
        map.extend(cmd.env.clone());
        let sys_root = std::env::var("SystemRoot")
            .or_else(|_| std::env::var("SYSTEMROOT"))
            .unwrap_or_else(|_| r"C:\Windows".to_string());
        let required_paths = [
            format!(r"{}\System32", sys_root),
            sys_root.clone(),
            format!(r"{}\System32\Wbem", sys_root),
        ];
        let current_path = map
            .get("PATH")
            .or(map.get("Path"))
            .cloned()
            .unwrap_or_default();
        let current_lower: Vec<String> =
            current_path.split(';').map(|s| s.to_lowercase()).collect();
        let mut additions = Vec::new();
        for rp in &required_paths {
            if !current_lower.iter().any(|p| p == &rp.to_lowercase()) {
                additions.push(rp.clone());
            }
        }
        if !additions.is_empty() {
            let new_path = if current_path.is_empty() {
                additions.join(";")
            } else {
                format!("{};{}", additions.join(";"), current_path)
            };
            map.remove("Path");
            map.insert("PATH".to_string(), new_path);
        }
        build_env_block(&map)
    };
    let env_ptr = env_block.as_ptr();
    let create_flags: PROCESS_CREATION_FLAGS = EXTENDED_STARTUPINFO_PRESENT | 0x0000_0400u32;

    // ── 10. CreateProcessW, retrying without containment if necessary ────────
    let create_process = |job_handle| {
        // CreateProcessW may modify its command-line buffer, so every attempt
        // starts from the same original command line.
        let mut cmdline_w: Vec<u16> = cmdline.encode_utf16().chain(std::iter::once(0)).collect();
        create_process_with_attributes(
            hpc.val,
            job_handle,
            &mut cmdline_w,
            cwd_ptr,
            env_ptr,
            create_flags,
        )
    };
    let containment_job = create_kill_on_close_job();
    let (pi, job_handle, kill_tree_scope) = match containment_job {
        Ok(job_handle) => match create_process(Some(job_handle.0)) {
            Ok(pi) => (pi, Some(job_handle), KillTreeScope::WholeTree),
            // A host job can reject nesting. Retry the actual spawn without a
            // job instead of attempting to predict that policy in advance.
            Err(error) => (
                report_retry(error, create_process(None))?,
                None,
                KillTreeScope::DirectProcess,
            ),
        },
        Err(error) => (
            report_retry(error, create_process(None))?,
            None,
            KillTreeScope::DirectProcess,
        ),
    };

    // SAFETY: CreateProcessW returned this thread handle, which is no longer
    // needed after process creation has completed.
    unsafe { CloseHandle(pi.hThread) };

    // (diagnostics removed)

    // Watcher: close pseudoconsole when child exits
    let process_handle = SendHandle(pi.hProcess);
    {
        let hpc_watcher = Arc::clone(&hpc);
        let watcher_handle = duplicate_handle(process_handle.0)?;
        task::spawn_blocking(move || {
            let _ = wait_for_exit(watcher_handle);
            hpc_watcher.close();
        });
    }

    let (input_tx, stdout_rx, _input_task) = start_io_pumps(stdin_write, stdout_read);

    Ok(WinPtyProcess {
        hpc,
        process_handle,
        job_handle,
        kill_tree_scope,
        process_id: pi.dwProcessId,
        output_rx: Arc::new(tokio::sync::Mutex::new(stdout_rx)),
        input_tx,
    })
}

type InputSender = tokio::sync::mpsc::Sender<Vec<u8>>;
type OutputReceiver = tokio::sync::mpsc::Receiver<io::Result<Vec<u8>>>;

fn start_io_pumps(
    stdin_write: SendHandle,
    stdout_read: SendHandle,
) -> (InputSender, OutputReceiver, task::JoinHandle<()>) {
    // stdout channel: blocking reader thread → async consumer (bounded, 64)
    let (stdout_tx, stdout_rx) = tokio::sync::mpsc::channel::<io::Result<Vec<u8>>>(64);
    // stdin channel: async producer → blocking writer thread (bounded, 64)
    let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);

    // Both pumps can use stdin. Keep it open until the last pump exits.
    let stdin_write = Arc::new(stdin_write);
    let stdin_write_for_dsr = Arc::clone(&stdin_write);

    // Background thread: read from stdout pipe, detect DSR, send chunks.
    task::spawn_blocking(move || {
        // Respond only when a cursor query appears in the output stream.

        let mut buf = vec![0u8; 4096];
        loop {
            let mut bytes_read: u32 = 0;
            let ok = unsafe {
                ReadFile(
                    stdout_read.raw(),
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut bytes_read,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || bytes_read == 0 {
                let err = io::Error::last_os_error();
                let _ = stdout_tx.blocking_send(Err(err));
                break;
            }
            let chunk = buf[..bytes_read as usize].to_vec();

            // A terminal application can request a cursor-position report.
            if contains_dsr(&chunk) {
                let mut written: u32 = 0;
                unsafe {
                    WriteFile(
                        stdin_write_for_dsr.raw(),
                        DSR_RESPONSE.as_ptr(),
                        DSR_RESPONSE.len() as u32,
                        &mut written,
                        std::ptr::null_mut(),
                    )
                };
            }

            if stdout_tx.blocking_send(Ok(chunk)).is_err() {
                break;
            }
        }
    });

    // Background thread: receive from stdin channel, write to stdin pipe.
    let input_task = task::spawn_blocking(move || {
        while let Some(data) = stdin_rx.blocking_recv() {
            let mut offset = 0usize;
            while offset < data.len() {
                let mut written: u32 = 0;
                let ok = unsafe {
                    WriteFile(
                        stdin_write.raw(),
                        data[offset..].as_ptr(),
                        (data.len() - offset) as u32,
                        &mut written,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 {
                    break;
                }
                offset += written as usize;
            }
        }
    });

    (stdin_tx, stdout_rx, input_task)
}

// ─────────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Returns `true` if `data` contains a DSR query sequence (`\x1b[6n`).
fn contains_dsr(data: &[u8]) -> bool {
    data.windows(DSR_QUERY.len()).any(|w| w == DSR_QUERY)
}

/// Build a properly quoted command line string for `CreateProcessW`.
///
/// Rules (simplified, sufficient for our use case):
/// - If an argument contains a space or quote, wrap it in double-quotes and
///   escape internal double-quotes as `\"`.
/// - Otherwise pass the argument as-is.
fn build_cmdline(program: &str, args: &[String]) -> String {
    let mut parts = Vec::with_capacity(1 + args.len());
    parts.push(quote_arg(program));
    for a in args {
        parts.push(quote_arg(a));
    }
    parts.join(" ")
}

fn quote_arg(s: &str) -> String {
    if s.is_empty() {
        "\"\"".to_string()
    } else if !s.contains(' ') && !s.contains('"') && !s.contains('\t') {
        s.to_string()
    } else {
        let escaped = s.replace('"', "\\\"");
        format!("\"{}\"", escaped)
    }
}

/// Build a null-terminated, double-null-terminated UTF-16 environment block
/// as required by `CreateProcessW` with `CREATE_UNICODE_ENVIRONMENT`.
///
/// Format: `KEY=VALUE\0KEY=VALUE\0\0`
fn build_env_block(env: &std::collections::HashMap<String, String>) -> Vec<u16> {
    let mut block: Vec<u16> = Vec::new();
    for (k, v) in env {
        let entry = format!("{}={}", k, v);
        block.extend(entry.encode_utf16());
        block.push(0); // null-terminate each entry
    }
    block.push(0); // double-null to terminate the block
    block
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::windows::io::{FromRawHandle, IntoRawHandle};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};
    use std::time::Duration;

    use tokio::io::AsyncWrite;
    use tokio::sync::mpsc;

    use super::{start_io_pumps, CreatePipe, SendHandle, WinPtyWriter};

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
                        let _ = response_tx
                            .send(conpty_input.read_to_end(&mut response).map(|_| response));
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
}
