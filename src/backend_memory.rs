/*! In-memory backend module for MoonBlokz storage contract testing/integration. */

use crate::{
    CONTROL_PLANE_COUNT, CONTROL_PLANE_VERSION, ControlPlaneData, ControlRecord, INIT_PARAMS_SIZE,
    StorageError, StorageIndex, StorageTrait, slot_flag,
};
use moonblokz_chain_types::{Block, BlockView, MAX_BLOCK_SIZE};
use moonblokz_crypto::PRIVATE_KEY_SIZE;

const VERSION_OFFSET: usize = 0;
const PRIVATE_KEY_SIZE_OFFSET: usize = VERSION_OFFSET + 1;
const PRIVATE_KEY_OFFSET: usize = PRIVATE_KEY_SIZE_OFFSET + 1;
const OWN_NODE_ID_OFFSET: usize = PRIVATE_KEY_OFFSET + PRIVATE_KEY_SIZE;
const INIT_PARAMS_SIZE_OFFSET: usize = OWN_NODE_ID_OFFSET + 4;
const INIT_PARAMS_OFFSET: usize = INIT_PARAMS_SIZE_OFFSET + 1;
// The persisted build block capacity is a `u32` (DEC-226): a block-size tier
// above `u16` must be representable, and nothing truncates it. The layout stays
// control-plane version 1 — no system is deployed — so a record in the earlier
// 2-byte layout fails its CRC and loads as `ControlPlaneCorrupted`, and the node
// re-initializes (the documented rollback).
const MAX_BLOCK_SIZE_OFFSET: usize = INIT_PARAMS_OFFSET + INIT_PARAMS_SIZE;
const CHAIN_CONFIG_OFFSET: usize = MAX_BLOCK_SIZE_OFFSET + 4;
const CONTROL_CRC32_OFFSET: usize = CHAIN_CONFIG_OFFSET + MAX_BLOCK_SIZE;
const CONTROL_PLANE_ENTRY_SIZE: usize = CONTROL_CRC32_OFFSET + 4;
const CONTROL_PLANE_RESERVED_BYTES: usize = CONTROL_PLANE_COUNT * CONTROL_PLANE_ENTRY_SIZE;

/// In-memory backend with compile-time byte capacity.
///
/// This struct intentionally omits a `Default` impl to minimize binary size
/// on embedded targets.
///
/// Capacity rule:
/// - Control-plane uses the first `CONTROL_PLANE_COUNT * CONTROL_PLANE_ENTRY_SIZE` bytes.
/// - A slot is `MAX_BLOCK_SIZE + 1` bytes: the zero-padded block, then its
///   flag byte (bit 0 the flag, the others the mark; DEC-581), as on the RP2040
///   backend.
/// - Effective block slots are `(STORAGE_SIZE - control_plane_reserved_bytes) / (MAX_BLOCK_SIZE + 1)`.
/// - Remainder bytes are intentionally unused.
/// - Empty slot marker is `slot[0] == 0` (block version byte is zero).
///
/// Startup read-cycle example:
/// ```
/// use moonblokz_chain_types::{Block, HEADER_SIZE, MAX_BLOCK_SIZE};
/// use moonblokz_storage::{
///     INIT_PARAMS_SIZE, MemoryBackend, StorageError, StorageTrait,
/// };
/// use moonblokz_crypto::PRIVATE_KEY_SIZE;
///
/// let mut backend = MemoryBackend::<{ 4 * MAX_BLOCK_SIZE + 8000 }>::new();
/// let init_result = backend.init([1u8; PRIVATE_KEY_SIZE], 7, [0u8; INIT_PARAMS_SIZE]);
/// assert!(init_result.is_ok());
///
/// let mut bytes = [0u8; HEADER_SIZE];
/// bytes[0] = 1;
/// let block = match Block::from_bytes(&bytes) {
///     Ok(b) => b,
///     Err(_) => panic!("block parse failed"),
/// };
/// assert!(backend.save_block(1, &block, false).is_ok());
///
/// for storage_index in 0u32..4u32 {
///     match backend.read_block(storage_index) {
///         Ok(_) => { /* populated slot */ }
///         Err(StorageError::BlockAbsent) => { /* empty slot */ }
///         Err(StorageError::InvalidIndex) => { /* out-of-range, stop or skip */ }
///         Err(StorageError::IntegrityFailure) => { /* reserved for integrity stories */ }
///         Err(StorageError::ControlPlaneUninitialized) => { /* init missing */ }
///         Err(StorageError::ChainConfigurationAlreadySet) => { /* not used in read */ }
///         Err(StorageError::ControlPlaneCorrupted) => { /* control-plane issue */ }
///         Err(StorageError::ControlPlaneIncompatible) => { /* control-plane incompatibility */ }
///         Err(StorageError::InvalidConfiguration) => { /* backend configuration issue */ }
///         Err(StorageError::BackendIo { .. }) => { /* backend error */ }
///     }
/// }
/// ```
pub struct MemoryBackend<const STORAGE_SIZE: usize> {
    storage: [u8; STORAGE_SIZE],
}

