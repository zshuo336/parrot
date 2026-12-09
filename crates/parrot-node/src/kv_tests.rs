// SPDX-License-Identifier: AGPL-3.0-only
use super::*;

#[tokio::test]
async fn owned_put_reuses_exact_buffers_and_keeps_replies_independent() {
    let mut actor = KvActor::default();
    let mut ctx = ThreadContext::new_for_test("/user/kv");
    let key = String::from("键");
    let value = String::from("first");
    let buffers = (key.as_ptr(), value.as_ptr());
    let reply = actor
        .receive_message(Box::new(NPut(key, value)), &mut ctx)
        .await
        .unwrap()
        .downcast::<NGot>()
        .unwrap();
    let (key, value) = actor.map.iter().next().unwrap();
    assert_eq!((key.as_ptr(), value.as_ptr()), buffers);

    // A sender may reserve far more than the replacement value needs.
    let mut replacement = String::with_capacity(64 * 1024);
    replacement.push_str("second");
    let mut updated = actor
        .receive_message(Box::new(NPut("键".into(), replacement)), &mut ctx)
        .await
        .unwrap()
        .downcast::<NGot>()
        .unwrap();
    assert_eq!(updated.0.as_deref(), Some("second"));
    updated.0.as_mut().unwrap().clear();
    assert_eq!(reply.0.as_deref(), Some("first"));
    let readback = actor
        .receive_message(Box::new(NGet("键".into())), &mut ctx)
        .await
        .unwrap()
        .downcast::<NGot>()
        .unwrap();
    assert_eq!(readback.0.as_deref(), Some("second"));
    assert_eq!(actor.map.len(), 1);
}
