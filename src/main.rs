use slabdb::buffer::BufferManager;
use slabdb::error::DbResult;
use slabdb::storage::disk::DiskManager;
use slabdb::storage::page::SlottedPage;

fn main() -> DbResult<()> {
    let disk = DiskManager::open("data")?;
    let bm = BufferManager::new(disk, 64 * 1024 * 1024)?; // 64 MiB budget

    let pid = bm.allocate_page(0)?;
    {
        let mut guard = bm.fix_write(pid)?;
        let mut page = SlottedPage::init(&mut guard[..]);
        page.insert(b"hello from slabdb")?;
    }
    bm.flush_all()?;

    let guard = bm.fix_read(pid)?;
    let page = SlottedPage::from_bytes(&guard[..]);
    println!("{:?} slot 0: {}", pid, String::from_utf8_lossy(page.get(0)?));
    println!("resident bytes: {}", bm.resident_bytes());
    Ok(())
}