impl<const STORAGE_SIZE: usize> Default for MemoryBackend<STORAGE_SIZE> {
    fn default() -> Self {
        Self::new()
    }
}

/// One slot: the block area, then its flag byte (DEC-427).
const SLOT_SIZE: usize = MAX_BLOCK_SIZE + 1;

impl<const STORAGE_SIZE: usize> MemoryBackend<STORAGE_SIZE> {
    const MAX_STORAGE_SLOTS: StorageIndex = if STORAGE_SIZE > CONTROL_PLANE_RESERVED_BYTES {
        ((STORAGE_SIZE - CONTROL_PLANE_RESERVED_BYTES) / SLOT_SIZE) as StorageIndex
    } else {
        0
    };

    /// Creates a new memory backend.
    ///
    /// Parameters:
    /// - none.
    ///
    /// Example:
    /// ```
    /// use moonblokz_chain_types::MAX_BLOCK_SIZE;
    /// use moonblokz_storage::backend_memory::MemoryBackend;
    ///
    /// let _backend = MemoryBackend::<{ 8 * MAX_BLOCK_SIZE + 8000 }>::new();
    /// ```
    pub fn new() -> Self {
        Self {
            storage: [0u8; STORAGE_SIZE],
        }
    }

    fn slot_range(storage_index: StorageIndex) -> Result<(usize, usize), StorageError> {
        if storage_index >= Self::MAX_STORAGE_SLOTS {
            return Err(StorageError::InvalidIndex);
        }

        let slot_start = CONTROL_PLANE_RESERVED_BYTES + storage_index as usize * SLOT_SIZE;
        let slot_end = slot_start + SLOT_SIZE;
        Ok((slot_start, slot_end))
    }

    fn control_plane_entry_offset(replica_index: usize) -> usize {
        replica_index * CONTROL_PLANE_ENTRY_SIZE
    }

    fn validate_control_plane_capacity() -> Result<(), StorageError> {
        if STORAGE_SIZE < CONTROL_PLANE_RESERVED_BYTES {
            return Err(StorageError::InvalidConfiguration);
        }
        Ok(())
    }

    fn read_control_plane_entry(&self, replica_index: usize) -> [u8; CONTROL_PLANE_ENTRY_SIZE] {
        let start = Self::control_plane_entry_offset(replica_index);
        let end = start + CONTROL_PLANE_ENTRY_SIZE;
        let mut out = [0u8; CONTROL_PLANE_ENTRY_SIZE];
        out.copy_from_slice(&self.storage[start..end]);
        out
    }

    fn write_control_plane_entry(
        &mut self,
        replica_index: usize,
        entry: &[u8; CONTROL_PLANE_ENTRY_SIZE],
    ) {
        let start = Self::control_plane_entry_offset(replica_index);
        let end = start + CONTROL_PLANE_ENTRY_SIZE;
        self.storage[start..end].copy_from_slice(entry);
    }

    /// CRC32 checksum for error-detection only (bit-rot protection).
    /// This is NOT a cryptographic integrity check and does not provide tamper-resistance.
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                if (crc & 1) != 0 {
                    crc = (crc >> 1) ^ 0xEDB8_8320;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    }

