// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use crate::roles::directory::command::MAX_COMMAND_BYTES;

const BLOCK_TARGET: usize = 256 * 1024;
// One final legal Upsert can extend the block. The length and snapshot-only
// revision and TTL fields need at most 32 additional bytes.
const MAX_BLOCK: usize = BLOCK_TARGET + MAX_COMMAND_BYTES + 32;
const MAX_EXPANDED: usize = 64 * 1024 * 1024;
const MAX_NODES: usize = 1 << 20;

pub(in super::super) fn encode_compressed(
    index: u64,
    term: u64,
    sm: &DirectoryState<CompactNodes>,
    requests: &Requests,
    ownership: &ownership::State,
    floors: &Floors,
) -> Result<Vec<u8>, DirectoryApplyError> {
    let count = sm.nodes.node_count();
    if count > MAX_NODES {
        return Err(DirectoryApplyError::Capacity);
    }
    let metadata = encode_image(index, term, sm, requests, ownership, floors, false)?;
    if metadata.len() + 9 > MAX_BYTES {
        return Err(DirectoryApplyError::Capacity);
    }
    let mut bytes = vec![3];
    bytes.extend_from_slice(&(metadata.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&(count as u32).to_le_bytes());
    bytes.extend_from_slice(&metadata);
    let mut entries: Vec<_> = sm.nodes.entries().collect();
    entries.sort_unstable_by_key(|(key, _)| *key);
    let mut expanded = 0;
    let mut block = Vec::with_capacity(BLOCK_TARGET);
    let mut compressor = zstd::bulk::Compressor::new(1).map_err(codec_error)?;
    for entry in entries {
        let start = block.len();
        block.extend_from_slice(&[0; 4]);
        bincode::serde::encode_into_std_write(entry, &mut block, bincode::config::standard())
            .map_err(codec_error)?;
        let len = block.len() - start - 4;
        block[start..start + 4].copy_from_slice(&(len as u32).to_le_bytes());
        expanded += len + 4;
        if expanded > MAX_EXPANDED {
            return Err(DirectoryApplyError::Capacity);
        }
        if block.len() >= BLOCK_TARGET {
            flush(&mut compressor, &mut block, &mut bytes)?;
        }
    }
    if !block.is_empty() {
        flush(&mut compressor, &mut block, &mut bytes)?;
    }
    Ok(bytes)
}
fn codec_error(error: impl std::fmt::Display) -> DirectoryApplyError {
    DirectoryApplyError::Invalid(error.to_string())
}
fn flush(
    compressor: &mut zstd::bulk::Compressor<'_>,
    block: &mut Vec<u8>,
    bytes: &mut Vec<u8>,
) -> Result<(), DirectoryApplyError> {
    let compressed = compressor.compress(block).map_err(codec_error)?;
    if compressed.len() + 4 > MAX_BYTES - bytes.len() {
        return Err(DirectoryApplyError::Capacity);
    }
    bytes.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&compressed);
    block.clear();
    Ok(())
}
fn length(input: &mut &[u8]) -> Result<usize, DirectoryApplyError> {
    let header = input.split_off(..4).ok_or_else(invalid)?;
    Ok(u32::from_le_bytes(header.try_into().expect("four-byte length")) as usize)
}
fn section<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], DirectoryApplyError> {
    let len = length(input)?;
    input.split_off(..len).ok_or_else(invalid)
}
pub(super) fn decode_compressed(snapshot: &RaftSnapshot) -> Result<Recovered, DirectoryApplyError> {
    let mut input = &snapshot.data[1..];
    let metadata_len = length(&mut input)?;
    let count = length(&mut input)?;
    if count > MAX_NODES {
        return Err(DirectoryApplyError::Capacity);
    }
    let metadata = input.split_off(..metadata_len).ok_or_else(invalid)?;
    let mut state = decode_image(snapshot.index, snapshot.term, metadata, false)?;
    let mut remaining = MAX_EXPANDED;
    let mut previous = String::new();
    let mut decoder = zstd::bulk::Decompressor::new().map_err(codec_error)?;
    decoder.window_log_max(21).map_err(codec_error)?;
    while !input.is_empty() {
        let compressed = section(&mut input)?;
        let size = zstd::zstd_safe::get_frame_content_size(compressed)
            .ok()
            .flatten()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(invalid)?;
        if size == 0 || size > MAX_BLOCK || size > remaining {
            return Err(DirectoryApplyError::Capacity);
        }
        if !compressed.starts_with(&[0x28, 0xb5, 0x2f, 0xfd])
            || zstd::zstd_safe::find_frame_compressed_size(compressed) != Ok(compressed.len())
        {
            return Err(invalid());
        }
        let block = decoder.decompress(compressed, size).map_err(codec_error)?;
        if block.len() != size {
            return Err(invalid());
        }
        remaining -= size;
        let mut rows = block.as_slice();
        while !rows.is_empty() {
            if state.sm.nodes.node_count() >= count {
                return Err(invalid());
            }
            let row = section(&mut rows)?;
            let limits = parrot_api::message::RemoteDecodeLimits {
                max_payload_bytes: MAX_COMMAND_BYTES + 32,
                max_values: 4096 + 16,
                max_depth: 8,
            };
            let (key, entry): (String, DirEntry) =
                parrot_api::message::serde_remote_deserialize_with_limits(row, limits)
                    .map_err(codec_error)?;
            if key <= previous {
                return Err(invalid());
            }
            previous.clone_from(&key);
            restore_node(&mut state.sm.nodes, key, entry, state.sm.version)?;
        }
    }
    if state.sm.nodes.node_count() != count {
        return Err(invalid());
    }
    Ok(state)
}
