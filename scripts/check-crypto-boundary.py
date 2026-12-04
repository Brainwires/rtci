#!/usr/bin/env python3
"""Enforce the G3 crypto boundary: `rtci-crypto` is the only crate that names a crypto
implementation.

Checks each crate's `[dependencies]` / `[dev-dependencies]` / `[build-dependencies]` and
`[target.*.dependencies]` sections. Deliberately ignored:

* `[features]` entries such as `ring = ["crypto/ring"]`, which are provider-feature forwarding
  and are how a standalone crate exposes backend selection.
* `[workspace.dependencies]` in the root manifest, which declares versions on behalf of
  `rtci-crypto`.
* `rand`. It is an entropy source, not a crypto implementation, appears in no public signature,
  and is a documented exception (see `docs/crypto-provider-decisions.md`).
* `aes` as a dev-dependency of `rtci-srtp` and `rtci-dtls` only (`TEST_MODEL_ALLOWED`). Their
  key residue measurements build RustCrypto's cipher objects to learn the form its portable
  code keeps a key in, and look for that form in memory (`rtci-srtp/tests/portable_aes`). The
  tests encrypt nothing with it and no build of either crate links it.

Run from the workspace root. Exits non-zero and prints offenders on failure.
"""

from __future__ import annotations

import glob
import re
import sys
from pathlib import Path

CRYPTO_IMPLEMENTATIONS = {
    "ring",
    "aws-lc-rs",
    "aes",
    "aes-gcm",
    "sha1",
    "sha2",
    "hmac",
    "hkdf",
    "p256",
    "p384",
    "ctr",
    "cbc",
    "ccm",
    "md-5",
    "subtle",
    "x25519-dalek",
    "chacha20poly1305",
    "sec1",
    "ed25519-dalek",
    "rsa",
    "openssl",
    "ml-kem",
}

# Certificate format and trust policy are deliberately outside the provider (design section 5.2),
# so these stay in the crates that own X.509 handling.
# `webpki` is `rustls-webpki`, the verification crate rustls itself uses: rtci-dtls names the
# signature verification algorithms of its rustls provider on ring from it (public keys only).
CERTIFICATE_FORMAT_ALLOWED = {"rcgen", "rustls", "webpki", "x509-parser", "der-parser", "pem"}

# (crate, dependency) pairs allowed in a `[dev-dependencies]` section only (or a
# `[target.*.dev-dependencies]` one): see the module docstring.
TEST_MODEL_ALLOWED = {("rtci-srtp", "aes"), ("rtci-dtls", "aes")}

DEV_DEPENDENCY_SECTION = re.compile(r"^\[(?:target\.[^\]]+\.)?dev-dependencies\]$")

DEPENDENCY_SECTION = re.compile(
    r"^\[(?:target\.[^\]]+\.)?(?:dev-|build-)?dependencies\]$"
)
SECTION = re.compile(r"^\[.*\]$")
DEPENDENCY_NAME = re.compile(r"^([A-Za-z0-9_-]+)\s*[.=]")


def dependencies_of(manifest: Path, crate: str) -> set[str]:
    names: set[str] = set()
    in_dependencies = False
    in_dev = False
    for line in manifest.read_text().splitlines():
        stripped = line.strip()
        if SECTION.match(stripped):
            in_dependencies = bool(DEPENDENCY_SECTION.match(stripped))
            in_dev = bool(DEV_DEPENDENCY_SECTION.match(stripped))
            continue
        if not in_dependencies:
            continue
        match = DEPENDENCY_NAME.match(stripped)
        if match:
            name = match.group(1)
            if in_dev and (crate, name) in TEST_MODEL_ALLOWED:
                continue
            names.add(name)
    return names


def main() -> int:
    offenders: list[str] = []
    for manifest_path in sorted(glob.glob("rtci-*/Cargo.toml")) + ["Cargo.toml"]:
        manifest = Path(manifest_path)
        crate = manifest.parent.name if manifest.parent.name else "rtci"
        if crate == "rtci-crypto":
            continue
        found = dependencies_of(manifest, crate) & CRYPTO_IMPLEMENTATIONS
        for dependency in sorted(found):
            offenders.append(f"{manifest_path}: {dependency}")

    if offenders:
        print("Crypto implementation dependencies found outside rtci-crypto:")
        for offender in offenders:
            print(f"  {offender}")
        print()
        print("Route the operation through rtci-crypto's provider traits instead.")
        print(f"Certificate-format crates remain allowed: {sorted(CERTIFICATE_FORMAT_ALLOWED)}")
        return 1

    print("Crypto boundary holds: no crypto implementation outside rtci-crypto.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
