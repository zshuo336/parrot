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
struct Context {
  fs::path root;
  std::string phase;
  uint8_t scratch = 0;
};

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
      require(view(m->source) == "rust.test" && view(m->type_key) == "counter:add" &&
              m->sequence == 1 && m->payload.len == 1 && state.len == 1 && state.data[0] == 10,
              "rejected delivery changed state or stream position");
      const uint8_t value[] = {99, 99};
      switch (m->payload.data[0]) {
        case 1: return 0; // Success without a state.
        case 2:
          require(pl_inbox_set_state(update, {value, 2}) == -4, "oversized state");
          require(pl_inbox_set_state(update, {value, 1}) == -1, "retry after oversized state");
          return 0;
        case 3:
          require(pl_inbox_set_state(update, {value, 1}) == 0, "stage first state");
          require(pl_inbox_set_state(update, {value, 1}) == -1, "duplicate write");
          return 0;
        case 4:
          if (fs::exists(context.root / "allow-retry")) break;
          require(pl_inbox_set_state(update, {value, 1}) == 0, "stage before business refusal");
          return 1;
        default: return 1;
      }
    } else {
      if (state.len != 1 || view(m->source) != "rust.test" || view(m->session) != "ledger" ||
          view(m->type_key) != "counter:add" || m->payload.len != 1) return 1;
      if (m->sequence == 1) {
        require(state.data[0] == 0 && m->payload.data[0] == 7, "original pending input");
        if (context.phase == "commit" || context.phase == "admit") {
          publish(context.root / "in-handler", 1);
          while (context.phase == "admit" || !fs::exists(context.root / "disconnected"))
            std::this_thread::sleep_for(std::chrono::milliseconds(5));
        } else {
          require(!fs::exists(context.root / "port"), "recovery before serving");
          if (context.phase == "reject-recovery") {
            publish(context.root / "rejected-recovery", 1);
            return 1;
          }
          require(context.phase == "recover-admit", "duplicate committed transition");
        }
      } else {
        require(m->sequence == 2 && state.data[0] == 7 && m->payload.data[0] == 3, "next input");
      }
    }
    const unsigned sum = state.data[0] + m->payload.data[0];
    if (sum > 255) return 1;
    context.scratch = static_cast<uint8_t>(sum);
    const int result = pl_inbox_set_state(update, {&context.scratch, 1});
    context.scratch = 255;
    return result;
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
  Context context{argv[1], phase};
  const auto storage = (context.root / "inbox").string(), tls = (context.root / "tls").string();
  const char *grants[] = {"rust.test"};
  const uint8_t initial = 0;
  pl_inbox *box = nullptr;
  uint16_t port = 0;
  const int opened = pl_inbox_open(storage.c_str(), "cpp.test", "127.0.0.1:0", "/counter",
                                   tls.c_str(), grants, 1, {&initial, 1}, 1, add, &context, &box, &port);
  if (phase == "reject-recovery") {
    require(opened == -5 && !box && !port && fs::exists(context.root / "rejected-recovery"),
            "failed recovery must reject open");
    return 0;
  }
  require(opened == 0 && port != 0 && box, "open");
  uint64_t revision = 0;
  if (phase == "inspect") {
    require(snapshot(box, &revision) == 14 && revision == 3, "durable retry commit");
  } else {
    const bool first = phase == "commit" || phase == "admit";
    require(snapshot(box, &revision) == (first ? 0 : 7) && revision == (first ? 0u : 1u),
            "recovered business state and revision");
    publish(context.root / "port", port);
    if (phase == "admit") {
      while (!fs::exists(context.root / "disconnected"))
        std::this_thread::sleep_for(std::chrono::milliseconds(5));
      require(snapshot(box, &revision) == 0 && revision == 0, "crash before commit");
      std::_Exit(86);
    }
    if (phase == "commit") {
      while (snapshot(box, &revision) == 0) std::this_thread::sleep_for(std::chrono::milliseconds(5));
      require(snapshot(box, &revision) == 7 && revision == 1, "commit before crash");
      std::_Exit(86);
    }
    while (!fs::exists(context.root / "finish"))
      std::this_thread::sleep_for(std::chrono::milliseconds(5));
    require(snapshot(box, &revision) == 14 && revision == 3, "post-retry business state");
  }
  require(pl_inbox_close(box) == 0, "join receiver");
}
