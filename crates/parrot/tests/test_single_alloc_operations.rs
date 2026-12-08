// SPDX-License-Identifier: AGPL-3.0-only
#[path = "support/single_alloc_operations.rs"]
mod operations;

#[test]
fn single_alloc_replays_interleaved_message_and_reply_ownership() {
    for modes in 0..4 {
        // Includes rejected type conversions, duplicate transfers, a reply
        // buffered before close, and a rejected send after receiver disposal.
        for steps in [
            &[0, 1, 2, 3, 0, 1, 4, 7, 18, 9, 8, 12, 11, 10][..],
            &[11, 0, 4, 14, 8, 18, 1, 13, 9, 11, 7],
            &[0, 1, 6, 7, 11, 10, 16, 17, 10, 11],
            &[2, 3, 10, 11, 0, 1, 4, 5, 8, 9, 11, 10],
        ] {
            let mut input = vec![modes];
            input.extend_from_slice(steps);
            operations::replay(&input);
        }
    }
}