    fn serialize_record(record: &ControlRecord) -> [u8; CONTROL_PLANE_ENTRY_SIZE] {
        let mut out = [0u8; CONTROL_PLANE_ENTRY_SIZE];
        out[VERSION_OFFSET] = CONTROL_PLANE_VERSION;
        // Intentional truncation: PRIVATE_KEY_SIZE is guaranteed <= 255 by the
        // control-plane schema.
        out[PRIVATE_KEY_SIZE_OFFSET] = PRIVATE_KEY_SIZE as u8;
        out[PRIVATE_KEY_OFFSET..PRIVATE_KEY_OFFSET + PRIVATE_KEY_SIZE]
            .copy_from_slice(&record.private_key);
        out[OWN_NODE_ID_OFFSET..OWN_NODE_ID_OFFSET + 4]
            .copy_from_slice(&record.data.own_node_id.to_le_bytes());
        // Intentional truncation: INIT_PARAMS_SIZE is guaranteed <= 255 by the
        // control-plane schema.
        out[INIT_PARAMS_SIZE_OFFSET] = INIT_PARAMS_SIZE as u8;
        out[INIT_PARAMS_OFFSET..INIT_PARAMS_OFFSET + INIT_PARAMS_SIZE]
            .copy_from_slice(&record.data.init_params);

        // Lossless: chain-types asserts `MAX_BLOCK_SIZE <= u32::MAX`.
        let max_block_size = MAX_BLOCK_SIZE as u32;
        out[MAX_BLOCK_SIZE_OFFSET..MAX_BLOCK_SIZE_OFFSET + 4]
            .copy_from_slice(&max_block_size.to_le_bytes());

        if let Some(chain_configuration) = &record.data.chain_configuration {
            let bytes = chain_configuration.serialized_bytes();
            out[CHAIN_CONFIG_OFFSET..CHAIN_CONFIG_OFFSET + bytes.len()].copy_from_slice(bytes);
        }

        let crc = Self::crc32(&out[..CONTROL_CRC32_OFFSET]);
        out[CONTROL_CRC32_OFFSET..CONTROL_CRC32_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
        out
    }

    fn deserialize_record(
        bytes: &[u8; CONTROL_PLANE_ENTRY_SIZE],
    ) -> Result<ControlRecord, StorageError> {
        if bytes.iter().all(|value| *value == 0) {
            return Err(StorageError::ControlPlaneUninitialized);
        }

        let mut stored_crc_bytes = [0u8; 4];
        stored_crc_bytes.copy_from_slice(&bytes[CONTROL_CRC32_OFFSET..CONTROL_CRC32_OFFSET + 4]);
        let stored_crc = u32::from_le_bytes(stored_crc_bytes);
        let computed_crc = Self::crc32(&bytes[..CONTROL_CRC32_OFFSET]);
        if stored_crc != computed_crc {
            return Err(StorageError::ControlPlaneCorrupted);
        }

        if bytes[VERSION_OFFSET] != CONTROL_PLANE_VERSION {
            return Err(StorageError::ControlPlaneIncompatible);
        }

        if bytes[PRIVATE_KEY_SIZE_OFFSET] as usize != PRIVATE_KEY_SIZE {
            return Err(StorageError::ControlPlaneIncompatible);
        }

        if bytes[INIT_PARAMS_SIZE_OFFSET] as usize != INIT_PARAMS_SIZE {
            return Err(StorageError::ControlPlaneIncompatible);
        }

        let mut max_block_size_bytes = [0u8; 4];
        max_block_size_bytes
            .copy_from_slice(&bytes[MAX_BLOCK_SIZE_OFFSET..MAX_BLOCK_SIZE_OFFSET + 4]);
        let persisted_max_block_size = u32::from_le_bytes(max_block_size_bytes) as usize;
        if persisted_max_block_size != MAX_BLOCK_SIZE {
            return Err(StorageError::ControlPlaneIncompatible);
        }

        let mut private_key = [0u8; PRIVATE_KEY_SIZE];
        private_key
            .copy_from_slice(&bytes[PRIVATE_KEY_OFFSET..PRIVATE_KEY_OFFSET + PRIVATE_KEY_SIZE]);

        let mut own_node_id_bytes = [0u8; 4];
        own_node_id_bytes.copy_from_slice(&bytes[OWN_NODE_ID_OFFSET..OWN_NODE_ID_OFFSET + 4]);
        let own_node_id = u32::from_le_bytes(own_node_id_bytes);

        let mut init_params = [0u8; INIT_PARAMS_SIZE];
        init_params
            .copy_from_slice(&bytes[INIT_PARAMS_OFFSET..INIT_PARAMS_OFFSET + INIT_PARAMS_SIZE]);

        let chain_configuration = if bytes[CHAIN_CONFIG_OFFSET] == 0 {
            None
        } else {
            let mut value = [0u8; MAX_BLOCK_SIZE];
            value
                .copy_from_slice(&bytes[CHAIN_CONFIG_OFFSET..CHAIN_CONFIG_OFFSET + MAX_BLOCK_SIZE]);
            Some(Block::from_bytes(&value).map_err(|_| StorageError::ControlPlaneCorrupted)?)
        };

        Ok(ControlRecord {
            private_key,
            data: ControlPlaneData {
                own_node_id,
                init_params,
                chain_configuration,
            },
        })
    }

    fn load_primary_record_and_repair(&mut self) -> Result<ControlRecord, StorageError> {
        Self::validate_control_plane_capacity()?;

        let mut first_valid_index: Option<usize> = None;
        let mut first_valid_record: Option<ControlRecord> = None;
        let mut invalid_indexes = [usize::MAX; CONTROL_PLANE_COUNT];
        let mut invalid_len = 0usize;
        let mut saw_non_zero = false;
        let mut saw_incompatible = false;
        let mut saw_corrupted = false;

        for index in 0..CONTROL_PLANE_COUNT {
            let entry = self.read_control_plane_entry(index);
            if entry.iter().any(|value| *value != 0) {
                saw_non_zero = true;
            }

            match Self::deserialize_record(&entry) {
                Ok(record) => {
                    if first_valid_index.is_none() {
                        first_valid_index = Some(index);
                        first_valid_record = Some(record);
                    }
                }
                Err(err) => {
                    if matches!(err, StorageError::ControlPlaneIncompatible) {
                        saw_incompatible = true;
                    }
                    if matches!(err, StorageError::ControlPlaneCorrupted) {
                        saw_corrupted = true;
                    }
                    invalid_indexes[invalid_len] = index;
                    invalid_len += 1;
                }
            }
        }

        let record = match first_valid_record {
            Some(value) => value,
            None => {
                if !saw_non_zero {
                    return Err(StorageError::ControlPlaneUninitialized);
                }
                if saw_incompatible {
                    return Err(StorageError::ControlPlaneIncompatible);
                }
                if saw_corrupted {
                    return Err(StorageError::ControlPlaneCorrupted);
                }
                return Err(StorageError::ControlPlaneCorrupted);
            }
        };

        let encoded = Self::serialize_record(&record);
        for &target in invalid_indexes.iter().take(invalid_len) {
            if Some(target) != first_valid_index {
                self.write_control_plane_entry(target, &encoded);
            }
        }

        Ok(record)
    }

    fn write_record_to_all_replicas(&mut self, record: &ControlRecord) -> Result<(), StorageError> {
        Self::validate_control_plane_capacity()?;
        let encoded = Self::serialize_record(record);
        for index in 0..CONTROL_PLANE_COUNT {
            self.write_control_plane_entry(index, &encoded);
        }
        Ok(())
    }

    /// Loads the persisted private key, for the node runtime to hand to the
    /// crypto module (FR54). It reads the replica `load_control_data` reads,
    /// with the same errors and the same best-effort repair. Not part of
    /// `StorageTrait`, so the blockchain cannot call it (blockchain FR68).
    ///
    /// The key is stored in plaintext: CRC32 detects bit rot only, and
    /// physical flash dumps are outside the threat model.
    ///
    /// Example:
    /// ```
    /// use moonblokz_chain_types::MAX_BLOCK_SIZE;
    /// use moonblokz_crypto::PRIVATE_KEY_SIZE;
    /// use moonblokz_storage::{INIT_PARAMS_SIZE, StorageTrait, backend_memory::MemoryBackend};
    ///
    /// let mut storage = MemoryBackend::<{ 8 * MAX_BLOCK_SIZE + 8000 }>::new();
    /// let key = [7u8; PRIVATE_KEY_SIZE];
    /// assert!(storage.init(key, 1, [0u8; INIT_PARAMS_SIZE]).is_ok());
    /// assert!(matches!(storage.load_private_key(), Ok(loaded) if loaded == key));
    /// ```
    pub fn load_private_key(&mut self) -> Result<[u8; PRIVATE_KEY_SIZE], StorageError> {
        Ok(self.load_primary_record_and_repair()?.private_key)
    }
}

impl<const STORAGE_SIZE: usize> StorageTrait for MemoryBackend<STORAGE_SIZE> {
    fn init(
        &mut self,
        private_key: [u8; PRIVATE_KEY_SIZE],
        own_node_id: u32,
        init_params: [u8; INIT_PARAMS_SIZE],
    ) -> Result<(), StorageError> {
        Self::validate_control_plane_capacity()?;
        self.storage.fill(0);

        let record = ControlRecord {
            private_key,
            data: ControlPlaneData {
                own_node_id,
                init_params,
                chain_configuration: None,
            },
        };
        self.write_record_to_all_replicas(&record)?;
        Ok(())
    }

