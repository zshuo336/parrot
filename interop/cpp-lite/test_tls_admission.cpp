// SPDX-License-Identifier: AGPL-3.0-only
// Stop a real TLS connect at either ownership handoff while the main thread
// closes or replaces it. Both wrappers delegate to the linked Rust library.
#define pl_tls_prepare gated_tls_prepare
#define pl_tls_start gated_tls_start
#define pl_tls_stop gated_tls_stop
#include "parrot_lite.cpp"
#undef pl_tls_prepare
#undef pl_tls_start
#undef pl_tls_stop

#include <cstdio>
#include <dirent.h>
#include <signal.h>

extern "C" PlTlsCredentials *pl_tls_prepare(const char *, const char *);
extern "C" int pl_tls_start(int, const PlTlsCredentials *, int *, PlTlsBridge **);
extern "C" void pl_tls_stop(PlTlsBridge *);

enum class Gate { None, Credentials, Bridge };
static thread_local Gate pause_at = Gate::None;
static thread_local bool close_write_side = false;
static std::mutex gate_mu;
static std::condition_variable gate_changed;
static bool entered = false, released = false;
static std::atomic<unsigned> bridges_started{0}, bridges_joined{0};
static std::atomic<bool> private_fds{true};

static void pause_caller(Gate point) {
  if (point != pause_at) return;
  std::unique_lock<std::mutex> lock(gate_mu);
  entered = true;
  gate_changed.notify_all();
  gate_changed.wait(lock, [] { return released; });
}

extern "C" PlTlsCredentials *gated_tls_prepare(const char *dir, const char *peer) {
  auto *credentials = pl_tls_prepare(dir, peer);
  if (credentials) pause_caller(Gate::Credentials);
  return credentials;
}
extern "C" int gated_tls_start(int fd, const PlTlsCredentials *config, int *local, PlTlsBridge **bridge) {
  const auto private_fd = [](int socket) {
    const int flags = ::fcntl(socket, F_GETFD);
    return flags >= 0 && (flags & FD_CLOEXEC);
  };
  if (close_write_side && ::shutdown(fd, SHUT_WR) != 0) std::abort();
  const int rc = pl_tls_start(fd, config, local, bridge);
  if (rc == 0) {
    ++bridges_started;
    if (!private_fd(fd) || !private_fd(*local)) private_fds = false;
    pause_caller(Gate::Bridge);
  }
  return rc;
}
extern "C" void gated_tls_stop(PlTlsBridge *bridge) {
  if (!bridge) return;
  pl_tls_stop(bridge);
  ++bridges_joined;
}

static void require(bool ok, const char *message) {
  if (!ok) { std::fprintf(stderr, "TLS admission: %s\n", message); std::exit(1); }
}

static void echo() {
  const uint8_t value = 42;
  uint8_t *reply = nullptr;
  size_t len = 0;
  const int rc = pl_ask("/user/echo", "bin:deploy::NEcho#v1", &value, 1, &reply, &len, 2000);
  const bool ok = rc == 0 && len == 1 && reply && reply[0] == value;
  pl_free(reply);
  require(ok, "replacement did not answer the business request");
}

static unsigned open_fds() {
  auto *directory = ::opendir("/dev/fd");
  require(directory != nullptr, "open fd inventory");
  unsigned count = 0;
  while (auto *entry = ::readdir(directory))
    if (entry->d_name[0] >= '0' && entry->d_name[0] <= '9') ++count;
  ::closedir(directory);
  return count;
}

int main(int argc, char **argv) {
  if (argc != 5) return 2;
  const std::string phase = argv[3], action = argv[4];
  const Gate gate = phase == "credentials" ? Gate::Credentials : Gate::Bridge;
  const auto connect = [&](const char *dir) {
    return pl_connect_mtls(argv[1], "reader.test", "server.test", dir);
  };
  require(connect(argv[2]) == 0, "initial connect");
  echo();
  pl_close();
  const auto baseline = open_fds();
  if (action == "write-shutdown") {
    close_write_side = true;
    require(connect(argv[2]) < 0, "handshake succeeded after write shutdown");
    close_write_side = false;
    require(connect(argv[2]) == 0, "reconnect after TLS write failure");
    echo();
    pl_close();
    struct sigaction disposition{};
    require(::sigaction(SIGPIPE, nullptr, &disposition) == 0 && disposition.sa_handler == SIG_DFL,
            "library changed host signal disposition");
    require(open_fds() == baseline && bridges_started == bridges_joined, "failed bridge retained resources");
    return 0;
  }
  int rc = -99;
  std::thread preparing([&] { pause_at = gate; rc = connect(argv[2]); });
  {
    std::unique_lock<std::mutex> lock(gate_mu);
    require(gate_changed.wait_for(lock, std::chrono::seconds(5), [] { return entered; }),
            "connect did not reach handoff");
  }
  if (action == "replace") {
    require(connect(argv[2]) == 0, "new connect");
    echo();
  } else if (action == "invalid") {
    const std::string missing = std::string(argv[2]) + "/missing";
    require(connect(missing.c_str()) == -1, "invalid credentials accepted");
  } else {
    pl_close();
  }
  {
    std::lock_guard<std::mutex> lock(gate_mu);
    released = true;
  }
  gate_changed.notify_all();
  preparing.join();
  std::printf("%s %s pending connect returned %d\n", phase.c_str(), action.c_str(), rc);
  require(rc == (action == "invalid" ? 0 : -2), "unexpected pending connect result");
  if (action == "close") {
    size_t active = 0, limit = 0;
    require(pl_pending_status(&active, &limit) == -2, "closed connection reopened");
    require(connect(argv[2]) == 0, "reconnect after close");
  }
  echo();
  pl_close();
  require(open_fds() == baseline, "descriptors retained after join and close");
  require(bridges_started == bridges_joined, "TLS worker not joined");
  require(private_fds, "transport descriptor lacks close-on-exec");
}
