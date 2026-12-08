// SPDX-License-Identifier: AGPL-3.0-only
#ifndef PARROT_INBOX_H
#define PARROT_INBOX_H
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif

typedef struct pl_inbox pl_inbox;
typedef struct pl_inbox_update pl_inbox_update;
typedef struct { const uint8_t *data; size_t len; } pl_inbox_bytes;
typedef struct {
  pl_inbox_bytes source, session, type_key, payload;
  uint64_t sequence;
} pl_inbox_message;

/* Called serially on the inbox worker, possibly during open/recovery. Inputs
 * and update are borrowed until return. Catch all C++ exceptions in the
 * callback. Compute state without external effects. On success, call
 * pl_inbox_set_state exactly once and return 0. The library copies the bytes
 * before set_state returns. A nonzero callback result rejects the transition.
 * If the callback returns zero after a failed write, the sender receives the
 * first set_state error even if the callback attempted another write. */
typedef int (*pl_inbox_transition)(pl_inbox_bytes state, const pl_inbox_message *message,
                                    pl_inbox_update *update, void *user);
/* Returns -4 for oversized state and -1 for invalid input or a second call.
 * A zero-length state may have a NULL data pointer. */
int pl_inbox_set_state(pl_inbox_update *update, pl_inbox_bytes next);
/* During a transition, copy the trace ID (16 bytes), native transaction span
 * ID (8), and its parent span ID (8). An untraced transaction returns 32
 * zero bytes. Returns 0 on success. Older libraries lack this optional symbol. */
int pl_inbox_transition_trace_v1(const pl_inbox_update *update, uint8_t out[32]);

/* Authenticated POSIX build, link libparrot_cpp_tls. bind is IP:port
 * (port 0 selects an ephemeral port). One handle owns one actor and storage
 * directory. max_state_bytes is 1..1048576. Use the same bound and state
 * encoding on reopen. grants lists exact authenticated source node IDs.
 * user must be usable on the worker until close returns. */
int pl_inbox_open(const char *directory, const char *node, const char *bind,
                  const char *actor_path, const char *tls_dir,
                  const char *const *grants, size_t grant_count, pl_inbox_bytes initial,
                  size_t max_state_bytes, pl_inbox_transition transition, void *user,
                  pl_inbox **out, uint16_t *port);

/* One consistent snapshot. On -4 (buffer too small), size and revision still
 * describe the observed version. Concurrent deliveries can grow the next read.
 * For capacity zero the buffer may be NULL. */
int pl_inbox_snapshot(const pl_inbox *box, uint8_t *buffer, size_t capacity,
                      size_t *size, uint64_t *revision);
/* Call once from an external thread after concurrent API calls have returned.
 * Joins the worker before releasing callback context. Handles are process-local. */
int pl_inbox_close(pl_inbox *box);
#ifdef __cplusplus
}
#endif
#endif
