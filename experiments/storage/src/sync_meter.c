// Linked only to the arm64 macOS benchmark. Observe the actual sync calls
// made by the binary and its libraries, including those in SQLite and Rust std.
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>

// Only the isolated recovery child arms a fault. Its ledger is outside the
// scratch directory. Match both the current directory and the DB prefix, so
// neither pipes nor arbitrary file descriptors can be faulted.
static _Atomic unsigned fault;
static _Atomic uint64_t hits, short_writes;
uint64_t selection_short_writes(void) { return short_writes; }
void selection_fault(unsigned kind) {
  if (kind) {
    hits = 0;
    short_writes = 0;
  }
  fault = kind;
}
uint64_t selection_hits(void) { return hits; }
static int trial_fd(int fd) {
  if (fd <= 2)
    return 0;
  char cwd[PATH_MAX], path[PATH_MAX];
  int saved = errno;
  int matched = getcwd(cwd, sizeof(cwd)) && strstr(cwd, "/storage-tmp-") &&
                fcntl(fd, F_GETPATH, path) == 0 &&
                strncmp(path, cwd, strlen(cwd)) == 0 &&
                strncmp(path + strlen(cwd), "/shared", 7) == 0;
  errno = saved;
  return matched;
}
static int fault_sync(int fd) {
  unsigned kind = fault;
  if ((kind != 1 && kind != 4) || !trial_fd(fd))
    return 0;
  hits++;
  if (kind == 4)
    raise(SIGSTOP);
  errno = EIO;
  return 1;
}
static int fault_write(int fd, size_t *size) {
  unsigned kind = fault;
  if ((kind != 2 && kind != 3) || !trial_fd(fd))
    return 0;
  uint64_t previous = atomic_fetch_add(&hits, 1);
  if (kind == 2 && previous == 0 && *size > 1) {
    *size /= 2;
    return 0;
  }
  errno = kind == 2 ? EIO : ENOSPC;
  return 1;
}
static ssize_t app_write(int fd, const void *data, size_t n) {
  size_t requested = n;
  if (fault_write(fd, &n))
    return -1;
  ssize_t result = write(fd, data, n);
  if (n < requested && result > 0)
    short_writes++;
  return result;
}
static ssize_t app_pwrite(int fd, const void *data, size_t n, off_t off) {
  size_t requested = n;
  if (fault_write(fd, &n))
    return -1;
  ssize_t result = pwrite(fd, data, n, off);
  if (n < requested && result > 0)
    short_writes++;
  return result;
}
static ssize_t app_writev(int fd, const struct iovec *iov, int count) {
  if (count > 0 && fault) {
    int i = 0;
    while (i < count && !iov[i].iov_len)
      i++;
    if (i == count)
      return writev(fd, iov, count);
    size_t n = iov[i].iov_len;
    if (fault_write(fd, &n))
      return -1;
    if (n < iov[i].iov_len) {
      ssize_t result = write(fd, iov[i].iov_base, n);
      if (result > 0)
        short_writes++;
      return result;
    }
  }
  return writev(fd, iov, count);
}

// One measurement window per benchmark process. Counts/times are summed
// across threads, not fractions of wall time when syncs can overlap.
// Count calls that entered during the window. Never hold the counter lock
// during I/O. On stop, wait for those calls to publish all three fields.
static uint64_t counts[4][3];
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t drained = PTHREAD_COND_INITIALIZER;
static unsigned pending;
static int enabled;
static int enter(void) {
  pthread_mutex_lock(&lock);
  int measure = enabled;
  pending += measure;
  pthread_mutex_unlock(&lock);
  return measure;
}
void selection_start(void) {
  pthread_mutex_lock(&lock);
  memset(counts, 0, sizeof counts);
  enabled = 1;
  pthread_mutex_unlock(&lock);
}
void selection_stop(uint64_t *out) {
  pthread_mutex_lock(&lock);
  enabled = 0;
  while (pending)
    pthread_cond_wait(&drained, &lock);
  memcpy(out, counts, sizeof counts);
  pthread_mutex_unlock(&lock);
}
static uint64_t now(void) { return clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW); }
static int observe(int op, uint64_t start, int result) {
  int saved = errno;
  uint64_t elapsed = now() - start;
  pthread_mutex_lock(&lock);
  counts[op][0]++;
  counts[op][1] += elapsed;
  counts[op][2] += result != 0;
  if (--pending == 0 && !enabled)
    pthread_cond_signal(&drained);
  pthread_mutex_unlock(&lock);
  errno = saved;
  return result;
}
static int app_fsync(int fd) {
  if (fault_sync(fd))
    return -1;
  if (!enter())
    return fsync(fd);
  uint64_t start = now();
  return observe(0, start, fsync(fd));
}
static int app_msync(void *addr, size_t len, int flags) {
  if (!(flags & MS_SYNC) || !enter())
    return msync(addr, len, flags);
  uint64_t start = now();
  return observe(3, start, msync(addr, len, flags));
}
__attribute__((used)) static int app_flush(int fd, int op) {
  if (fault_sync(fd))
    return -1;
  if (!enter())
    return fcntl(fd, op, 0);
  uint64_t start = now();
  return observe(op == F_FULLFSYNC ? 1 : 2, start, fcntl(fd, op, 0));
}
// fcntl is variadic. Only the two flush operations take no payload; tail
// call the original with untouched stack/arguments for all other commands.
_Static_assert(F_FULLFSYNC == 51 && F_BARRIERFSYNC == 85, "unexpected SDK");
__attribute__((naked)) static int app_fcntl(int fd, int op, ...) {
  __asm__("cmp w1, #51\n b.eq 1f\n cmp w1, #85\n b.ne 2f\n 1: b _app_flush\n "
          "2: b _fcntl");
}
__attribute__((used, section("__DATA,__interpose"))) static const struct {
  const void *observer;
  const void *original;
} observers[] = {{app_fsync, fsync},   {app_fcntl, fcntl},
                 {app_msync, msync},   {app_write, write},
                 {app_pwrite, pwrite}, {app_writev, writev}};
