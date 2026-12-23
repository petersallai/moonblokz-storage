/*! Backend conformance tests that validate shared storage trait semantics. */

#[cfg(test)]
mod tests {
    use crate::{MoonblokzStorage, StorageError, StorageTrait};
    use moonblokz_chain_types::{Block, MAX_BLOCK_SIZE};
    use moonblokz_crypto::PRIVATE_KEY_SIZE;

    #[cfg(feature = "backend-memory")]
    const TEST_STORAGE_SIZE: usize = 8 * MAX_BLOCK_SIZE;
    #[cfg(feature = "backend-rp2040")]
    const TEST_STORAGE_SIZE: usize = (crate::CONTROL_PLANE_COUNT + 2) * 4096;
    #[cfg(feature = "backend-rp2040")]
    const TEST_INVALID_INDEX: u32 = ((TEST_STORAGE_SIZE / crate::backend_rp2040::FLASH_PAGE_SIZE)
        * crate::backend_rp2040::BLOCKS_PER_PAGE) as u32;
    #[cfg(feature = "backend-memory")]
    const TEST_CONTROL_PLANE_ENTRY_SIZE: usize =
        1 + 1 + PRIVATE_KEY_SIZE + 4 + 1 + crate::INIT_PARAMS_SIZE + 4 + MAX_BLOCK_SIZE + 4;
    #[cfg(feature = "backend-memory")]
    const TEST_CONTROL_PLANE_RESERVED_BYTES: usize =
        crate::CONTROL_PLANE_COUNT * TEST_CONTROL_PLANE_ENTRY_SIZE;
    #[cfg(feature = "backend-memory")]
    const TEST_INVALID_INDEX: u32 = if TEST_STORAGE_SIZE > TEST_CONTROL_PLANE_RESERVED_BYTES {
        // A memory slot is the block area plus its flag byte (DEC-427).
        ((TEST_STORAGE_SIZE - TEST_CONTROL_PLANE_RESERVED_BYTES) / (MAX_BLOCK_SIZE + 1)) as u32
    } else {
        0
    };

    #[cfg(feature = "backend-memory")]
    fn new_backend() -> MoonblokzStorage<TEST_STORAGE_SIZE> {
        MoonblokzStorage::<TEST_STORAGE_SIZE>::new()
    }

    #[cfg(feature = "backend-rp2040")]
    fn new_backend() -> MoonblokzStorage<TEST_STORAGE_SIZE> {
        MoonblokzStorage::<TEST_STORAGE_SIZE>::new_for_tests(0).unwrap_or_else(|_| unreachable!())
    }

    fn block_from_marker(marker: u8) -> Block {
        let mut bytes = [0u8; MAX_BLOCK_SIZE];
        bytes[0] = 1;
        bytes[1] = marker;
        let block_result = Block::from_bytes(&bytes);
        assert!(block_result.is_ok());
        match block_result {
            Ok(value) => value,
            Err(_) => unreachable!(),
        }
    }

    /// DEC-426 / DEC-427: the slot flag is written with its block and read
    /// back with it, on every backend; a later write of the same slot replaces
    /// both.
    #[test]
    fn conformance_the_slot_flag_round_trips_with_its_block() {
        let mut storage = new_backend();
        assert!(
            storage
                .init([1u8; PRIVATE_KEY_SIZE], 1, [0u8; crate::INIT_PARAMS_SIZE])
                .is_ok()
        );
        let mut out = [0u8; MAX_BLOCK_SIZE];
        assert!(storage.save_block(0, &block_from_marker(61), true).is_ok());
        assert!(storage.save_block(1, &block_from_marker(62), false).is_ok());
        assert!(matches!(storage.read_block_into(0, &mut out), Ok(true)));
        assert_eq!(out[1], 61);
        assert!(matches!(storage.read_block_into(1, &mut out), Ok(false)));
        assert_eq!(out[1], 62);

        assert!(storage.save_block(0, &block_from_marker(63), false).is_ok());
        assert!(matches!(storage.read_block_into(0, &mut out), Ok(false)));
        assert_eq!(out[1], 63);
        assert!(storage.save_block(1, &block_from_marker(64), true).is_ok());
        assert!(matches!(storage.read_block_into(1, &mut out), Ok(true)));
        assert_eq!(out[1], 64);
    }

