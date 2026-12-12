# async-xpty 0.1.0

First crates.io release of the Tokio-based pseudo-terminal library used by Lasterm.

- Start interactive processes on Linux and macOS with `openpty`, and on supported Windows versions with ConPTY.
- Read and write terminal data asynchronously; resize, wait for exit, and terminate the child or its supported process scope.
- Include the Windows wait-cancellation, launch-diagnostic, and unread-output fixes validated before this release.

See the README for the exact-version dependency and a short example. This release does not claim a stable 1.0 API.
