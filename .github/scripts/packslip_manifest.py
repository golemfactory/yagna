"""Generate a Packslip manifest for the archives from .ci/pack-build.sh."""

import argparse
import json
import os
import re
import tarfile
import zipfile
from pathlib import Path


PLATFORMS = {
    "linux": ("linux", "x86_64"),
    "linux_aarch64": ("linux", "aarch64"),
    "osx": ("darwin", "aarch64"),
    "windows": ("windows", "x86_64"),
}
COMMANDS = {
    "requestor": ("yagna", "gftp"),
    "provider": ("yagna", "ya-provider", "golemsp"),
}


def check_archive(archive, required):
    if archive.suffix == ".zip":
        with zipfile.ZipFile(archive) as package:
            files = {f.filename for f in package.infolist() if f.file_size and not f.is_dir()}
    else:
        with tarfile.open(archive, "r:gz") as package:
            files = {f.name for f in package if f.isfile() and f.size and f.mode & 0o111}
    if missing := required - files:
        raise ValueError(f"{archive} lacks executable files: {sorted(missing)}")


def manifest(directory, tag, repository):
    match = re.fullmatch(
        r"(?:pre-rel-|preview-)?v(\d+\.\d+\.\d+(?:-[a-zA-Z0-9.-]+)?(?:\+[a-zA-Z0-9.-]+)?)",
        tag,
    )
    if not match:
        raise ValueError(f"Unsupported Yagna release tag: {tag}")
    version = match[1]
    project = f"github.com/{repository}"
    lines = [
        f'project = "{project}"',
        f'version = "{version}"',
        f'url_base = "https://{project}/releases/download/{tag}"',
        "",
        "[source]",
        f'repo = "https://{project}"',
        f'tag = "{tag}"',
    ]
    archives = []
    for label, (system, arch) in PLATFORMS.items():
        windows = system == "windows"
        suffix = ".exe" if windows else ""
        for variant, commands in COMMANDS.items():
            stem = f"golem-{variant}-{label}-{tag}"
            archive = directory / (stem + (".zip" if windows else ".tar.gz"))
            # Only the tarballs have a top-level directory.
            prefix = "" if windows else f"{stem}/"
            bins = {name: f"{prefix}{name}{suffix}" for name in commands}
            required = set(bins.values())
            if variant == "provider":
                # The provider looks for plugins next to its executable.
                required.add(f"{prefix}plugins/exe-unit{suffix}")
            check_archive(archive, required)
            archives.append(archive.as_posix())
            lines += [
                "",
                "[[artifact]]",
                f"path = {json.dumps(archive.as_posix())}",
                f'os = "{system}"',
                f'arch = "{arch}"',
                f'variant = "{variant}"',
                "bin = [",
                *(f'  {{ name = "{name}", path = "{path}" }},' for name, path in bins.items()),
                "]",
            ]
    return version, archives, "\n".join(lines) + "\n"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag")
    args = parser.parse_args()
    directory = Path("releases")
    version, archives, contents = manifest(
        directory, args.tag, os.getenv("GITHUB_REPOSITORY", "golemfactory/yagna")
    )
    (directory / "release.toml").write_text(contents, encoding="utf-8")
    if "GITHUB_OUTPUT" in os.environ:
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
            print(f"version={version}", file=output)
            print("artifacts=" + " ".join(archives), file=output)
