# CI layout

Pull requests and regular branch pushes enter through `ci.yml`.

The first stage is a single Linux gate. It checks the lockfile and workflow
syntax, formatting, workspace Clippy, and the standard workspace unit tests.
All of these commands run in one job so they can reuse the same Rust build
directory. The gate disables Rust debug information and incremental state;
these artifacts are not needed on an ephemeral runner and otherwise exceed the
14 GB storage available on standard GitHub-hosted runners. The dependency cache
does not upload the complete `target` directory, which keeps repository cache
usage bounded and avoids restoring large build trees from unrelated revisions.

The more expensive jobs start only after the Linux gate succeeds:

- macOS unit tests;
- Linux and macOS market tests;
- Linux system tests;
- AArch64 builds.

Windows and E2E checks are opt-in on pull requests. Add `ci:windows` to run
Windows unit tests, market tests, and the Windows cross-build. Add `ci:e2e` to
build integration binaries on `yagna-builder` and run Goth and payment tests.
Adding either label cancels any older run for the same pull request and restarts
the pipeline. The selected optional jobs start after the new Linux gate passes.
Trusted branch pushes and manual workflow runs still execute the complete
matrix.

`mise.toml` is the single source of truth for tool versions and
developer-facing CI commands. CI installs those tools through the repository's
`setup-tools` composite action. Cargo-based tools use the pinned
`cargo-binstall` binary when a prebuilt release is available. The action also
sets `PROTOC` explicitly, preventing Rust build scripts from downloading their
own compiler.
Run the complete first-stage check locally with:

```shell
mise install actionlint rust protoc shellcheck
export PROTOC="$(mise which protoc)"
mise run ci:gate
```

Pushes to the same pull request cancel older CI runs. Branch builds and pull
requests from this repository update the Cargo dependency cache; fork pull
requests are read-only.

## Packslip releases

The release workflow signs the eight requestor and provider archives from
the same run and uploads one `packslip.sigstore.json` to the GitHub release.
The Debian packages are distributed separately. The Linux PR gate checks
the manifest with test archives and has no signing permissions.

For a release with a signed bundle and a `vX.Y.Z` tag, choose one variant.
Both export `yagna`, so use separate installation and command directories
if you need both on one host.

| Install command | Commands on PATH |
| --- | --- |
| `packslip install github.com/golemfactory/yagna --variant requestor` | `yagna`, `gftp` |
| `packslip install github.com/golemfactory/yagna --variant provider` | `yagna`, `ya-provider`, `golemsp` |

The provider keeps `exe-unit` in the `plugins/` directory in the installation tree.

To inspect the manifest before signing, put the four pairs of archives in
`releases/` and run `python3 .github/scripts/packslip_manifest.py "$TAG"` from
the repository root. The script writes `releases/release.toml`. The root
`release.toml` configures cargo-release.

Use a tag such as `v1.2.3-rc1` for prereleases that Packslip should discover
from GitHub tags. The generator preserves `pre-rel-v` and `preview-v` in
download URLs, but Packslip needs a [signed release list](https://packslip.dev/docs/release-lists/)
to discover those tags.
