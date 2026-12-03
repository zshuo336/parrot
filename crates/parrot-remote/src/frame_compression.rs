// SPDX-License-Identifier: AGPL-3.0-only
use crate::frame::{flags, frame_type, Frame, FrameError, MAX_FRAME_LEN};
use tokio::sync::Semaphore;

impl Frame {
    fn compressible_kind(&self) -> bool {
        matches!(
            self.header.frame_type,
            frame_type::TELL | frame_type::ASK | frame_type::REPLY
        )
    }

    pub(crate) fn compress_payload(&mut self) {
        if !self.compressible_kind()
            || self.payload.len() < 1024
            || self.header.flags & flags::COMPRESSED_ZSTD != 0
        {
            return;
        }
        if let Ok(compressed) = zstd::bulk::compress(&self.payload, 1) {
            if compressed.len() < self.payload.len() {
                self.payload = compressed.into();
                self.header.flags |= flags::COMPRESSED_ZSTD;
            }
        }
    }

    /// Restore the complete original Wire payload before interpreting request
    /// prefixes, batch members or codecs. Both limits apply before allocation.
    pub fn expand_zstd_payload(
        &mut self,
        max_frame: u32,
        max_payload: usize,
    ) -> Result<(), FrameError> {
        self.expand_zstd_with_budget(max_frame, max_payload, None)
    }

    pub(crate) fn expand_zstd_with_budget(
        &mut self,
        max_frame: u32,
        max_payload: usize,
        budget: Option<&Semaphore>,
    ) -> Result<(), FrameError> {
        if self.header.flags & flags::COMPRESSED_ZSTD == 0 {
            return Ok(());
        }
        if !self.compressible_kind()
            || self.header.flags & flags::APP_ENCRYPTED != 0
            || !self.payload.starts_with(&[0x28, 0xb5, 0x2f, 0xfd])
        {
            return Err(FrameError::InvalidCompression);
        }
        let wire = self.validate_size(max_frame)? as usize;
        let overhead = wire - self.payload.len();
        let declared = zstd::zstd_safe::get_frame_content_size(&self.payload)
            .ok()
            .flatten()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or(FrameError::InvalidCompression)?;
        if declared > max_payload.min(max_frame.min(MAX_FRAME_LEN) as usize - overhead)
            || zstd::zstd_safe::find_frame_compressed_size(&self.payload) != Ok(self.payload.len())
        {
            return Err(FrameError::InvalidCompression);
        }
        let _charge = budget
            .map(|b| b.try_acquire_many((wire + 4 + declared) as u32))
            .transpose()
            .map_err(|_| FrameError::InvalidCompression)?;
        let decoded = zstd::bulk::decompress(&self.payload, declared)
            .map_err(|_| FrameError::InvalidCompression)?;
        if decoded.len() != declared {
            return Err(FrameError::InvalidCompression);
        }
        self.payload = decoded.into();
        self.header.flags &= !flags::COMPRESSED_ZSTD;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expansion_respects_frame_payload_and_shared_decode_budgets() {
        let mut frame = Frame::tell("/x", "bin:key", vec![42; 8192].into());
        let limit = frame.validate_size(MAX_FRAME_LEN).unwrap();
        frame.compress_payload();
        assert_ne!(frame.header.flags & flags::COMPRESSED_ZSTD, 0);
        assert!(frame.expand_zstd_payload(limit - 1, usize::MAX).is_err());
        assert!(frame.expand_zstd_payload(limit, 8191).is_err());
        let needed = frame.validate_size(limit).unwrap() as usize + 4 + 8192;
        let budget = Semaphore::new(needed);
        let occupied = budget.try_acquire().unwrap();
        assert!(frame
            .expand_zstd_with_budget(limit, 8192, Some(&budget))
            .is_err());
        drop(occupied);
        frame
            .expand_zstd_with_budget(limit, 8192, Some(&budget))
            .unwrap();
        assert_eq!(budget.available_permits(), needed);
        assert_eq!(frame.payload.as_ref(), vec![42; 8192]);
        assert_eq!(frame.header.flags, 0);
    }

    #[test]
    fn malformed_trailing_and_control_payloads_are_rejected_without_mutation() {
        let mut original = Frame::tell("/x", "bin:key", vec![1; 2048].into());
        original.compress_payload();
        for bytes in [
            original.payload[..5].to_vec(),
            [original.payload.as_ref(), &[0]].concat(),
            [original.payload.as_ref(), original.payload.as_ref()].concat(),
        ] {
            let mut frame = original.clone();
            frame.payload = bytes.clone().into();
            assert!(frame.expand_zstd_payload(MAX_FRAME_LEN, 2048).is_err());
            assert_eq!(frame.payload.as_ref(), bytes);
            assert_ne!(frame.header.flags & flags::COMPRESSED_ZSTD, 0);
        }
        original.header.frame_type = frame_type::HEARTBEAT;
        assert!(original.expand_zstd_payload(MAX_FRAME_LEN, 2048).is_err());
    }
}
