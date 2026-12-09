//! Minimal RFC 6455 WebSocket framing, handshake accept key (SHA-1 + Base64),
//! URL parsing, and a synchronous client stream for `dev-cli`.
//!
//! Kept dependency-free (`std` only) so both `dev-cli` (blocking TCP) and
//! `dev-daemon` (async Tokio TCP) share one audited implementation.

use std::fs::{OpenOptions, Permissions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// Maximum WebSocket frame or message size (64 MiB, matching `dev-daemon`'s wire cap).
pub const MAX_MESSAGE: usize = 64 << 20;

pub const OP_CONTINUATION: u8 = 0x0;
pub const OP_TEXT: u8 = 0x1;
pub const OP_BINARY: u8 = 0x2;
pub const OP_CLOSE: u8 = 0x8;
pub const OP_PING: u8 = 0x9;
pub const OP_PONG: u8 = 0xA;

const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Computes RFC 3174 SHA-1 of `data`. Used solely for RFC 6455 `Sec-WebSocket-Accept`.
pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64) * 8;
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

/// Standard RFC 4648 Base64 encoding with `=` padding.
pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// URL-safe Base64 without padding (for compact 256-bit bearer tokens).
pub fn base64url_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        }
    }
    out
}

/// Computes RFC 6455 `Sec-WebSocket-Accept` for `key`.
pub fn accept_key(key: &str) -> String {
    let mut input = Vec::with_capacity(key.trim().len() + WS_GUID.len());
    input.extend_from_slice(key.trim().as_bytes());
    input.extend_from_slice(WS_GUID);
    base64_encode(&sha1(&input))
}

/// Constant-time byte slice equality check.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Applies a 4-byte WebSocket XOR mask in place.
pub fn apply_mask(payload: &mut [u8], mask: [u8; 4]) {
    let mask_u32 = u32::from_ne_bytes(mask);
    let (chunks, remainder) = payload.as_chunks_mut::<4>();
    for chunk in chunks {
        let word = u32::from_ne_bytes(*chunk) ^ mask_u32;
        *chunk = word.to_ne_bytes();
    }
    for (i, byte) in remainder.iter_mut().enumerate() {
        *byte ^= mask[i];
    }
}

/// Encodes a single unfragmented WebSocket frame (`FIN = 1`).
/// Server-to-client frames pass `mask: None`; client-to-server pass `Some(mask)`.
pub fn encode_frame(opcode: u8, payload: &[u8], mask: Option<[u8; 4]>) -> Vec<u8> {
    let mut header = Vec::with_capacity(14 + payload.len());
    header.push(0x80 | (opcode & 0x0F));
    let mask_bit = if mask.is_some() { 0x80 } else { 0x00 };
    match payload.len() {
        len @ 0..=125 => header.push(mask_bit | (len as u8)),
        len @ 126..=65535 => {
            header.push(mask_bit | 126);
            header.extend_from_slice(&(len as u16).to_be_bytes());
        }
        len => {
            header.push(mask_bit | 127);
            header.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    if let Some(m) = mask {
        header.extend_from_slice(&m);
        let start = header.len();
        header.extend_from_slice(payload);
        apply_mask(&mut header[start..], m);
    } else {
        header.extend_from_slice(payload);
    }
    header
}

/// Fills `buf` from OS CSPRNG (`/dev/urandom` on Unix).
pub fn fill_random(buf: &mut [u8]) -> io::Result<()> {
    let mut file = std::fs::File::open("/dev/urandom")?;
    file.read_exact(buf)
}

/// A fresh 256-bit bearer token.
pub fn new_token() -> io::Result<String> {
    let mut raw = [0u8; 32];
    fill_random(&mut raw)?;
    Ok(base64url_encode(&raw))
}

/// Writes a [`new_token`] to `path`, readable by its owner only, and returns it.
pub fn write_new_token(path: &Path) -> io::Result<String> {
    let token = new_token()?;
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // `mode` only applies to a file this call creates.
    file.set_permissions(Permissions::from_mode(0o600))?;
    file.write_all(format!("{token}\n").as_bytes())?;
    Ok(token)
}

/// Parsed remote WebSocket endpoint (`ws://host:port/ws` + optional token).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteUrl {
    pub host_port: String,
    pub host_header: String,
    pub path: String,
    pub token: Option<String>,
}

impl RemoteUrl {
    /// Parses `ws://host:port[/path][?token=...][#t=...]` or `http://...` or `host:port`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("remote URL is empty".into());
        }
        let rest = trimmed
            .strip_prefix("ws://")
            .or_else(|| trimmed.strip_prefix("http://"))
            .unwrap_or(trimmed);
        if rest.starts_with("wss://")
            || trimmed.starts_with("wss://")
            || trimmed.starts_with("https://")
        {
            return Err("TLS URLs (wss:///https://) are not supported directly; use WireGuard ws://host:port".into());
        }
        let (before_hash, hash) = match rest.split_once('#') {
            Some((a, b)) => (a, Some(b)),
            None => (rest, None),
        };
        let (authority_and_path, query) = match before_hash.split_once('?') {
            Some((a, b)) => (a, Some(b)),
            None => (before_hash, None),
        };
        let (authority, path) = match authority_and_path.split_once('/') {
            Some((a, p)) => {
                let p = p.trim_end_matches('/');
                let ws_path = if p.is_empty() {
                    "/ws".to_owned()
                } else if p == "ws" || p.ends_with("/ws") {
                    format!("/{p}")
                } else {
                    format!("/{p}/ws")
                };
                (a, ws_path)
            }
            None => (authority_and_path, "/ws".to_owned()),
        };
        if authority.is_empty() {
            return Err("remote URL has no host".into());
        }
        let has_port = if authority.starts_with('[') {
            authority.contains("]:")
        } else {
            authority.contains(':')
        };
        let host_port = if has_port {
            authority.to_owned()
        } else {
            format!("{authority}:7420")
        };
        let token = hash
            .and_then(extract_token_param)
            .or_else(|| query.and_then(extract_token_param));
        Ok(Self {
            host_header: host_port.clone(),
            host_port,
            path,
            token,
        })
    }
}

