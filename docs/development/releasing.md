# Releasing

This page is for maintainers. It describes how a version of Minar is made and published.

## Version numbers

Minar follows [Semantic Versioning](https://semver.org). The number is in these places and must be the same everywhere:

| File | Entry |
|---|---|
| `Cargo.toml` | `version` under `[workspace.package]` |
| `web/package.json` | `version` |
| `bridge/claude/package.json` | `version` |

Run `cargo check --workspace` and `npm install --package-lock-only` in `web` and in `bridge/claude` afterwards, so that the lock files follow.

## Before a release

1. Check that [CI](testing.md#what-ci-runs) is green on `main`.
2. If a file in `crates/store/migrations` is new, say so in the changelog. The first start then changes the database, older versions can no longer open it,
   and a hot update is not possible. Never edit a migration that was part of a release.
3. Move the entries under `Unreleased` in `CHANGELOG.md` and `CHANGELOG.zh-CN.md` to the new version and add the date.
4. Change the version number, commit, and open a pull request.

## Publish

1. Merge the pull request.
2. Tag the merge commit, for example `v1.0.0`, and push the tag.
3. Build the archives for Windows (x64), Linux (x64 and arm64) and macOS (x64 and arm64).
4. Unpack each archive into an empty folder on its system and start it as [Getting started](../getting-started.md) describes. Open the page and send one
   message.
5. Create the release on GitHub with the entries from the changelog and attach the archives with their checksums.

If something is wrong after publishing, do not replace files of an existing release. Fix the problem and publish the next patch version.
