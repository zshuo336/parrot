// SPDX-License-Identifier: AGPL-3.0-only
//! Offline compression of individual receipt frames. The original byte string
//! remains the input to the journal's existing domain decoder and limits.
use super::path_journal::Compaction;
use crate::durable::{Wal, WalRecord};
use flate2::{write::ZlibEncoder, Compression, Decompress, FlushDecompress, Status};
use std::io::Write;

const PACKED: &str = "parrot:receipt-zlib#v1";

#[derive(Clone, Copy)]
pub(super) struct Format {
    pub key: &'static str,
    pub path: &'static str,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Usage {
    count: usize,
    bytes: usize,
}
impl Usage {
    pub fn check(
        self,
        limits: crate::durable::WalLimits,
        frame: &WalRecord,
        key: &str,
        len: usize,
    ) -> Result<(), String> {
        limits
            .reserve_receipt_fact(self.count, self.bytes, frame, key, len)
            .map(|_| ())
    }
    pub fn next_sequence(self) -> u64 {
        self.count as u64 + 1
    }
    pub fn reserve(
        self,
        wal: &Wal,
        frame: &WalRecord,
        key: &str,
        len: usize,
    ) -> Result<Self, String> {
        let bytes = wal.reserve_receipt_fact(self.count, self.bytes, frame, key, len)?;
        Ok(Self {
            count: self.count + 1,
            bytes,
        })
    }
}

impl Format {
    #[cfg(test)]
    pub fn replay(
        self,
        wal: &Wal,
        node: &str,
        mut apply: impl FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<Usage, String> {
        self.replay_frames(wal, node, |_, bytes, _| apply(bytes))
    }
    pub fn replay_frames(
        self,
        wal: &Wal,
        node: &str,
        mut apply: impl FnMut(&WalRecord, &[u8], Usage) -> Result<(), String>,
    ) -> Result<Usage, String> {
        let mut usage = Usage::default();
        wal.visit_receipt_frames(|r| {
            let previous = usage;
            if r.path != self.path
                || r.endpoint != node
                || r.sender != node
                || r.seq != usage.next_sequence()
            {
                return Err("invalid mirror receipt identity or sequence".into());
            }
            if r.type_key == self.key {
                usage = usage.reserve(wal, &r, self.key, r.payload.len())?;
                return apply(&r, &r.payload, previous);
            }
            if r.type_key != PACKED {
                return Err("invalid mirror receipt type".into());
            }
            let (size, input) = r
                .payload
                .split_first_chunk::<4>()
                .ok_or("missing receipt length")?;
            let len = u32::from_le_bytes(*size) as usize;
            usage = usage.reserve(wal, &r, self.key, len)?;
            let mut original = vec![0; len];
            let mut decoder = Decompress::new(true);
            let status = decoder
                .decompress(input, &mut original, FlushDecompress::Finish)
                .map_err(|e| e.to_string())?;
            if status != Status::StreamEnd
                || decoder.total_in() != input.len() as u64
                || decoder.total_out() != len as u64
            {
                return Err("incomplete or trailing compressed mirror receipt".into());
            }
            apply(&r, &original, previous)
        })?;
        Ok(usage)
    }

    /// Caller has replayed the entire journal under the same exclusive WAL lock.
    pub fn compact(self, wal: Wal) -> Result<Compaction, String> {
        let (segments_replaced, bytes_before, bytes_after) =
            wal.repack_receipt_segments(|mut rows| {
                for row in &mut rows {
                    if row.type_key == PACKED {
                        continue;
                    }
                    if row.type_key != self.key {
                        return Err("unexpected mirror receipt type".into());
                    }
                    let size = u32::try_from(row.payload.len()).map_err(|e| e.to_string())?;
                    let mut encoder =
                        ZlibEncoder::new(size.to_le_bytes().to_vec(), Compression::fast());
                    encoder.write_all(&row.payload).map_err(|e| e.to_string())?;
                    let body = encoder.finish().map_err(|e| e.to_string())?;
                    if body.len() < row.payload.len()
                        && body.len() + PACKED.len() < row.payload.len() + self.key.len()
                    {
                        row.payload = body.into();
                        row.type_key = PACKED.into();
                    }
                }
                Ok(rows)
            })?;
        Ok(Compaction {
            segments_replaced,
            bytes_before,
            bytes_after,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable::WalLimits;

    const FORMAT: Format = Format {
        key: "parrot:test-receipt",
        path: "/test-receipt",
    };
    fn record(seq: u64, body: Vec<u8>) -> WalRecord {
        WalRecord {
            seq,
            endpoint: "node".into(),
            sender: "node".into(),
            path: FORMAT.path.into(),
            type_key: PACKED.into(),
            payload: body.into(),
        }
    }
    fn encoded(data: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(
            (data.len() as u32).to_le_bytes().to_vec(),
            Compression::fast(),
        );
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }
    #[test]
    fn replay_checks_the_complete_stream_before_applying_the_record() {
        let body = encoded(&[42; 512]);
        for variant in [
            "truncated",
            "trailing",
            "declared-short",
            "declared-long",
            "over-limit",
        ] {
            let mut changed = body.clone();
            match variant {
                "truncated" => {
                    changed.pop();
                }
                "trailing" => changed.push(0),
                "declared-short" => changed[..4].copy_from_slice(&511u32.to_le_bytes()),
                "declared-long" => changed[..4].copy_from_slice(&513u32.to_le_bytes()),
                _ => changed[..4].copy_from_slice(&u32::MAX.to_le_bytes()),
            }
            let dir = tempfile::tempdir().unwrap();
            let wal = Wal::open(dir.path()).unwrap();
            wal.append(record(1, changed)).unwrap();
            assert!(
                FORMAT
                    .replay(&wal, "node", |_| panic!("applied {variant}"))
                    .is_err(),
                "{variant}"
            );
        }
    }
    #[test]
    fn compressed_and_plain_records_share_one_logical_budget() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open_with_limits(
            dir.path(),
            4096,
            WalLimits {
                max_pending_bytes: 1200,
                ..Default::default()
            },
        )
        .unwrap();
        wal.append(record(1, encoded(&[42; 800]))).unwrap();
        let mut raw = record(2, vec![40; 400]);
        raw.type_key = FORMAT.key.into();
        let usage = FORMAT
            .replay(&wal, "node", |b| {
                assert_eq!(b, &[42; 800]);
                Ok(())
            })
            .unwrap();
        assert!(usage
            .reserve(&wal, &raw, FORMAT.key, raw.payload.len())
            .is_err());
        wal.append(raw).unwrap();
        let mut applied = 0;
        assert!(FORMAT
            .replay(&wal, "node", |_| {
                applied += 1;
                Ok(())
            })
            .is_err());
        assert_eq!(applied, 1);
    }
}
