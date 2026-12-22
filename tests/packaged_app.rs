//! A console app from an MSIX package, open in two terminals at once (Windows).
#![cfg(windows)]

use std::process::{Command, Stdio};
use std::time::Duration;

use async_xpty::{CommandBuilder, KillTreeScope, PtyProcess};

/// Ends the terminal's processes even when the test fails.
struct Terminal(PtyProcess);

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.0.kill_tree();
    }
}

impl Terminal {
    /// Opens winget, which Windows ships as the App Installer package. `--wait`
    /// keeps it running, inside that package's container, until Enter.
    async fn open_winget() -> Self {
        let process = CommandBuilder::new("winget.exe")
            .args(["--version", "--wait"])
            .spawn()
            .await
            .expect("winget (App Installer) must open in a terminal");
        Self(process)
    }

    async fn is_running(&mut self) -> bool {
        tokio::time::timeout(Duration::from_secs(1), self.0.wait())
            .await
            .is_err()
    }
}

/// Windows keeps every process of a package in one container, created with the
/// first of them. A terminal that holds that container in its own job shuts the
/// app out of every other terminal, and of the rest of the session.
#[tokio::test(flavor = "multi_thread")]
async fn a_packaged_app_opens_in_two_terminals_each_with_its_whole_tree() {
    let mut first = Terminal::open_winget().await;
    let mut second = Terminal::open_winget().await;

    let elsewhere = Command::new("winget.exe")
        .arg("--version")
        .stdin(Stdio::null())
        .status()
        .expect("the app must still start outside the terminals");
    assert!(elsewhere.success());

    assert!(first.is_running().await, "the first terminal ended early");
    assert!(second.is_running().await, "the second terminal ended early");
    assert_eq!(first.0.kill_tree_scope(), KillTreeScope::WholeTree);
    assert_eq!(second.0.kill_tree_scope(), KillTreeScope::WholeTree);
}
