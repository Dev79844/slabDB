//! Injects write failures with `RLIMIT_FSIZE`. The limit applies to the whole
//! process, so this file must contain one test only.

use slabdb::buffer::BufferManager;
use slabdb::storage::disk::DiskManager;
use slabdb::storage::page::{MAX_PAGE_SIZE, NUM_SIZE_CLASSES};

fn with_failing_writes<T>(f: impl FnOnce() -> T) -> T {
    // SAFETY: plain libc calls with valid pointers to local structs.
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        let mut old: libc::rlimit = std::mem::zeroed();
        assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut old), 0);
        let none = libc::rlimit { rlim_cur: 0, rlim_max: old.rlim_max };
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &none), 0);
        let result = f();
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &old), 0);
        result
    }
}

#[test]
fn a_failed_write_back_does_not_lose_the_page() {
    let dir = tempfile::tempdir().unwrap();
    let bm = BufferManager::new(DiskManager::open(dir.path()).unwrap(), MAX_PAGE_SIZE).unwrap();
    let small = bm.allocate_page(0).unwrap();
    let big = bm.allocate_page((NUM_SIZE_CLASSES - 1) as u8).unwrap();
    bm.fix_write(small).unwrap()[0] = 42;

    // The big page needs the full budget, so fixing it evicts the small one.
    with_failing_writes(|| {
        assert!(bm.flush_all().is_err());
        assert!(bm.fix_read(big).is_err());
    });

    drop(bm.fix_read(big).unwrap());
    assert_eq!(bm.fix_read(small).unwrap()[0], 42);
}
