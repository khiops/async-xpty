# Releasing async-xpty

The manual walkthrough below records the completed first publication,
`1.0.0`, which used informational coverage. Subsequent releases require the
reviewed Trusted Publishing upload workflow, explicit approval of the release
candidate, and strict coverage of at least 90% on each OS at its exact commit.
Until that workflow and the strict gate in #17 are available, stop before
creating or pushing a release tag, obtaining an upload credential, or
uploading a later version. A package version cannot be overwritten on
crates.io.

Python 3.11 or newer, Git, Cargo, GitHub CLI, and a crates.io account are
required for the manual walkthrough. crates.io Trusted Publishing can be
configured once the crate exists. Keep tokens out of command arguments,
files, shell history, and logs.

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
   SHAs, conclusions, scores, and coverage mode. For the first release,
   the informational `cargo llvm-cov` jobs qualify. Take the total source-line
   count and missed source lines from each job's `TOTAL` row. Subtract missed
   from total for `covered`. Confirm the job command does not enforce a score.
   A strict run qualifies for any release when each OS reaches at least 90%.
   PR runs normally test a temporary merge SHA and do not qualify. If a
   candidate run was cancelled, rerun the entire original run at its SHA when
   available; otherwise dispatch CI on a branch whose head is that candidate,
   or select and validate a new candidate. A later advance
   of `main` does not invalidate an already qualified run on this SHA.
   Save the verified result as `ci-evidence.json` in the private directory:
    `repository: "khiops/async-xpty"`, `workflow: "CI"`,
    `conclusion: "success"`, the actual `ref: "refs/heads/<branch>"`,
    `event: "push"` or `"workflow_dispatch"`, `candidate_sha`, numeric `run_id` and
    `attempt`, and `jobs` keyed by `linux`, `macos`, and `windows`. The overall
    run attempt must have succeeded, even if its coverage jobs passed before a
    later cancellation. Each job has
   the same `run_id`, `attempt`, and `checkout_sha`, plus numeric `job_id`,
   `strict` (a boolean, with the same mode for every job),
   `conclusion: "success"`, and integer source-line `covered` and `total`.
   Compare this record with the retained complete job logs and
   GitHub run metadata before approving its SHA-256. A push run must have
   `ref: "refs/heads/main"`; a manual run may use another branch if its
   checked-out candidate SHA is already an ancestor of fetched `origin/main`.
   The runner rejects
   inconsistent records; the operator establishes that their contents are real.
3. Keep an authoritative private directory outside the checkout for this
   `(registry, crate, version)`. Use one such directory and one active
   operator. A copy of the directory is not an independent authorization.

## 2. Verify the package without a token

1. Use Cargo 1.97 or newer. Set `CARGO_RESOLVER_LOCKFILE_PATH` to the canonical
   absolute path of `Cargo.lock` at the candidate checkout root. Use that
   setting for generation, listing, and both dry-runs. Generate `Cargo.lock`,
   record its SHA-256, and confirm the tracked checkout is clean. Git ignores
   `Cargo.lock`, so check its hash separately.
2. Run `cargo package --list --locked --registry crates-io`. For each of two dry-runs, set both
   `CARGO_TARGET_DIR` and `CARGO_BUILD_BUILD_DIR` to a separate, initially
   empty directory outside the checkout. Ensure neither
    `CARGO_REGISTRY_TOKEN` nor `CARGO_REGISTRIES_CRATES_IO_TOKEN` nor another
    registry credential is in the dry-run environment. Use a separate
    `CARGO_HOME` with no credentials file, credential helper, or credential
    environment variable. Set `CARGO_REGISTRIES_CRATES_IO_PROTOCOL` to
    `sparse` and `CARGO_NET_GIT_FETCH_WITH_CLI` to `false`. Check the Cargo
    home, checkout and its ancestor directories for Cargo configuration,
    and remove inherited source overrides from the release shell. Use the
    public registry without source replacement for both dry-runs and upload.
    Run:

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
    paths and rejects duplicate or conflicting entries, links, parent traversal,
    Windows-reserved names and invalid Windows path characters, and incomplete content.
   It refuses archives over 50 MiB compressed or 100 MiB uncompressed; review
   that bound if a later release genuinely needs a larger package.
   The file sets and hashes must agree. Check `.cargo_vcs_info.json` against
   the candidate SHA and packaged `Cargo.lock` against the checkout lock.
   Inspect the packaged README's conditional registry and pinned-Git
   instructions. Archive gzip bytes need not agree if the files do.
