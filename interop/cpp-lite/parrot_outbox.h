// SPDX-License-Identifier: AGPL-3.0-only
#ifndef PARROT_OUTBOX_H
#define PARROT_OUTBOX_H
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* POSIX authenticated build. Link libparrot_cpp_tls. Each handle owns a
 * separate mTLS sender, runtime and exclusively locked WAL directory. */
typedef struct pl_outbox pl_outbox;
enum pl_outbox_result {
  PL_OUTBOX_OK = 0, PL_OUTBOX_INVALID = -1, PL_OUTBOX_CLOSED = -2,
  PL_OUTBOX_TIMEOUT = -3, PL_OUTBOX_CAPACITY = -4, PL_OUTBOX_REJECTED = -5,
  PL_OUTBOX_STORAGE = -6, PL_OUTBOX_RUNTIME = -7
};

/* peer is tcp://node@IP:port. tls_dir contains ca.pem, cert.pem, key.pem.
 * Bindings persist across opens. Use a stable source, peer node, path and
 * session for this directory. A reachable peer is not required to open. */
int pl_outbox_open(const char *directory, const char *source, const char *peer,
                   const char *actor_path, const char *session, const char *tls_dir,
                   pl_outbox **out);

/* Success means local WAL acceptance. Repeating the same request_id with the
 * same key and bytes returns the original sequence, including after restart.
 * A zero-length payload can use NULL. On error a valid sequence slot is zeroed. */
int pl_outbox_submit(const pl_outbox *box, const char *request_id, const char *key,
                     const uint8_t *bytes, size_t len, uint64_t *sequence);
/* Optional symbol. parent is the 25-byte Wire v1 trace parent. The first
 * accepted submission owns its parent across retries and process restarts. */
int pl_outbox_submit_traced_v1(const pl_outbox *box, const char *request_id, const char *key,
                               const uint8_t *bytes, size_t len, const uint8_t *parent,
                               size_t parent_len, uint64_t *sequence);

/* Wait for a previously accepted sequence's persisted remote commit receipt.
 * A positive timeout bounds this wait. Delivery continues after timeout. */
int pl_outbox_wait(const pl_outbox *box, uint64_t sequence, uint32_t timeout_ms);
/* Both outputs come from a single observation. */
int pl_outbox_status(const pl_outbox *box, uint64_t *accepted, uint64_t *acked);
/* Close once after all concurrent calls return. Pending work stays on disk.
 * Handles belong to the opening process. After fork, exec before opening. */
int pl_outbox_close(pl_outbox *box);

#ifdef __cplusplus
}
#endif
#endif
