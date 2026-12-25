//! Wireshark `SSLKEYLOGFILE` (NSS Key Log Format) writer and formatters.
//!
//! **Security notice:** Key log lines expose the session's DTLS/TLS decryption secrets in the
//! clear. Key logging is strictly opt-in for debugging and incident analysis; never enable it in
//! production unless the output is protected with the same access controls as plaintext call
//! recordings.
//!
//! Lines follow the [NSS Key Log Format] / IETF `draft-ietf-tls-keylogfile`:
//!
//! ```text
//! <LABEL> <ClientRandom (64 lowercase hex chars)> <Secret (lowercase hex chars)>
//! ```
//!
//! Together with `rtci_stream_driver::pcapng::PcapngWriter::write_decryption_secrets_block`,
//! key logs written by this module can be embedded directly into a `.pcapng` Decryption Secrets
//! Block (`0x0000000A`, `TLSK`) so Wireshark auto-decrypts DTLS and SRTP from a single capture
//! file with zero external keylog configuration.
//!
//! [NSS Key Log Format]: https://firefox-source-docs.mozilla.org/security/nss/legacy/key_log_format/index.html

use std::fmt;
use std::io::{self, Write};

/// NSS `SSLKEYLOGFILE` secret label identifying the DTLS/TLS key material on a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum KeyLogLabel {
    /// DTLS 1.2 / TLS 1.2 master secret (`CLIENT_RANDOM`, 48-byte secret).
    ClientRandom,
    /// DTLS 1.3 / TLS 1.3 client handshake traffic secret (`CLIENT_HANDSHAKE_TRAFFIC_SECRET`).
    ClientHandshakeTrafficSecret,
    /// DTLS 1.3 / TLS 1.3 server handshake traffic secret (`SERVER_HANDSHAKE_TRAFFIC_SECRET`).
    ServerHandshakeTrafficSecret,
    /// DTLS 1.3 / TLS 1.3 client application traffic secret 0 (`CLIENT_TRAFFIC_SECRET_0`).
    ClientTrafficSecret0,
    /// DTLS 1.3 / TLS 1.3 server application traffic secret 0 (`SERVER_TRAFFIC_SECRET_0`).
    ServerTrafficSecret0,
    /// DTLS 1.3 / TLS 1.3 exporter master secret (`EXPORTER_SECRET`), used for DTLS-SRTP export.
    ExporterSecret,
    /// TLS 1.3 / DTLS 1.3 client early (0-RTT) traffic secret (`CLIENT_EARLY_TRAFFIC_SECRET`).
    ClientEarlyTrafficSecret,
    /// TLS 1.3 / DTLS 1.3 early exporter master secret (`EARLY_EXPORTER_SECRET`).
    EarlyExporterSecret,
}

impl KeyLogLabel {
    /// The canonical uppercase NSS keylog label token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClientRandom => "CLIENT_RANDOM",
            Self::ClientHandshakeTrafficSecret => "CLIENT_HANDSHAKE_TRAFFIC_SECRET",
            Self::ServerHandshakeTrafficSecret => "SERVER_HANDSHAKE_TRAFFIC_SECRET",
            Self::ClientTrafficSecret0 => "CLIENT_TRAFFIC_SECRET_0",
            Self::ServerTrafficSecret0 => "SERVER_TRAFFIC_SECRET_0",
            Self::ExporterSecret => "EXPORTER_SECRET",
            Self::ClientEarlyTrafficSecret => "CLIENT_EARLY_TRAFFIC_SECRET",
            Self::EarlyExporterSecret => "EARLY_EXPORTER_SECRET",
        }
    }

    /// Returns `true` if this label is a TLS 1.3 / DTLS 1.3 per-epoch secret label.
    pub const fn is_tls13(self) -> bool {
        !matches!(self, Self::ClientRandom)
    }
}

impl fmt::Display for KeyLogLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Formats a single NSS `SSLKEYLOGFILE` line (without trailing newline).
///
/// The client random is 32 bytes (encoded as 64 lowercase hexadecimal characters) and `secret`
/// is encoded as lowercase hexadecimal characters.
pub fn format_keylog_line(label: KeyLogLabel, client_random: &[u8; 32], secret: &[u8]) -> String {
    let mut out = String::with_capacity(label.as_str().len() + 2 + 64 + secret.len() * 2);
    out.push_str(label.as_str());
    out.push(' ');
    push_lower_hex(&mut out, client_random);
    out.push(' ');
    push_lower_hex(&mut out, secret);
    out
}

