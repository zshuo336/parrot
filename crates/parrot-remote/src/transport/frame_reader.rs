// SPDX-License-Identifier: AGPL-3.0-only
use super::{Frame, FrameError, RemoteError};
use bytes::{BufMut, BytesMut};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Semaphore;

/// Reads exactly one frame. Keeping the next frame in the transport prevents a
/// per-connection read-ahead buffer from escaping the shared decode allowance.
pub(super) struct FrameReader<R> {
    io: R,
    budget: Arc<Semaphore>,
    pub(super) max_frame_len: u32,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub(super) fn new(io: R, budget: Arc<Semaphore>) -> Self {
        Self {
            io,
            budget,
            max_frame_len: crate::frame::MAX_FRAME_LEN,
        }
    }

    pub(super) async fn next_frame(&mut self) -> Result<Option<Frame>, RemoteError> {
        let full = |_| RemoteError::Transport("node decode byte capacity exhausted".into());
        let mut prefix = [0; 4];
        let mut read = self.io.read(&mut prefix).await.map_err(FrameError::from)?;
        if read == 0 {
            return Ok(None);
        }
        // Idle connections hold no permits. A fragmented prefix owns four
        // bytes before the reader suspends waiting for the remaining bytes.
        let prefix_charge = if read < 4 {
            let permit = self.budget.try_acquire_many(4).map_err(full)?;
            while read < 4 {
                let n = self
                    .io
                    .read(&mut prefix[read..])
                    .await
                    .map_err(FrameError::from)?;
                if n == 0 {
                    return Err(FrameError::Truncated {
                        received: read,
                        expected: None,
                    }
                    .into());
                }
                read += n;
            }
            Some(permit)
        } else {
            None
        };
        let body = Frame::checked_body_len(prefix, self.max_frame_len)?;
        let total = body + 4;
        let needed = if prefix_charge.is_some() { body } else { total };
        let _charge = self.budget.try_acquire_many(needed).map_err(full)?;
        let mut buf = BytesMut::with_capacity(total as usize);
        buf.extend_from_slice(&prefix);
        while buf.len() < total as usize {
            let remaining = total as usize - buf.len();
            let n = self
                .io
                .read_buf(&mut (&mut buf).limit(remaining))
                .await
                .map_err(FrameError::from)?;
            if n == 0 {
                return Err(FrameError::Truncated {
                    received: buf.len(),
                    expected: Some(total as usize),
                }
                .into());
            }
        }
        Ok(Frame::decode_with_limit(&mut buf, self.max_frame_len)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn fragmented_and_pipelined_frames_obey_exact_shared_budget() {
        let mut wire = BytesMut::new();
        Frame::heartbeat().encode(&mut wire).unwrap();
        let size = wire.len();
        let budget = Arc::new(Semaphore::new(size));
        let (mut writer, io) = tokio::io::duplex(4 * size);
        let mut reader = FrameReader::new(io, budget.clone());
        let mut next = Box::pin(reader.next_frame());
        assert!(next.as_mut().now_or_never().is_none());
        assert_eq!(budget.available_permits(), size);
        writer.write_all(&wire[..2]).await.unwrap();
        assert!(next.as_mut().now_or_never().is_none());
        assert_eq!(budget.available_permits(), size - 4);
        let mut other = FrameReader::new(wire.as_ref(), budget.clone());
        assert!(matches!(
            other.next_frame().await,
            Err(RemoteError::Transport(_))
        ));
        assert_eq!(other.io.len(), size - 4);
        writer.write_all(&wire[2..size - 1]).await.unwrap();
        assert!(next.as_mut().now_or_never().is_none());
        assert_eq!(budget.available_permits(), 0);
        writer.write_all(&wire[size - 1..]).await.unwrap();
        writer.write_all(&wire).await.unwrap();
        drop(writer);
        for frame in [
            next.await.unwrap().unwrap(),
            reader.next_frame().await.unwrap().unwrap(),
        ] {
            assert_eq!(frame.header.frame_type, crate::frame::frame_type::HEARTBEAT);
        }
        assert!(reader.next_frame().await.unwrap().is_none());
        assert_eq!(budget.available_permits(), size);
    }

    #[tokio::test]
    async fn eof_cancellation_and_parse_error_release_decode_bytes() {
        let mut wire = BytesMut::new();
        Frame::heartbeat().encode(&mut wire).unwrap();
        let size = wire.len();
        let budget = Arc::new(Semaphore::new(size));
        for end in [1, 4, size - 1] {
            let mut reader = FrameReader::new(&wire[..end], budget.clone());
            let expected = (end >= 4).then_some(size);
            assert!(
                matches!(reader.next_frame().await, Err(RemoteError::Frame(FrameError::Truncated {received, expected: length})) if received == end && length == expected)
            );
            assert_eq!(budget.available_permits(), size);
            let (mut writer, io) = tokio::io::duplex(size);
            writer.write_all(&wire[..end]).await.unwrap();
            let mut reader = FrameReader::new(io, budget.clone());
            let mut next = Box::pin(reader.next_frame());
            assert!(next.as_mut().now_or_never().is_none());
            assert_eq!(
                budget.available_permits(),
                if end < 4 { size - 4 } else { 0 }
            );
            drop(next);
            assert_eq!(budget.available_permits(), size);
        }
        wire[4] = 0;
        let mut reader = FrameReader::new(wire.as_ref(), budget.clone());
        assert!(matches!(
            reader.next_frame().await,
            Err(RemoteError::Frame(FrameError::VersionMismatch { .. }))
        ));
        assert_eq!(budget.available_permits(), size);
    }
}
