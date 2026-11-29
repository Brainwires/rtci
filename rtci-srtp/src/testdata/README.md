# NIST CAVP SRTP KDF vectors

`nist_cavp_srtp_kdf.rsp` is `srtp.rsp` from the NIST Cryptographic Algorithm Validation
Program's SP 800-135 component test vectors, `srtp.zip` (CAVS 12.0, generated 2012-03-19),
unmodified (CRLF line ends kept):
<https://csrc.nist.gov/CSRC/media/Projects/Cryptographic-Algorithm-Validation-Program/documents/components/800-135testvectors/srtp.zip>,
fetched 2026-11-29, SHA-256 of the zip
`5912a33fe46ca0500ced4fc3d676d78f655787c4264b49bef4a3f9d8c8d73aff`, of the file
`c7204338b58be629a97a1369580a2d531389949a90b7867e5967128e9d3faa7a`. A work of the United
States government, not subject to copyright in the United States (public domain).

`src/cavp_srtp_kdf_test.rs` reads it; `docs/conformance/vectors.tsv` registers it.