    /// DEC-581: a mark leaves the block and its flag, in both neighbouring
    /// slots; the neighbour's save keeps it, the slot's own save clears it. An
    /// empty slot is unmarked, an index beyond the capacity an error.
    #[test]
    fn conformance_a_mark_survives_all_but_its_own_slots_save() {
        for idx in 0..2u32 {
            for flag in [false, true] {
                let mut storage = new_backend();
                assert!(
                    storage
                        .init([1u8; PRIVATE_KEY_SIZE], 1, [0u8; crate::INIT_PARAMS_SIZE])
                        .is_ok()
                );
                assert!(matches!(storage.is_marked(idx), Ok(false)));
                assert!(storage.save_block(0, &block_from_marker(61), flag).is_ok());
                assert!(storage.save_block(1, &block_from_marker(61), flag).is_ok());
                assert!(matches!(storage.is_marked(idx), Ok(false)));
                assert!(storage.mark_block(idx).is_ok());
                assert!(storage.mark_block(idx).is_ok());
                assert!(matches!(storage.is_marked(idx), Ok(true)));
                assert!(matches!(storage.is_marked(1 - idx), Ok(false)));

                assert!(
                    storage
                        .save_block(1 - idx, &block_from_marker(62), !flag)
                        .is_ok()
                );
                assert!(matches!(storage.is_marked(idx), Ok(true)));
                let mut out = [0u8; MAX_BLOCK_SIZE];
                assert!(matches!(storage.read_block_into(idx, &mut out), Ok(f) if f == flag));
                assert_eq!(out[1], 61);

                assert!(
                    storage
                        .save_block(idx, &block_from_marker(63), flag)
                        .is_ok()
                );
                assert!(matches!(storage.is_marked(idx), Ok(false)));
            }
        }
        let mut storage = new_backend();
        assert!(matches!(
            storage.mark_block(TEST_INVALID_INDEX),
            Err(StorageError::InvalidIndex)
        ));
        assert!(matches!(
            storage.is_marked(TEST_INVALID_INDEX),
            Err(StorageError::InvalidIndex)
        ));
    }

    #[test]
    fn conformance_save_read_round_trip_returns_exact_saved_block() {
        let mut storage = new_backend();
        assert!(
            storage
                .init([1u8; PRIVATE_KEY_SIZE], 1, [0u8; crate::INIT_PARAMS_SIZE],)
                .is_ok()
        );
        let block = block_from_marker(41);
        assert!(storage.save_block(0, &block, false).is_ok());

        let read_result = storage.read_block(0);
        assert!(read_result.is_ok());
        let read_block = read_result.unwrap();
        assert_eq!(read_block.serialized_bytes(), block.serialized_bytes());
    }

    /// Exercises every `StorageTrait` method through a `&mut` borrow, the way
    /// the node runtime hands the backend to the blockchain (Story 12.1), and
    /// checks the changes land in the borrowed backend itself.
    #[test]
    fn conformance_a_mutable_borrow_is_the_same_storage() {
        fn as_storage<S: StorageTrait>(mut storage: S) -> S {
            assert!(
                storage
                    .init([7u8; PRIVATE_KEY_SIZE], 9, [0u8; crate::INIT_PARAMS_SIZE])
                    .is_ok()
            );
            assert!(storage.save_block(0, &block_from_marker(43), false).is_ok());
            assert!(
                storage
                    .set_chain_configuration(&block_from_marker(44))
                    .is_ok()
            );
            let mut out = [0u8; MAX_BLOCK_SIZE];
            assert!(storage.read_block_into(0, &mut out).is_ok());
            assert_eq!(out[1], 43);
            assert!(storage.capacity() > 0);
            storage
        }

        let mut backend = new_backend();
        let borrowed = as_storage(&mut backend);
        assert!(matches!(borrowed.read_block(0), Ok(block) if block.serialized_bytes()[1] == 43));
        assert!(matches!(
            backend.load_control_data(),
            Ok(data) if data.own_node_id == 9 && data.chain_configuration.is_some()
        ));
        assert!(matches!(backend.load_private_key(), Ok(key) if key == [7u8; PRIVATE_KEY_SIZE]));
    }

