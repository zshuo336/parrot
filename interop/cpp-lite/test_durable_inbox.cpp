// SPDX-License-Identifier: AGPL-3.0-only
#include "parrot_inbox.h"
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <string>
#include <string_view>
#include <thread>

namespace fs = std::filesystem;
struct Context { fs::path root; bool hold; };

static void require(bool condition, const char *why) {
  if (!condition) { std::fprintf(stderr, "C++ inbox check failed: %s\n", why); std::exit(1); }
}
static void publish(const fs::path &path, unsigned value) {
  const auto tmp = path.string() + ".tmp";
  std::ofstream file(tmp);
  file << value;
  file.close();
  require(file.good(), "write marker");
  fs::rename(tmp, path);
}
static std::string_view view(pl_inbox_bytes bytes) {
  return {reinterpret_cast<const char *>(bytes.data), bytes.len};
}
static int add(pl_inbox_bytes state, const pl_inbox_message *m, pl_inbox_update *update, void *user) noexcept {
  try {
    auto &context = *static_cast<Context *>(user);
    if (view(m->session) == "bad-transition") {
      if (m->payload.len != 1) return 1;
      const uint8_t value[] = {99, 99};
      switch (m->payload.data[0]) {
        case 1: return 0; // Success without a state.
        case 2: pl_inbox_set_state(update, {value, 2}); return 0; // Ignore an oversized write.
        case 3: pl_inbox_set_state(update, {value, 1}); pl_inbox_set_state(update, {value, 1}); return 0;
        case 4: pl_inbox_set_state(update, {value, 1}); return 1; // Fail after staging a value.
        default: return 1;
      }
    }
    if (state.len != 1 || view(m->source) != "rust.test" || view(m->session) != "ledger" ||
        view(m->type_key) != "counter:add" || m->payload.len != 1) return 1;
    if (context.hold && m->sequence == 1) {
      publish(context.root / "in-handler", 1);
      while (!fs::exists(context.root / "disconnected"))
        std::this_thread::sleep_for(std::chrono::milliseconds(5));
    }
    const unsigned sum = state.data[0] + m->payload.data[0];
    if (sum > 255) return 1;
    const auto next = static_cast<uint8_t>(sum);
    return pl_inbox_set_state(update, {&next, 1});
  } catch (...) { return 1; }
}
static uint8_t snapshot(pl_inbox *box, uint64_t *revision) {
  size_t len = 0;
  require(pl_inbox_snapshot(box, nullptr, 0, &len, revision) == -4 && len == 1, "size query");
  uint8_t state = 0;
  require(pl_inbox_snapshot(box, &state, 1, &len, revision) == 0 && len == 1, "read state");
  return state;
}
int main(int argc, char **argv) {
  if (argc != 3) return 2;
  const std::string phase = argv[2];
  Context context{argv[1], phase == "commit"};
  const auto storage = (context.root / "inbox").string(), tls = (context.root / "tls").string();
  const char *grants[] = {"rust.test"};
  const uint8_t initial = 0;
  pl_inbox *box = nullptr;
  uint16_t port = 0;
  require(pl_inbox_open(storage.c_str(), "cpp.test", "127.0.0.1:0", "/counter", tls.c_str(), grants, 1,
                        {&initial, 1}, 1, add, &context, &box, &port) == 0 && port != 0, "open");
  uint64_t revision = 0;
  const uint8_t expected = phase == "commit" ? 0 : (phase == "recover" ? 7 : 10);
  require(snapshot(box, &revision) == expected, "recovered business state");
  if (phase == "inspect") {
    require(revision == 2, "exactly two committed transitions");
  } else {
    publish(context.root / "port", port);
    if (phase == "commit") {
      while (snapshot(box, &revision) == 0) std::this_thread::sleep_for(std::chrono::milliseconds(5));
      require(snapshot(box, &revision) == 7 && revision == 1, "commit before crash");
      std::_Exit(86);
    }
    while (!fs::exists(context.root / "finish"))
      std::this_thread::sleep_for(std::chrono::milliseconds(5));
    require(snapshot(box, &revision) == 10 && revision == 2, "post-replay business state");
  }
  require(pl_inbox_close(box) == 0, "join receiver");
}