4. In a separate temporary consumer, set `CARGO_RESOLVER_LOCKFILE_PATH` for
   that invocation to the absolute path of the consumer's own `Cargo.lock`.
   Compile the README quick start using
   `async-xpty = "=<version>"` plus a temporary `[patch.crates-io]` path to the
   freshly extracted package. This tests the packaged code and instructions
    before the version exists in the public index. Use the same tokenless
    `CARGO_HOME` as the dry-runs. Remove the patch after the
   upload; a local override is never proof of public availability.
5. Save `package-files.json` with `crate`, `version`, and a nonempty `files`
    map from package-relative paths to SHA-256 values. It must include
    `README.md`, `Cargo.lock`, and `.cargo_vcs_info.json`.
    Save `dry-runs.json` with `package_list` equal to the names from
    `cargo package --list --locked`, two `runs`, and a `consumer` result.
    Each run records a distinct absolute `output_root` outside the checkout.
    Keep both output directories available through the upload precheck; aliases
    and reused directories from earlier attempts are refused. Each run records
    `exit_code: 0`, `warning: "aborting upload due to dry run"`,
    `archive_sha256`, `manifest_sha256`, `lock_sha256`, and `vcs_sha`.
    The consumer records `exit_code: 0`, the same `manifest_sha256`, and
    `dependency: 'async-xpty = "=<version>"'` (for example,
    `async-xpty = "=1.0.0"`). Retain the complete redacted Cargo
    and consumer command output alongside these records and inspect it;
    the structured fields do not replace that inspection. Screen output for
    credentials before storing it. Write immutable `preflight.json` in the
    private directory with the fields
   `candidate_sha`, `crate`, `version`, `registry`, `lock_sha256`, and
   `manifest_sha256` (the hash of `package-files.json`), plus `tag`, `account`,
    `ci_sha256` and `dry_runs_sha256`. Start the proposed
    `release-notes.md` from `RELEASE_NOTES_1.0.0.md` and keep the approved
    copy in the private directory. The runner checks the structure and
    cross-file identities; the maintainer verifies the saved results came
    from the named commands and fresh output roots. Review all records.
    A changed receipt needs fresh approval.

## 3. Manual approval and upload used for 1.0.0

The maintainer must approve the exact candidate SHA, tag, crate, version,
registry, crates.io account, `Cargo.lock` hash, `package-files.json` hash,
`ci-evidence.json` hash, `dry-runs.json` hash and release-notes hash
(`notes_sha256`). Store those values in `approval.json` in the same
private directory, along with `preflight_sha256`, its canonical
`authority_dir`, `attempt: 1`, and a never-reused `approval_id`. Any changed value
requires a new approval. The approval file contains no token.

Before pushing the tag, recheck the complete approved preflight, registry
name/version state, GitHub destination `github.com/khiops/async-xpty`, and clean checkout.
Use the GitHub identity that will finish the release. Check that it can read
both draft and published releases and has repository write privileges with a
credential that can create a release and close the issue. Before pushing the
tag, run `git remote get-url --push --all origin` and require exactly one
effective URL, pointing to that same github.com repository.
List all GitHub releases with pagination, including drafts, for the approved
tag. A draft, a divergent published release, or an incomplete read stops the
procedure before the tag push. Use `--repo github.com/khiops/async-xpty` for
GitHub CLI release commands so ambient host configuration cannot change the
destination.
Run `python tools/publish_once.py --check-only --checkout <clean checkout>
--authority <private directory>` without a token to validate the same dossier
and checkout rules the upload uses, without creating an admission sentinel.

