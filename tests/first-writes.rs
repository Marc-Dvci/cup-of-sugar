
/// 4,096 pages nobody has written, each written once, while another region maps the zero page: how often is anything unmapped for it?
#[test]
#[ignore = "needs root and the host module loaded"]
fn first_writes_to_memory_nobody_wrote() {
    let run = std::process::id();
    let control = crate::common::open().unwrap();
    let (other, reads) = mapped(&control, 16, &[], &format!("first-other-{run}"));
    assert_eq!(reads.page(0)[0], 0);
    let (fresh, writes) = mapped(&control, 4096, &[], &format!("first-fresh-{run}"));
    let count = |on: &str| std::fs::write("/sys/kernel/tracing/function_profile_enabled", on).unwrap();
    count("1");
    for index in 0..4096 {
        writes.write(index, 0x11);
    }
    count("0");
    assert_eq!(writes.page(4095)[100], 0x11);
    removed(&control, vec![(fresh, writes), (other, reads)]);
}
