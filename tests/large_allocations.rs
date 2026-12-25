#[test]
fn a_large_block_gets_its_own_mapping_even_after_a_larger_one_was_freed() {
    let mapped = || unsafe { libc::mallinfo2() }.hblkhd;
    eclipse::runtime::map_large_allocations_separately().expect("glibc takes the threshold");
    drop(std::hint::black_box(vec![1_u8; 8 << 20]));
    let before = mapped();
    let block = std::hint::black_box(vec![1_u8; 256 << 10]);
    assert!(
        mapped() >= before + (256 << 10),
        "a 256 KiB block came from the heap: {} -> {} mapped bytes",
        before,
        mapped()
    );
    drop(block);
    assert_eq!(mapped(), before, "freeing the block returns its mapping");
}
