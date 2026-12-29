#[cfg(target_os = "macos")]
pub fn cpu_ns() -> Option<u64> {
    unsafe extern "C" {
        fn clock_gettime_nsec_np(clock: u32) -> u64;
    }
    // Darwin CLOCK_THREAD_CPUTIME_ID, no pointer arguments.
    Some(unsafe { clock_gettime_nsec_np(16) })
}
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
pub fn cpu_ns() -> Option<u64> {
    unsafe extern "C" {
        fn clock_gettime(clock: i32, ts: *mut [i64; 2]) -> i32;
    }
    let mut ts = [0; 2];
    // Linux CLOCK_THREAD_CPUTIME_ID; timespec is two longs on LP64.
    (unsafe { clock_gettime(3, &mut ts) } == 0).then(|| (ts[0] * 1_000_000_000 + ts[1]) as u64)
}
#[cfg(not(any(
    target_os = "macos",
    all(target_os = "linux", target_pointer_width = "64")
)))]
pub fn cpu_ns() -> Option<u64> {
    None
}

// Count SQLite's requests, not physical device traffic or system calls. The
// bundled unix VFS still performs all I/O, locking and durability operations.
pub mod vfs {
    use anyhow::{Result, ensure};
    use rusqlite::ffi::{self, sqlite3_file, sqlite3_io_methods, sqlite3_vfs};
    use std::{
        cell::Cell,
        ffi::{c_char, c_void},
        time::Instant,
    };

    #[derive(Default, Clone, Copy, Debug, serde::Serialize)]
    pub struct Io {
        pub reads: u64,
        pub read_bytes: u64,
        pub read_ns: u64,
        pub writes: u64,
        pub write_bytes: u64,
        pub write_ns: u64,
        pub syncs: u64,
        pub sync_ns: u64,
    }
    thread_local! { static IO: Cell<Io> = Cell::default(); }
    pub fn take() -> Io {
        IO.take()
    }

    // SQLite owns each file from successful xOpen through xClose. Only our
    // callbacks cast pMethods back to this allocation (first field, repr C).
    #[repr(C)]
    struct Probe {
        methods: sqlite3_io_methods,
        original: *const sqlite3_io_methods,
    }
    unsafe fn original(f: *mut sqlite3_file) -> &'static sqlite3_io_methods {
        // The bundled unix VFS uses static const method tables.
        unsafe { &*(*(*f).pMethods.cast::<Probe>()).original }
    }
    unsafe extern "C" fn close(f: *mut sqlite3_file) -> i32 {
        unsafe {
            let probe = Box::from_raw((*f).pMethods.cast_mut().cast::<Probe>());
            (*f).pMethods = probe.original;
            ((*probe.original).xClose.unwrap())(f)
        }
    }
    unsafe extern "C" fn read(f: *mut sqlite3_file, buf: *mut c_void, n: i32, off: i64) -> i32 {
        let start = Instant::now();
        let rc = unsafe { (original(f).xRead.unwrap())(f, buf, n, off) };
        let mut io = IO.get();
        io.read_ns += start.elapsed().as_nanos() as u64;
        io.reads += 1;
        io.read_bytes += n as u64;
        IO.set(io);
        rc
    }
    unsafe extern "C" fn write(f: *mut sqlite3_file, buf: *const c_void, n: i32, off: i64) -> i32 {
        let start = Instant::now();
        let rc = unsafe { (original(f).xWrite.unwrap())(f, buf, n, off) };
        let mut io = IO.get();
        io.write_ns += start.elapsed().as_nanos() as u64;
        io.writes += 1;
        io.write_bytes += n as u64;
        IO.set(io);
        rc
    }
    unsafe extern "C" fn sync(f: *mut sqlite3_file, flags: i32) -> i32 {
        let start = Instant::now();
        let rc = unsafe { (original(f).xSync.unwrap())(f, flags) };
        let mut io = IO.get();
        io.syncs += 1;
        io.sync_ns += start.elapsed().as_nanos() as u64;
        IO.set(io);
        rc
    }
    unsafe extern "C" fn open(
        _: *mut sqlite3_vfs,
        path: *const c_char,
        f: *mut sqlite3_file,
        flags: i32,
        out: *mut i32,
    ) -> i32 {
        unsafe {
            let unix = ffi::sqlite3_vfs_find(c"unix".as_ptr());
            let rc = ((*unix).xOpen.unwrap())(unix, path, f, flags, out);
            if rc == ffi::SQLITE_OK {
                let original = (*f).pMethods;
                let methods = sqlite3_io_methods {
                    xRead: Some(read),
                    xWrite: Some(write),
                    xSync: Some(sync),
                    xClose: Some(close),
                    ..*original
                };
                (*f).pMethods = Box::into_raw(Box::new(Probe { methods, original })).cast();
            }
            rc
        }
    }
    pub fn install() -> Result<()> {
        // Register once before opening any DB or starting threads. SQLite
        // retains the VFS pointer for the lifetime of this standalone process.
        unsafe {
            let unix = ffi::sqlite3_vfs_find(c"unix".as_ptr());
            ensure!(
                !unix.is_null() && unix == ffi::sqlite3_vfs_find(std::ptr::null()),
                "expected default unix VFS"
            );
            let probe = Box::new(sqlite3_vfs {
                zName: c"p9-count".as_ptr(),
                xOpen: Some(open),
                ..*unix
            });
            ensure!(
                ffi::sqlite3_vfs_register(Box::into_raw(probe), 1) == ffi::SQLITE_OK,
                "VFS registration failed"
            );
        }
        Ok(())
    }
}