    fn save_block(
        &mut self,
        storage_index: StorageIndex,
        block: &Block,
        flag: bool,
    ) -> Result<(), StorageError> {
        let (slot_start, slot_end) = Self::slot_range(storage_index)?;

        let block_bytes = block.serialized_bytes();
        if block_bytes.len() > MAX_BLOCK_SIZE {
            return Err(StorageError::BackendIo { code: 1 });
        }

        self.storage[slot_start..slot_end].fill(0);
        let write_end = slot_start + block_bytes.len();
        self.storage[slot_start..write_end].copy_from_slice(block_bytes);
        self.storage[slot_start + MAX_BLOCK_SIZE] = slot_flag::unmarked(flag);
        Ok(())
    }

    fn read_block_into(
        &self,
        storage_index: StorageIndex,
        out: &mut [u8; MAX_BLOCK_SIZE],
    ) -> Result<bool, StorageError> {
        let (slot_start, slot_end) = Self::slot_range(storage_index)?;
        let slot = &self.storage[slot_start..slot_end];
        if slot[0] == 0 {
            return Err(StorageError::BlockAbsent);
        }
        let block = &slot[..MAX_BLOCK_SIZE];
        BlockView::from_bytes(block).map_err(|_| StorageError::BackendIo { code: 2 })?;
        out.copy_from_slice(block);
        Ok(slot_flag::flag_value(slot[MAX_BLOCK_SIZE]) != 0)
    }

    fn mark_block(&mut self, storage_index: StorageIndex) -> Result<(), StorageError> {
        let (slot_start, _) = Self::slot_range(storage_index)?;
        self.storage[slot_start + MAX_BLOCK_SIZE] &= slot_flag::MARK;
        Ok(())
    }

    fn is_marked(&self, storage_index: StorageIndex) -> Result<bool, StorageError> {
        let (slot_start, _) = Self::slot_range(storage_index)?;
        // An empty slot is all zeros here, not erased flash.
        Ok(self.storage[slot_start] != 0
            && slot_flag::is_marked(self.storage[slot_start + MAX_BLOCK_SIZE]))
    }

