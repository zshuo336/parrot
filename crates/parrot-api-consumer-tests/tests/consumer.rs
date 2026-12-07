// SPDX-License-Identifier: AGPL-3.0-only
use actor_api::actor::Actor;
use actor_api::typed::{ParrotMsgVariant, ParrotTypedDispatch, TypedReceive};
use actor_api::types::{ActorResult, BoxedFuture, BoxedMessage};
use actor_api::{Message, MessageDerive, ParrotActor, ParrotTypedActor};

#[derive(Debug, PartialEq, MessageDerive)]
#[message(result = "u64")]
#[cfg_attr(
    feature = "remote",
    derive(serde::Serialize, serde::Deserialize, parrot_api_derive::RemoteMessage)
)]
pub struct Count(u64);

mod __parrot_engine {
    pub type EngineContext<A> = std::marker::PhantomData<A>;
}

#[derive(ParrotActor, ParrotTypedActor)]
#[ParrotActor(engine = "thread")]
#[ParrotTypedActor(msgs(Count))]
pub struct Counter;

impl TypedReceive<Count> for Counter {
    fn receive_typed<'a>(&'a mut self, msg: Count) -> BoxedFuture<'a, ActorResult<u64>> {
        Box::pin(async move { Ok(msg.0 + 1) })
    }
}

impl Counter {
    async fn handle_message(
        &mut self,
        msg: BoxedMessage,
        _: &mut __parrot_engine::EngineContext<Self>,
    ) -> ActorResult<BoxedMessage> {
        let count = msg.downcast::<Count>().unwrap();
        Ok(Box::new(self.receive_typed(*count).await?))
    }
}

#[tokio::test]
async fn renamed_api_dispatches_and_extracts_replies() {
    let msg = Count::new(Count(40)).unwrap();
    let reply = Counter
        .receive_message(Box::new(msg), &mut Default::default())
        .await
        .unwrap();
    assert_eq!(Count::extract_result(reply).unwrap(), 41);
    let reply = Counter
        .dispatch(<Count as ParrotMsgVariant<Counter>>::inject(Count(41)))
        .await
        .unwrap();
    assert_eq!(
        <Count as ParrotMsgVariant<Counter>>::extract(reply).unwrap(),
        42
    );
}

#[cfg(feature = "remote")]
fn assert_wire<M>(key: &str, value: M, wire: &[u8])
where
    M: actor_api::message::RemoteMessage + std::fmt::Debug + PartialEq,
{
    use actor_api::message::{inventory, CodecRegistration};
    let registrations: Vec<_> = inventory::iter::<CodecRegistration>
        .into_iter()
        .filter(|r| r.type_key == key)
        .collect();
    assert_eq!(registrations.len(), 1);
    let codec = registrations[0];
    assert_eq!(codec.type_id, std::any::TypeId::of::<M>());
    assert_eq!(M::TYPE_KEY, key);
    let decoded = (codec.decode)(wire).unwrap().downcast::<M>().unwrap();
    assert_eq!(*decoded, value);
    let boxed: BoxedMessage = Box::new(value);
    assert_eq!((codec.encode)(&boxed).unwrap(), wire);
}

#[cfg(feature = "remote")]
#[test]
fn renamed_api_registers_bincode_with_module_key() {
    assert_wire("bin:consumer::Count#v1", Count(300), &[251, 44, 1]);
}

#[cfg(feature = "remote-protobuf")]
#[test]
fn renamed_api_registers_protobuf_with_explicit_field_tag() {
    #[derive(Clone, PartialEq, prost::Message, MessageDerive, parrot_api_derive::RemoteMessage)]
    #[remote(key = "pb:consumer.Count")]
    struct CountRecord {
        #[prost(uint64, tag = "7")]
        value: u64,
    }
    assert_wire(
        "pb:consumer.Count",
        CountRecord { value: 300 },
        &[0x38, 0xac, 0x02],
    );
}
