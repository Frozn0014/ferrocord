//! Discord gateway `zlib-stream` transport codec.
//!
//! The gateway can send a single, continuous zlib stream whose per-message
//! boundaries are a zlib sync-flush suffix (`00 00 ff ff`). The context carries
//! across messages, so one [`ZlibInflater`] / [`ZlibDeflater`] lives for the
//! whole connection. We inflate what Discord sends, then re-deflate before
//! passing it to the client (our deflate stream is what the client inflates, so
//! it only needs to stay internally consistent, not match Discord's bytes).

use anyhow::{Result, bail};
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use zstd::stream::raw::{Decoder, Encoder, InBuffer, Operation, OutBuffer};

/// The zlib sync-flush marker that ends every gateway message.
const SYNC_SUFFIX: [u8; 4] = [0x00, 0x00, 0xff, 0xff];

/// Most compressed bytes held while waiting for a sync flush. Frames that never
/// end in one (e.g. per-message `compress: true` zlib) would otherwise pile up
/// forever while the client receives nothing.
const MAX_PENDING: usize = 64 * 1024 * 1024;

/// Inflates Discord's `zlib-stream` transport, one connection's worth.
pub struct ZlibInflater {
    inner: Decompress,
    /// Accumulates frames until one completes a message (ends at a sync flush).
    buf: Vec<u8>,
}

impl Default for ZlibInflater {
    fn default() -> Self {
        Self::new()
    }
}

impl ZlibInflater {
    pub fn new() -> Self {
        Self {
            inner: Decompress::new(true),
            buf: Vec::new(),
        }
    }

    /// Push one WebSocket binary frame. Returns the inflated message once a
    /// frame completes a sync-flush boundary, or `None` while more is expected.
    ///
    /// shortcut: a message is assumed to be one frame ending in `00 00 ff ff`
    /// (how Discord sends them); revisit if a message ever splits across frames
    /// with an interior sync marker.
    pub fn push(&mut self, frame: &[u8]) -> Result<Option<Vec<u8>>> {
        self.buf.extend_from_slice(frame);
        let n = self.buf.len();
        if n > MAX_PENDING {
            bail!("zlib-stream: {n} bytes without a sync flush; not a zlib-stream transport?");
        }
        if n < 4 || self.buf[n - 4..] != SYNC_SUFFIX {
            return Ok(None);
        }
        let input = std::mem::take(&mut self.buf);
        let mut out = Vec::with_capacity(input.len() * 4);
        let mut offset = 0;
        loop {
            let consumed_before = self.inner.total_in();
            if out.len() == out.capacity() {
                out.reserve(input.len() * 2 + 1);
            }
            let status =
                self.inner
                    .decompress_vec(&input[offset..], &mut out, FlushDecompress::Sync)?;
            offset += (self.inner.total_in() - consumed_before) as usize;
            match status {
                // Output buffer full with input left: grow and continue.
                Status::Ok if out.len() == out.capacity() => continue,
                _ => break,
            }
        }
        Ok(Some(out))
    }
}

/// Deflates messages into a `zlib-stream` for the client, one connection's worth.
pub struct ZlibDeflater {
    inner: Compress,
}

impl Default for ZlibDeflater {
    fn default() -> Self {
        Self::new()
    }
}

impl ZlibDeflater {
    pub fn new() -> Self {
        Self {
            inner: Compress::new(Compression::default(), true),
        }
    }