/// Formats a TLS 1.3 / DTLS 1.3 `SSLKEYLOGFILE` line (without trailing newline).
///
/// Supports `CLIENT_HANDSHAKE_TRAFFIC_SECRET`, `SERVER_HANDSHAKE_TRAFFIC_SECRET`,
/// `CLIENT_TRAFFIC_SECRET_0`, `SERVER_TRAFFIC_SECRET_0`, `EXPORTER_SECRET`,
/// `CLIENT_EARLY_TRAFFIC_SECRET`, and `EARLY_EXPORTER_SECRET`.
pub fn format_tls13_keylog_line(
    label: KeyLogLabel,
    client_random: &[u8; 32],
    secret: &[u8],
) -> String {
    format_keylog_line(label, client_random, secret)
}

/// Formats a DTLS 1.2 / TLS 1.2 `CLIENT_RANDOM` keylog line (without trailing newline).
///
/// Per RFC 5246 §8.1, the client random is 32 bytes and the master secret is 48 bytes.
pub fn format_dtls12_keylog_line(client_random: &[u8; 32], master_secret: &[u8; 48]) -> String {
    format_keylog_line(KeyLogLabel::ClientRandom, client_random, master_secret)
}

/// Pure-Rust writer emitting NSS `SSLKEYLOGFILE` records to any [`std::io::Write`] sink.
///
/// Each record is terminated by `\n`. For embedding in a PCAPNG Decryption Secrets Block, use
/// [`KeyLogWriter::in_memory`] and pass [`KeyLogWriter::as_str`] to
/// `PcapngWriter::write_decryption_secrets_block`.
#[derive(Debug)]
pub struct KeyLogWriter<W: Write> {
    out: W,
    entries_written: usize,
}

impl<W: Write> KeyLogWriter<W> {
    /// Creates a new keylog writer wrapping `out`.
    pub fn new(out: W) -> Self {
        Self {
            out,
            entries_written: 0,
        }
    }

    /// Writes a `# <comment>` line (useful for annotating session id or role).
    ///
    /// Embedded CR/LF characters in `comment` are replaced with spaces so a comment cannot
    /// inject synthetic keylog entries.
    pub fn write_comment(&mut self, comment: &str) -> io::Result<()> {
        let sanitized: String = comment
            .chars()
            .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
            .collect();
        writeln!(self.out, "# {sanitized}")
    }

    /// Writes one NSS keylog entry with the given label, 32-byte client random, and secret.
    pub fn write_secret(
        &mut self,
        label: KeyLogLabel,
        client_random: &[u8; 32],
        secret: &[u8],
    ) -> io::Result<()> {
        let line = format_keylog_line(label, client_random, secret);
        self.out.write_all(line.as_bytes())?;
        self.out.write_all(b"\n")?;
        self.entries_written += 1;
        Ok(())
    }

    /// Writes a TLS 1.3 / DTLS 1.3 secret entry.
    pub fn write_tls13_secret(
        &mut self,
        label: KeyLogLabel,
        client_random: &[u8; 32],
        secret: &[u8],
    ) -> io::Result<()> {
        let line = format_tls13_keylog_line(label, client_random, secret);
        self.out.write_all(line.as_bytes())?;
        self.out.write_all(b"\n")?;
        self.entries_written += 1;
        Ok(())
    }

    /// Writes a DTLS 1.2 / TLS 1.2 `CLIENT_RANDOM` master-secret entry.
    pub fn write_dtls12_master_secret(
        &mut self,
        client_random: &[u8; 32],
        master_secret: &[u8; 48],
    ) -> io::Result<()> {
        let line = format_dtls12_keylog_line(client_random, master_secret);
        self.out.write_all(line.as_bytes())?;
        self.out.write_all(b"\n")?;
        self.entries_written += 1;
        Ok(())
    }

    /// Returns the number of secret lines written so far (excluding comments).
    pub fn entries_written(&self) -> usize {
        self.entries_written
    }