    #[test]
    fn conformance_private_key_is_loaded_apart_from_control_data() {
        let mut storage = new_backend();
        assert!(matches!(
            storage.load_private_key(),
            Err(StorageError::ControlPlaneUninitialized)
        ));

        let key = [5u8; PRIVATE_KEY_SIZE];
        assert!(storage.init(key, 1, [0u8; crate::INIT_PARAMS_SIZE]).is_ok());
        assert!(
            storage
                .set_chain_configuration(&block_from_marker(46))
                .is_ok()
        );
        assert!(matches!(storage.load_private_key(), Ok(loaded) if loaded == key));
        assert!(matches!(
            storage.load_control_data(),
            Ok(data) if data.own_node_id == 1 && data.chain_configuration.is_some()
        ));
    }

    #[test]
    fn conformance_empty_slot_reports_block_absent() {
        let mut storage = new_backend();
        assert!(
            storage
                .init([1u8; PRIVATE_KEY_SIZE], 1, [0u8; crate::INIT_PARAMS_SIZE],)
                .is_ok()
        );
        assert!(matches!(
            storage.read_block(0),
            Err(StorageError::BlockAbsent)
        ));
    }

    #[test]
    fn conformance_invalid_index_reports_invalid_index_for_read_and_save() {
        let mut storage = new_backend();
        assert!(
            storage
                .init([1u8; PRIVATE_KEY_SIZE], 1, [0u8; crate::INIT_PARAMS_SIZE],)
                .is_ok()
        );
        let block = block_from_marker(42);

        assert!(matches!(
            storage.read_block(TEST_INVALID_INDEX),
            Err(StorageError::InvalidIndex)
        ));
        assert!(matches!(
            storage.save_block(TEST_INVALID_INDEX, &block, false),
            Err(StorageError::InvalidIndex)
        ));
    }

    #[test]
    fn conformance_capacity_boundary_reports_invalid_index_at_upper_bound() {
        let mut storage = new_backend();
        assert!(
            storage
                .init([1u8; PRIVATE_KEY_SIZE], 1, [0u8; crate::INIT_PARAMS_SIZE],)
                .is_ok()
        );

        let capacity = storage.capacity();
        assert!(capacity > 0);

        let block = block_from_marker(45);
        assert!(matches!(
            storage.read_block(capacity),
            Err(StorageError::InvalidIndex)
        ));
        assert!(matches!(
            storage.save_block(capacity, &block, false),
            Err(StorageError::InvalidIndex)
        ));
    }

    #[test]
    fn conformance_startup_scan_returns_typed_outcomes_for_mixed_slots() {
        let mut storage = new_backend();
        assert!(
            storage
                .init([1u8; PRIVATE_KEY_SIZE], 1, [0u8; crate::INIT_PARAMS_SIZE],)
                .is_ok()
        );
        let block_a = block_from_marker(43);
        let block_b = block_from_marker(44);
        assert!(storage.save_block(1, &block_a, false).is_ok());
        assert!(storage.save_block(3, &block_b, false).is_ok());

        assert!(matches!(
            storage.read_block(0),
            Err(StorageError::BlockAbsent)
        ));
        assert!(storage.read_block(1).is_ok());
        assert!(matches!(
            storage.read_block(2),
            Err(StorageError::BlockAbsent)
        ));
        assert!(storage.read_block(3).is_ok());
    }
}
