# Release Process

This document defines the release checklist for Morph Reth. Maintainers must complete every mandatory step before a release is considered finished.

## Prepare the release

1. Set the workspace version in `Cargo.toml` and update `Cargo.lock` so every `morph-*` package uses the same version.
2. Confirm that required CI checks pass on the exact commit that will be released.
3. Create and push the matching `release/<version>` branch to both `origin` and `gitlab`.
4. Prepare release notes that cover user-visible behavior changes, operational requirements, validation, and known limits.

## Build and publish the release

1. Create the release tag from the verified release commit.
2. Push the tag to both GitHub and GitLab. Pushing the tag to GitHub starts the Release and Docker workflows.
3. Wait for both workflows to succeed. Confirm that the multi-architecture Docker image contains `linux/amd64` and `linux/arm64`.
4. Download every release archive and verify it against its published SHA-256 sidecar. Run the x86_64 binary with `--version` and confirm the version and commit SHA.
5. Replace the generated draft notes with the reviewed release notes, then publish the GitHub Release.

## Mandatory GitLab security verification MR

Every release must include a GitLab Draft MR that compares the new release with the previous release for security and signature verification. This MR is review evidence only. It must never be merged.

GitLab merge requests require a source branch, so create a temporary security branch at the new release tag and target the previous release branch. For a `v2.0.0` release following `v1.6.0`:

```bash
CURRENT=v2.0.0
PREVIOUS=v1.6.0
PREVIOUS_BRANCH=release/1.6.0
VERIFY_BRANCH=security/verify-v2.0.0-vs-v1.6.0

# Confirm that both sides resolve to the intended release refs on GitLab.
git ls-remote gitlab "refs/tags/${CURRENT}" "refs/heads/${PREVIOUS_BRANCH}"

git branch "${VERIFY_BRANCH}" "${CURRENT}"
git push gitlab "${VERIFY_BRANCH}" \
  -o merge_request.create \
  -o merge_request.target="${PREVIOUS_BRANCH}" \
  -o "merge_request.title=Draft: Security verification only - ${CURRENT} vs ${PREVIOUS}" \
  -o "merge_request.description=Do not merge. This merge request exists only to compare the ${CURRENT} release against ${PREVIOUS} for the requested security/signature verification. No code changes are proposed." \
  -o merge_request.draft
```

For later releases, replace the version values and branch names with the new release and its immediate predecessor. Record the resulting GitLab MR URL in the release completion record. Leave the MR open until security verification finishes, and never merge it.

## Release completion criteria

A release is complete only when all of the following are true:

- The release tag is present on GitHub and GitLab.
- The GitHub Release and Docker workflows succeeded.
- Release archives match their published checksums, and the x86_64 binary reports the expected version and commit.
- The GitHub Release is published with reviewed notes.
- The mandatory GitLab Draft MR exists, targets the previous release branch, is marked as security verification only, and has not been merged.