    /// Flushes the underlying writer.
    pub fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }

    /// Flushes and returns the underlying writer.
    pub fn into_inner(mut self) -> io::Result<W> {
        self.out.flush()?;
        Ok(self.out)
    }
}

impl KeyLogWriter<Vec<u8>> {
    /// Creates an in-memory keylog writer backed by a `Vec<u8>`.
    pub fn in_memory() -> Self {
        Self::new(Vec::new())
    }

    /// Returns the accumulated keylog text as a UTF-8 string slice.
    pub fn as_str(&self) -> &str {
        // Every byte written by `KeyLogWriter` is valid ASCII/UTF-8.
        std::str::from_utf8(&self.out).unwrap_or_default()
    }

    /// Consumes the writer and returns the accumulated keylog text.
    pub fn into_string(self) -> String {
        String::from_utf8(self.out).unwrap_or_default()
    }
}

fn push_lower_hex(out: &mut String, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dtls12_client_random_line_matches_nss_format() {
        let client_random = [0xab; 32];
        let master_secret = [0x01; 48];
        let line = format_dtls12_keylog_line(&client_random, &master_secret);
        let parts: Vec<&str> = line.split(' ').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0], "CLIENT_RANDOM");
        assert_eq!(parts[1], "ab".repeat(32));
        assert_eq!(parts[2], "01".repeat(48));
    }

    #[test]
    fn all_tls13_labels_format_in_lowercase_hex() {
        let client_random = [0x12; 32];
        let secret = [0xfe; 32];
        let cases = [
            (
                KeyLogLabel::ClientHandshakeTrafficSecret,
                "CLIENT_HANDSHAKE_TRAFFIC_SECRET",
            ),
            (
                KeyLogLabel::ServerHandshakeTrafficSecret,
                "SERVER_HANDSHAKE_TRAFFIC_SECRET",
            ),
            (KeyLogLabel::ClientTrafficSecret0, "CLIENT_TRAFFIC_SECRET_0"),
            (KeyLogLabel::ServerTrafficSecret0, "SERVER_TRAFFIC_SECRET_0"),
            (KeyLogLabel::ExporterSecret, "EXPORTER_SECRET"),
            (
                KeyLogLabel::ClientEarlyTrafficSecret,
                "CLIENT_EARLY_TRAFFIC_SECRET",
            ),
            (KeyLogLabel::EarlyExporterSecret, "EARLY_EXPORTER_SECRET"),
        ];
        for (label, expected_name) in cases {
            assert!(label.is_tls13());
            let line = format_tls13_keylog_line(label, &client_random, &secret);
            assert_eq!(
                line,
                format!("{} {} {}", expected_name, "12".repeat(32), "fe".repeat(32))
            );
        }
        assert!(!KeyLogLabel::ClientRandom.is_tls13());
    }

    #[test]
    fn keylog_writer_emits_comments_and_multiple_secrets() {
        let mut writer = KeyLogWriter::in_memory();
        writer.write_comment("rtci session\ninjected").unwrap();
        let cr = [0x00; 32];
        let sec_hs = [0xaa; 32];
        let sec_app = [0xbb; 48];
        let master = [0xcc; 48];

        writer
            .write_tls13_secret(KeyLogLabel::ClientHandshakeTrafficSecret, &cr, &sec_hs)
            .unwrap();
        writer
            .write_tls13_secret(KeyLogLabel::ServerTrafficSecret0, &cr, &sec_app)
            .unwrap();
        writer
            .write_tls13_secret(KeyLogLabel::ExporterSecret, &cr, &sec_hs)
            .unwrap();
        writer.write_dtls12_master_secret(&cr, &master).unwrap();

        assert_eq!(writer.entries_written(), 4);
        let text = writer.as_str().to_owned();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0], "# rtci session injected");
        assert!(lines[1].starts_with("CLIENT_HANDSHAKE_TRAFFIC_SECRET "));
        assert!(lines[2].starts_with("SERVER_TRAFFIC_SECRET_0 "));
        assert!(lines[3].starts_with("EXPORTER_SECRET "));
        assert!(lines[4].starts_with("CLIENT_RANDOM "));
        assert!(text.ends_with('\n'));
        assert_eq!(writer.into_string(), text);
    }
}