Confirm the approved personal crates.io account and its verified email
before pushing the tag. The first release used a short-lived token permitted
to create the crate. Check the issuer, expiration, and effective scope for
this crate and operation.

Create an annotated signed `v<version>` tag with the approved candidate SHA
as an explicit target, for example `git tag -s v1.0.0 -m "async-xpty 1.0.0"
<approved SHA>`. Verify its signature with `git tag -v v<version>` against
 the approved maintainer key. Require
 `git rev-parse --verify "refs/tags/v<version>^{commit}"` to equal
the approved candidate SHA. Record its tag-object ID, signer fingerprint and
peeled commit in the private record **before** pushing it. Push the exact tag
with `git push --no-follow-tags origin refs/tags/v<version>:refs/tags/v<version>`.
Read the remote tag object and peeled commit back after the push, even
when the push reported success. If the remote tag already exists, continue
only if its signed object and peeled commit match the record and the peeled
commit equals the approved candidate SHA. Recheck that equality before Cargo
and before creating or reconciling the GitHub release. An unavailable
or divergent read stops the upload; never replace a divergent tag. A later
preflight failure stops the upload while leaving a valid pushed tag in place.

For the first release's manual upload, keep the same isolated `CARGO_HOME`
and source configuration used for the dry-runs. Complete the remote tag
readback and check crate name absence. Just before invoking the runner,
verify the issuer, effective scope, and remaining validity of the token
again. Allow enough time for Cargo's preflight and registry request. If the
token expired or has too little time left before any upload attempt, create an eligible
replacement from the same approved account and repeat the tag, registry, and
final token checks in that order. Supply the token only as
`CARGO_REGISTRY_TOKEN` to the process running the
following command; do not put it in `approval.json`. The runner forces
`cargo:token` as the credential provider, selects sparse protocol for
crates.io, pins the checkout's lockfile and disables CLI Git fetching. It runs the
authenticated upload with `--no-verify`. Both full verification builds already ran without a
token, so dependency build scripts do not inherit it during upload.

```text
python tools/publish_once.py --checkout <clean checkout> --authority <private directory>
```

The runner checks the approved checkout and hashes, acquires an exclusive
 lock, records one fixed admission sentinel before invoking Cargo, and waits
 for it while the runner remains alive. Ctrl+C does not interrupt the runner's
 launch or wait after admission; Cargo may still receive the signal. The live
 runner retains the lock until the child finishes and records its result.
 A second caller cannot launch another
upload. A crash or uncertain result keeps the sentinel; it is never deleted
to retry. The runner permits a
new numbered attempt only after its **own** pre-child refusal is recorded,
the former runner is inert, the full preflight is repeated, and the maintainer
 has approved a new `approval_id` and attempt number. The new dry-run output
 roots must differ from all earlier attempts, and the new dry-run and
 preflight hashes must differ from the prior attempt. Changing only the
 approval ID or JSON formatting is insufficient. Once Cargo launch has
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
override, or mirror. Set `CARGO_RESOLVER_LOCKFILE_PATH` for that invocation
to the absolute path of this consumer's own `Cargo.lock`. Confirm the lockfile resolves that exact version from
the public crates.io index. Inspect the versioned crates.io page separately
to confirm its rendered README shows the installation instructions.

With GitHub write access that can see drafts, inspect both draft and
published releases for the tag in `khiops/async-xpty`. Create the release
only on confirmed absence. Before creating it, rehash the local UTF-8 notes
file and require the approved `notes_sha256`. Use that same file with
`gh release create v<version> --repo github.com/khiops/async-xpty --verify-tag
--notes-file <private>/release-notes.md`. An existing matching
published release can be accepted; a draft, divergence, or unknown state
stops for review. Read back the release body as a Unicode string through
`gh release view v<version> --repo github.com/khiops/async-xpty --json body,tagName,isDraft,url`.
Rehash the local notes file again and compare its Unicode text exactly with
the remote body; a difference stops
for review. Read back the tag and URL too. For the completed first release,
this verification preceded closing issue #25. The final check confirmed
that the issue was closed.

