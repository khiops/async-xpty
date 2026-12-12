# Releasing async-xpty

This procedure publishes a selected version only after its exact commit has
passed the mandatory Linux, macOS, and Windows source-coverage jobs. The first
release is `0.1.0`. A package version cannot be overwritten on crates.io.

Python 3.11 or newer, Git, Cargo, GitHub CLI, and a crates.io account are
required. The first crates.io publication is manual: trusted publishing can
be configured only after the crate exists. Keep the token out of command
arguments, files, shell history, and logs.

## 1. Select and verify the candidate

1. Fetch `khiops/async-xpty` and use a clean checkout of a commit reachable
   from its fetched `origin/main`. Record its full SHA and target version.
   Verify that the crates.io target version is absent. The tag `v<version>`
   must be absent for a new attempt or match the previously recorded signed
   object and peeled commit when resuming an interrupted release.
   For the first release, the crate name itself must be absent; an existing or
   indeterminate name is a stop, not an invitation to publish into it.
2. Obtain one successful `main` or manual CI run/attempt that **checked out
   this exact SHA**. Record the run and its three coverage job IDs, checkout
   SHAs, conclusions, scores, and `strict` decisions. Each OS must be at least
   90%. PR runs normally test a temporary merge SHA and do not qualify. If a
   candidate run was cancelled, rerun the entire original run at its SHA when
   available; otherwise select and validate a new candidate. A later advance
   of `main` does not invalidate an already qualified run on this SHA.
   Save the verified result as `ci-evidence.json` in the private directory:
   `repository: "khiops/async-xpty"`, the actual `ref: "refs/heads/<branch>"`,
   `event: "push"` or `"workflow_dispatch"`, `candidate_sha`, numeric `run_id` and
   `attempt`, and `jobs` keyed by `linux`, `macos`, and `windows`. Each job has
   the same `run_id`, `attempt`, and `checkout_sha`, plus numeric `job_id`,
   `strict: true`, `conclusion: "success"`, and integer source-line `covered`
   and `total`. Compare this record with the retained complete job logs and
   GitHub run metadata before approving its SHA-256. A push run must have
   `ref: "refs/heads/main"`; a manual run may use another branch if its
   checked-out candidate SHA is already an ancestor of fetched `origin/main`.
   The runner rejects
   inconsistent records; the operator establishes that their contents are real.
3. Keep an authoritative private directory outside the checkout for this
   `(registry, crate, version)`. Use one such directory and one active
   operator. A copy of the directory is not an independent authorization.

## 2. Verify the package without a token

1. Generate `Cargo.lock`, record its SHA-256, and confirm the tracked checkout
   is clean. `Cargo.lock` is ignored by Git, so check its hash separately.
