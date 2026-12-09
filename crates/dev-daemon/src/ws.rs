//! Reading WebSocket messages, for both ends: the remote control listener
//! (see [`crate::remote`]) and the links to peer daemons (see [`crate::peers`]).

use std::io;
use std::time::Duration;

use dev_socket::ws::{
    MAX_MESSAGE, OP_BINARY, OP_CLOSE, OP_CONTINUATION, OP_PING, OP_PONG, OP_TEXT, apply_mask,
};
use tokio::io::{AsyncRead, AsyncReadExt};

/// Which end reads: a server only takes masked frames (RFC 6455 §5.1).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum End {
    Server,
    Client,
}

/// The next text message, fragments joined. A ping is answered and a close
/// acknowledged through `reply`, which is given the opcode and payload of the
/// frame to send back. `None` once the other end closed.
///
/// An end that sends nothing for `idle`, not even the pong it owes each ping,
/// is gone: a phone that left the network closes nothing.
///
/// Not cancel safe: a caller that drops it mid-message must drop the
/// connection too.
pub async fn read_text<R: AsyncRead + Unpin>(
    reader: &mut R,
    end: End,
    idle: Duration,
    mut reply: impl FnMut(u8, &[u8]),
) -> io::Result<Option<String>> {
    let mut assembled = Vec::new();
    let mut fragmenting = false;

    loop {
        let mut hdr = [0u8; 2];
        match tokio::time::timeout(idle, reader.read_exact(&mut hdr)).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) if e.kind() == io::ErrorKind::UnexpectedEof && !fragmenting => {
                return Ok(None);
            }
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the other end went silent",
                ));
            }
        }
        let fin = (hdr[0] & 0x80) != 0;
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        if end == End::Server && !masked {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unmasked client WebSocket frame",
            ));
        }
        let len_code = (hdr[1] & 0x7F) as usize;
        let len = match len_code {
            0..=125 => len_code,
            126 => {
                let mut b = [0u8; 2];
                reader.read_exact(&mut b).await?;
                u16::from_be_bytes(b) as usize
            }
            _ => {
                let mut b = [0u8; 8];
                reader.read_exact(&mut b).await?;
                usize::try_from(u64::from_be_bytes(b))
                    .map_err(|_| io::Error::other("WebSocket frame too large"))?
            }
        };
        if len > MAX_MESSAGE || assembled.len().saturating_add(len) > MAX_MESSAGE {
            return Err(io::Error::other("WebSocket message exceeds 64 MiB limit"));
        }
        let mask = if masked {
            let mut mask = [0u8; 4];
            reader.read_exact(&mut mask).await?;
            Some(mask)
        } else {
            None
        };
        let mut payload = vec![0u8; len];
        reader.read_exact(&mut payload).await?;
        if let Some(mask) = mask {
            apply_mask(&mut payload, mask);
        }

        match opcode {
            OP_PING => reply(OP_PONG, &payload),
            OP_PONG => {}
            OP_CLOSE => {
                reply(OP_CLOSE, b"");
                return Ok(None);
            }
            OP_TEXT | OP_BINARY if !fragmenting => {
                if fin {
                    return text(payload);
                }
                fragmenting = true;
                assembled = payload;
            }
            OP_CONTINUATION if fragmenting => {
                assembled.extend_from_slice(&payload);
                if fin {
                    return text(assembled);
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

fn text(bytes: Vec<u8>) -> io::Result<Option<String>> {
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}