For a later version, confirm immediately before upload that the approved
crates.io account remains an owner of the existing crate, can publish a new
version through the crate's Trusted Publishing settings, and that the
**target version** is absent, including from yanked versions. A missing or
uncertain ownership or version response stops the upload. Update the README's
exact registry version and verify the consumer copies that version from the
packaged README. Keep the exact-SHA CI, package, approval, and registry
checks.

## 5. One-time Trusted Publishing authentication proof

`release.yml` verifies authentication. The pinned action exchanges a GitHub
OIDC credential for a temporary, publication-capable crates.io token and
attempts to revoke it in the post step. The workflow has no upload step or
separate token consumer.

1. Before merging the reviewed workflow, configure the GitHub environment
   `crates-io`. Use a custom deployment policy with one literal `main`
   branch rule and zero tag rules.
   Require `oorabona` as the sole reviewer, allow self-review for this check, and
   disable administrative bypass. Read back the environment and complete
   policy list. Keep the environment after the check.
2. Before creating a publisher, verify that the merged workflow blob
   matches the reviewed file and read back the environment protections and
   complete branch and tag policy list from step 1. Confirm the
   authenticated crates.io session is the direct owner
   with a verified email and the linked GitHub login `oorabona`. Record
   the full publisher list for the crate `async-xpty` by provider, ID and
   fields. Verify that the complete version list for the same crate,
   including yanked versions, contains only `1.0.0`.
   Stop if a GitHub publisher could already match the repository and
   workflow with either the same environment or no environment. Compare
   repository and environment names case-insensitively.
3. On the crates.io settings page for the crate `async-xpty`, create one
   temporary GitHub publisher for `khiops/async-xpty`, `release.yml`, and
   `crates-io`. Read the full publisher list again and confirm that the
   only change is a row with a new ID and those exact fields. Record that
   provider, ID and tuple privately. If the
   response is uncertain or the readback is incomplete or differs, go
   straight to cleanup without dispatching. Otherwise record the
   expected SHA of `main` and dispatch the workflow on that branch once.
   Keep the run ID returned by GitHub. For attempt 1 of that run, require
   event `workflow_dispatch` on `refs/heads/main`, the recorded SHA,
   the reviewed workflow blob, and a pending `crates-io` deployment naming
   `oorabona` as reviewer.
   Re-read the environment protections, complete branch and tag policy
   list, and the same recorded publisher ID and tuple. Approve the
   deployment only after those checks pass, and record the actor. If
   dispatch returns no run ID, or any of the checks fail, skip approval
   and go to step 5. Reconcile an uncertain approval by reading the known
   run, without repeating the approval.
4. Require the exact attempt to finish successfully. The action must log
   the crates.io destination and `Retrieved JWT token successfully`,
   followed by `Retrieved token successfully` in the main step, then
   `Token revoked successfully` in the post step. Keep credentials and
   raw error responses out of the proof.
   Stop on uncertainty. Reconcile from readback before making any further
   change. Do not repeat a create, dispatch, or approval, or rerun the
   workflow or any of its jobs.
5. Always complete this step after attempting to create the publisher,
   even if the check stopped before dispatch or approval. Before removing
   the temporary publisher for `async-xpty`, confirm the
   authenticated owner, provider, ID and fields again. Remove only the
   attributable row. If deletion responds ambiguously, read again without
   repeating it. Confirm that the complete fresh publisher list matches
   the recorded baseline. An unchanged list after uncertain creation with
   no attributed row leaves the publisher potentially active. Report
   any potentially active or known remaining publisher, with its provider,
   ID and fields when available. Preserve the environment and all other
   rows. Regardless of the removal outcome, check the full `async-xpty`
   version list, including yanked versions, for `1.0.0` only. Record the
   version readback, publisher removal and token revocation as separate
   outcomes. If issuance was possible and revocation unverified, record the
   token state as unknown. Report any remaining uncertainty before deferring
   to the maintainer. Recreate the binding only for the reviewed uploader
   after #17.
