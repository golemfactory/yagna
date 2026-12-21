"""Keep production reqwest clients on Rustls with Mozilla roots on every target."""

import subprocess
from pathlib import Path

# These clients supply their own Rustls configuration with embedded WebPKI
# roots. Reqwest 0.13 no longer has the rustls-tls-webpki-roots feature.
# Review the constructors before allowing new consumers or versions.
IROH_CLIENTS = {"iroh v1.7.0", "iroh-relay v1.7.0", "n0-dns-resolver v0.1.2"}


def check_tree(tree):
    parents = []
    checked = set()
    for line in tree.splitlines():
        if not line.strip():
            continue
        depth, package, enabled = line.removesuffix(" (*)").split("|", 2)
        del parents[int(depth):]
        parent = parents[-1] if parents else None
        parents.append(package)
        features = set(enabled.split(","))
        if package in IROH_CLIENTS and "platform-verifier" in features:
            raise SystemExit(f"Unexpected platform verifier in {package}")
        if not package.startswith("reqwest v"):
            continue
        forbidden = features & {
            "default-tls", "__native-tls", "native-tls", "native-tls-alpn",
            "native-tls-vendored", "rustls-tls-native-roots",
            "rustls-tls-native-roots-no-provider",
        }
        if package.startswith("reqwest v0.13."):
            allowed = parent in IROH_CLIENTS and "rustls-no-provider" in features
        else:
            allowed = "rustls-tls-webpki-roots" in features
        if forbidden or not allowed:
            raise SystemExit(f"Unexpected TLS configuration for {package} in {parent}: {enabled}")
        checked.add(package)
    if not checked:
        raise SystemExit("No production reqwest dependency found")
    for package in sorted(checked):
        print(f"{package} passed the Rustls configuration checks")


def main():
    # Inspect every consumer edge, including repeated dependencies. Inverting
    # by package name is ambiguous when two versions of reqwest are linked.
    tree = subprocess.check_output(
        [
            "cargo", "tree", "--locked",
            "-p", "yagna", "-p", "ya-exe-unit", "-p", "ya-erc20-driver",
            "--features", "require-consent,static-openssl",
            "--edges", "normal,build", "--target", "all",
            "--prefix", "depth", "--format", "|{p}|{f}",
        ],
        cwd=Path(__file__).resolve().parents[2],
        text=True,
    )
    check_tree(tree)


if __name__ == "__main__":
    main()
