[简体中文](../zh-CN/development/releasing.md)

# Releasing

This page is for maintainers. It describes how a version of Minar is made and published.

| Topic | In short |
|---|---|
| [Version numbers](#version-numbers) | Four files name the version |
| [Before a release](#before-a-release) | Changelog, version, pull request |
| [Publish](#publish) | Push a tag, check the draft, publish it |
| [Build an archive yourself](#build-an-archive-yourself) | The same steps on your own computer |

## Version numbers

Minar follows [Semantic Versioning](https://semver.org). The number is in these files and must be the same everywhere:

| File | Entry |
|---|---|
| `Cargo.toml` | `version` under `[workspace.package]` |
| `package.json`, `web/package.json`, `bridge/claude/package.json` | `version` |

Afterwards run `cargo check --workspace` in the top folder, and `npm install --package-lock-only` in each of the three folders, so that the lock files
follow.

## Before a release

1. If a file in `crates/store/migrations` is new, say so in the changelog. The first start then changes the database, older versions can no longer open it,
   and a hot update is not possible. Never edit a migration that was part of a release.
2. Write what changed into `CHANGELOG.md` and `CHANGELOG.zh-CN.md`, under a heading with the version number: `## 1.0.0`. These two sections become the text
   of the release. Without them the workflow stops. Keep every paragraph and every point on one line, because GitHub shows line breaks in the text of a
   release, and write links with the full address.
3. Change the version number and open a pull request.
4. To try the archives before you tag, start the workflow `Release` by hand on GitHub. It builds them for every system, installs and starts each one on a
   fresh computer, and stops before it publishes anything.

## Publish

1. Merge the pull request and wait until [CI](testing.md#what-ci-runs) has passed for the merge commit. The workflow refuses a commit without it.
2. Tag this commit and push the tag:

   ```
   git tag v1.0.0
   git push origin v1.0.0
   ```

3. The workflow `Release` builds the archives for Windows (x64), Linux (x64 and arm64) and macOS (x64 and arm64) and tries them. Then it makes a draft of
   the release with the archives, both install scripts and the checksums (`SHA256SUMS`).
4. Open the draft on GitHub, read the text, and publish it. Nobody else can see a draft, and the install scripts do not find it.
5. Install the version with the command from [Getting started](../getting-started.md) on one computer and send one message.

GitHub also records for every file that this workflow built it. Anybody can check this:

```
gh attestation verify <file> --repo wdsewdser-bit/minar
```

If something is wrong after publishing, do not replace files of an existing release. Fix the problem and publish the next patch version.

## Build an archive yourself

You need Rust and Node.js. The example is for Linux; on Windows the platform is `windows-x64` and the program ends with `.exe`.

```
npm ci --prefix web
npm run build --prefix web
cargo build --locked --profile dist -p harness-cli
node scripts/release/licenses.mjs THIRD-PARTY-LICENSES.txt
node scripts/release/pack.mjs --platform linux-x64 --exe target/dist/harness --licenses THIRD-PARTY-LICENSES.txt --out archive
```

The last command prints the path of the archive. Unpack it into an empty folder and try it. This starts the server with an empty home directory and a local
stand-in for the model, and leaves nothing behind:

```
node scripts/release/smoke.mjs <path to the unpacked harness>
```
