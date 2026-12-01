// SPDX-License-Identifier: AGPL-3.0-only
//! An application runner that can widen the stock counter and convert its
//! latest value back to the original runner's representation during rollback.
use bytes::Bytes;
use parrot_app::durable::inbox::{InboxHandler, InboxHandlerMigration};

const TAG: &[u8] = b"CNT2";
const INITIAL: &[u8] = b"CNT2\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";

fn decode(state: &[u8]) -> Result<u128, String> {
    let value = state.strip_prefix(TAG).ok_or("expected counter v2 tag")?;
    Ok(u128::from_le_bytes(
        value.try_into().map_err(|_| "invalid counter v2 length")?,
    ))
}
fn encode(value: u128) -> Bytes {
    [TAG, &value.to_le_bytes()].concat().into()
}

parrot_api::message::inventory::submit! {
    InboxHandler {
        name: "example.counter.v2", initial: INITIAL,
        validate_state: |state| decode(state).map(|_| ()),
        apply: |state, message| {
            if message.type_key != "bin:deploy::NInc#v1" { return Err("expected NInc".into()); }
            let delta: u64 = parrot_api::message::serde_remote_deserialize(&message.payload)?;
            Ok(encode(decode(state)?.checked_add(delta.into()).ok_or("counter v2 overflow")?))
        },
    }
}
parrot_api::message::inventory::submit! {
    InboxHandlerMigration { handler: "example.counter.v2", convert: |state| {
        let old = u64::from_le_bytes(state.try_into().map_err(|_| "expected a counter v1 value")?);
        Ok(encode(old.into()))
    }}
}
parrot_api::message::inventory::submit! {
    InboxHandlerMigration { handler: "parrot.counter.v1", convert: |state| {
        let old = u64::try_from(decode(state)?).map_err(|_| "latest value exceeds counter v1 range")?;
        Ok(Bytes::copy_from_slice(&old.to_le_bytes()))
    }}
}

#[tokio::main]
async fn main() -> Result<(), parrot_app::cli::Error> {
    parrot_app::cli::execute(std::env::args_os().skip(1)).await
}
