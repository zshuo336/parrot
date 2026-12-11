// SPDX-License-Identifier: AGPL-3.0-only
#include "parrot_lite.h"
#include "parrot_outbox.h"
#include <cstdio>
#include <cstdlib>
#include <string>
#include <vector>

static void check(bool passed, const char *what) {
  if (!passed) {
    std::fprintf(stderr, "outbox admission failed: %s\n", what);
    std::exit(1);
  }
}

int main(int argc, char **argv) {
  if (argc != 5) return 2;
  const std::string root = argv[1];
  const size_t exact = std::stoul(argv[3]);
  const std::string phase = argv[4];
  check(exact < PL_MAX_FRAME_LEN && exact > 25, "wire boundary supplied by host");
  pl_outbox *box = nullptr;
  check(pl_outbox_open((root + "/wal").c_str(), "reader.test", argv[2], "/user/counter",
                       "bounds", root.c_str(), &box) == PL_OUTBOX_OK && box, "open");
  std::vector<uint8_t> payload(PL_MAX_FRAME_LEN + 1, 0x5a);
  payload[exact - 1] = 0xa5;
  uint8_t parent[25] = {1};
  parent[1] = 7;
  parent[17] = 8;
  uint64_t seq = 99;
  auto traced = [&](const char *id, size_t size) {
    seq = 99;
    return pl_outbox_submit_traced_v1(box, id, "k", payload.data(), size,
                                      parent, sizeof(parent), &seq);
  };
  auto plain = [&](const char *id, const uint8_t *bytes, size_t size) {
    seq = 99;
    return pl_outbox_submit(box, id, "k", bytes, size, &seq);
  };
  auto watermarks = [&](uint64_t expected) {
    uint64_t accepted = 99, acked = 99;
    check(pl_outbox_status(box, &accepted, &acked) == PL_OUTBOX_OK &&
          accepted == expected && acked == 0, "persisted watermarks");
  };
  if (phase == "write") {
    watermarks(0);
    const char bad_text[] = {static_cast<char>(0xff), '\0'};
    check(plain(bad_text, nullptr, 0) == PL_OUTBOX_INVALID && seq == 0, "non-UTF-8 request ID");
    seq = 99;
    check(pl_outbox_submit(box, "bad-key", bad_text, nullptr, 0, &seq) == PL_OUTBOX_INVALID &&
          seq == 0, "non-UTF-8 key");
    check(pl_outbox_submit(box, "no-slot", "k", nullptr, 0, nullptr) == PL_OUTBOX_INVALID,
          "missing sequence output");
    check(plain("null", nullptr, 1) == PL_OUTBOX_INVALID && seq == 0, "null nonempty payload");
    check(plain("raw", payload.data(), payload.size()) == PL_OUTBOX_INVALID && seq == 0,
          "allocated buffer beyond raw limit");
    check(plain("wire", payload.data(), exact + 1) == PL_OUTBOX_INVALID && seq == 0,
          "one byte beyond plain wire limit");
    check(traced("trace", exact - sizeof(parent) + 1) == PL_OUTBOX_INVALID && seq == 0,
          "one byte beyond traced wire limit");
    watermarks(0);
    check(plain("empty", nullptr, 0) == PL_OUTBOX_OK && seq == 1, "null empty payload");
    check(plain("empty", payload.data(), 0) == PL_OUTBOX_OK && seq == 1, "empty retry");
    check(plain("plain", payload.data(), exact) == PL_OUTBOX_OK && seq == 2,
          "plain payload at wire limit");
    check(traced("trace", exact - sizeof(parent)) == PL_OUTBOX_OK && seq == 3,
          "traced payload at wire limit");
  } else if (phase != "reopen") {
    return 2;
  }
  watermarks(3);
  check(traced("plain", exact) == PL_OUTBOX_OK && seq == 2,
        "retry at plain limit must return original sequence with a new parent");
  payload[exact - 1] ^= 1;
  check(traced("plain", exact) == PL_OUTBOX_REJECTED && seq == 0, "conflicting last byte");
  watermarks(3);
  check(pl_outbox_close(box) == PL_OUTBOX_OK, "close");
  return 0;
}
