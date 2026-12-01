//! Line framing: u32 big-endian length prefix + UTF-8 bytes.

use anyhow::{Context, bail};
use tokio::io::{AsyncRead, AsyncReadExt};

/// Largest payload accepted in one frame (1 MiB).
pub const MAX_FRAME: usize = 1_048_576;

/// Encodes one text message as a frame.
pub fn encode(text: &str) -> anyhow::Result<Vec<u8>> {
    let len = text.len();
    if len > MAX_FRAME {
        bail!("message too large: {len} bytes (max {MAX_FRAME})");
    }
    let mut out = Vec::with_capacity(4 + len);
    out.extend_from_slice(&(len as u32).to_be_bytes());
    out.extend_from_slice(text.as_bytes());
    Ok(out)
}

/// Reads one frame. Returns `Ok(None)` on a clean end of stream before a new frame.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> anyhow::Result<Option<String>> {
    let mut header = [0u8; 4];
    let mut filled = 0;
    while filled < header.len() {
        let n = r.read(&mut header[filled..]).await?;
        if n == 0 {
            if filled == 0 {
                return Ok(None);
            }
            bail!("stream ended inside a frame header");
        }
        filled += n;
    }
    let len = u32::from_be_bytes(header) as usize;
    if len > MAX_FRAME {
        bail!("frame too large: {len} bytes (max {MAX_FRAME})");
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)
        .await
        .context("stream ended inside a frame body")?;
    String::from_utf8(body)
        .map(Some)
        .context("frame is not valid UTF-8")
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn decode_all(bytes: &[u8]) -> anyhow::Result<Vec<String>> {
        let mut r = bytes;
        let mut out = Vec::new();
        while let Some(line) = read_frame(&mut r).await? {
            out.push(line);
        }
        Ok(out)
    }

    #[tokio::test]
    async fn roundtrip_ascii_unicode_empty() {
        let mut bytes = Vec::new();
        for t in ["hello", "wörld 🌍", ""] {
            bytes.extend(encode(t).unwrap());
        }
        assert_eq!(decode_all(&bytes).await.unwrap(), ["hello", "wörld 🌍", ""]);
    }

    #[test]
    fn encode_rejects_oversize() {
        assert!(encode(&"a".repeat(MAX_FRAME + 1)).is_err());
        assert!(encode(&"a".repeat(MAX_FRAME)).is_ok());
    }

    #[tokio::test]
    async fn read_rejects_oversize_header() {
        let bytes = ((MAX_FRAME as u32) + 1).to_be_bytes();
        let err = decode_all(&bytes).await.unwrap_err();
        assert!(err.to_string().contains("too large"));
    }

    #[tokio::test]
    async fn read_errors_on_truncated_body() {
        let mut bytes = encode("hello").unwrap();
        bytes.truncate(6);
        assert!(decode_all(&bytes).await.is_err());
    }

    #[tokio::test]
    async fn read_errors_on_truncated_header() {
        assert!(decode_all(&[0, 0]).await.is_err());
    }

    #[tokio::test]
    async fn read_errors_on_invalid_utf8() {
        let bytes = [0, 0, 0, 2, 0xff, 0xfe];
        assert!(decode_all(&bytes).await.is_err());
    }

    #[tokio::test]
    async fn clean_eof_is_none() {
        assert!(decode_all(&[]).await.unwrap().is_empty());
    }
}
