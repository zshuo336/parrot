// SPDX-License-Identifier: AGPL-3.0-only
#include "parrot_lite.h"
#include <nlohmann/json.hpp>
#include <array>
#include <charconv>
#include <cstdio>
#include <chrono>
#include <fstream>
#include <future>
#include <iostream>
#include <iterator>
#include <stdexcept>
#include <string>
#include <vector>

using Clock = std::chrono::steady_clock;
using Ns = std::chrono::nanoseconds;

using Interval = std::array<Ns::rep, 2>;
using Windows = std::vector<std::vector<Interval>>;

static Windows run_phase(const std::vector<uint8_t>& entries, size_t first,
                         size_t last, size_t writers, Ns::rep& elapsed) {
  std::vector<std::future<std::vector<Interval>>> tasks;
  // Destroy the promise before the futures if launching a worker fails.
  std::promise<Clock::time_point> start;
  auto release = start.get_future().share();
  for (size_t lane = 0; lane < writers; ++lane) {
    tasks.push_back(std::async(std::launch::async, [&, lane, release] {
      std::vector<Interval> windows;
      windows.reserve((last - first) / writers);
      const auto origin = release.get();
      for (size_t i = first + lane; i < last; i += writers) {
        uint8_t* reply = nullptr;
        size_t size = 0;
        const auto before = Clock::now();
        const int rc = pl_ask("/jvm/user/version-ledger", "bin:append", &entries[i], 1,
                              &reply, &size, 5000);
        const bool correct = rc == 0 && size == 1 && reply && *reply == entries[i];
        pl_free(reply);
        if (!correct) {
          throw std::runtime_error("unexpected receipt at entry " + std::to_string(i) +
                                   " (rc=" + std::to_string(rc) + ")");
        }
        windows.push_back({std::chrono::duration_cast<Ns>(before - origin).count(),
                           std::chrono::duration_cast<Ns>(Clock::now() - origin).count()});
      }
      return windows;
    }));
  }
  const auto origin = Clock::now();
  start.set_value(origin);
  Windows windows;
  for (auto& task : tasks) windows.push_back(task.get());
  elapsed = std::chrono::duration_cast<Ns>(Clock::now() - origin).count();
  size_t active = 0, limit = 0;
  if (pl_pending_status(&active, &limit) != 0 || active != 0 || limit < writers) {
    throw std::runtime_error("C++ pending calls did not retire");
  }
  return windows;
}

int main(int argc, char **argv) {
  if (argc != 5) return 2;
  const std::string lanes(argv[4]);
  if (lanes != "1" && lanes != "2" && lanes != "4" && lanes != "8") return 2;
  const size_t writers = static_cast<size_t>(std::stoi(lanes));
  std::ifstream input(argv[2], std::ios::binary);
  if (!input) return 2;
  std::vector<uint8_t> entries{std::istreambuf_iterator<char>(input), {}};
  const std::string warmup_arg = argv[3];
  size_t warmup = 0;
  const char *limit = warmup_arg.data() + warmup_arg.size();
  const auto parsed = std::from_chars(warmup_arg.data(), limit, warmup);
  if (input.bad() || parsed.ec != std::errc{} || parsed.ptr != limit || warmup >= entries.size()) return 2;

  if (!warmup || warmup % writers || (entries.size() - warmup) % writers) return 2;
  const std::string url = "tcp://127.0.0.1:" + std::string(argv[1]);
  const int connected = pl_connect_with_codec(url.c_str(), "ledger-writer-0", nullptr, nullptr, PL_CODEC_BIN);
  if (connected != 0) {
    std::cerr << "Wire connect failed: " << connected << '\n';
    return 1;
  }
  Windows windows;
  Ns::rep elapsed = 0;
  try {
    run_phase(entries, 0, warmup, writers, elapsed);
    windows = run_phase(entries, warmup, entries.size(), writers, elapsed);
  } catch (const std::exception& error) {
    pl_close();
    std::cerr << error.what() << '\n';
    return 1;
  }
  pl_close();
  std::ifstream status("/proc/self/status");
  long peak_kib = 0;
  for (std::string line; std::getline(status, line);)
    if (std::sscanf(line.c_str(), "VmHWM: %ld kB", &peak_kib) == 1) break;
  if (peak_kib <= 0) return 1;
  std::vector<Ns::rep> samples;
  for (const auto& lane : windows) {
    for (const auto& interval : lane) samples.push_back(interval[1] - interval[0]);
  }
  nlohmann::json result = {{"elapsed_ns", elapsed}, {"client_peak_kib", peak_kib},
                           {"connections", 1}, {"windows_ns", windows}, {"samples_ns", samples}};
  std::cout << result.dump() << '\n';
}
