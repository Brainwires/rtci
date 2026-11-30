# NIST CAVP TLS KDF vectors

`nist_cavp_tls_kdf.rsp` is `tls.rsp` from the NIST Cryptographic Algorithm Validation
Program's SP 800-135 component test vectors, `tls.zip` (CAVS 12.0, generated 2012-03-19),
unmodified (CRLF line ends kept):
<https://csrc.nist.gov/CSRC/media/Projects/Cryptographic-Algorithm-Validation-Program/documents/components/800-135testvectors/tls.zip>,
fetched 2026-11-29, SHA-256 of the zip
`5944b3affa6bfccd1fc4b2876ab273526910447aa754effae0db9fe7c8412793`, of the file
`006e47616f4dd6a783d549f917a48cf16eabf873973f2e2ad747ad866239154e`. A work of the United
States government, not subject to copyright in the United States (public domain).

`src/prf/cavp_tls_kdf_test.rs` reads it; `docs/conformance/vectors.tsv` registers it.
