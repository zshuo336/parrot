// SPDX-License-Identifier: AGPL-3.0-only
use parrot::thread::{ReplyReceiver, single_alloc::SingleAllocEnvelope};
use parrot_api::types::{ActorResult, BoxedMessage};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::oneshot::{Sender, error::TryRecvError};

#[derive(Debug)]
struct Tracked {
    id: usize,
    drops: Arc<AtomicUsize>,
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Owner {
    Envelope,
    Caller,
    Retired,
}

struct Exchange {
    envelope: Option<SingleAllocEnvelope>,
    payload: Option<Tracked>,
    sender: Option<Sender<ActorResult<BoxedMessage>>>,
    receiver: Option<ReplyReceiver>,

    // Expected ownership comes from the operation stream.
    id: usize,
    payload_owner: Owner,
    sender_owner: Owner,
    accepting: bool,
    sent: bool,
    buffered: Option<usize>,
    payload_drops: Arc<AtomicUsize>,
    reply_drops: Arc<AtomicUsize>,
}

impl Exchange {
    fn new(id: usize, ask: bool) -> Self {
        let payload_drops = Arc::new(AtomicUsize::new(0));
        let value = Tracked {
            id,
            drops: payload_drops.clone(),
        };
        let (envelope, receiver) = if ask {
            let (env, rx) = SingleAllocEnvelope::new_ask(value);
            (env, Some(rx))
        } else {
            (SingleAllocEnvelope::new(value), None)
        };
        Self {
            envelope: Some(envelope),
            payload: None,
            sender: None,
            receiver,
            id,
            payload_owner: Owner::Envelope,
            sender_owner: if ask { Owner::Envelope } else { Owner::Retired },
            accepting: ask,
            sent: false,
            buffered: None,
            payload_drops,
            reply_drops: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn retire_envelope(&mut self, extract: bool) {
        if let Some(env) = self.envelope.take() {
            if extract {
                let value = env
                    .downcast::<Tracked>()
                    .ok()
                    .expect("original message type");
                assert_eq!(value.id, self.id);
                self.payload = Some(value);
                self.payload_owner = Owner::Caller;
            } else {
                drop(env);
                self.payload_owner = Owner::Retired;
            }
            if self.sender_owner == Owner::Envelope {
                self.sender_owner = Owner::Retired;
            }
        }
    }

    fn take_sender(&mut self) {
        if let Some(env) = &mut self.envelope {
            let tx = env.take_reply();
            assert_eq!(tx.is_some(), self.sender_owner == Owner::Envelope);
            if tx.is_some() {
                self.sender = tx;
                self.sender_owner = Owner::Caller;
            }
        }
    }

    fn send(&mut self, tag: usize) {
        if self.sender_owner != Owner::Caller {
            return;
        }
        let value = Tracked {
            id: tag,
            drops: self.reply_drops.clone(),
        };
        let result = self.sender.take().unwrap().send(Ok(Box::new(value)));
        assert_eq!(
            result.is_ok(),
            self.accepting,
            "reply accepted after receiver closure"
        );
        if let Err(returned) = result {
            assert_eq!(returned.unwrap().downcast::<Tracked>().unwrap().id, tag);
        } else {
            self.buffered = Some(tag);
        }
        self.sent = true;
        self.sender_owner = Owner::Retired;
    }

    fn receive(&mut self) {
        if let Some(rx) = &mut self.receiver {
            let result = rx.try_recv();
            if let Some(tag) = self.buffered.take() {
                let value = result.unwrap().unwrap().downcast::<Tracked>().unwrap();
                assert_eq!(value.id, tag, "reply delivered to the wrong request");
            } else if self.accepting && self.sender_owner != Owner::Retired {
                assert!(
                    matches!(result, Err(TryRecvError::Empty)),
                    "live sender lost"
                );
            } else {
                assert!(
                    matches!(result, Err(TryRecvError::Closed)),
                    "sender still live"
                );
            }
        }
    }

    fn step(&mut self, opcode: u8, tag: usize) {
        match opcode {
            0 => self.take_sender(),
            1 => {
                if let Some(env) = self.envelope.take() {
                    self.envelope = Some(env.downcast::<String>().expect_err("wrong type matched"));
                }
            }
            2 => self.retire_envelope(true),
            3 => self.retire_envelope(false),
            4 => self.send(tag),
            5 => self.receive(),
            6 => {
                if let Some(rx) = &mut self.receiver {
                    rx.close();
                }
                self.accepting = false;
            }
            7 => {
                drop(self.receiver.take());
                self.accepting = false;
                self.buffered = None;
            }
            8 => {
                if self.sender_owner == Owner::Caller {
                    drop(self.sender.take().unwrap());
                    self.sender_owner = Owner::Retired;
                }
            }
            9 => {
                if self.payload_owner == Owner::Caller {
                    drop(self.payload.take().unwrap());
                    self.payload_owner = Owner::Retired;
                }
            }
            _ => unreachable!(),
        }
    }

    fn check_drops(&self) {
        assert_eq!(
            self.payload_drops.load(Ordering::Relaxed),
            usize::from(self.payload_owner == Owner::Retired)
        );
        assert_eq!(
            self.reply_drops.load(Ordering::Relaxed),
            usize::from(self.sent && self.buffered.is_none())
        );
    }
}

// Two independent requests stay live together. Each send gets a distinct tag
// and every message/reply has its own observable destructor.
pub fn replay(input: &[u8]) {
    let Some((&modes, steps)) = input.split_first() else {
        return;
    };
    let mut exchanges = [
        Exchange::new(0, modes & 1 != 0),
        Exchange::new(1, modes & 2 != 0),
    ];
    for (index, &command) in steps.iter().take(64).enumerate() {
        let slot = usize::from(command & 1);
        exchanges[slot].step((command >> 1) % 10, 2 + index);
        for exchange in &exchanges {
            exchange.check_drops();
        }
    }
    for exchange in &mut exchanges {
        exchange.retire_envelope(false);
        exchange.step(8, 0);
        exchange.receive();
        exchange.step(9, 0);
        exchange.check_drops();
    }
}