fn extract_token_param(params: &str) -> Option<String> {
    for part in params.split('&') {
        if let Some((k, v)) = part.split_once('=')
            && (k == "t" || k == "token")
            && !v.is_empty()
        {
            return Some(v.to_owned());
        }
    }
    None
}

/// Blocking WebSocket client over `TcpStream` for `dev-cli`.
pub struct SyncWsClient {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
}

impl SyncWsClient {
    pub fn connect(url: &RemoteUrl, token: Option<&str>) -> io::Result<Self> {
        let stream = TcpStream::connect(&url.host_port)?;
        let writer = stream.try_clone()?;
        let mut reader = BufReader::new(stream);

        let mut key_bytes = [0u8; 16];
        fill_random(&mut key_bytes)?;
        let key = base64_encode(&key_bytes);
        let expected_accept = accept_key(&key);

        let mut req = format!(
            "GET {} HTTP/1.1\r\n\
             Host: {}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {}\r\n\
             Sec-WebSocket-Version: 13\r\n",
            url.path, url.host_header, key
        );
        if let Some(tok) = token.or(url.token.as_deref()) {
            req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
        }
        req.push_str("\r\n");
        (&writer).write_all(req.as_bytes())?;
        (&writer).flush()?;

        let mut status_line = String::new();
        if reader.read_line(&mut status_line)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "remote closed connection during handshake",
            ));
        }
        if !status_line.starts_with("HTTP/1.1 101") {
            let trimmed = status_line.trim();
            if trimmed.contains("401") || trimmed.contains("403") {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "remote rejected authentication ({trimmed}); set DEV_REMOTE_TOKEN or include #t=<token>"
                    ),
                ));
            }
            return Err(io::Error::other(format!(
                "unexpected WebSocket handshake response: {trimmed}"
            )));
        }

        let mut got_accept = None;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF in handshake headers",
                ));
            }
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, val)) = trimmed.split_once(':')
                && name.trim().eq_ignore_ascii_case("sec-websocket-accept")
            {
                got_accept = Some(val.trim().to_owned());
            }
        }
        if got_accept.as_deref() != Some(expected_accept.as_str()) {
            return Err(io::Error::other("invalid Sec-WebSocket-Accept from server"));
        }
        Ok(Self { reader, writer })
    }

    pub fn try_clone_writer(&self) -> io::Result<SyncWsWriter> {
        Ok(SyncWsWriter {
            writer: self.writer.try_clone()?,
        })
    }

    pub fn send_text(&mut self, text: &str) -> io::Result<()> {
        let mut mask = [0u8; 4];
        fill_random(&mut mask)?;
        let frame = encode_frame(OP_TEXT, text.as_bytes(), Some(mask));
        self.writer.write_all(&frame)?;
        self.writer.flush()
    }

    /// Reads the next text message, answering `Ping` frames automatically.
    /// Returns `Ok(None)` on clean `Close` or EOF before a frame.
    pub fn read_text(&mut self) -> io::Result<Option<String>> {
        let mut message = Vec::new();
        let mut fragmenting = false;
        loop {
            let mut hdr = [0u8; 2];
            match self.reader.read_exact(&mut hdr) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && !fragmenting => {
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0F;
            let masked = (hdr[1] & 0x80) != 0;
            let len_code = (hdr[1] & 0x7F) as usize;
            let len = match len_code {
                0..=125 => len_code,
                126 => {
                    let mut b = [0u8; 2];
                    self.reader.read_exact(&mut b)?;
                    u16::from_be_bytes(b) as usize
                }
                _ => {
                    let mut b = [0u8; 8];
                    self.reader.read_exact(&mut b)?;
                    let v = u64::from_be_bytes(b);
                    usize::try_from(v).map_err(|_| io::Error::other("WebSocket frame too large"))?
                }
            };
            if len > MAX_MESSAGE || message.len().saturating_add(len) > MAX_MESSAGE {
                return Err(io::Error::other("WebSocket message exceeds 64 MiB limit"));
            }
            let mask = if masked {
                let mut m = [0u8; 4];
                self.reader.read_exact(&mut m)?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; len];
            self.reader.read_exact(&mut payload)?;
            if let Some(m) = mask {
                apply_mask(&mut payload, m);
            }
            match opcode {
                OP_PING => {
                    let mut out_mask = [0u8; 4];
                    fill_random(&mut out_mask)?;
                    let pong = encode_frame(OP_PONG, &payload, Some(out_mask));
                    let _ = self.writer.write_all(&pong);
                    let _ = self.writer.flush();
                }
                OP_PONG => {}
                OP_CLOSE => return Ok(None),
                OP_TEXT | OP_BINARY if !fragmenting => {
                    if fin {
                        return String::from_utf8(payload)
                            .map(Some)
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
                    }
                    fragmenting = true;
                    message.extend_from_slice(&payload);
                }
                OP_CONTINUATION if fragmenting => {
                    message.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(message)
                            .map(Some)
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
                    }
                }
                _ => {
                    return Err(io::Error::other(format!(
                        "unexpected WebSocket opcode {opcode}"
                    )));
                }
            }
        }
    }
}