2. Run `cargo package --list --locked`. For each of two dry-runs, set both
   `CARGO_TARGET_DIR` and `CARGO_BUILD_BUILD_DIR` to a separate, initially
   empty directory outside the checkout. Ensure neither
   `CARGO_REGISTRY_TOKEN` nor `CARGO_REGISTRIES_CRATES_IO_TOKEN` nor another
   registry credential is in the dry-run environment. Run:

   ```text
   cargo publish --dry-run --locked --registry crates-io
   ```

   Both must exit zero with no warning except Cargo's expected `aborting
   upload due to dry run`. Save each complete command result and inspect its
   fresh package archive and extracted package **before** the next run. Do
   not compare two paths that actually share a Cargo build directory.
3. Locate the archive produced under each fresh output root and inspect its
   path before using it. Use `python tools/verify_crate.py manifest --archive
   <first .crate> --crate async-xpty --version <version> --manifest
   <private>/package-files.json` for the first archive. For the second, use
   `python tools/verify_crate.py verify --archive <second .crate> --crate
   async-xpty --version <version> --manifest <private>/package-files.json
   --checksum <second archive SHA-256>`. The helper reads without extracting
   paths and rejects duplicates, links, unsafe paths and incomplete content.
   It refuses archives over 50 MiB compressed or 100 MiB uncompressed; review
   that bound if a later release genuinely needs a larger package.
   The file sets and hashes must agree. Check `.cargo_vcs_info.json` against
   the candidate SHA and packaged `Cargo.lock` against the checkout lock.
   Inspect the packaged README's conditional registry and pinned-Git
   instructions. Archive gzip bytes need not agree if the files do.
4. In a separate temporary consumer, compile the README quick start using
   `async-xpty = "=<version>"` plus a temporary `[patch.crates-io]` path to the
   freshly extracted package. This tests the packaged code and instructions
   before the version exists in the public index. Remove the patch after the
   upload; a local override is never proof of public availability.
5. Save `dry-runs.json` with two distinct output roots, complete redacted
   command results, exit codes, expected warning, archive hashes, VCS SHA,
   lockfile SHA and package-file manifest hash. Screen output for credentials
   before storing it. Write immutable `preflight.json` in the private
   directory with the fields
   `candidate_sha`, `crate`, `version`, `registry`, `lock_sha256`, and
   `manifest_sha256` (the hash of `package-files.json`), plus `tag`, `account`,
   `ci_sha256` and `dry_runs_sha256`. Keep the proposed `release-notes.md`
   there. Review all records. A changed receipt needs fresh approval.

## 3. Approve and upload once

The maintainer must approve the exact candidate SHA, tag, crate, version,
registry, crates.io account, `Cargo.lock` hash, `package-files.json` hash,
`ci-evidence.json` hash, `dry-runs.json` hash and release-notes hash
(`notes_sha256`). Store those values in `approval.json` in the same
private directory, along with `preflight_sha256`, its canonical
`authority_dir`, `attempt: 1`, and a never-reused `approval_id`. Any changed value
requires a new approval. The approval file contains no token.

Before pushing the tag, recheck the complete approved preflight, registry
name/version state, GitHub destination `khiops/async-xpty`, and clean checkout.
Create an annotated signed `v<version>` tag and verify its signature with
`git tag -v v<version>` against the approved maintainer key. Record its
tag-object ID, signer fingerprint and peeled commit in the private record
**before** pushing it. Then push only that tag to the verified repository.
Read the remote tag object and peeled commit back after the push, even
when the push reported success. If the remote tag already exists, continue
only if its signed object and peeled commit match the record. An unavailable
or divergent read stops the upload; never replace a divergent tag. A later
preflight failure stops the upload while leaving a valid pushed tag in place.

Create a short-lived first-publication token in the approved crates.io
account. Confirm the selected account before creating the token. Recheck that
the first crate name remains absent immediately before the upload; a present
or indeterminate response stops. Supply the token only as
`CARGO_REGISTRY_TOKEN` to the process running the
following command; do not put it in `approval.json`. The runner forces
`cargo:token` as the credential provider and runs the authenticated upload
with `--no-verify`. Both full verification builds already ran without a
token, so dependency build scripts do not inherit it during upload.

```text
python tools/publish_once.py --checkout <clean checkout> --authority <private directory>
```

The runner checks the approved checkout and hashes, acquires an exclusive
lock, records one fixed admission sentinel before invoking Cargo, and waits
for it while the runner remains alive. A second caller cannot launch another
upload. A crash or uncertain result keeps the sentinel; it is never deleted
to retry. The runner permits a
new numbered attempt only after its **own** pre-child refusal is recorded,
the former runner is inert, the full preflight is repeated, and the maintainer
has approved a new `approval_id` and attempt number. Once Cargo launch has
been attempted, even an exception or a timeout is ambiguous. A registry 404
after that point does not authorize another upload.

## 4. Verify what was published

Read the crates.io version metadata and require the expected crate, target
version and a 64-character hexadecimal checksum. Download the complete `.crate`
over HTTPS, recording the effective URL and accepting only the official
crates.io download host; a changed redirect host needs investigation. A
partial response or error page is unverified. Run `tools/verify_crate.py
verify` with the registry checksum and approved manifest; it checks the
archive hash and every file path and SHA-256, including README and
`Cargo.lock`, without writing archive paths to disk. Confirm the crate owner
is the approved account.
If any check fails or the registry is unavailable, stop before a GitHub
release and investigate; the published version cannot be overwritten.

Compile a fresh consumer with the README's exact `async-xpty = "=<version>"`
dependency, without a local patch, source replacement, inherited Cargo
override, or mirror. Confirm the lockfile resolves that exact version from
the public crates.io index. Inspect the versioned crates.io page separately
to confirm its rendered README shows the installation instructions.

With GitHub write access that can see drafts, inspect both draft and
published releases for the tag in `khiops/async-xpty`. Create the release
only on confirmed absence, with the approved `release-notes.md`, explicit
`--repo khiops/async-xpty`, and `--verify-tag`. An existing matching
published release can be accepted; a draft, divergence, or unknown state
stops for review. Read back the release body as a Unicode string through
`gh release view v<version> --repo khiops/async-xpty --json body,tagName,isDraft,url`.
First rehash the local UTF-8 notes file and compare it with the approved
`notes_sha256`, then compare its Unicode text exactly with the remote body; a difference stops
for review. Read back the tag and URL too. Only then close
issue #25 and read back its closed state.

For a later version, verify that the approved crates.io account can publish
to the existing crate and that the **target version** is absent, including
from yanked versions. Update the README's exact registry version and verify
the consumer copies that version from the packaged README. Keep the exact-SHA CI, package, approval, and registry
checks. A trusted-publishing workflow is a separate change after its
identity and permissions are configured.
