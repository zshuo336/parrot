// SPDX-License-Identifier: AGPL-3.0-only
use parrot::thread::message_pool::{self as pool, Pooled};
use std::{cell::RefCell, mem, ptr};

#[derive(Default)]
struct Message(Option<usize>);

thread_local! {
    static DESTROYED: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

impl Drop for Message {
    fn drop(&mut self) {
        DESTROYED.with_borrow_mut(|ids| ids.push(self.0.expect("initialized message")));
    }
}

#[derive(Clone, Copy)]
enum Action {
    Acquire,
    ReturnFirst,
    ReturnLast,
    Clear,
}

fn check_history(actions: &[Action]) {
    let before = pool::stats();
    let mut addresses = Vec::new();
    let mut held: Vec<Pooled<Message>> = Vec::new();
    let mut cached = Vec::new();
    let mut expected_drops = Vec::new();
    let (mut reused, mut released) = (0, 0);
    for action in actions {
        match action {
            Action::Acquire => {
                let mut value = pool::acquire::<Message>();
                let address = ptr::from_ref(&*value);
                if cached.is_empty() {
                    assert_eq!(value.0, None);
                    value.0 = Some(addresses.len());
                    addresses.push(address);
                } else {
                    let id = value.0.expect("cached box retains its contents");
                    let slot = cached
                        .iter()
                        .position(|&item| item == id)
                        .expect("owned by cache");
                    cached.swap_remove(slot);
                    assert_eq!(addresses[id], address, "reused the original allocation");
                    reused += 1;
                }
                held.push(value);
            }
            Action::ReturnFirst | Action::ReturnLast if !held.is_empty() => {
                let index = if matches!(action, Action::ReturnFirst) {
                    0
                } else {
                    held.len() - 1
                };
                let value = held.remove(index);
                cached.push(value.0.unwrap());
                drop(value);
                released += 1;
            }
            Action::Clear => {
                expected_drops.append(&mut cached);
                pool::clear_local();
            }
            _ => {}
        }
        let mut actual = DESTROYED.with_borrow_mut(mem::take);
        actual.sort_unstable();
        expected_drops.sort_unstable();
        assert_eq!(actual, expected_drops);
        expected_drops.clear();
        let current = pool::stats();
        assert_eq!(
            current.acquired_fresh - before.acquired_fresh,
            addresses.len() as u64
        );
        assert_eq!(current.acquired_reused - before.acquired_reused, reused);
        assert_eq!(current.released - before.released, released);
        assert_eq!(current.dropped_overflow, before.dropped_overflow);
    }
    cached.extend(held.iter().map(|value| value.0.unwrap()));
    drop(held);
    pool::clear_local();
    let mut actual = DESTROYED.with_borrow_mut(mem::take);
    cached.sort_unstable();
    actual.sort_unstable();
    assert_eq!(actual, cached);
}

#[test]
fn pool_ownership_across_short_histories() {
    use Action::*;
    pool::clear_local();
    let actions = [Acquire, ReturnFirst, ReturnLast, Clear];
    for a in actions {
        for b in actions {
            for c in actions {
                // Two outstanding allocations let either return order be observed.
                check_history(&[Acquire, Acquire, a, b, c, Acquire]);
            }
        }
    }
}

#[test]
fn pool_handle_layout_and_aligned_zero_sized_messages() {
    #[derive(Default)]
    #[repr(align(256))]
    struct Aligned;
    assert_eq!(mem::size_of::<Aligned>(), 0);
    assert_eq!(
        mem::size_of::<Pooled<Aligned>>(),
        mem::size_of::<Box<Aligned>>()
    );
    assert_eq!(
        mem::align_of::<Pooled<Aligned>>(),
        mem::align_of::<Box<Aligned>>()
    );
    assert_eq!(
        mem::size_of::<Pooled<Message>>(),
        mem::size_of::<Box<Message>>()
    );
    pool::clear_local();
    let before = pool::stats();
    for _ in 0..2 {
        let value = pool::acquire::<Aligned>();
        assert!(ptr::from_ref(&*value).is_aligned());
    }
    let after = pool::stats();
    assert_eq!(after.acquired_fresh - before.acquired_fresh, 1);
    assert_eq!(after.acquired_reused - before.acquired_reused, 1);
    assert_eq!(after.released - before.released, 2);
    pool::clear_local();
}

#[derive(Debug)]
struct Bytes<const N: usize>([u8; N]);

impl<const N: usize> Default for Bytes<N> {
    fn default() -> Self {
        Self([0; N])
    }
}

impl<const N: usize> Drop for Bytes<N> {
    fn drop(&mut self) {
        // A bypassed return runs user code after releasing the TLS borrow.
        let _ = pool::stats();
        DESTROYED.with_borrow_mut(|sizes| sizes.push(N));
    }
}

fn check_size<const N: usize>(cacheable: bool) {
    pool::clear_local();
    let before = pool::stats();
    let mut value = pool::acquire::<Bytes<N>>();
    value.0[0] = 7;
    drop(value);
    let immediate = DESTROYED.with_borrow_mut(mem::take);
    if cacheable {
        assert!(immediate.is_empty());
    } else {
        assert_eq!(immediate, [N], "oversized return must dispose immediately");
    }
    let again = pool::acquire::<Bytes<N>>();
    assert_eq!(again.0[0], if cacheable { 7 } else { 0 });
    drop(again);
    pool::clear_local();
    assert_eq!(DESTROYED.with_borrow_mut(mem::take), [N]);
    let after = pool::stats();
    let hits = u64::from(cacheable);
    assert_eq!(after.acquired_fresh - before.acquired_fresh, 2 - hits);
    assert_eq!(after.acquired_reused - before.acquired_reused, hits);
    assert_eq!(after.released - before.released, 2 * hits);
    assert_eq!(
        after.dropped_overflow - before.dropped_overflow,
        2 * (1 - hits)
    );
}

#[test]
fn pool_inline_size_admission() {
    check_size::<4095>(true);
    check_size::<4096>(true);
    check_size::<4097>(false);
}
