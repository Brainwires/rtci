#!/usr/bin/env python3
"""Unit tests of scripts/fuzz-crates-changed.py (no cargo, no git: a hand-made metadata)."""

from __future__ import annotations

import importlib.util
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("fuzz_crates_changed", HERE / "fuzz-crates-changed.py")
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

ROOT = module.ROOT


def package(name: str, directory: str, dependencies: list[str]) -> dict:
    manifest = ROOT / directory / "Cargo.toml" if directory else ROOT / "Cargo.toml"
    return {
        "name": name,
        "manifest_path": str(manifest),
        "dependencies": [{"name": d} for d in dependencies],
    }


METADATA = {
    "packages": [
        package("rtci-shared", "rtci-shared", []),
        package("rtci-crypto", "rtci-crypto", ["rtci-shared"]),
        package("rtci-rtp", "rtci-rtp", ["rtci-shared"]),
        package("rtci-rtcp", "rtci-rtcp", ["rtci-shared", "rtci-rtp"]),
        package("rtci-dtls", "rtci-dtls", ["rtci-shared", "rtci-crypto"]),
        package("rtci-sctp", "rtci-sctp", ["rtci-shared"]),
        package("rtci-video", "rtci-video", ["rtci-rtp", "rtci-shared", "rtci"]),
        package("rtci-video-interop", "rtci-video/interop", ["rtci-video"]),
        package("rtci", "", ["rtci-shared", "rtci-crypto", "rtci-rtp", "rtci-rtcp", "rtci-dtls", "rtci-sctp"]),
    ]
}

KEYS = {
    "rtci-shared": "shared",
    "rtci-rtp": "rtp",
    "rtci-rtcp": "rtcp",
    "rtci-dtls": "dtls",
    "rtci-sctp": "sctp",
    "rtci-video": "video",
    "rtci": "root",
}

ALL = sorted(set(KEYS.values()))


class KeysFor(unittest.TestCase):
    def test_a_leaf_crate_reaches_itself_and_its_dependents(self):
        self.assertEqual(module.keys_for(["rtci-rtp/src/packet.rs"], KEYS, METADATA), ["root", "rtcp", "rtp", "video"])

    def test_shared_reaches_everything(self):
        self.assertEqual(module.keys_for(["rtci-shared/src/lib.rs"], KEYS, METADATA), ALL)

    def test_crypto_reaches_its_consumers_not_rtp(self):
        self.assertEqual(module.keys_for(["rtci-crypto/src/lib.rs"], KEYS, METADATA), ["dtls", "root", "video"])

    def test_the_root_crate_is_reached_by_src_and_fuzz(self):
        self.assertEqual(module.keys_for(["src/peer_connection/mod.rs"], KEYS, METADATA), ["root", "video"])
        self.assertEqual(module.keys_for(["fuzz/fuzz_targets/x.rs"], KEYS, METADATA), ["root", "video"])

    def test_a_nested_package_is_its_own_and_reaches_nothing_with_a_key(self):
        self.assertEqual(module.keys_for(["rtci-video/interop/src/main.rs"], KEYS, METADATA), [])
        self.assertEqual(module.keys_for(["rtci-video/src/receive.rs"], KEYS, METADATA), ["video"])

    def test_paths_outside_every_crate_reach_nothing(self):
        self.assertEqual(module.keys_for(["docs/performance.md", "README.md", "scripts/other.py"], KEYS, METADATA), [])
        self.assertEqual(module.keys_for([], KEYS, METADATA), [])

    def test_global_paths_reach_everything(self):
        for path in [".github/workflows/fuzz.yml", "oss-fuzz/build.sh", "Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "scripts/fuzz-crates-changed.py"]:
            self.assertEqual(module.keys_for([path], KEYS, METADATA), ALL, path)

    def test_without_metadata_everything(self):
        self.assertEqual(module.keys_for(["rtci-rtp/src/lib.rs"], KEYS, None), ALL)

    def test_the_matrix_keys_are_read_from_the_workflow(self):
        keys = module.matrix_keys(module.FUZZ_YML.read_text(encoding="utf-8"))
        self.assertIn("rtci", keys, "the root crate has a fuzz crate and a key of its own")
        self.assertEqual(keys.get("rtci-dtls"), "dtls")
        self.assertEqual(keys.get("rtci-video"), "video")
        self.assertEqual(keys.get("rtci-ingest"), "ingest")
        self.assertEqual(keys.get("rtci-record"), "record")
        self.assertEqual(keys.get("rtci-moq"), "moq")
        self.assertEqual(keys.get("rtci-terminal"), "terminal")
        self.assertEqual(keys.get("rtci-turn-ebpf"), "turn_ebpf")
        self.assertEqual(len(keys), 21)


if __name__ == "__main__":
    unittest.main()
