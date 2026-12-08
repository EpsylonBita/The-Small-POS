use super::*;

#[test]
#[serial_test::serial]
fn a_second_sale_can_use_the_slot_after_a_pending_edit_is_archived() {
    let _keyring = crate::tests::fake_keyring::install_seeded([(
        "terminal_id",
        "11111111-1111-4111-8111-111111111111",
    )]);
    let db = crate::tests::harness::TestDb::open();
    let conn = db.state.conn.lock().unwrap();
    let edit = edit_set_aside_fixture(&conn, "checkout_pending", true);
    let empty = set_aside_edit_write(&conn, &edit).unwrap();
    let mut sale = edit.clone();
    sale["expectedGeneration"] = empty["generation"].clone();
    sale["draft"] = json!({
        "schemaVersion": 1, "draftId": "new-sale", "checkoutRequestId": "new-sale",
        "phase": "editing", "context": {"editMode": false}, "cartItems": [], "state": {}
    });
    let occupied = write(&conn, &sale, false).unwrap();

    assert_eq!(
        write(&conn, &edit, false).unwrap_err(),
        "CHECKOUT_DRAFT_VERSION_CHANGED"
    );
    assert_eq!(
        park_candidate(&conn, &edit).err().as_deref(),
        Some("CHECKOUT_DRAFT_VERSION_CHANGED")
    );
    assert_eq!(load(&conn, &sale).unwrap(), occupied);
    let archived: String = conn
        .query_row(
            "SELECT draft_json FROM checkout_draft_archive_v1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&archived).unwrap(),
        edit["draft"]
    );
}