pub struct SyncWsWriter {
    writer: TcpStream,
}

impl SyncWsWriter {
    pub fn send_text(&mut self, text: &str) -> io::Result<()> {
        let mut mask = [0u8; 4];
        fill_random(&mut mask)?;
        let frame = encode_frame(OP_TEXT, text.as_bytes(), Some(mask));
        self.writer.write_all(&frame)?;
        self.writer.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6455_accept_key_matches_spec_vector() {
        // RFC 6455 Section 1.3 example:
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn sha1_handles_multi_block_inputs() {
        // Standard NIST test vector: "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
        let digest = sha1(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq");
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "84983e441c3bd26ebaae4aa1f95129e5e54670f1");
    }

    #[test]
    fn mask_roundtrips_unaligned_and_large_slices() {
        let original: Vec<u8> = (0..1029).map(|i| (i * 37 % 251) as u8).collect();
        let mut buf = original.clone();
        let mask = [0x12, 0x34, 0x56, 0x78];
        apply_mask(&mut buf[1..], mask);
        assert_ne!(&buf[1..], &original[1..]);
        apply_mask(&mut buf[1..], mask);
        assert_eq!(buf, original);
    }

    #[test]
    fn remote_url_parses_variants() {
        let u = RemoteUrl::parse("http://10.8.0.1:7420/#t=abc123").unwrap();
        assert_eq!(u.host_port, "10.8.0.1:7420");
        assert_eq!(u.path, "/ws");
        assert_eq!(u.token.as_deref(), Some("abc123"));

        let u2 = RemoteUrl::parse("10.8.0.1").unwrap();
        assert_eq!(u2.host_port, "10.8.0.1:7420");
        assert_eq!(u2.path, "/ws");
        assert_eq!(u2.token, None);
    }
}
