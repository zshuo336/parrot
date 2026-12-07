// SPDX-License-Identifier: AGPL-3.0-only
#include "parrot_lite.h"
#include <nlohmann/json.hpp>
#include <array>
#include <charconv>
#include <cstdio>
#include <chrono>
#include <fstream>
#include <iostream>
#include <iterator>
#include <string>
#include <vector>

using Clock = std::chrono::steady_clock;
using Ns = std::chrono::nanoseconds;

int main(int argc, char **argv) {
  if (argc != 5 || std::string(argv[4]) != "1") return 2;
  std::ifstream input(argv[2], std::ios::binary);
  if (!input) return 2;
  std::vector<uint8_t> entries{std::istreambuf_iterator<char>(input), {}};
  const std::string warmup_arg = argv[3];
  size_t warmup = 0;
  const char *limit = warmup_arg.data() + warmup_arg.size();
  const auto parsed = std::from_chars(warmup_arg.data(), limit, warmup);
  if (input.bad() || parsed.ec != std::errc{} || parsed.ptr != limit || warmup >= entries.size()) return 2;

  std::vector<std::array<Ns::rep, 2>> windows;
  std::vector<Ns::rep> samples;
  windows.reserve(entries.size() - warmup);
  samples.reserve(entries.size() - warmup);
  const std::string url = "tcp://127.0.0.1:" + std::string(argv[1]);
  const int connected = pl_connect_with_codec(url.c_str(), "ledger-writer-0", nullptr, nullptr, PL_CODEC_BIN);
  if (connected != 0) {
    std::cerr << "Wire connect failed: " << connected << '\n';
    return 1;
  }
  Clock::time_point start;
  for (size_t i = 0; i < entries.size(); ++i) {
    if (i == warmup) start = Clock::now();
    uint8_t *reply = nullptr;
    size_t size = 0;
    const auto before = Clock::now();
    const int rc = pl_ask("/jvm/user/version-ledger", "bin:append", &entries[i], 1, &reply, &size, 5000);
    const bool correct = rc == 0 && size == 1 && reply && *reply == entries[i];
    pl_free(reply);
    if (!correct) {
      pl_close();
      std::cerr << "Unexpected receipt at entry " << i << " (rc=" << rc << ")\n";
      return 1;
    }
    if (i >= warmup) {
      const auto end = std::chrono::duration_cast<Ns>(Clock::now() - start).count();
      const auto begin = std::chrono::duration_cast<Ns>(before - start).count();
      windows.push_back({begin, end});
      samples.push_back(end - begin);
    }
  }
  const auto elapsed = std::chrono::duration_cast<Ns>(Clock::now() - start).count();
  pl_close();
  std::ifstream status("/proc/self/status");
  long peak_kib = 0;
  for (std::string line; std::getline(status, line);)
    if (std::sscanf(line.c_str(), "VmHWM: %ld kB", &peak_kib) == 1) break;
  if (peak_kib <= 0) return 1;
  nlohmann::json result = {{"elapsed_ns", elapsed}, {"client_peak_kib", peak_kib},
                           {"windows_ns", nlohmann::json::array({windows})}, {"samples_ns", samples}};
  std::cout << result.dump() << '\n';
}
