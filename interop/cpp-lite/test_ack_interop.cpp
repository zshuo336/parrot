// SPDX-License-Identifier: AGPL-3.0-only
#include "parrot_lite.h"
#include <cstdio>
#include <cstring>
#include <string>

static int count(const char *path, const char *key, const uint8_t *data, size_t len, void *context) {
  if (std::strcmp(path, "parrot://cpp-counter/user/count") != 0 ||
      std::strcmp(key, "bin:u:Echo") != 0 || len != 1) return PL_ERR_PROTOCOL_VIOLATION;
  if (data[0] == 13) return PL_ERR_FORBIDDEN;
  *static_cast<int *>(context) += data[0];
  return 0;
}

int main(int argc, char **argv) {
  if (argc != 2) return 2;
  const auto url = std::string("tcp://127.0.0.1:") + argv[1];
  if (pl_connect(url.c_str(), "cpp-counter", nullptr)) return 1;
  int total = 0;
  pl_set_on_tell(count, &total);
  for (const uint8_t value : {7, 3, 13}) {
    const int status = pl_tell_with_ack("/user/forward", "bin:u:Echo", &value, 1, 5000);
    if ((value == 13 ? status >= 0 : status != 0) || total != (value == 7 ? 7 : 10)) {
      std::fprintf(stderr, "value=%u status=%d total=%d\n", value, status, total);
      return 1;
    }
  }
  pl_close();
  std::puts("CABI-COMPLETION PASS total=10, rejected=13");
}
