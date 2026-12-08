// SPDX-License-Identifier: AGPL-3.0-only
#include "parrot_outbox.h"
#include <cstdio>
#include <cstdlib>
#include <fstream>
#include <string>
#include <unistd.h>

static void require(bool condition, const char *operation) {
  if (!condition) {
    std::fprintf(stderr, "C++ outbox check failed: %s\n", operation);
    std::exit(1);
  }
}

int main(int argc, char **argv) {
  if (argc != 4) return 2;
  const std::string dir = argv[1], phase = argv[3];
  const std::string peer = std::string("tcp://rust.test@127.0.0.1:") + argv[2];
  pl_outbox *box = nullptr;
  auto open = [&](const char *session, pl_outbox **out) {
    return pl_outbox_open((dir + "/wal").c_str(), "reader.test", peer.c_str(),
                          "/user/counter", session, (dir + "/client-tls").c_str(), out);
  };
  if (phase == "inspect") {
    require(open("different-stream", &box) != 0 && !box, "persistent stream binding");
  }
  require(open("ledger", &box) == 0 && box, "open");
  const uint8_t seven = 7, three = 3;
  uint64_t seq = 0, accepted = 0, acked = 0;
  auto submit_first = [&](uint8_t trace, uint8_t span) {
    uint8_t parent[25] = {1};
    for (size_t i = 1; i < 17; i += 2) parent[i] = trace;
    for (size_t i = 17; i < sizeof(parent); i += 2) parent[i] = span;
    seq = 0;
    return pl_outbox_submit_traced_v1(box, "first", "counter:add", &seven, 1,
                                      parent, sizeof(parent), &seq);
  };
  if (phase == "commit") {
    uint8_t parent[25] = {1};
    auto invalid = [&](const uint8_t *p, size_t n) {
      seq = 99;
      require(pl_outbox_submit_traced_v1(box, "invalid", "counter:add", &seven, 1, p, n, &seq)
              == PL_OUTBOX_INVALID && seq == 0, "invalid trace parent rejected");
    };
    invalid(nullptr, sizeof(parent));
    invalid(parent, sizeof(parent) - 1);
    invalid(parent, sizeof(parent));
    parent[1] = 7;
    invalid(parent, sizeof(parent));
    parent[17] = 8;
    parent[0] = 2;
    invalid(parent, sizeof(parent));
    require(pl_outbox_status(box, &accepted, &acked) == 0 && !accepted && !acked, "invalid trace did not enter WAL");
    require(submit_first(7, 8) == PL_OUTBOX_OK && seq == 1, "accept traced request");
    require(pl_outbox_wait(box, 1, 150) == PL_OUTBOX_TIMEOUT, "lost receipt");
    require(pl_outbox_status(box, &accepted, &acked) == 0 && accepted == 1 && acked == 0, "pending WAL status");
    require(submit_first(17, 18) == PL_OUTBOX_OK && seq == 1, "retry while receipt is missing");
    std::ofstream marker(dir + "/pending");
    marker << "1 0\n";
    marker.close();
    require(marker.good(), "record pending status");
    for (;;) pause(); // Parent kills this sender after the receiver exits.
  } else if (phase == "recover") {
    // Require automatic replay before submitting anything in this process.
    require(pl_outbox_wait(box, 1, 10000) == 0, "replay persisted message");
    require(submit_first(17, 18) == PL_OUTBOX_OK && seq == 1, "idempotent retry after restart");
    require(pl_outbox_submit(box, "first", "counter:add", &three, 1, &seq) == PL_OUTBOX_REJECTED && seq == 0, "conflicting retry");
    require(pl_outbox_submit(box, "second", "counter:add", &three, 1, &seq) == 0 && seq == 2, "accept 2");
    require(pl_outbox_wait(box, 2, 10000) == 0, "commit 2");
  } else if (phase != "inspect") {
    return 2;
  }
  require(pl_outbox_status(box, &accepted, &acked) == 0 && accepted == 2 && acked == 2, "durable progress");
  require(pl_outbox_wait(box, 3, 10) == PL_OUTBOX_INVALID, "unknown sequence");
  require(pl_outbox_close(box) == 0, "close");
  return 0;
}