    fn capacity(&self) -> StorageIndex {
        Self::MAX_STORAGE_SLOTS
    }

    fn set_chain_configuration(&mut self, block: &Block) -> Result<(), StorageError> {
        let mut record = self.load_primary_record_and_repair()?;
        if record.data.chain_configuration.is_some() {
            return Err(StorageError::ChainConfigurationAlreadySet);
        }

        record.data.chain_configuration = Some(
            Block::from_bytes(block.serialized_bytes())
                .map_err(|_| StorageError::BackendIo { code: 1 })?,
        );

        self.write_record_to_all_replicas(&record)?;
        Ok(())
    }

    fn load_control_data(&mut self) -> Result<ControlPlaneData, StorageError> {
        Ok(self.load_primary_record_and_repair()?.data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moonblokz_chain_types::HEADER_SIZE;

    const TEST_PRIVATE_KEY: [u8; PRIVATE_KEY_SIZE] = [7u8; PRIVATE_KEY_SIZE];
    const TEST_NODE_ID: u32 = 42;
    const TEST_INIT_PARAMS: [u8; INIT_PARAMS_SIZE] = [9u8; INIT_PARAMS_SIZE];
    const TEST_STORAGE_SIZE_2_SLOTS: usize = CONTROL_PLANE_RESERVED_BYTES + (2 * SLOT_SIZE);
    const TEST_STORAGE_SIZE_3_SLOTS: usize = CONTROL_PLANE_RESERVED_BYTES + (3 * SLOT_SIZE);
    const TEST_STORAGE_SIZE_4_SLOTS: usize = CONTROL_PLANE_RESERVED_BYTES + (4 * SLOT_SIZE);
    const TEST_STORAGE_SIZE_UNDERSIZED: usize = CONTROL_PLANE_RESERVED_BYTES - 1;

    fn block_from_len_and_marker(len: usize, marker: u8) -> Block {
        let mut bytes = [0u8; HEADER_SIZE + 8];
        bytes[0] = marker;
        let parse_result = Block::from_bytes(&bytes[..len]);
        assert!(parse_result.is_ok());
        match parse_result {
            Ok(value) => value,
            Err(_) => unreachable!(),
        }
    }

    fn expected_slot_bytes(block: &Block) -> [u8; MAX_BLOCK_SIZE] {
        let mut out = [0u8; MAX_BLOCK_SIZE];
        let bytes = block.serialized_bytes();
        out[..bytes.len()].copy_from_slice(bytes);
        out
    }

    fn initialized_backend<const STORAGE_SIZE: usize>() -> MemoryBackend<STORAGE_SIZE> {
        let mut backend = MemoryBackend::<STORAGE_SIZE>::new();
        assert!(
            backend
                .init(TEST_PRIVATE_KEY, TEST_NODE_ID, TEST_INIT_PARAMS)
                .is_ok()
        );
        backend
    }

    #[test]
    fn load_control_data_reports_uninitialized_before_init() {
        let mut backend = MemoryBackend::<TEST_STORAGE_SIZE_2_SLOTS>::new();
        assert!(matches!(
            backend.load_control_data(),
            Err(StorageError::ControlPlaneUninitialized)
        ));
    }

    #[test]
    fn load_control_data_returns_invalid_configuration_for_undersized_uninitialized_storage() {
        let mut backend = MemoryBackend::<TEST_STORAGE_SIZE_UNDERSIZED>::new();
        assert!(matches!(
            backend.load_control_data(),
            Err(StorageError::InvalidConfiguration)
        ));
    }

    #[test]
    fn init_returns_invalid_configuration_for_undersized_storage() {
        let mut backend = MemoryBackend::<TEST_STORAGE_SIZE_UNDERSIZED>::new();
        assert!(matches!(
            backend.init(TEST_PRIVATE_KEY, TEST_NODE_ID, TEST_INIT_PARAMS),
            Err(StorageError::InvalidConfiguration)
        ));
    }

    /// DEC-226: the persisted block capacity became a `u32` without a version
    /// bump. A record in the earlier layout (2-byte field, CRC two bytes
    /// earlier) fails the CRC and loads as corrupted — the documented rollback
    /// signal, on which the node re-initializes.
    #[test]
    fn a_record_in_the_two_byte_layout_loads_as_corrupted() {
        let mut backend = initialized_backend::<TEST_STORAGE_SIZE_2_SLOTS>();
        let current = backend.read_control_plane_entry(0);
        let mut old = current;
        // The earlier layout: the same prefix, a 2-byte capacity, the chain-config
        // area two bytes earlier, and its CRC over the 2-byte-shorter record.
        old[MAX_BLOCK_SIZE_OFFSET..MAX_BLOCK_SIZE_OFFSET + 2]
            .copy_from_slice(&(MAX_BLOCK_SIZE as u16).to_le_bytes());
        old[MAX_BLOCK_SIZE_OFFSET + 2..].fill(0);
        let old_crc_offset = CONTROL_CRC32_OFFSET - 2;
        let crc = MemoryBackend::<TEST_STORAGE_SIZE_2_SLOTS>::crc32(&old[..old_crc_offset]);
        old[old_crc_offset..old_crc_offset + 4].copy_from_slice(&crc.to_le_bytes());
        for replica in 0..3 {
            backend.write_control_plane_entry(replica, &old);
        }

        assert!(matches!(
            backend.load_control_data(),
            Err(StorageError::ControlPlaneCorrupted)
        ));
        assert!(matches!(
            backend.load_private_key(),
            Err(StorageError::ControlPlaneCorrupted)
        ));
    }

    /// DEC-581: the memory backend keeps the flag byte after the block, coded
    /// as in the RP2040 slot: the mark and its majority reading leave the flag.
    #[test]
    fn the_flag_byte_is_coded_as_on_flash() {
        for flag in [false, true] {
            let mut backend = initialized_backend::<TEST_STORAGE_SIZE_2_SLOTS>();
            assert!(
                backend
                    .save_block(1, &block_from_len_and_marker(HEADER_SIZE, 5), flag)
                    .is_ok()
            );
            let (slot_start, _) = MemoryBackend::<TEST_STORAGE_SIZE_2_SLOTS>::slot_range(1)
                .unwrap_or_else(|_| unreachable!());
            let at = slot_start + MAX_BLOCK_SIZE;
            assert_eq!(backend.storage[at], slot_flag::unmarked(flag));
            assert!(backend.mark_block(1).is_ok());
            assert_eq!(backend.storage[at], u8::from(flag));
            for (raw, marked) in [(0b0001_1110, false), (0b0000_1110, true)] {
                backend.storage[at] = raw | u8::from(flag);
                assert!(matches!(backend.is_marked(1), Ok(m) if m == marked));
                let mut out = [0u8; MAX_BLOCK_SIZE];
                assert!(matches!(backend.read_block_into(1, &mut out), Ok(f) if f == flag));
            }
        }
    }

    #[test]
    fn load_control_data_reports_incompatible_when_all_replicas_incompatible() {
        let mut backend = initialized_backend::<TEST_STORAGE_SIZE_2_SLOTS>();
        let mut replica = backend.read_control_plane_entry(0);
        replica[VERSION_OFFSET] = CONTROL_PLANE_VERSION.wrapping_add(1);
        let crc =
            MemoryBackend::<TEST_STORAGE_SIZE_2_SLOTS>::crc32(&replica[..CONTROL_CRC32_OFFSET]);
        replica[CONTROL_CRC32_OFFSET..CONTROL_CRC32_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
        backend.write_control_plane_entry(0, &replica);
        backend.write_control_plane_entry(1, &replica);
        backend.write_control_plane_entry(2, &replica);

        assert!(matches!(
            backend.load_control_data(),
            Err(StorageError::ControlPlaneIncompatible)
        ));
        assert!(matches!(
            backend.load_private_key(),
            Err(StorageError::ControlPlaneIncompatible)
        ));
    }

    #[test]
    fn load_private_key_reports_uninitialized_before_init() {
        let mut backend = MemoryBackend::<TEST_STORAGE_SIZE_2_SLOTS>::new();
        assert!(matches!(
            backend.load_private_key(),
            Err(StorageError::ControlPlaneUninitialized)
        ));
    }

    /// The key is not in `ControlPlaneData`, so the backend must carry it
    /// through `set_chain_configuration`'s rewrite and a replica repair.
    #[test]
    fn private_key_survives_chain_configuration_and_replica_repair() {
        let mut key = [0u8; PRIVATE_KEY_SIZE];
        for (i, byte) in key.iter_mut().enumerate() {
            *byte = i as u8 + 1;
        }
        let mut backend = MemoryBackend::<TEST_STORAGE_SIZE_2_SLOTS>::new();
        assert!(backend.init(key, TEST_NODE_ID, TEST_INIT_PARAMS).is_ok());
        let config = block_from_len_and_marker(HEADER_SIZE, 3);
        assert!(backend.set_chain_configuration(&config).is_ok());

        // Corrupt a key byte of replica 0: the key must come from a good
        // replica, and the repair must rewrite replica 0's key.
        let mut replica = backend.read_control_plane_entry(0);
        replica[PRIVATE_KEY_OFFSET] ^= 0xFF;
        backend.write_control_plane_entry(0, &replica);

        assert_eq!(backend.load_private_key().unwrap(), key);
        let repaired = MemoryBackend::<TEST_STORAGE_SIZE_2_SLOTS>::deserialize_record(
            &backend.read_control_plane_entry(0),
        )
        .unwrap_or_else(|_| unreachable!());
        assert_eq!(repaired.private_key, key);
        assert!(repaired.data.chain_configuration.is_some());
        let loaded = backend.load_control_data().unwrap();
        assert_eq!(loaded.own_node_id, TEST_NODE_ID);
        assert!(loaded.chain_configuration.is_some());
    }

    /// The persisted layout is unchanged by Story 6.9. The stored CRC field is
    /// the CRC32 of every byte before it, so pinning it pins the whole record:
    /// key, node id, init params, capacity and chain-config block. Captured on
    /// `main` before the split; the value is the same under all three schemes
    /// and holds for the reference block-size tier only. Re-pinned for the
    /// 2015 B tier (Story 12.4): computed independently from the layout (the
    /// same computation reproduces the 2016 B tier's `0x0ac7_ba57`).
    #[cfg(feature = "block-size-2015")]
    #[test]
    fn control_plane_layout_matches_pre_split_bytes() {
        let mut key = [0u8; PRIVATE_KEY_SIZE];
        for (i, byte) in key.iter_mut().enumerate() {
            *byte = i as u8 + 1;
        }
        let mut config = [0u8; MAX_BLOCK_SIZE];
        config[0] = 1;
        config[1] = 55;
        let config = Block::from_bytes(&config)
            .ok()
            .unwrap_or_else(|| unreachable!());
        let mut backend = MemoryBackend::<TEST_STORAGE_SIZE_2_SLOTS>::new();
        assert!(backend.init(key, 0x0102_0304, TEST_INIT_PARAMS).is_ok());
        assert!(backend.set_chain_configuration(&config).is_ok());
        let entry = backend.read_control_plane_entry(0);
        let mut stored_crc = [0u8; 4];
        stored_crc.copy_from_slice(&entry[CONTROL_CRC32_OFFSET..CONTROL_CRC32_OFFSET + 4]);
        assert_eq!(u32::from_le_bytes(stored_crc), 0x0bc0_636a);
    }

    #[test]
    fn init_stores_control_plane_and_clears_block_slots() {
        let mut backend = MemoryBackend::<TEST_STORAGE_SIZE_2_SLOTS>::new();
        let block = block_from_len_and_marker(HEADER_SIZE, 1);
        assert!(backend.save_block(0, &block, false).is_ok());

        assert!(
            backend
                .init(TEST_PRIVATE_KEY, TEST_NODE_ID, TEST_INIT_PARAMS)
                .is_ok()
        );

        assert!(matches!(
            backend.read_block(0),
            Err(StorageError::BlockAbsent)
        ));
        let loaded = backend.load_control_data().unwrap();
        assert_eq!(backend.load_private_key().unwrap(), TEST_PRIVATE_KEY);
        assert_eq!(loaded.own_node_id, TEST_NODE_ID);
        assert_eq!(loaded.init_params, TEST_INIT_PARAMS);
        assert!(loaded.chain_configuration.is_none());
    }

    #[test]
    fn set_chain_configuration_is_set_once() {
        let mut backend = initialized_backend::<TEST_STORAGE_SIZE_2_SLOTS>();
        let config = block_from_len_and_marker(HEADER_SIZE, 3);

        assert!(backend.set_chain_configuration(&config).is_ok());
        assert!(matches!(
            backend.set_chain_configuration(&config),
            Err(StorageError::ChainConfigurationAlreadySet)
        ));

        let loaded = backend.load_control_data().unwrap();
        assert!(loaded.chain_configuration.is_some());
    }

    #[test]
    fn load_repairs_corrupted_control_plane_replica() {
        let mut backend = initialized_backend::<TEST_STORAGE_SIZE_2_SLOTS>();
        let mut replica = backend.read_control_plane_entry(1);
        replica[VERSION_OFFSET] ^= 0xFF;
        backend.write_control_plane_entry(1, &replica);

        let loaded = backend.load_control_data();
        assert!(loaded.is_ok());
        let repaired = MemoryBackend::<TEST_STORAGE_SIZE_2_SLOTS>::deserialize_record(
            &backend.read_control_plane_entry(1),
        );
        assert!(repaired.is_ok());
    }

    #[test]
    fn compile_time_block_storage_size_is_enforced() {
        let mut backend = initialized_backend::<TEST_STORAGE_SIZE_2_SLOTS>();
        let block = block_from_len_and_marker(HEADER_SIZE, 1);

        assert!(backend.save_block(0, &block, false).is_ok());
        assert!(backend.save_block(1, &block, false).is_ok());
        assert!(matches!(
            backend.save_block(2, &block, false),
            Err(StorageError::InvalidIndex)
        ));
    }

    #[test]
    fn capacity_returns_slot_count() {
        let backend = initialized_backend::<TEST_STORAGE_SIZE_3_SLOTS>();
        assert_eq!(backend.capacity(), 3);
    }

    #[test]
    fn read_reports_absent_for_valid_empty_slot() {
        let backend = initialized_backend::<TEST_STORAGE_SIZE_2_SLOTS>();
        assert!(matches!(
            backend.read_block(0),
            Err(StorageError::BlockAbsent)
        ));
    }

    #[test]
    fn read_reports_invalid_index_for_out_of_range_slot() {
        let backend = initialized_backend::<TEST_STORAGE_SIZE_2_SLOTS>();
        assert!(matches!(
            backend.read_block(2),
            Err(StorageError::InvalidIndex)
        ));
    }

    #[test]
    fn save_and_read_round_trip() {
        let mut backend = initialized_backend::<TEST_STORAGE_SIZE_2_SLOTS>();
        let block = block_from_len_and_marker(HEADER_SIZE, 1);

        assert!(backend.save_block(0, &block, false).is_ok());
        let read_block = backend.read_block(0).unwrap();
        assert_eq!(read_block.len(), MAX_BLOCK_SIZE);
        assert_eq!(read_block.serialized_bytes(), &expected_slot_bytes(&block));
    }

    #[test]
    fn startup_read_cycle_over_empty_backend_is_deterministic() {
        let backend = initialized_backend::<TEST_STORAGE_SIZE_3_SLOTS>();

        for storage_index in 0u32..3u32 {
            let result = backend.read_block(storage_index);
            assert!(matches!(result, Err(StorageError::BlockAbsent)));
        }

        assert!(matches!(
            backend.read_block(3),
            Err(StorageError::InvalidIndex)
        ));
    }

    #[test]
    fn overwrite_same_index_is_deterministic() {
        let mut backend = initialized_backend::<TEST_STORAGE_SIZE_2_SLOTS>();
        let first = block_from_len_and_marker(HEADER_SIZE, 3);
        let second = block_from_len_and_marker(HEADER_SIZE + 1, 4);

        assert!(backend.save_block(0, &first, false).is_ok());
        assert!(backend.save_block(0, &second, false).is_ok());

        let read_result = backend.read_block(0);
        assert!(read_result.is_ok());
        let read_block = read_result.unwrap();
        assert_eq!(read_block.serialized_bytes(), &expected_slot_bytes(&second));
    }

    #[test]
    fn multi_index_save_and_retrieve_returns_expected_blocks() {
        let mut backend = initialized_backend::<TEST_STORAGE_SIZE_3_SLOTS>();
        let block_a = block_from_len_and_marker(HEADER_SIZE, 5);
        let block_b = block_from_len_and_marker(HEADER_SIZE + 2, 6);

        assert!(backend.save_block(0, &block_a, false).is_ok());
        assert!(backend.save_block(1, &block_b, false).is_ok());

        let read_a = backend.read_block(0);
        let read_b = backend.read_block(1);
        assert!(read_a.is_ok());
        assert!(read_b.is_ok());

        let read_a = read_a.unwrap();
        let read_b = read_b.unwrap();

        assert_eq!(read_a.serialized_bytes(), &expected_slot_bytes(&block_a));
        assert_eq!(read_b.serialized_bytes(), &expected_slot_bytes(&block_b));
    }

    #[test]
    fn startup_read_cycle_with_mixed_slots_returns_typed_outcomes() {
        let mut backend = initialized_backend::<TEST_STORAGE_SIZE_4_SLOTS>();
        let block = block_from_len_and_marker(HEADER_SIZE + 1, 7);

        assert!(backend.save_block(1, &block, false).is_ok());
        assert!(backend.save_block(3, &block, false).is_ok());

        assert!(matches!(
            backend.read_block(0),
            Err(StorageError::BlockAbsent)
        ));
        assert!(backend.read_block(1).is_ok());
        assert!(matches!(
            backend.read_block(2),
            Err(StorageError::BlockAbsent)
        ));
        assert!(backend.read_block(3).is_ok());
        assert!(matches!(
            backend.read_block(4),
            Err(StorageError::InvalidIndex)
        ));
    }

    #[test]
    fn ingest_query_integration_flow_covers_positive_and_negative_paths() {
        let mut backend = initialized_backend::<TEST_STORAGE_SIZE_4_SLOTS>();
        let block_a = block_from_len_and_marker(HEADER_SIZE, 8);
        let block_b = block_from_len_and_marker(HEADER_SIZE + 3, 9);

        assert!(matches!(
            backend.read_block(0),
            Err(StorageError::BlockAbsent)
        ));
        assert!(matches!(
            backend.read_block(1),
            Err(StorageError::BlockAbsent)
        ));

        assert!(backend.save_block(0, &block_a, false).is_ok());
        assert!(backend.save_block(2, &block_b, false).is_ok());

        let read_a = backend.read_block(0);
        let read_b = backend.read_block(2);
        assert!(read_a.is_ok());
        assert!(read_b.is_ok());
        let read_a = read_a.unwrap();
        let read_b = read_b.unwrap();
        assert_eq!(read_a.serialized_bytes(), &expected_slot_bytes(&block_a));
        assert_eq!(read_b.serialized_bytes(), &expected_slot_bytes(&block_b));

        assert!(matches!(
            backend.read_block(1),
            Err(StorageError::BlockAbsent)
        ));
        assert!(matches!(
            backend.save_block(4, &block_a, false),
            Err(StorageError::InvalidIndex)
        ));
        assert!(matches!(
            backend.read_block(4),
            Err(StorageError::InvalidIndex)
        ));
    }
}