    /// Deflate one message, sync-flushed so it ends on a `00 00 ff ff` boundary
    /// the client can read immediately.
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(data.len() / 2 + 64);
        let mut offset = 0;
        loop {
            let consumed_before = self.inner.total_in();
            if out.len() == out.capacity() {
                out.reserve(data.len() + 64);
            }
            let status = self
                .inner
                .compress_vec(&data[offset..], &mut out, FlushCompress::Sync)?;
            offset += (self.inner.total_in() - consumed_before) as usize;
            match status {
                Status::Ok if out.len() == out.capacity() => continue,
                _ => break,
            }
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// zstd-stream (the Phoenix client's gateway transport)
// ---------------------------------------------------------------------------

/// Scratch output size per decompress/compress step.
const ZSTD_CHUNK: usize = 16 * 1024;

/// Run one zstd streaming op over `data`: feed all input, then flush the block
/// boundary (for the encoder this emits the per-message `ZSTD_e_flush` Discord
/// uses; for the decoder it just drains the buffer). Context carries across
/// calls, so one op lives for the whole connection.
fn pump<O: Operation>(op: &mut O, data: &[u8]) -> Result<Vec<u8>> {
    let mut input = InBuffer::around(data);
    let mut out = Vec::with_capacity(data.len() * 2 + 64);
    let mut scratch = [0u8; ZSTD_CHUNK];

    loop {
        let n = {
            let mut ob = OutBuffer::around(&mut scratch[..]);
            op.run(&mut input, &mut ob)?;
            ob.pos()
        };
        out.extend_from_slice(&scratch[..n]);
        if input.pos == data.len() && n < ZSTD_CHUNK {
            break;
        }
    }
    loop {
        let (remaining, n) = {
            let mut ob = OutBuffer::around(&mut scratch[..]);
            let remaining = op.flush(&mut ob)?;
            (remaining, ob.pos())
        };
        out.extend_from_slice(&scratch[..n]);
        if remaining == 0 && n < ZSTD_CHUNK {
            break;
        }
    }
    Ok(out)
}

/// Inflates Discord's `zstd-stream` transport, one connection's worth.
pub struct ZstdInflater {
    inner: Decoder<'static>,
}

impl ZstdInflater {
    pub fn new() -> Result<Self> {
        Ok(Self {
            inner: Decoder::new()?,
        })
    }

    /// Decompress one WebSocket binary frame into its message. Returns `None`
    /// if nothing came out (a partial frame).
    ///
    /// shortcut: a message is assumed to be one frame ending at a zstd flush
    /// (how Discord sends them); revisit if a message ever splits across frames.
    pub fn push(&mut self, frame: &[u8]) -> Result<Option<Vec<u8>>> {
        let out = pump(&mut self.inner, frame)?;
        Ok((!out.is_empty()).then_some(out))
    }
}

/// Deflates messages into a `zstd-stream` for the client, one connection's worth.
pub struct ZstdDeflater {
    inner: Encoder<'static>,
}

impl ZstdDeflater {
    pub fn new() -> Result<Self> {
        // Level 0 = zstd's default; the client decompresses any valid stream, so
        // the level only trades ratio for CPU.
        Ok(Self {
            inner: Encoder::new(0)?,
        })
    }

    /// Compress one message, flushed so it ends on a block boundary the client
    /// can decompress immediately.
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        pump(&mut self.inner, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zstd_stream_round_trips_across_messages() {
        // Like the zlib test: the context must carry across messages, so a fresh
        // inflater reads what a fresh deflater produced, message after message.
        let mut deflater = ZstdDeflater::new().unwrap();
        let mut inflater = ZstdInflater::new().unwrap();

        for msg in [
            br#"{"op":10,"d":{"heartbeat_interval":41250}}"#.as_slice(),
            br#"{"op":0,"t":"READY","s":1,"d":{"v":9}}"#.as_slice(),
            br#"{"op":0,"t":"MESSAGE_CREATE","s":2,"d":{"content":"hello there"}}"#.as_slice(),
        ] {
            let framed = deflater.push(msg).unwrap();
            let got = inflater.push(&framed).unwrap().expect("one whole message");
            assert_eq!(got, msg);
        }
    }

    #[test]
    fn zlib_stream_round_trips_across_messages() {
        // The whole point of the stream form: the context must carry across
        // messages, so a fresh inflater reads what a fresh deflater produced,
        // message after message.
        let mut deflater = ZlibDeflater::new();
        let mut inflater = ZlibInflater::new();

        for msg in [
            br#"{"op":10,"d":{"heartbeat_interval":41250}}"#.as_slice(),
            br#"{"op":0,"t":"READY","s":1,"d":{"v":9}}"#.as_slice(),
            br#"{"op":0,"t":"MESSAGE_CREATE","s":2,"d":{"content":"hello there"}}"#.as_slice(),
        ] {
            let framed = deflater.push(msg).unwrap();
            assert_eq!(framed[framed.len() - 4..], SYNC_SUFFIX, "sync-flushed");
            let got = inflater.push(&framed).unwrap().expect("one whole message");
            assert_eq!(got, msg);
        }
    }

    #[test]
    fn inflater_gives_up_without_a_sync_boundary() {
        let mut inflater = ZlibInflater::new();
        let chunk = vec![1u8; MAX_PENDING / 2];
        assert!(inflater.push(&chunk).unwrap().is_none());
        assert!(inflater.push(&chunk).unwrap().is_none());
        assert!(inflater.push(&[1]).is_err());
    }

    #[test]
    fn inflater_waits_for_the_sync_boundary() {
        let mut deflater = ZlibDeflater::new();
        let mut inflater = ZlibInflater::new();
        let framed = deflater.push(br#"{"op":11}"#).unwrap();
        // Split the frame: the first half completes no boundary.
        let (head, tail) = framed.split_at(framed.len() - 2);
        assert!(inflater.push(head).unwrap().is_none());
        assert_eq!(inflater.push(tail).unwrap().unwrap(), br#"{"op":11}"#);
    }
}
