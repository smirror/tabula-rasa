// Run in a disposable storage-tmp-* directory on macOS arm64.
#include "src/sync_meter.c"
#include <assert.h>
#include <sched.h>

static void *stop_window(void *out) {
  selection_stop(out);
  return NULL;
}

int main(void) {
  uint64_t out[12];
  pthread_t worker;
  selection_start();
  assert(enter());
  uint64_t start = now();
  assert(pthread_create(&worker, NULL, stop_window, out) == 0);
  // Hold one measured call open until the other thread closes admission.
  for (;;) {
    pthread_mutex_lock(&lock);
    int closed = !enabled;
    pthread_mutex_unlock(&lock);
    if (closed)
      break;
    sched_yield();
  }
  assert(!enter());
  assert(observe(0, start, -1) == -1);
  assert(pthread_join(worker, NULL) == 0);
  assert(out[0] == 1 && out[1] > 0 && out[2] == 1);

  int fd = open("shared", O_CREAT | O_EXCL | O_WRONLY, 0600);
  assert(fd >= 0);
  selection_fault(2);
  assert(app_write(fd, "x", 1) == -1 && errno == EIO);
  assert(selection_hits() == 1 && selection_short_writes() == 0);
  selection_fault(2);
  struct iovec vec[2] = {{"", 0}, {"test", 4}};
  assert(app_writev(fd, vec, 2) == 2);
  assert(selection_short_writes() == 1);
  assert(app_pwrite(fd, "test", 4, 0) == -1 && errno == EIO);
  selection_fault(0);
  assert(close(fd) == 0);
  return 0;
}
