// SPDX-License-Identifier: AGPL-3.0-only
#include "parrot_lite.h"
#include <array>
#include <chrono>
#include <cstdio>
#include <cstring>
#include <fstream>
#include <string>
#include <vector>

struct Ledger {
  std::vector<unsigned> entries;
  unsigned rejected = 0;
};

static int update(const char *path, const char *key, const uint8_t *data, size_t size, void *context) {
  auto &ledger = *static_cast<Ledger *>(context);
  if (std::strcmp(path, "parrot://cpp.test/user/ledger") || std::strcmp(key, "bin:u:Echo") || size != 1)
    return PL_ERR_PROTOCOL_VIOLATION;
  if (data[0] == 255) {
    ++ledger.rejected;
    return PL_ERR_FORBIDDEN;
  }
  ledger.entries.push_back(data[0]);
  return 0;
}

int main(int argc, char **argv) {
  if (argc != 5) return 2;
  const auto url = std::string("tcp://127.0.0.1:") + argv[1];
  if (pl_connect_mtls(url.c_str(), "cpp.test", "rust.test", argv[2]) != 0) return 1;
  Ledger ledger;
  pl_set_on_tell(update, &ledger);
  if (!(std::ofstream(argv[3]) << "connected\n")) return 1;
  const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(30);
  // TLS can still be flushing a receipt after pl_poll returns.
  while (!std::ifstream(argv[4]) && std::chrono::steady_clock::now() < deadline) pl_poll(50);
  pl_close();
  if (!std::ifstream(argv[4])) return 1;
  if (ledger.rejected != 1 || ledger.entries.size() != 18 ||
      ledger.entries[0] != 7 || ledger.entries[1] != 3) return 1;
  std::array<unsigned, 4> rounds{};
  for (size_t pos = 2; pos < ledger.entries.size(); ++pos) {
    const unsigned value = ledger.entries[pos], lane = value / 16;
    if (lane >= rounds.size() || value % 16 != rounds[lane]) {
      std::fprintf(stderr, "C++ callback order mismatch at %zu: value=%u\n", pos, value);
      return 1;
    }
    ++rounds[lane];
  }
  for (auto count : rounds) if (count != 4) return 1;
  std::printf("CPP ledger:");
  for (auto value : ledger.entries) std::printf(" %u", value);
  std::printf("; rejected=1\n");
  return 0;
}
