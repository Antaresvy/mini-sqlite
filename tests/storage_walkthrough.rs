use mini_sqlite::storage::io::{FaultInjectionStorage, Storage};

#[test]
fn unsynced_bytes_are_lost() {
    let storage = FaultInjectionStorage::new();
    storage.write_at(0, b"OLD").unwrap();
    storage.sync().unwrap();
    storage.write_at(0, b"NEW").unwrap();

    assert_eq!(storage.volatile_bytes(), b"NEW");
    assert_eq!(storage.durable_bytes(), b"OLD");
    storage.simulate_power_loss();

    let mut buf = [0u8; 3];
    storage.read_at(0, &mut buf).unwrap();
    assert_eq!(&buf, b"OLD");
}
