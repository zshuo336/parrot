// SPDX-License-Identifier: AGPL-3.0-only
use super::*;

pub(in super::super) const MAGIC: &[u8] = b"\xffOWN\x03";
pub(in super::super) const TAKEOVER_MAGIC: &[u8] = b"\xffOWN\x04";

pub(in super::super) fn generation(command: &OwnershipCommand) -> Result<u64, DirectoryApplyError> {
    match command {
        OwnershipCommand::Claim { expected, .. } => Ok(expected.unwrap_or(0)),
        OwnershipCommand::Release { expected, .. } => Ok(*expected),
        _ => Err(DirectoryApplyError::Invalid(
            "shard control requires Claim or Release".into(),
        )),
    }
}

// Bind the nonce into the digest so two processes observing the same
// source generation cannot claim a single successful invocation as their own.
pub(in super::super) fn key(resource: &str, generation: u64) -> String {
    format!(
        "\x01{}/{generation:016x}",
        hex::encode(window::scope(resource))
    )
}
pub(in super::super) fn parts(id: &str) -> Option<([u8; 32], &str)> {
    let (scope, generation) = id.strip_prefix('\x01')?.split_once('/')?;
    let mut digest = [0; 32];
    hex::decode_to_slice(scope, &mut digest).ok()?;
    if !window::is_epoch(generation) || scope.bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    Some((digest, generation))
}
pub(in super::super) fn encode(
    client: &str,
    nonce: &str,
    command: &OwnershipCommand,
    takeover: bool,
) -> Result<Vec<u8>, DirectoryApplyError> {
    super::super::request::identity(client, nonce)?;
    generation(command)?;
    command.validate()?;
    if takeover
        && !matches!(
            command,
            OwnershipCommand::Claim {
                expected: Some(_),
                ..
            }
        )
    {
        return Err(DirectoryApplyError::Invalid(
            "takeover requires a held generation".into(),
        ));
    }
    let mut bytes = if takeover { TAKEOVER_MAGIC } else { MAGIC }.to_vec();
    bincode::serde::encode_into_std_write(
        (client, nonce, command),
        &mut bytes,
        bincode::config::standard(),
    )
    .map_err(|e| DirectoryApplyError::Invalid(e.to_string()))?;
    Ok(bytes)
}
pub(super) fn decode(payload: &[u8], takeover: bool) -> Result<Request, DirectoryApplyError> {
    let (client, nonce, command): (String, String, OwnershipCommand) =
        parrot_api::message::serde_remote_deserialize_with_limits(payload, limits())
            .map_err(DirectoryApplyError::Invalid)?;
    let bytes = encode(&client, &nonce, &command, takeover)?;
    Ok(Request {
        takeover,
        id: key(command.resource(), generation(&command)?),
        client,
        digest: Sha256::digest(bytes).into(),
        command,
    })
}
