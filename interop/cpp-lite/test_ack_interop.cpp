// SPDX-License-Identifier: AGPL-3.0-only
#include "parrot_lite.h"
#include <cstdio>
#include <cstring>
#include <string>

struct Counter {
  int total = 0;
  int rejections = 0;
  pl_cancel_token *cancel = nullptr;
  bool observed_limit = false;
};

static int count(const char *path, const char *key, const uint8_t *data, size_t len, void *context) {
  if (std::strcmp(path, "parrot://cpp-counter/user/count") != 0 ||
      std::strcmp(key, "bin:u:Echo") != 0 || len != 1) return PL_ERR_PROTOCOL_VIOLATION;
  auto &counter = *static_cast<Counter *>(context);
  if (data[0] == 13) {
    ++counter.rejections;
    return PL_ERR_FORBIDDEN;
  }
  counter.total += data[0];
  if (counter.cancel) {
    size_t active = 0, limit = 0;
    uint8_t *out = nullptr;
    size_t size = 0;
    counter.observed_limit = pl_pending_status(&active, &limit) == 0 && active == 1 && limit == 1 &&
        pl_ask("/user/echo", "bin:u:Echo", data, len, &out, &size, 500) == -(100 + PL_ERR_OVERLOADED);
    pl_free(out);
    pl_cancel_request(counter.cancel);
  }
  return 0;
}

int main(int argc, char **argv) {
  if (argc != 2) return 2;
  const auto url = std::string("tcp://127.0.0.1:") + argv[1];
  if (pl_connect(url.c_str(), "cpp-counter", nullptr)) return 1;
  Counter counter;
  pl_set_on_tell(count, &counter);
  for (const uint8_t value : {7, 3}) {
    const int status = pl_tell_with_ack("/user/forward", "bin:u:Echo", &value, 1, 5000);
    if (status != 0 || counter.total != (value == 7 ? 7 : 10)) {
      std::fprintf(stderr, "value=%u status=%d total=%d\n", value, status, counter.total);
      return 1;
    }
  }
  if (pl_set_pending_limit(1) || pl_set_pending_limit(0) != -1 ||
      pl_set_pending_limit(PL_MAX_PENDING_CALLS + 1) != -1) return 1;
  const uint8_t value = 11;
  auto *before = pl_cancel_new();
  if (!before) return 1;
  pl_cancel_request(before);
  if (pl_tell_with_ack_cancelable("/user/forward", "bin:u:Echo", &value, 1, 3000, before) != PL_CANCELLED) return 1;
  pl_cancel_free(before);
  for (bool ask : {false, true}) {
    auto *token = pl_cancel_new();
    if (!token) return 1;
    counter.cancel = token;
    counter.observed_limit = false;
    uint8_t *out = nullptr;
    size_t len = 0;
    int rc = ask ? pl_ask_cancelable("/user/forward", "bin:u:Echo", &value, 1, &out, &len, 3000, token)
                 : pl_tell_with_ack_cancelable("/user/forward", "bin:u:Echo", &value, 1, 3000, token);
    counter.cancel = nullptr;
    pl_cancel_request(token);
    pl_cancel_free(token);
    size_t active = 9, limit = 0;
    const int status = pl_pending_status(&active, &limit);
    if (rc != PL_CANCELLED || out || len || !counter.observed_limit ||
        counter.total != (ask ? 32 : 21) || status || active || limit != 1) {
      std::fprintf(stderr, "%s cancel: rc=%d len=%zu out=%p overload=%d total=%d status=%d active=%zu limit=%zu\n",
                   ask ? "ASK" : "TELL", rc, len, static_cast<void *>(out), counter.observed_limit,
                   counter.total, status, active, limit);
      return 1;
    }
  }
  const uint8_t final = 3;
  const int final_status = pl_tell_with_ack("/user/forward", "bin:u:Echo", &final, 1, 3000);
  if (final_status || counter.total != 35) {
    std::fprintf(stderr, "after cancel: rc=%d total=%d\n", final_status, counter.total);
    return 1;
  }
  // A handler error stops the forwarding actor. Exercise rejection after its last success.
  const uint8_t rejected = 13;
  const int rejected_status = pl_tell_with_ack("/user/forward", "bin:u:Echo", &rejected, 1, 3000);
  if (rejected_status != -(100 + PL_ERR_FORBIDDEN) || counter.rejections != 1 || counter.total != 35) {
    std::fprintf(stderr, "rejection: rc=%d rejections=%d total=%d\n",
                 rejected_status, counter.rejections, counter.total);
    return 1;
  }
  std::printf("CABI-COMPLETION PASS total=35, rejected=13 status=%d\n", rejected_status);
  pl_close();
  std::puts("CABI-CANCEL PASS total=35, late receipts isolated, single slot reused");
}
