//! JSON-RPC message framing over an async byte stream.
//!
//! LSP frames each message like HTTP: a `Content-Length: N\r\n` header, a blank
//! line, then exactly `N` bytes of JSON. This layer only turns bytes into one JSON
//! value and back. Request/response correlation lives in [`client`](super::client).

use std::io;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

/// Write one JSON-RPC message as an LSP frame.
pub async fn write_message<W>(writer: &mut W, message: &Value) -> io::Result<()>
where
    W: AsyncWriteExt + Unpin,
{
    // Content-Length counts bytes, so serialize to bytes before building the header.
    let body =
        serde_json::to_vec(message).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let header = format!("Content-Length: {}\r\n\r\n", body.len());

    writer.write_all(header.as_bytes()).await?;
    writer.write_all(&body).await?;

    // Without the flush the frame can sit in a buffer while the server waits for it.
    writer.flush().await?;
    Ok(())
}

/// Read exactly one JSON-RPC message from an LSP frame.
///
/// Returns `Ok(None)` on end-of-stream at a frame boundary, which callers treat as
/// "the server is gone". A stream that ends inside a frame is an error.
pub async fn read_message<R>(reader: &mut R) -> io::Result<Option<Value>>
where
    R: AsyncBufReadExt + Unpin,
{
    let mut content_length: Option<usize> = None;
    let mut line = String::new();

    loop {
        line.clear();
        let bytes_read = reader.read_line(&mut line).await?;

        if bytes_read == 0 {
            if content_length.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "stream closed in the middle of a message header",
                ));
            }
            return Ok(None);
        }

        let header = line.trim_end();

        if header.is_empty() {
            break;
        }

        // The spec allows other headers (an optional Content-Type); only the
        // length matters for framing.
        if let Some(value) = header.strip_prefix("Content-Length:") {
            let len: usize = value.trim().parse().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid Content-Length value: {:?}", value.trim()),
                )
            })?;
            content_length = Some(len);
        }
    }

    // Without a length we cannot know where the body ends, so we cannot read on.
    let len = content_length.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "frame had no Content-Length header",
        )
    })?;

    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;

    let value =
        serde_json::from_slice(&body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn round_trip_single_message() {
        let msg = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "hello": "world" }
        });

        let mut buffer: Vec<u8> = Vec::new();
        write_message(&mut buffer, &msg).await.unwrap();

        let body = serde_json::to_vec(&msg).unwrap();
        let expected_header = format!("Content-Length: {}\r\n\r\n", body.len());
        assert!(buffer.starts_with(expected_header.as_bytes()));

        let mut cursor = &buffer[..];
        let read_back = read_message(&mut cursor).await.unwrap();
        assert_eq!(read_back, Some(msg));
    }

    /// Reading the first of two back-to-back frames must not consume any of the second.
    #[tokio::test]
    async fn reads_two_framed_messages_in_sequence() {
        let first = json!({ "n": 1 });
        let second = json!({ "n": 2 });

        let mut buffer: Vec<u8> = Vec::new();
        write_message(&mut buffer, &first).await.unwrap();
        write_message(&mut buffer, &second).await.unwrap();

        let mut cursor = &buffer[..];
        assert_eq!(read_message(&mut cursor).await.unwrap(), Some(first));
        assert_eq!(read_message(&mut cursor).await.unwrap(), Some(second));
        assert_eq!(read_message(&mut cursor).await.unwrap(), None);
    }

    #[tokio::test]
    async fn empty_stream_is_clean_eof() {
        let mut cursor = &b""[..];
        assert_eq!(read_message(&mut cursor).await.unwrap(), None);
    }
}
