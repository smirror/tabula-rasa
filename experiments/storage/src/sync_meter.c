// Linked only to the arm64 macOS benchmark. Observe the actual sync calls
// made by the binary and its libraries, including those in SQLite and Rust std.
#include <errno.h>
#include <fcntl.h>
#include <stdatomic.h>
#include <stdint.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>
#include <signal.h>
#include <limits.h>
#include <string.h>
#include <sys/uio.h>

// Only the isolated recovery child arms a fault. Its ledger is outside the
// scratch directory. Match both the current directory and the DB prefix, so
// neither pipes nor arbitrary file descriptors can be faulted.
static _Atomic unsigned fault;
static _Atomic uint64_t hits;
void selection_fault(unsigned kind) {
    if (kind) hits=0;
    fault=kind;
}
uint64_t selection_hits(void) { return hits; }
static int trial_fd(int fd) {
    if (fd<=2) return 0;
    char cwd[PATH_MAX], path[PATH_MAX];
    int saved=errno;
    int matched=getcwd(cwd,sizeof(cwd)) && strstr(cwd,"/storage-tmp-") &&
        fcntl(fd,F_GETPATH,path)==0 && strncmp(path,cwd,strlen(cwd))==0 &&
        strncmp(path+strlen(cwd),"/shared",7)==0;
    errno=saved;
    return matched;
}
static int fault_sync(int fd) {
    unsigned kind=fault;
    if ((kind!=1 && kind!=4) || !trial_fd(fd)) return 0;
    hits++;
    if (kind==4) raise(SIGSTOP);
    errno=EIO;
    return 1;
}
static int fault_write(int fd,size_t *size) {
    unsigned kind=fault;
    if ((kind!=2 && kind!=3) || !trial_fd(fd)) return 0;
    uint64_t previous=atomic_fetch_add(&hits,1);
    if (kind==2 && previous==0 && *size>1) {
        *size/=2;
        return 0;
    }
    errno=kind==2 ? EIO : ENOSPC;
    return 1;
}
static ssize_t app_write(int fd, const void *data, size_t n) {
    if (fault_write(fd,&n)) return -1;
    return write(fd,data,n);
}
static ssize_t app_pwrite(int fd, const void *data, size_t n, off_t off) {
    if (fault_write(fd,&n)) return -1;
    return pwrite(fd,data,n,off);
}
static ssize_t app_writev(int fd, const struct iovec *iov, int count) {
    if (count>0 && fault) {
        size_t n=iov[0].iov_len;
        if (fault_write(fd,&n)) return -1;
        if (n<iov[0].iov_len) return write(fd,iov[0].iov_base,n);
    }
    return writev(fd,iov,count);
}

// One measurement window per benchmark process. Counts/times are summed
// across threads, not fractions of wall time when syncs can overlap.
static _Atomic uint64_t counts[4][3];
static _Atomic int enabled;
void selection_start(void) {
    for (int i=0; i<4; i++) for (int j=0;j<3;j++) counts[i][j]=0;
    enabled=1;
}
void selection_stop(uint64_t *out) {
    enabled=0;
    for (int i=0; i<4; i++) for (int j=0;j<3;j++) *out++=counts[i][j];
}
static uint64_t now(void) { return clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW); }
static int observe(int op, uint64_t start, int result) {
    int saved = errno;
    uint64_t elapsed = now()-start;
    counts[op][0]++;
    counts[op][1]+=elapsed;
    counts[op][2]+=result!=0;
    errno=saved;
    return result;
}
static int app_fsync(int fd) {
    if (fault_sync(fd)) return -1;
    if (!enabled) return fsync(fd);
    uint64_t start = now();
    return observe(0, start, fsync(fd));
}
static int app_msync(void *addr, size_t len, int flags) {
    if (!enabled || !(flags & MS_SYNC)) return msync(addr, len, flags);
    uint64_t start = now();
    return observe(3, start, msync(addr,len,flags));
}
__attribute__((used)) static int app_flush(int fd, int op) {
    if (fault_sync(fd)) return -1;
    if (!enabled) return fcntl(fd,op,0);
    uint64_t start = now();
    return observe(op==F_FULLFSYNC ? 1 : 2, start, fcntl(fd,op,0));
}
// fcntl is variadic. Only the two flush operations take no payload; tail
// call the original with untouched stack/arguments for all other commands.
_Static_assert(F_FULLFSYNC==51 && F_BARRIERFSYNC==85, "unexpected SDK");
__attribute__((naked)) static int app_fcntl(int fd, int op, ...) {
    __asm__("cmp w1, #51\n b.eq 1f\n cmp w1, #85\n b.ne 2f\n 1: b _app_flush\n 2: b _fcntl");
}
__attribute__((used,section("__DATA,__interpose")))
static const struct { const void *observer; const void *original; } observers[] = {
    {app_fsync, fsync}, {app_fcntl, fcntl}, {app_msync, msync},
    {app_write, write}, {app_pwrite, pwrite}, {app_writev, writev}
};
