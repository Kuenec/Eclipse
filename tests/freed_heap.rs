const BLOCK_BYTES: usize = 64 << 10;
const BLOCKS: usize = 512;

fn resident_bytes() -> usize {
    let statm = std::fs::read_to_string("/proc/self/statm").expect("read /proc/self/statm");
    let pages: usize = statm
        .split_whitespace()
        .nth(1)
        .and_then(|pages| pages.parse().ok())
        .expect("resident pages");
    pages * rustix::param::page_size()
}

#[test]
fn memory_freed_below_a_live_block_goes_back_to_the_system() {
    let blocks: Vec<Vec<u8>> = (0..BLOCKS).map(|_| vec![1; BLOCK_BYTES]).collect();
    let live = std::hint::black_box(vec![1_u8; BLOCK_BYTES]);
    drop(std::hint::black_box(blocks));

    let held = resident_bytes();
    eclipse::runtime::return_freed_heap();
    let returned = held.saturating_sub(resident_bytes());

    assert!(
        returned >= BLOCKS * BLOCK_BYTES * 3 / 4,
        "only {returned} of {} freed bytes were returned",
        BLOCKS * BLOCK_BYTES
    );
    drop(live);
}
