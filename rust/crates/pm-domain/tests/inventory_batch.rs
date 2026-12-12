use pm_domain::{InventoryBatch, MAX_INVENTORY_PARTS};

#[test]
fn inventory_batch_indexes_are_zero_based_and_bounded() {
    let valid = |index, total| {
        InventoryBatch {
            id: "ab".repeat(16),
            index,
            total,
        }
        .is_valid()
    };

    assert!(!valid(0, 0));
    for total in 1..=MAX_INVENTORY_PARTS {
        assert!(valid(0, total), "total={total}");
        assert!(valid(total - 1, total), "total={total}");
        assert!(!valid(total, total), "total={total}");
    }
    assert!(!valid(0, MAX_INVENTORY_PARTS + 1));
    assert!(!valid(u16::MAX, 1));
}
