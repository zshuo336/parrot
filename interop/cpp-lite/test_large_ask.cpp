// SPDX-License-Identifier: AGPL-3.0-only
#include "parrot_lite.h"
#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <thread>
#include <vector>
#include <sys/resource.h>
#if defined(__GLIBC__)
#include <malloc.h>
#if __GLIBC_PREREQ(2, 33)
#define PL_MEASURE_GLIBC_HEAP
#endif
#endif

using Clock = std::chrono::steady_clock;
constexpr char node[] = "cpp-large";
constexpr char key[] = "bin:u:Echo";
constexpr char echo[] = "/user/echo";

static size_t payload_limit(const char *path) {
  // Negotiated 1 MiB body minus fixed header, path, key and ASK reply address.
  return (1u << 20) - 28 - std::strlen(path) - std::strlen(key) - 4 - std::strlen(node) - 5;
}

static long long heap_bytes() {
#ifdef PL_MEASURE_GLIBC_HEAP
  const auto info = mallinfo2();
  return static_cast<long long>(info.uordblks) + static_cast<long long>(info.hblkhd);
#else
  return -1;
#endif
}

static long peak_rss_kib() {
  rusage usage{};
  if (getrusage(RUSAGE_SELF, &usage)) return -1;
#ifdef __APPLE__
  return usage.ru_maxrss / 1024;
#else
  return usage.ru_maxrss;
#endif
}

struct Sample {
  long long before = -1, waiting = -1;
  unsigned calls = 0;
};
static int sample_heap(const char *path, const char *type, const uint8_t *data, size_t len, void *ptr) {
  if (std::strcmp(path, "parrot://cpp-large/user/sample") || std::strcmp(type, key) ||
      len != 1 || data[0] != 1) return PL_ERR_PROTOCOL_VIOLATION;
  auto &sample = *static_cast<Sample *>(ptr);
  ++sample.calls;
  sample.waiting = heap_bytes();
  return 0;
}

static bool checked_ask(const char *path, const std::vector<uint8_t> &input) {
  uint8_t *reply = nullptr;
  size_t n = 0;
  const int rc = pl_ask(path, key, input.data(), input.size(), &reply, &n, 10000);
  const bool ok = rc == 0 && n == input.size() && reply && !std::memcmp(input.data(), reply, n);
  if (!ok) std::fprintf(stderr, "large echo failed rc=%d sent=%zu received=%zu\n", rc, input.size(), n);
  pl_free(reply);
  return ok;
}

int main(int argc, char **argv) {
  if (argc != 2) return 2;
  const auto url = std::string("tcp://127.0.0.1:") + argv[1];
  if (pl_connect(url.c_str(), node, nullptr) || pl_set_pending_limit(4)) return 1;
  Sample sample;
  pl_set_on_tell(sample_heap, &sample);
  {
    const char path[] = "/user/measured";
    std::vector<uint8_t> request(payload_limit(path), 0x73);
    sample.before = heap_bytes();
    if (!checked_ask(path, request) || sample.calls != 1) return 1;
  }
  pl_set_on_tell(nullptr, nullptr);
  if (sample.before >= 0) {
    const auto retained = sample.waiting - sample.before;
    std::printf("waiting_heap_delta_bytes=%lld\n", retained);
    // Allow small allocator and protocol bookkeeping while the peer owns the request.
    if (retained > 256 * 1024) {
      std::fprintf(stderr, "completed write retained large request storage\n");
      return 1;
    }
  }

  const size_t bytes = payload_limit(echo);
  const char *mode = std::getenv("PL_CPP_LARGE_SOAK");
  const bool soak = mode && std::strcmp(mode, "1") == 0;
  std::array<std::thread, 4> workers;
  std::array<uint64_t, 4> counts{};
  std::atomic<bool> failed{false};
  const auto start = Clock::now();
  const auto until = start + std::chrono::seconds(120);
  for (size_t lane = 0; lane < workers.size(); ++lane) {
    workers[lane] = std::thread([&, lane] {
      std::vector<uint8_t> request(bytes);
      for (size_t i = 0; i < bytes; ++i) request[i] = static_cast<uint8_t>(i * 31 + lane);
      do {
        const auto seq = ++counts[lane];
        std::memcpy(request.data(), &seq, sizeof(seq));
        std::memcpy(request.data() + bytes - sizeof(seq), &seq, sizeof(seq));
        if (!checked_ask(echo, request)) failed = true;
      } while (!failed && (soak ? Clock::now() < until : counts[lane] < 8));
    });
  }
  for (auto &worker : workers) worker.join();
  uint64_t requests = 0;
  for (const auto count : counts) requests += count;
  const double seconds = std::chrono::duration<double>(Clock::now() - start).count();
  size_t active = 0, limit = 0;
  if (failed || pl_pending_status(&active, &limit) || active != 0 || limit != 4) return 1;
  pl_close();
  std::printf("CABI-LARGE PASS requests=%llu payload_bytes=%zu seconds=%.3f request_MiB_s=%.2f client_peak_rss_KiB=%ld active=%zu limit=%zu\n",
              static_cast<unsigned long long>(requests), bytes, seconds,
              requests * static_cast<double>(bytes) / 1048576 / seconds, peak_rss_kib(), active, limit);
}
