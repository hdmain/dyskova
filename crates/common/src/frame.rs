//! Length prefixed frames.

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::io::{Error, ErrorKind, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Upper bound for a message frame. A manifest entry takes 33 bytes, so this
/// covers files of several terabytes.
pub const MAX_FRAME: usize = 64 * 1024 * 1024;

pub async fn write_msg<W, T>(w: &mut W, msg: &T) -> Result<()>
where
    W: AsyncWrite + Unpin + ?Sized,
    T: Serialize,
{
    let mut buf = vec![0u8; 4];
    buf = postcard::to_extend(msg, buf).map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
    let len = buf.len() - 4;
    if len > MAX_FRAME {
        return Err(Error::new(ErrorKind::InvalidData, "message too large"));
    }
    buf[..4].copy_from_slice(&(len as u32).to_le_bytes());
    w.write_all(&buf).await?;
    w.flush().await
}

/// Reads one message. Returns `None` when the peer closed the stream cleanly.
pub async fn read_msg_opt<R, T>(r: &mut R, max: usize) -> Result<Option<T>>
where
    R: AsyncRead + Unpin + ?Sized,
    T: DeserializeOwned,
{
    let mut head = [0u8; 4];
    if r.read(&mut head[..1]).await? == 0 {
        return Ok(None);
    }
    r.read_exact(&mut head[1..]).await?;
    let len = u32::from_le_bytes(head) as usize;
    if len > max {
        return Err(Error::new(ErrorKind::InvalidData, "message too large"));
    }
    // Grow with the data that really arrives instead of trusting the header.
    let mut buf = Vec::with_capacity(len.min(64 * 1024));
    r.take(len as u64).read_to_end(&mut buf).await?;
    if buf.len() != len {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    postcard::from_bytes(&buf).map(Some).map_err(|e| Error::new(ErrorKind::InvalidData, e))
}

pub async fn read_msg<R, T>(r: &mut R) -> Result<T>
where
    R: AsyncRead + Unpin + ?Sized,
    T: DeserializeOwned,
{
    read_msg_opt(r, MAX_FRAME).await?.ok_or_else(|| ErrorKind::UnexpectedEof.into())
}

pub async fn write_data<W: AsyncWrite + Unpin + ?Sized>(w: &mut W, data: &[u8]) -> Result<()> {
    w.write_all(&(data.len() as u32).to_le_bytes()).await?;
    w.write_all(data).await
}

/// Reads one data frame of at most `max` bytes and appends it to `out`.
pub async fn read_data<R>(r: &mut R, out: &mut Vec<u8>, max: usize) -> Result<usize>
where
    R: AsyncRead + Unpin + ?Sized,
{
    let len = r.read_u32_le().await? as usize;
    if len == 0 || len > max {
        return Err(Error::new(ErrorKind::InvalidData, "invalid data frame"));
    }
    let start = out.len();
    out.resize(start + len, 0);
    if let Err(e) = r.read_exact(&mut out[start..]).await {
        out.truncate(start);
        return Err(e);
    }
    Ok(len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::Request;

    #[tokio::test]
    async fn messages_and_data_roundtrip() {
        let (mut a, mut b) = tokio::io::duplex(64);
        let writer = tokio::spawn(async move {
            write_msg(&mut a, &Request::ListDisks).await.unwrap();
            write_data(&mut a, &[7u8; 1000]).await.unwrap();
        });
        assert!(matches!(read_msg(&mut b).await.unwrap(), Request::ListDisks));
        let mut out = vec![1];
        assert_eq!(read_data(&mut b, &mut out, 1000).await.unwrap(), 1000);
        assert_eq!(out.len(), 1001);
        writer.await.unwrap();
        assert!(read_msg_opt::<_, Request>(&mut b, 10).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn oversized_and_garbage_frames_are_refused() {
        let huge = u32::MAX.to_le_bytes();
        assert!(read_msg::<_, Request>(&mut &huge[..]).await.is_err());
        let garbage = [3, 0, 0, 0, 255, 255, 255];
        assert!(read_msg::<_, Request>(&mut &garbage[..]).await.is_err());
        assert!(read_data(&mut &huge[..], &mut Vec::new(), 10).await.is_err());
    }
}
