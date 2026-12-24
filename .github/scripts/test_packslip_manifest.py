import io
import tarfile
import tempfile
import tomllib
import unittest
import zipfile
from pathlib import Path

from packslip_manifest import manifest


class PackslipManifest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.directory = Path(temp.name)

    def pack(self, tag):
        for variant, files in (
            ("requestor", ["yagna", "gftp"]),
            ("provider", ["yagna", "golemsp", "ya-provider", "plugins/exe-unit"]),
        ):
            for label in ("linux", "linux_aarch64", "osx"):
                stem = f"golem-{variant}-{label}-{tag}"
                with tarfile.open(self.directory / f"{stem}.tar.gz", "w:gz") as archive:
                    for name in files:
                        entry = tarfile.TarInfo(f"{stem}/{name}")
                        entry.mode = 0o755
                        entry.size = 1
                        archive.addfile(entry, io.BytesIO(b"x"))
            path = self.directory / f"golem-{variant}-windows-{tag}.zip"
            with zipfile.ZipFile(path, "w") as archive:
                for name in files:
                    archive.writestr(f"{name}.exe", b"x")

    def test_explicit_variants_and_release_urls(self):
        for prefix in ("v", "pre-rel-v", "preview-v"):
            tag = prefix + "1.2.3-rc1"
            self.pack(tag)
            version, paths, text = manifest(self.directory, tag, "owner/yagna")
            data = tomllib.loads(text)
            self.assertEqual(data["version"], "1.2.3-rc1")
            self.assertEqual(version, data["version"])
            self.assertEqual(data["source"]["tag"], tag)
            self.assertEqual(
                data["url_base"], f"https://github.com/owner/yagna/releases/download/{tag}"
            )
            self.assertEqual(paths, [item["path"] for item in data["artifact"]])
            self.assertEqual(len(set(paths)), 8)
            platforms = {
                ("linux", "x86_64"), ("linux", "aarch64"),
                ("darwin", "aarch64"), ("windows", "x86_64"),
            }
            commands = {
                "requestor": {"yagna", "gftp"},
                "provider": {"yagna", "golemsp", "ya-provider"},
            }
            self.assertEqual(
                {(a["os"], a["arch"], a["variant"]) for a in data["artifact"]},
                {(os, arch, role) for os, arch in platforms for role in commands},
            )
            for item in data["artifact"]:
                path = Path(item["path"])
                if path.suffix == ".zip":
                    with zipfile.ZipFile(path) as package:
                        files = package.namelist()
                else:
                    with tarfile.open(path) as package:
                        files = package.getnames()
                self.assertEqual({b["name"] for b in item["bin"]}, commands[item["variant"]])
                for binary in item["bin"]:
                    self.assertIn(binary["path"], files)

    def test_missing_provider_plugin(self):
        self.pack("v1.2.3")
        with zipfile.ZipFile(self.directory / "golem-provider-windows-v1.2.3.zip", "w") as archive:
            for name in ("yagna", "golemsp", "ya-provider"):
                archive.writestr(f"{name}.exe", b"x")
        with self.assertRaisesRegex(ValueError, "plugins/exe-unit.exe"):
            manifest(self.directory, "v1.2.3", "owner/yagna")


if __name__ == "__main__":
    unittest.main()
