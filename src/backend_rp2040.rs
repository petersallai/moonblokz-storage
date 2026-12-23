/*! RP2040 backend geometry mapping and synchronous flash save/retrieve paths. */

use crate::{
    CONTROL_PLANE_COUNT, CONTROL_PLANE_VERSION, ControlPlaneData, ControlRecord, INIT_PARAMS_SIZE,
    StorageError, StorageIndex, StorageTrait, slot_flag,
};
use core::cell::RefCell;
use moonblokz_chain_types::{Block, BlockView, HASH_SIZE, MAX_BLOCK_SIZE, calculate_hash};
use moonblokz_crypto::PRIVATE_KEY_SIZE;

#[cfg(all(not(test), target_arch = "arm"))]
use embassy_rp::Peri;
#[cfg(all(not(test), target_arch = "arm"))]
use embassy_rp::flash::{Blocking, Flash};
#[cfg(all(not(test), target_arch = "arm"))]
use embassy_rp::peripherals::FLASH;

/// RP2040 flash page size in bytes.
pub const FLASH_PAGE_SIZE: usize = 4096;
/// Default RP2040 full flash size in bytes.
pub const RP2040_DEFAULT_FLASH_SIZE: usize = 2 * 1024 * 1024;
/// Slot flag offset: the caller's flag byte right after the fixed-size block
/// area (DEC-427), its bit 0 the flag and the others the mark (DEC-581).
const SLOT_FLAG_OFFSET: usize = MAX_BLOCK_SIZE;
/// Slot hash metadata offset, after the block area and the flag. The hash
/// covers both: `[0, SLOT_HASH_OFFSET)` (DEC-427), the flag byte as 0 or 1, so
/// a mark leaves it valid (DEC-581).
const SLOT_HASH_OFFSET: usize = SLOT_FLAG_OFFSET + 1;
/// Total bytes used by one persisted slot (`block bytes + flag + hash`):
/// 2015 + 1 + 32 = 2048 on the reference tier, two slots per page (DEC-419).
const SLOT_SIZE_BYTES: usize = SLOT_HASH_OFFSET + HASH_SIZE;
/// Reserved control-plane bytes (one full page per replica).
const CONTROL_PLANE_RESERVED_BYTES: usize = CONTROL_PLANE_COUNT * FLASH_PAGE_SIZE;

const CP_VERSION_OFFSET: usize = 0;
const CP_PRIVATE_KEY_SIZE_OFFSET: usize = CP_VERSION_OFFSET + 1;
const CP_PRIVATE_KEY_OFFSET: usize = CP_PRIVATE_KEY_SIZE_OFFSET + 1;
const CP_OWN_NODE_ID_OFFSET: usize = CP_PRIVATE_KEY_OFFSET + PRIVATE_KEY_SIZE;
const CP_INIT_PARAMS_SIZE_OFFSET: usize = CP_OWN_NODE_ID_OFFSET + 4;
const CP_INIT_PARAMS_OFFSET: usize = CP_INIT_PARAMS_SIZE_OFFSET + 1;
// The persisted build block capacity is a `u32` (DEC-226): a block-size tier
// above `u16` must be representable, and nothing truncates it. The layout stays
// control-plane version 1 — no system is deployed — so a record in the earlier
// 2-byte layout fails its CRC and loads as `ControlPlaneCorrupted`, and the node
// re-initializes (the documented rollback).
const CP_MAX_BLOCK_SIZE_OFFSET: usize = CP_INIT_PARAMS_OFFSET + INIT_PARAMS_SIZE;
const CP_CHAIN_CONFIG_OFFSET: usize = CP_MAX_BLOCK_SIZE_OFFSET + 4;
const CP_CRC32_OFFSET: usize = CP_CHAIN_CONFIG_OFFSET + MAX_BLOCK_SIZE;
const CONTROL_PLANE_ENTRY_SIZE: usize = CP_CRC32_OFFSET + 4;

/// Number of block slots per RP2040 flash page.
pub const BLOCKS_PER_PAGE: usize = FLASH_PAGE_SIZE / SLOT_SIZE_BYTES;

/// Number of block slots per page in storage-index type space.
pub const BLOCKS_PER_PAGE_INDEX: StorageIndex = BLOCKS_PER_PAGE as StorageIndex;

// Compile-time geometry guard.
const _: () = {
    if BLOCKS_PER_PAGE == 0 {
        panic!(
            "MAX_BLOCK_SIZE must allow at least one block in a 4096-byte RP2040 page; select the block-size-2015 tier for the rp2040 backend"
        );
    }
    if CONTROL_PLANE_ENTRY_SIZE > FLASH_PAGE_SIZE {
        panic!(
            "control-plane entry must fit in one RP2040 flash page (MAX_BLOCK_SIZE <= 3949); select the block-size-2015 tier for the rp2040 backend"
        );
    }
};

/// Deterministic RP2040 flash mapping result for a `storage_index`.
pub struct Rp2040SlotMapping {
    /// Zero-based flash page index.
    pub page_index: StorageIndex,
    /// Zero-based slot index inside the page.
    pub slot_index: StorageIndex,
    /// Byte offset inside the page where the slot begins.
    pub byte_offset_in_page: usize,
}

/// Maps a `storage_index` to RP2040 page/slot/offset coordinates.
///
/// Parameters:
/// - `storage_index`: global slot index from chain logic.
///
/// Example:
/// ```ignore
/// use moonblokz_storage::backend_rp2040::BLOCKS_PER_PAGE;
///
/// let mapping = map_storage_index(BLOCKS_PER_PAGE as u32);
/// assert_eq!(mapping.page_index, 1);
/// assert_eq!(mapping.slot_index, 0);
/// ```
fn map_storage_index(storage_index: StorageIndex) -> Rp2040SlotMapping {
    let page_index = storage_index / BLOCKS_PER_PAGE_INDEX;
    let slot_index = storage_index % BLOCKS_PER_PAGE_INDEX;
    let byte_offset_in_page = slot_index as usize * SLOT_SIZE_BYTES;

    Rp2040SlotMapping {
        page_index,
        slot_index,
        byte_offset_in_page,
    }
}

/// RP2040 backend implementation.
pub struct Rp2040Backend<const RP2040_FLASH_SIZE: usize = RP2040_DEFAULT_FLASH_SIZE> {
    #[cfg(all(not(test), target_arch = "arm"))]
    flash: RefCell<Flash<'static, FLASH, Blocking, RP2040_FLASH_SIZE>>,
    data_storage_start_address: usize,
    max_storage_slots: StorageIndex,
    page_buffer: RefCell<[u8; FLASH_PAGE_SIZE]>,
    #[cfg(any(test, not(target_arch = "arm")))]
    flash_mock: RefCell<MockFlash<RP2040_FLASH_SIZE>>,
}

impl<const RP2040_FLASH_SIZE: usize> Rp2040Backend<RP2040_FLASH_SIZE> {
    fn validate_page_aligned_start_address(
        data_storage_start_address: usize,
    ) -> Result<(), StorageError> {
        if !data_storage_start_address.is_multiple_of(FLASH_PAGE_SIZE) {
            return Err(StorageError::InvalidConfiguration);
        }
        Ok(())
    }

    /// Creates a new RP2040 backend instance.
    ///
    /// Parameters:
    /// - `flash_peripheral`: RP2040 flash peripheral.
    /// - `data_storage_start_address`: first flash address reserved for block storage.
    ///
    /// Example:
    /// ```ignore
    /// use embassy_rp::init;
    /// use moonblokz_storage::backend_rp2040::Rp2040Backend;
    ///
    /// let peripherals = init(Default::default());
    /// let _backend = Rp2040Backend::<{ 2 * 1024 * 1024 }>::new(peripherals.FLASH, 256 * 1024);
    /// ```
    #[cfg(all(not(test), target_arch = "arm"))]
    pub fn new(
        flash_peripheral: Peri<'static, FLASH>,
        data_storage_start_address: usize,
    ) -> Result<Self, StorageError> {
        Self::validate_page_aligned_start_address(data_storage_start_address)?;
        let max_storage_slots = Self::calculate_max_storage_slots(data_storage_start_address);

        Ok(Self {
            flash: RefCell::new(Flash::new_blocking(flash_peripheral)),
            data_storage_start_address,
            max_storage_slots,
            page_buffer: RefCell::new([0xFF; FLASH_PAGE_SIZE]),
        })
    }

    /// Creates a host/non-ARM RP2040 backend with an in-memory flash mock.
    ///
    /// Parameters:
    /// - `data_storage_start_address`: first flash address reserved for block storage.
    ///
    /// Example:
    /// ```ignore
    /// use moonblokz_storage::backend_rp2040::Rp2040Backend;
    ///
    /// let _backend = Rp2040Backend::<{ 2 * 4096 }>::new(0);
    /// ```
    #[cfg(not(target_arch = "arm"))]
    pub fn new(data_storage_start_address: usize) -> Result<Self, StorageError> {
        Self::validate_page_aligned_start_address(data_storage_start_address)?;
        let max_storage_slots = Self::calculate_max_storage_slots(data_storage_start_address);

        Ok(Self {
            data_storage_start_address,
            max_storage_slots,
            page_buffer: RefCell::new([0xFF; FLASH_PAGE_SIZE]),
            flash_mock: RefCell::new(MockFlash::new()),
        })
    }

    /// Creates a host-test RP2040 backend with an in-memory flash mock.
    ///
    /// Parameters:
    /// - `data_storage_start_address`: first flash address reserved for block storage.
    ///
    /// Example:
    /// ```ignore
    /// use moonblokz_storage::backend_rp2040::Rp2040Backend;
    ///
    /// let _backend = Rp2040Backend::<{ 2 * 4096 }>::new_for_tests(0).unwrap_or_else(|_| unreachable!());
    /// ```
    #[cfg(test)]
    pub fn new_for_tests(data_storage_start_address: usize) -> Result<Self, StorageError> {
        Self::validate_page_aligned_start_address(data_storage_start_address)?;
        let max_storage_slots = Self::calculate_max_storage_slots(data_storage_start_address);

        Ok(Self {
            data_storage_start_address,
            max_storage_slots,
            page_buffer: RefCell::new([0xFF; FLASH_PAGE_SIZE]),
            flash_mock: RefCell::new(MockFlash::new()),
        })
    }

    fn calculate_max_storage_slots(data_storage_start_address: usize) -> StorageIndex {
        let available_bytes = RP2040_FLASH_SIZE.saturating_sub(data_storage_start_address);
        let block_storage_bytes = available_bytes.saturating_sub(CONTROL_PLANE_RESERVED_BYTES);
        let usable_pages = block_storage_bytes / FLASH_PAGE_SIZE;
        (usable_pages * BLOCKS_PER_PAGE) as StorageIndex
    }

    fn page_flash_address(&self, mapping: &Rp2040SlotMapping) -> usize {
        self.data_storage_start_address
            + CONTROL_PLANE_RESERVED_BYTES
            + mapping.page_index as usize * FLASH_PAGE_SIZE
    }

    fn slot_flash_address(&self, mapping: &Rp2040SlotMapping) -> usize {
        self.page_flash_address(mapping) + mapping.byte_offset_in_page
    }

    /// The flash address of the slot's flag byte.
    fn slot_flag_address(&self, storage_index: StorageIndex) -> Result<u32, StorageError> {
        if storage_index >= self.max_storage_slots {
            return Err(StorageError::InvalidIndex);
        }
        let mapping = map_storage_index(storage_index);
        Ok((self.slot_flash_address(&mapping) + SLOT_FLAG_OFFSET) as u32)
    }

    fn write_slot(
        &self,
        mapping: &Rp2040SlotMapping,
        block: &Block,
        flag: bool,
    ) -> Result<(), StorageError> {
        let page_address = self.page_flash_address(mapping);

        #[cfg(any(test, not(target_arch = "arm")))]
        {
            return self.write_slot_with_mock(page_address, mapping, block, flag);
        }

        #[cfg(all(not(test), target_arch = "arm"))]
        {
            return self.write_slot_with_flash(page_address, mapping, block, flag);
        }

        #[allow(unreachable_code)]
        Err(StorageError::BackendIo { code: 213 })
    }

    #[cfg(all(not(test), target_arch = "arm"))]
    fn write_slot_with_flash(
        &self,
        page_address: usize,
        mapping: &Rp2040SlotMapping,
        block: &Block,
        flag: bool,
    ) -> Result<(), StorageError> {
        let mut flash = self.flash.borrow_mut();
        let mut page_buffer = self.page_buffer.borrow_mut();
        flash
            .blocking_read(page_address as u32, &mut page_buffer[..])
            .map_err(|_| StorageError::BackendIo { code: 210 })?;

        Self::encode_block_to_slot(&mut page_buffer[..], mapping, block, flag)?;

        flash
            .blocking_erase(page_address as u32, (page_address + FLASH_PAGE_SIZE) as u32)
            .map_err(|_| StorageError::BackendIo { code: 211 })?;

        flash
            .blocking_write(page_address as u32, &page_buffer[..])
            .map_err(|_| StorageError::BackendIo { code: 212 })?;

        Ok(())
    }

    #[cfg(any(test, not(target_arch = "arm")))]
    fn write_slot_with_mock(
        &self,
        page_address: usize,
        mapping: &Rp2040SlotMapping,
        block: &Block,
        flag: bool,
    ) -> Result<(), StorageError> {
        let mut flash_mock = self.flash_mock.borrow_mut();
        let mut page_buffer = self.page_buffer.borrow_mut();
        flash_mock
            .read(page_address as u32, &mut page_buffer[..])
            .map_err(|code| StorageError::BackendIo { code })?;

        Self::encode_block_to_slot(&mut page_buffer[..], mapping, block, flag)?;

        flash_mock
            .erase(page_address as u32, (page_address + FLASH_PAGE_SIZE) as u32)
            .map_err(|code| StorageError::BackendIo { code })?;

        flash_mock
            .write(page_address as u32, &page_buffer[..])
            .map_err(|code| StorageError::BackendIo { code })?;

        Ok(())
    }

    /// Writes the block, its flag and the hash over both into the slot's bytes
    /// of the page buffer; the caller programs the page in one write, so the
    /// flag costs no extra erase or program (DEC-420).
    fn encode_block_to_slot(
        page_buffer: &mut [u8],
        mapping: &Rp2040SlotMapping,
        block: &Block,
        flag: bool,
    ) -> Result<(), StorageError> {
        let slot_start = mapping.byte_offset_in_page;
        let slot_end = slot_start + SLOT_SIZE_BYTES;
        page_buffer[slot_start..slot_end].fill(0);

        let block_bytes = block.serialized_bytes();
        if block_bytes.len() > MAX_BLOCK_SIZE {
            return Err(StorageError::BackendIo { code: 213 });
        }
        let data_end = slot_start + block_bytes.len();
        page_buffer[slot_start..data_end].copy_from_slice(block_bytes);

        page_buffer[slot_start + SLOT_FLAG_OFFSET] = u8::from(flag);

        let hash_start = slot_start + SLOT_HASH_OFFSET;
        let hash_end = hash_start + HASH_SIZE;
        let computed_hash = calculate_hash(&page_buffer[slot_start..hash_start]);
        page_buffer[hash_start..hash_end].copy_from_slice(&computed_hash);
        page_buffer[slot_start + SLOT_FLAG_OFFSET] = slot_flag::unmarked(flag);

        Ok(())
    }

    fn read_slot(
        &self,
        mapping: &Rp2040SlotMapping,
        out: &mut [u8; MAX_BLOCK_SIZE],
    ) -> Result<bool, StorageError> {
        let page_address = self.page_flash_address(mapping);

        #[cfg(any(test, not(target_arch = "arm")))]
        {
            return self.read_slot_with_mock(page_address, mapping, out);
        }

        #[cfg(all(not(test), target_arch = "arm"))]
        {
            return self.read_slot_with_flash(page_address, mapping, out);
        }

        #[allow(unreachable_code)]
        Err(StorageError::BackendIo { code: 220 })
    }

    #[cfg(any(test, not(target_arch = "arm")))]
    fn read_slot_with_mock(
        &self,
        page_address: usize,
        mapping: &Rp2040SlotMapping,
        out: &mut [u8; MAX_BLOCK_SIZE],
    ) -> Result<bool, StorageError> {
        let flash_mock = self.flash_mock.borrow();
        let mut page_buffer = self.page_buffer.borrow_mut();
        flash_mock
            .read(page_address as u32, &mut page_buffer[..])
            .map_err(|code| StorageError::BackendIo { code })?;

        let slot_start = mapping.byte_offset_in_page;
        let slot_end = slot_start + SLOT_SIZE_BYTES;
        Self::decode_slot_block(&mut page_buffer[slot_start..slot_end], out)
    }

    #[cfg(all(not(test), target_arch = "arm"))]
    fn read_slot_with_flash(
        &self,
        page_address: usize,
        mapping: &Rp2040SlotMapping,
        out: &mut [u8; MAX_BLOCK_SIZE],
    ) -> Result<bool, StorageError> {
        let mut flash = self.flash.borrow_mut();
        let mut page_buffer = self.page_buffer.borrow_mut();
        flash
            .blocking_read(page_address as u32, &mut page_buffer[..])
            .map_err(|_| StorageError::BackendIo { code: 220 })?;

        let slot_start = mapping.byte_offset_in_page;
        let slot_end = slot_start + SLOT_SIZE_BYTES;
        Self::decode_slot_block(&mut page_buffer[slot_start..slot_end], out)
    }

    /// Checks the slot's hash (over the block area and the flag's value) and
    /// the framing in place, in the page buffer, and copies the
    /// block bytes into `out` only once all hold; returns the flag.
    fn decode_slot_block(
        slot_bytes: &mut [u8],
        out: &mut [u8; MAX_BLOCK_SIZE],
    ) -> Result<bool, StorageError> {
        if slot_bytes.iter().all(|byte| *byte == 0xFF) {
            return Err(StorageError::BlockAbsent);
        }

        let mut stored_hash = [0u8; HASH_SIZE];
        stored_hash.copy_from_slice(&slot_bytes[SLOT_HASH_OFFSET..SLOT_HASH_OFFSET + HASH_SIZE]);

        let flag = slot_flag::flag_value(slot_bytes[SLOT_FLAG_OFFSET]);
        slot_bytes[SLOT_FLAG_OFFSET] = flag;
        if calculate_hash(&slot_bytes[..SLOT_HASH_OFFSET]) != stored_hash {
            return Err(StorageError::IntegrityFailure);
        }
        let block_bytes = &slot_bytes[..MAX_BLOCK_SIZE];
        BlockView::from_bytes(block_bytes).map_err(|_| StorageError::IntegrityFailure)?;
        out.copy_from_slice(block_bytes);
        Ok(flag != 0)
    }

    #[cfg(test)]
    fn with_corrupted_mock_slot_byte(&self, storage_index: StorageIndex, byte_index: usize) {
        let mapping = map_storage_index(storage_index);
        let slot_start = self.slot_flash_address(&mapping);
        self.flash_mock.borrow_mut().data[slot_start + byte_index] ^= 0xFF;
    }

    #[cfg(test)]
    fn write_mock_slot_raw(&self, storage_index: StorageIndex, slot_bytes: &[u8; SLOT_SIZE_BYTES]) {
        let mapping = map_storage_index(storage_index);
        let slot_start = self.slot_flash_address(&mapping);
        let slot_end = slot_start + SLOT_SIZE_BYTES;
        self.flash_mock.borrow_mut().data[slot_start..slot_end].copy_from_slice(slot_bytes);
    }

    fn control_plane_page_address(&self, replica_index: usize) -> usize {
        self.data_storage_start_address + replica_index * FLASH_PAGE_SIZE
    }

    fn read_page(
        &self,
        page_address: usize,
        out: &mut [u8; FLASH_PAGE_SIZE],
    ) -> Result<(), StorageError> {
        #[cfg(any(test, not(target_arch = "arm")))]
        {
            let flash_mock = self.flash_mock.borrow();
            return flash_mock
                .read(page_address as u32, out)
                .map_err(|code| StorageError::BackendIo { code });
        }

        #[cfg(all(not(test), target_arch = "arm"))]
        {
            let mut flash = self.flash.borrow_mut();
            return flash
                .blocking_read(page_address as u32, out)
                .map_err(|_| StorageError::BackendIo { code: 210 });
        }

        #[allow(unreachable_code)]
        Err(StorageError::BackendIo { code: 210 })
    }

    fn erase_page(&self, page_address: usize) -> Result<(), StorageError> {
        let page_end = page_address + FLASH_PAGE_SIZE;
        #[cfg(any(test, not(target_arch = "arm")))]
        {
            let mut flash_mock = self.flash_mock.borrow_mut();
            return flash_mock
                .erase(page_address as u32, page_end as u32)
                .map_err(|code| StorageError::BackendIo { code });
        }

        #[cfg(all(not(test), target_arch = "arm"))]
        {
            let mut flash = self.flash.borrow_mut();
            return flash
                .blocking_erase(page_address as u32, page_end as u32)
                .map_err(|_| StorageError::BackendIo { code: 211 });
        }

        #[allow(unreachable_code)]
        Err(StorageError::BackendIo { code: 211 })
    }

    fn write_page(
        &self,
        page_address: usize,
        page: &[u8; FLASH_PAGE_SIZE],
    ) -> Result<(), StorageError> {
        #[cfg(any(test, not(target_arch = "arm")))]
        {
            let mut flash_mock = self.flash_mock.borrow_mut();
            return flash_mock
                .write(page_address as u32, page)
                .map_err(|code| StorageError::BackendIo { code });
        }

        #[cfg(all(not(test), target_arch = "arm"))]
        {
            let mut flash = self.flash.borrow_mut();
            return flash
                .blocking_write(page_address as u32, page)
                .map_err(|_| StorageError::BackendIo { code: 212 });
        }

        #[allow(unreachable_code)]
        Err(StorageError::BackendIo { code: 212 })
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

    /// Encodes `record` into `out`, which the caller zeroes first (the bytes
    /// written are the same as ever; Story 12.1 only stopped returning a
    /// 2 KB array by value).
    fn serialize_control_record(record: &ControlRecord, out: &mut [u8; CONTROL_PLANE_ENTRY_SIZE]) {
        out[CP_VERSION_OFFSET] = CONTROL_PLANE_VERSION;
        // Intentional truncation: PRIVATE_KEY_SIZE is guaranteed <= 255 by the
        // control-plane schema.
        out[CP_PRIVATE_KEY_SIZE_OFFSET] = PRIVATE_KEY_SIZE as u8;
        out[CP_PRIVATE_KEY_OFFSET..CP_PRIVATE_KEY_OFFSET + PRIVATE_KEY_SIZE]
            .copy_from_slice(&record.private_key);
        out[CP_OWN_NODE_ID_OFFSET..CP_OWN_NODE_ID_OFFSET + 4]
            .copy_from_slice(&record.data.own_node_id.to_le_bytes());
        // Intentional truncation: INIT_PARAMS_SIZE is guaranteed <= 255 by the
        // control-plane schema.
        out[CP_INIT_PARAMS_SIZE_OFFSET] = INIT_PARAMS_SIZE as u8;
        out[CP_INIT_PARAMS_OFFSET..CP_INIT_PARAMS_OFFSET + INIT_PARAMS_SIZE]
            .copy_from_slice(&record.data.init_params);

        // Lossless: chain-types asserts `MAX_BLOCK_SIZE <= u32::MAX`.
        let max_block_size = MAX_BLOCK_SIZE as u32;
        out[CP_MAX_BLOCK_SIZE_OFFSET..CP_MAX_BLOCK_SIZE_OFFSET + 4]
            .copy_from_slice(&max_block_size.to_le_bytes());

        if let Some(chain_configuration) = &record.data.chain_configuration {
            let bytes = chain_configuration.serialized_bytes();
            out[CP_CHAIN_CONFIG_OFFSET..CP_CHAIN_CONFIG_OFFSET + bytes.len()]
                .copy_from_slice(bytes);
        }

        let crc = Self::crc32(&out[..CP_CRC32_OFFSET]);
        out[CP_CRC32_OFFSET..CP_CRC32_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
    }

    /// The entry checks, in the order `deserialize_control_record` applies them,
    /// without decoding anything: shared with the byte-level chain-config write
    /// so both classify a replica alike (Story 12.2, DEC-299). The chain-config
    /// block is checked through a borrowed view, with no 2 KB copy.
    fn validate_control_entry(bytes: &[u8; CONTROL_PLANE_ENTRY_SIZE]) -> Result<(), StorageError> {
        let all_zero = bytes.iter().all(|v| *v == 0);
        let all_ff = bytes.iter().all(|v| *v == 0xFF);
        if all_zero || all_ff {
            return Err(StorageError::ControlPlaneUninitialized);
        }

        let mut crc_bytes = [0u8; 4];
        crc_bytes.copy_from_slice(&bytes[CP_CRC32_OFFSET..CP_CRC32_OFFSET + 4]);
        let stored_crc = u32::from_le_bytes(crc_bytes);
        let computed_crc = Self::crc32(&bytes[..CP_CRC32_OFFSET]);
        if stored_crc != computed_crc {
            return Err(StorageError::ControlPlaneCorrupted);
        }

        if bytes[CP_VERSION_OFFSET] != CONTROL_PLANE_VERSION
            || bytes[CP_PRIVATE_KEY_SIZE_OFFSET] as usize != PRIVATE_KEY_SIZE
            || bytes[CP_INIT_PARAMS_SIZE_OFFSET] as usize != INIT_PARAMS_SIZE
        {
            return Err(StorageError::ControlPlaneIncompatible);
        }

        let mut max_block_size_bytes = [0u8; 4];
        max_block_size_bytes
            .copy_from_slice(&bytes[CP_MAX_BLOCK_SIZE_OFFSET..CP_MAX_BLOCK_SIZE_OFFSET + 4]);
        let persisted_max_block_size = u32::from_le_bytes(max_block_size_bytes) as usize;
        if persisted_max_block_size != MAX_BLOCK_SIZE {
            return Err(StorageError::ControlPlaneIncompatible);
        }

        if bytes[CP_CHAIN_CONFIG_OFFSET] != 0 {
            BlockView::from_bytes(
                &bytes[CP_CHAIN_CONFIG_OFFSET..CP_CHAIN_CONFIG_OFFSET + MAX_BLOCK_SIZE],
            )
            .map_err(|_| StorageError::ControlPlaneCorrupted)?;
        }
        Ok(())
    }

    fn deserialize_control_record(
        bytes: &[u8; CONTROL_PLANE_ENTRY_SIZE],
    ) -> Result<ControlRecord, StorageError> {
        Self::validate_control_entry(bytes)?;

        let mut private_key = [0u8; PRIVATE_KEY_SIZE];
        private_key.copy_from_slice(
            &bytes[CP_PRIVATE_KEY_OFFSET..CP_PRIVATE_KEY_OFFSET + PRIVATE_KEY_SIZE],
        );

        let mut own_node_id_bytes = [0u8; 4];
        own_node_id_bytes.copy_from_slice(&bytes[CP_OWN_NODE_ID_OFFSET..CP_OWN_NODE_ID_OFFSET + 4]);
        let own_node_id = u32::from_le_bytes(own_node_id_bytes);

        let mut init_params = [0u8; INIT_PARAMS_SIZE];
        init_params.copy_from_slice(
            &bytes[CP_INIT_PARAMS_OFFSET..CP_INIT_PARAMS_OFFSET + INIT_PARAMS_SIZE],
        );

        let chain_configuration = if bytes[CP_CHAIN_CONFIG_OFFSET] == 0 {
            None
        } else {
            Some(
                Block::from_bytes(
                    &bytes[CP_CHAIN_CONFIG_OFFSET..CP_CHAIN_CONFIG_OFFSET + MAX_BLOCK_SIZE],
                )
                .map_err(|_| StorageError::ControlPlaneCorrupted)?,
            )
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

    // The control-plane page goes through the backend's own `page_buffer`,
    // never a local page: on the node these run under the blockchain task's
    // deepest stack root, and out of line so the replica loop does not stack
    // one frame per replica (Story 12.1 AC3 footprint).
    #[inline(never)]
    fn read_control_record_from_replica(
        &self,
        replica_index: usize,
    ) -> Result<ControlRecord, StorageError> {
        let page_address = self.control_plane_page_address(replica_index);
        let mut page = self.page_buffer.borrow_mut();
        self.read_page(page_address, &mut page)?;
        let entry: &[u8; CONTROL_PLANE_ENTRY_SIZE] = page[..CONTROL_PLANE_ENTRY_SIZE]
            .try_into()
            .map_err(|_| StorageError::ControlPlaneCorrupted)?;
        Self::deserialize_control_record(entry)
    }

    /// Reads one replica into `page_buffer` and classifies its entry, with no
    /// decode (Story 12.2, DEC-299). The borrow ends before returning.
    #[inline(never)]
    fn classify_control_replica(&self, replica_index: usize) -> Result<(), StorageError> {
        let mut page = self.page_buffer.borrow_mut();
        self.read_page(self.control_plane_page_address(replica_index), &mut page)?;
        let entry: &[u8; CONTROL_PLANE_ENTRY_SIZE] = page[..CONTROL_PLANE_ENTRY_SIZE]
            .try_into()
            .map_err(|_| StorageError::ControlPlaneCorrupted)?;
        Self::validate_control_entry(entry)
    }

    #[inline(never)]
    fn write_control_record_to_replica(
        &self,
        replica_index: usize,
        record: &ControlRecord,
    ) -> Result<(), StorageError> {
        let page_address = self.control_plane_page_address(replica_index);
        let mut page = self.page_buffer.borrow_mut();
        page.fill(0);
        let entry: &mut [u8; CONTROL_PLANE_ENTRY_SIZE] = (&mut page[..CONTROL_PLANE_ENTRY_SIZE])
            .try_into()
            .map_err(|_| StorageError::ControlPlaneCorrupted)?;
        Self::serialize_control_record(record, entry);
        self.erase_page(page_address)?;
        self.write_page(page_address, &page)
    }

    fn load_primary_control_record_and_repair(&self) -> Result<ControlRecord, StorageError> {
        let (source, invalid) = self.classify_control_replicas()?;
        let record = self.read_control_record_from_replica(source)?;
        for (index, is_invalid) in invalid.iter().enumerate() {
            if *is_invalid {
                self.write_control_record_to_replica(index, &record)?;
            }
        }
        Ok(record)
    }

    /// Classifies every control replica with the shared entry validator: the
    /// first valid one and which are invalid, or, with none valid, the error
    /// by priority Incompatible > Corrupted > Uninitialized. A read error on
    /// any replica aborts.
    fn classify_control_replicas(
        &self,
    ) -> Result<(usize, [bool; CONTROL_PLANE_COUNT]), StorageError> {
        let mut first_valid: Option<usize> = None;
        let mut invalid = [false; CONTROL_PLANE_COUNT];
        let mut saw_non_uninitialized = false;
        let mut saw_incompatible = false;
        for (index, is_invalid) in invalid.iter_mut().enumerate() {
            match self.classify_control_replica(index) {
                Ok(()) => {
                    if first_valid.is_none() {
                        first_valid = Some(index);
                    }
                }
                Err(StorageError::ControlPlaneUninitialized) => *is_invalid = true,
                Err(StorageError::ControlPlaneIncompatible) => {
                    saw_non_uninitialized = true;
                    saw_incompatible = true;
                    *is_invalid = true;
                }
                Err(StorageError::ControlPlaneCorrupted) => {
                    saw_non_uninitialized = true;
                    *is_invalid = true;
                }
                Err(err) => return Err(err),
            }
        }
        match first_valid {
            Some(source) => Ok((source, invalid)),
            None if saw_incompatible => Err(StorageError::ControlPlaneIncompatible),
            None if saw_non_uninitialized => Err(StorageError::ControlPlaneCorrupted),
            None => Err(StorageError::ControlPlaneUninitialized),
        }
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
    /// ```ignore
    /// use moonblokz_storage::backend_rp2040::Rp2040Backend;
    ///
    /// let mut storage = Rp2040Backend::<{ 2 * 1024 * 1024 }>::new(flash, storage_flash_offset)?;
    /// let key = storage.load_private_key()?; // handed to the crypto module
    /// ```
    pub fn load_private_key(&mut self) -> Result<[u8; PRIVATE_KEY_SIZE], StorageError> {
        Ok(self.load_primary_control_record_and_repair()?.private_key)
    }
}

impl<const RP2040_FLASH_SIZE: usize> StorageTrait for Rp2040Backend<RP2040_FLASH_SIZE> {
    fn init(
        &mut self,
        private_key: [u8; PRIVATE_KEY_SIZE],
        own_node_id: u32,
        init_params: [u8; INIT_PARAMS_SIZE],
    ) -> Result<(), StorageError> {
        Self::validate_page_aligned_start_address(self.data_storage_start_address)?;
        let first_page = self.data_storage_start_address / FLASH_PAGE_SIZE;
        let page_count =
            (RP2040_FLASH_SIZE.saturating_sub(self.data_storage_start_address)) / FLASH_PAGE_SIZE;
        for page in 0..page_count {
            let page_address = (first_page + page) * FLASH_PAGE_SIZE;
            self.erase_page(page_address)?;
        }

        let record = ControlRecord {
            private_key,
            data: ControlPlaneData {
                own_node_id,
                init_params,
                chain_configuration: None,
            },
        };

        for replica_index in 0..CONTROL_PLANE_COUNT {
            self.write_control_record_to_replica(replica_index, &record)?;
        }

        Ok(())
    }

    fn save_block(
        &mut self,
        storage_index: StorageIndex,
        block: &Block,
        flag: bool,
    ) -> Result<(), StorageError> {
        if storage_index >= self.max_storage_slots {
            return Err(StorageError::InvalidIndex);
        }

        let mapping = map_storage_index(storage_index);
        self.write_slot(&mapping, block, flag)
    }

    fn read_block_into(
        &self,
        storage_index: StorageIndex,
        out: &mut [u8; MAX_BLOCK_SIZE],
    ) -> Result<bool, StorageError> {
        if storage_index >= self.max_storage_slots {
            return Err(StorageError::InvalidIndex);
        }

        let mapping = map_storage_index(storage_index);
        self.read_slot(&mapping, out)
    }

    fn mark_block(&mut self, storage_index: StorageIndex) -> Result<(), StorageError> {
        let address = self.slot_flag_address(storage_index)?;
        // One byte; the flash driver pads the rest of its program with ones,
        // which leaves it as it is.
        #[cfg(any(test, not(target_arch = "arm")))]
        return self
            .flash_mock
            .borrow_mut()
            .write(address, &[slot_flag::MARK])
            .map_err(|code| StorageError::BackendIo { code });

        #[cfg(all(not(test), target_arch = "arm"))]
        return self
            .flash
            .borrow_mut()
            .blocking_write(address, &[slot_flag::MARK])
            .map_err(|_| StorageError::BackendIo { code: 212 });
    }

    fn is_marked(&self, storage_index: StorageIndex) -> Result<bool, StorageError> {
        let address = self.slot_flag_address(storage_index)?;
        let mut raw = [0u8; 1];
        #[cfg(any(test, not(target_arch = "arm")))]
        self.flash_mock
            .borrow()
            .read(address, &mut raw)
            .map_err(|code| StorageError::BackendIo { code })?;

        #[cfg(all(not(test), target_arch = "arm"))]
        self.flash
            .borrow_mut()
            .blocking_read(address, &mut raw)
            .map_err(|_| StorageError::BackendIo { code: 220 })?;

        Ok(slot_flag::is_marked(raw[0]))
    }

    fn capacity(&self) -> StorageIndex {
        self.max_storage_slots
    }

    /// Works on the page bytes, with no decoded record and no block copy, so it
    /// stays off the node's deepest stack path (Story 12.2, DEC-299). It writes
    /// exactly the bytes the record-level path wrote: the same replica choice and
    /// repair, the same refusals in the same order, and a page that equals
    /// `serialize_control_record` of the updated record over a zeroed page.
    fn set_chain_configuration(&mut self, block: &Block) -> Result<(), StorageError> {
        let (source, invalid) = self.classify_control_replicas()?;

        let mut page = self.page_buffer.borrow_mut();
        self.read_page(self.control_plane_page_address(source), &mut page)?;
        // The classification validated an earlier read of this page; this one
        // is validated too, so nothing unchecked is sealed under a fresh CRC.
        let entry: &[u8; CONTROL_PLANE_ENTRY_SIZE] = page[..CONTROL_PLANE_ENTRY_SIZE]
            .try_into()
            .map_err(|_| StorageError::ControlPlaneCorrupted)?;
        Self::validate_control_entry(entry)?;
        // The record-level path rewrote pages from a zeroed buffer: past the
        // entry (outside the CRC) a page is zero.
        page[CONTROL_PLANE_ENTRY_SIZE..].fill(0);

        let bytes = block.serialized_bytes();
        let already_set = page[CP_CHAIN_CONFIG_OFFSET] != 0;
        let refusal = if already_set {
            Some(StorageError::ChainConfigurationAlreadySet)
        } else if BlockView::from_bytes(bytes).is_err() {
            Some(StorageError::BackendIo { code: 213 })
        } else {
            None
        };
        if !already_set {
            // A `None` region is all zero in the record-level bytes, whatever
            // stood behind its first byte; the block, if accepted, goes there.
            let region = &mut page[CP_CHAIN_CONFIG_OFFSET..CP_CHAIN_CONFIG_OFFSET + MAX_BLOCK_SIZE];
            region.fill(0);
            if refusal.is_none() {
                region[..bytes.len()].copy_from_slice(bytes);
            }
            let crc = Self::crc32(&page[..CP_CRC32_OFFSET]);
            page[CP_CRC32_OFFSET..CP_CRC32_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
        }

        // A refusal still repairs the invalid replicas with the valid page, as
        // the record-level load did before either check. On success the write
        // below covers them, so each replica is written once.
        if let Some(refusal) = refusal {
            for (index, is_invalid) in invalid.iter().enumerate() {
                if *is_invalid {
                    let address = self.control_plane_page_address(index);
                    self.erase_page(address)?;
                    self.write_page(address, &page)?;
                }
            }
            return Err(refusal);
        }

        for index in 0..CONTROL_PLANE_COUNT {
            let address = self.control_plane_page_address(index);
            self.erase_page(address)?;
            self.write_page(address, &page)?;
        }

        Ok(())
    }

    fn load_control_data(&mut self) -> Result<ControlPlaneData, StorageError> {
        Ok(self.load_primary_control_record_and_repair()?.data)
    }
}

#[cfg(any(test, not(target_arch = "arm")))]
struct MockFlash<const SIZE: usize> {
    data: [u8; SIZE],
    /// Test seam: `(reads to let pass, byte offset)` — the next read after
    /// that many flips that byte of what it returns, once (a disturbed read).
    #[cfg(test)]
    flip_read: core::cell::Cell<Option<(usize, usize)>>,
    #[cfg(test)]
    erases: usize,
}

#[cfg(any(test, not(target_arch = "arm")))]
impl<const SIZE: usize> MockFlash<SIZE> {
    fn new() -> Self {
        Self {
            data: [0xFF; SIZE],
            #[cfg(test)]
            flip_read: core::cell::Cell::new(None),
            #[cfg(test)]
            erases: 0,
        }
    }

    fn read(&self, from: u32, out: &mut [u8]) -> Result<(), u16> {
        let from_index = from as usize;
        let to_index = from_index + out.len();
        if to_index > SIZE {
            return Err(230);
        }
        out.copy_from_slice(&self.data[from_index..to_index]);
        #[cfg(test)]
        if let Some((pass, at)) = self.flip_read.get() {
            if pass == 0 {
                self.flip_read.set(None);
                out[at] ^= 0xFF;
            } else {
                self.flip_read.set(Some((pass - 1, at)));
            }
        }
        Ok(())
    }

    fn erase(&mut self, from: u32, to: u32) -> Result<(), u16> {
        let from_index = from as usize;
        let to_index = to as usize;
        if from_index > to_index || to_index > SIZE {
            return Err(231);
        }
        self.data[from_index..to_index].fill(0xFF);
        #[cfg(test)]
        {
            self.erases += 1;
        }
        Ok(())
    }

    fn write(&mut self, from: u32, bytes: &[u8]) -> Result<(), u16> {
        let from_index = from as usize;
        let to_index = from_index + bytes.len();
        if to_index > SIZE {
            return Err(232);
        }
        // As NOR flash: a program only clears bits, an erase sets them.
        for (stored, byte) in self.data[from_index..to_index].iter_mut().zip(bytes) {
            *stored &= *byte;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CONTROL_PLANE_COUNT;

    const TEST_FLASH_ONE_BLOCK_PAGE: usize = (CONTROL_PLANE_COUNT + 1) * FLASH_PAGE_SIZE;
    const TEST_FLASH_TWO_BLOCK_PAGES: usize = (CONTROL_PLANE_COUNT + 2) * FLASH_PAGE_SIZE;
    const TEST_FLASH_THREE_BLOCK_PAGES: usize = (CONTROL_PLANE_COUNT + 3) * FLASH_PAGE_SIZE;
    const TEST_FLASH_FOUR_BLOCK_PAGES: usize = (CONTROL_PLANE_COUNT + 4) * FLASH_PAGE_SIZE;
    const TEST_FLASH_EIGHT_BLOCK_PAGES: usize = (CONTROL_PLANE_COUNT + 8) * FLASH_PAGE_SIZE;

    fn block_from_marker(marker: u8) -> Block {
        let mut bytes = [0u8; MAX_BLOCK_SIZE];
        bytes[0] = marker;

        let parse_result = Block::from_bytes(&bytes);
        assert!(parse_result.is_ok());
        match parse_result {
            Ok(value) => value,
            Err(_) => unreachable!(),
        }
    }

    /// Story 12.2 (DEC-299): the byte-level chain-config write leaves every
    /// replica's whole page exactly as the record-level path did, which is
    /// `serialize_control_record` of the updated record over a zeroed page.
    /// The test uses a short block (the region's padding must be zero), a
    /// corrupted replica 0 (replica 1 is the source), garbage behind the
    /// source's None region byte and garbage in the source's page tail
    /// (outside the CRC); neither garbage may spread.
    #[test]
    fn chain_config_write_matches_the_record_level_pages() {
        let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        assert!(
            backend
                .init([7u8; PRIVATE_KEY_SIZE], 4, [9u8; INIT_PARAMS_SIZE])
                .is_ok()
        );
        let replica = |index: usize| index * FLASH_PAGE_SIZE;
        {
            let mut flash = backend.flash_mock.borrow_mut();
            flash.data[replica(0) + CP_OWN_NODE_ID_OFFSET] ^= 0xFF;
            flash.data[replica(1) + CONTROL_PLANE_ENTRY_SIZE..replica(1) + FLASH_PAGE_SIZE]
                .fill(0xA5);
            // A None entry only reads the region's first byte: garbage behind
            // it (under a valid CRC) must not survive the write either.
            let region = replica(1) + CP_CHAIN_CONFIG_OFFSET;
            flash.data[region + 1..region + MAX_BLOCK_SIZE].fill(0x5A);
            let crc = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::crc32(
                &flash.data[replica(1)..replica(1) + CP_CRC32_OFFSET],
            );
            flash.data[replica(1) + CP_CRC32_OFFSET..replica(1) + CP_CRC32_OFFSET + 4]
                .copy_from_slice(&crc.to_le_bytes());
        }
        let mut bytes = [0u8; moonblokz_chain_types::HEADER_SIZE + 10];
        bytes[0] = 1;
        bytes[moonblokz_chain_types::HEADER_SIZE..].fill(0x3C);
        let block = Block::from_bytes(&bytes).unwrap_or_else(|_| unreachable!());

        assert!(backend.set_chain_configuration(&block).is_ok());

        let record = ControlRecord {
            private_key: [7u8; PRIVATE_KEY_SIZE],
            data: ControlPlaneData {
                own_node_id: 4,
                init_params: [9u8; INIT_PARAMS_SIZE],
                chain_configuration: Some(
                    Block::from_bytes(block.serialized_bytes()).unwrap_or_else(|_| unreachable!()),
                ),
            },
        };
        let mut expected = [0u8; FLASH_PAGE_SIZE];
        let entry: &mut [u8; CONTROL_PLANE_ENTRY_SIZE] = (&mut expected
            [..CONTROL_PLANE_ENTRY_SIZE])
            .try_into()
            .unwrap_or_else(|_| unreachable!());
        Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::serialize_control_record(&record, entry);
        let flash = backend.flash_mock.borrow();
        for index in 0..CONTROL_PLANE_COUNT {
            assert_eq!(
                &flash.data[replica(index)..replica(index) + FLASH_PAGE_SIZE],
                &expected[..],
                "replica {index}"
            );
        }
    }

    #[test]
    fn new_calculates_max_slots_from_storage_geometry() {
        let backend = Rp2040Backend::<TEST_FLASH_THREE_BLOCK_PAGES>::new_for_tests(FLASH_PAGE_SIZE)
            .unwrap_or_else(|_| unreachable!());
        assert_eq!(
            backend.max_storage_slots,
            (2 * BLOCKS_PER_PAGE) as StorageIndex
        );
    }

    #[test]
    fn capacity_reports_slot_count() {
        let backend = Rp2040Backend::<TEST_FLASH_THREE_BLOCK_PAGES>::new_for_tests(FLASH_PAGE_SIZE)
            .unwrap_or_else(|_| unreachable!());
        assert_eq!(backend.capacity(), (2 * BLOCKS_PER_PAGE) as StorageIndex);
    }

    #[test]
    fn new_for_tests_returns_error_on_misaligned_start_address() {
        let backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(1);
        assert!(matches!(backend, Err(StorageError::InvalidConfiguration)));
    }

    #[test]
    fn first_page_mapping_is_deterministic() {
        let mapping = map_storage_index(0);
        assert_eq!(mapping.page_index, 0);
        assert_eq!(mapping.slot_index, 0);
        assert_eq!(mapping.byte_offset_in_page, 0);
    }

    #[test]
    fn last_slot_in_page_maps_to_expected_offset() {
        let index = (BLOCKS_PER_PAGE - 1) as StorageIndex;
        let mapping = map_storage_index(index);

        assert_eq!(mapping.page_index, 0);
        assert_eq!(mapping.slot_index, (BLOCKS_PER_PAGE - 1) as StorageIndex);
        assert_eq!(
            mapping.byte_offset_in_page,
            (BLOCKS_PER_PAGE - 1) * SLOT_SIZE_BYTES
        );
    }

    #[test]
    fn page_boundary_transition_maps_correctly() {
        let first_next_page = BLOCKS_PER_PAGE as StorageIndex;
        let mapping = map_storage_index(first_next_page);

        assert_eq!(mapping.page_index, 1);
        assert_eq!(mapping.slot_index, 0);
        assert_eq!(mapping.byte_offset_in_page, 0);
    }

    #[test]
    fn high_index_mapping_stays_consistent() {
        let high_index = StorageIndex::MAX;
        let mapping = map_storage_index(high_index);

        let expected_page = high_index / BLOCKS_PER_PAGE_INDEX;
        let expected_slot = high_index % BLOCKS_PER_PAGE_INDEX;

        assert_eq!(mapping.page_index, expected_page);
        assert_eq!(mapping.slot_index, expected_slot);
        assert_eq!(
            mapping.byte_offset_in_page,
            expected_slot as usize * SLOT_SIZE_BYTES
        );
    }

    #[test]
    fn save_block_succeeds_for_valid_index() {
        let mut backend = Rp2040Backend::<TEST_FLASH_TWO_BLOCK_PAGES>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        let block = block_from_marker(7);

        let save_result = backend.save_block(1, &block, false);
        assert!(save_result.is_ok());

        let read_result = backend.read_block(1);
        assert!(read_result.is_ok());
        let read_block = read_result.unwrap();
        assert_eq!(read_block.serialized_bytes(), block.serialized_bytes());
    }

    #[test]
    fn save_block_rejects_invalid_index() {
        let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        let block = block_from_marker(8);

        let save_result = backend.save_block(BLOCKS_PER_PAGE as StorageIndex, &block, false);
        assert!(matches!(save_result, Err(StorageError::InvalidIndex)));
    }

    #[test]
    fn save_block_succeeds_at_last_valid_index() {
        let mut backend = Rp2040Backend::<TEST_FLASH_EIGHT_BLOCK_PAGES>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        let block = block_from_marker(9);
        let last_valid_index = backend.max_storage_slots - 1;

        let save_result = backend.save_block(last_valid_index, &block, false);
        assert!(save_result.is_ok());
    }

    #[test]
    fn storage_start_address_reduces_capacity() {
        let backend =
            Rp2040Backend::<TEST_FLASH_THREE_BLOCK_PAGES>::new_for_tests(2 * FLASH_PAGE_SIZE)
                .unwrap_or_else(|_| unreachable!());
        assert_eq!(backend.max_storage_slots, BLOCKS_PER_PAGE as StorageIndex);
        assert_eq!(backend.data_storage_start_address, 2 * FLASH_PAGE_SIZE);
    }

    #[test]
    fn slot_flash_address_uses_storage_start_address() {
        let backend = Rp2040Backend::<TEST_FLASH_FOUR_BLOCK_PAGES>::new_for_tests(FLASH_PAGE_SIZE)
            .unwrap_or_else(|_| unreachable!());
        let mapping = map_storage_index(BLOCKS_PER_PAGE as StorageIndex);
        let address = backend.slot_flash_address(&mapping);

        assert_eq!(address, (CONTROL_PLANE_COUNT + 2) * FLASH_PAGE_SIZE);
    }

    #[test]
    fn read_block_reports_absent_for_empty_slot() {
        let backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        let read_result = backend.read_block(0);
        assert!(matches!(read_result, Err(StorageError::BlockAbsent)));
    }

    #[test]
    fn read_block_rejects_invalid_index() {
        let backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        let read_result = backend.read_block(BLOCKS_PER_PAGE as StorageIndex);
        assert!(matches!(read_result, Err(StorageError::InvalidIndex)));
    }

    #[test]
    fn read_block_detects_hash_mismatch() {
        let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        let block = block_from_marker(11);
        assert!(backend.save_block(0, &block, false).is_ok());

        // Corrupt first byte of stored hash in slot.
        let hash_byte_index = SLOT_HASH_OFFSET;
        backend.with_corrupted_mock_slot_byte(0, hash_byte_index);

        let read_result = backend.read_block(0);
        assert!(matches!(read_result, Err(StorageError::IntegrityFailure)));
    }

    #[test]
    fn read_block_succeeds_at_last_valid_index() {
        let mut backend = Rp2040Backend::<TEST_FLASH_EIGHT_BLOCK_PAGES>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        let block = block_from_marker(12);
        let last_valid_index = backend.max_storage_slots - 1;
        assert!(backend.save_block(last_valid_index, &block, false).is_ok());

        let read_result = backend.read_block(last_valid_index);
        assert!(read_result.is_ok());
    }

    #[test]
    fn read_block_detects_partially_written_slot_data() {
        let backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        let mut raw_slot = [0xFFu8; SLOT_SIZE_BYTES];
        raw_slot[0] = 1;
        raw_slot[1] = 2;
        backend.write_mock_slot_raw(0, &raw_slot);

        let read_result = backend.read_block(0);
        assert!(matches!(read_result, Err(StorageError::IntegrityFailure)));
    }

    #[test]
    fn read_block_detects_malformed_slot_with_matching_hash() {
        let backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        let mut raw_slot = [0u8; SLOT_SIZE_BYTES];
        let computed_hash = calculate_hash(&raw_slot[..SLOT_HASH_OFFSET]);
        raw_slot[SLOT_HASH_OFFSET..SLOT_HASH_OFFSET + HASH_SIZE].copy_from_slice(&computed_hash);
        backend.write_mock_slot_raw(0, &raw_slot);

        let read_result = backend.read_block(0);
        assert!(matches!(read_result, Err(StorageError::IntegrityFailure)));
    }

    /// The slot bytes as stored in the mock flash.
    fn mock_slot_bytes(
        backend: &Rp2040Backend<TEST_FLASH_ONE_BLOCK_PAGE>,
        storage_index: StorageIndex,
    ) -> [u8; SLOT_SIZE_BYTES] {
        let mapping = map_storage_index(storage_index);
        let start = backend.slot_flash_address(&mapping);
        let mut out = [0u8; SLOT_SIZE_BYTES];
        out.copy_from_slice(&backend.flash_mock.borrow().data[start..start + SLOT_SIZE_BYTES]);
        out
    }

    /// DEC-419 / DEC-427, pinned on the stored fields: on the reference tier a
    /// slot is 2015 block bytes, the flag byte and the SHA-256 over both —
    /// 2048 B, two per page. The hash values were computed independently
    /// (SHA-256 of the zero-padded block with marker 11, then the flag byte).
    #[cfg(feature = "block-size-2015")]
    #[test]
    fn the_slot_layout_pins_the_flag_and_the_hash_over_block_and_flag() {
        assert_eq!(SLOT_SIZE_BYTES, 2048);
        assert_eq!(BLOCKS_PER_PAGE, 2);
        let golden: [(bool, &str); 2] = [
            (
                false,
                "d7f59b664cfbc7f00fc14c9d9c46e2f43d612a1385086be0ccda026cf039d524",
            ),
            (
                true,
                "217c28a341449c856d9c15745d3054cea4be526cbf7f0e844c023b5b306a2afe",
            ),
        ];
        for (flag, hash_hex) in golden {
            let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
                .unwrap_or_else(|_| unreachable!());
            assert!(backend.save_block(1, &block_from_marker(11), flag).is_ok());
            let slot = mock_slot_bytes(&backend, 1);
            assert_eq!(slot[0], 11);
            assert!(slot[1..MAX_BLOCK_SIZE].iter().all(|byte| *byte == 0));
            assert_eq!(slot[MAX_BLOCK_SIZE], if flag { 0xFF } else { 0xFE });
            let mut expected = [0u8; HASH_SIZE];
            for (i, byte) in expected.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&hash_hex[2 * i..2 * i + 2], 16)
                    .unwrap_or_else(|_| unreachable!());
            }
            assert_eq!(&slot[MAX_BLOCK_SIZE + 1..], &expected[..]);
            let mut out = [0u8; MAX_BLOCK_SIZE];
            assert!(matches!(backend.read_block_into(1, &mut out), Ok(f) if f == flag));
        }
    }

    /// DEC-427: the flag is under the slot hash, so corruption cannot turn it
    /// either way, on an unmarked and on a marked slot.
    #[test]
    fn a_corrupted_flag_fails_the_slot() {
        for flag in [false, true] {
            for marked in [false, true] {
                let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
                    .unwrap_or_else(|_| unreachable!());
                assert!(backend.save_block(0, &block_from_marker(21), flag).is_ok());
                if marked {
                    assert!(backend.mark_block(0).is_ok());
                }
                let mut slot = mock_slot_bytes(&backend, 0);
                slot[SLOT_FLAG_OFFSET] ^= 1;
                backend.write_mock_slot_raw(0, &slot);
                assert!(matches!(
                    backend.read_block(0),
                    Err(StorageError::IntegrityFailure)
                ));
            }
        }
    }

    /// DEC-581: marking changes the seven mark bits and nothing else, without
    /// an erase, in either slot of a page; the neighbour's save keeps the raw
    /// byte, the slot's own save clears it.
    #[test]
    fn a_mark_programs_seven_bits_of_the_flag_byte() {
        for flag in [false, true] {
            for idx in 0..BLOCKS_PER_PAGE as StorageIndex {
                let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
                    .unwrap_or_else(|_| unreachable!());
                for slot in 0..BLOCKS_PER_PAGE as StorageIndex {
                    assert!(
                        backend
                            .save_block(slot, &block_from_marker(21), flag)
                            .is_ok()
                    );
                }
                let mut expected = backend.flash_mock.borrow().data;
                let at = backend
                    .slot_flag_address(idx)
                    .unwrap_or_else(|_| unreachable!()) as usize;
                expected[at] = u8::from(flag);
                let erases = backend.flash_mock.borrow().erases;
                assert!(backend.mark_block(idx).is_ok());
                assert_eq!(backend.flash_mock.borrow().erases, erases);
                assert!(backend.flash_mock.borrow().data == expected);

                let neighbour = (idx + 1) % BLOCKS_PER_PAGE as StorageIndex;
                assert!(
                    backend
                        .save_block(neighbour, &block_from_marker(22), !flag)
                        .is_ok()
                );
                assert_eq!(backend.flash_mock.borrow().data[at], u8::from(flag));
                assert!(
                    backend
                        .save_block(idx, &block_from_marker(23), flag)
                        .is_ok()
                );
                assert_eq!(
                    backend.flash_mock.borrow().data[at],
                    slot_flag::unmarked(flag)
                );
            }
        }
    }

    /// Every value of the byte: marked from four zero mark bits on, whatever
    /// the flag; the block and its flag read back as long as bit 0 stands.
    #[test]
    fn the_mark_is_read_by_majority() {
        let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        assert!(backend.save_block(0, &block_from_marker(21), true).is_ok());
        let mut slot = mock_slot_bytes(&backend, 0);
        for raw in 0..=u8::MAX {
            slot[SLOT_FLAG_OFFSET] = raw;
            backend.write_mock_slot_raw(0, &slot);
            let zeros = (1..8).filter(|bit| raw & (1 << bit) == 0).count();
            assert!(matches!(backend.is_marked(0), Ok(marked) if marked == (zeros >= 4)));
            assert_eq!(backend.read_block(0).is_ok(), raw & 1 == 1);
        }
    }

    #[test]
    fn startup_read_cycle_reports_typed_outcomes_for_mixed_slot_states() {
        let mut backend = Rp2040Backend::<TEST_FLASH_TWO_BLOCK_PAGES>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        let block = block_from_marker(13);
        assert!(backend.save_block(0, &block, false).is_ok());

        let mut partial_slot = [0xFFu8; SLOT_SIZE_BYTES];
        partial_slot[0] = 1;
        backend.write_mock_slot_raw(1, &partial_slot);

        let slot0 = backend.read_block(0);
        let slot1 = backend.read_block(1);
        let slot2 = backend.read_block(2);

        assert!(slot0.is_ok());
        assert!(matches!(slot1, Err(StorageError::IntegrityFailure)));
        assert!(matches!(slot2, Err(StorageError::BlockAbsent)));
    }

    #[test]
    fn integration_startup_ingest_query_flow_with_valid_dataset() {
        let mut backend = Rp2040Backend::<TEST_FLASH_THREE_BLOCK_PAGES>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        let block_a = block_from_marker(21);
        let block_b = block_from_marker(22);
        let block_c = block_from_marker(23);

        // Ingest flow: accepted blocks are saved at deterministic indices.
        assert!(backend.save_block(0, &block_a, false).is_ok());
        assert!(backend.save_block(2, &block_b, false).is_ok());
        assert!(backend.save_block(5, &block_c, false).is_ok());

        // Startup flow: chain logic reads a contiguous range and gets typed outcomes.
        let startup_scan = [
            backend.read_block(0),
            backend.read_block(1),
            backend.read_block(2),
            backend.read_block(3),
            backend.read_block(4),
            backend.read_block(5),
        ];

        assert!(startup_scan[0].is_ok());
        assert!(matches!(startup_scan[1], Err(StorageError::BlockAbsent)));
        assert!(startup_scan[2].is_ok());
        assert!(matches!(startup_scan[3], Err(StorageError::BlockAbsent)));
        assert!(matches!(startup_scan[4], Err(StorageError::BlockAbsent)));
        assert!(startup_scan[5].is_ok());

        // Query flow: retrieval returns exact stored blocks for populated indices.
        let read_a = backend.read_block(0);
        let read_b = backend.read_block(2);
        let read_c = backend.read_block(5);
        assert!(read_a.is_ok());
        assert!(read_b.is_ok());
        assert!(read_c.is_ok());
        let read_a = read_a.unwrap();
        let read_b = read_b.unwrap();
        let read_c = read_c.unwrap();
        assert_eq!(read_a.serialized_bytes(), block_a.serialized_bytes());
        assert_eq!(read_b.serialized_bytes(), block_b.serialized_bytes());
        assert_eq!(read_c.serialized_bytes(), block_c.serialized_bytes());
    }

    #[test]
    fn integration_startup_and_query_flow_reports_integrity_on_corrupted_dataset() {
        let mut backend = Rp2040Backend::<TEST_FLASH_TWO_BLOCK_PAGES>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        let block_ok = block_from_marker(31);
        let block_corrupted = block_from_marker(32);

        // Ingest flow.
        assert!(backend.save_block(0, &block_ok, false).is_ok());
        assert!(backend.save_block(1, &block_corrupted, false).is_ok());

        // Corrupt one persisted slot and inject one partial slot.
        backend.with_corrupted_mock_slot_byte(1, SLOT_HASH_OFFSET);
        let mut partial_slot = [0xFFu8; SLOT_SIZE_BYTES];
        partial_slot[0] = 1;
        backend.write_mock_slot_raw(2, &partial_slot);

        // Startup flow over mixed health states.
        assert!(backend.read_block(0).is_ok());
        assert!(matches!(
            backend.read_block(1),
            Err(StorageError::IntegrityFailure)
        ));
        assert!(matches!(
            backend.read_block(2),
            Err(StorageError::IntegrityFailure)
        ));
        assert!(matches!(
            backend.read_block(3),
            Err(StorageError::BlockAbsent)
        ));

        // Query flow: contract consistency for invalid index remains intact.
        let invalid_index = backend.max_storage_slots;
        assert!(matches!(
            backend.read_block(invalid_index),
            Err(StorageError::InvalidIndex)
        ));
    }

    #[test]
    fn control_plane_load_reports_uninitialized_before_init() {
        let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        assert!(matches!(
            backend.load_control_data(),
            Err(StorageError::ControlPlaneUninitialized)
        ));
    }

    #[test]
    fn control_plane_init_and_load_round_trip() {
        let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        let private_key = [7u8; PRIVATE_KEY_SIZE];
        let init_params = [9u8; INIT_PARAMS_SIZE];
        assert!(backend.init(private_key, 42, init_params).is_ok());

        let loaded = backend.load_control_data().unwrap();

        assert_eq!(backend.load_private_key().unwrap(), private_key);
        assert_eq!(loaded.own_node_id, 42);
        assert_eq!(loaded.init_params, init_params);
        assert!(loaded.chain_configuration.is_none());
    }

    #[test]
    fn control_plane_set_chain_configuration_is_set_once() {
        let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        assert!(
            backend
                .init([1u8; PRIVATE_KEY_SIZE], 1, [2u8; INIT_PARAMS_SIZE])
                .is_ok()
        );
        let cfg_block = block_from_marker(55);

        assert!(backend.set_chain_configuration(&cfg_block).is_ok());
        assert!(matches!(
            backend.set_chain_configuration(&cfg_block),
            Err(StorageError::ChainConfigurationAlreadySet)
        ));

        let loaded = backend.load_control_data().unwrap();
        assert!(loaded.chain_configuration.is_some());
    }

    /// Review 12.2: the source page is read again after the classification;
    /// a second read that differs is refused, not sealed under a fresh CRC
    /// and written to every replica.
    #[test]
    fn chain_config_write_refuses_a_disturbed_reread() {
        let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        assert!(
            backend
                .init([1u8; PRIVATE_KEY_SIZE], 1, [2u8; INIT_PARAMS_SIZE])
                .is_ok()
        );
        let control = CONTROL_PLANE_COUNT * FLASH_PAGE_SIZE;
        let mut before = [0u8; CONTROL_PLANE_COUNT * FLASH_PAGE_SIZE];
        before.copy_from_slice(&backend.flash_mock.borrow().data[..control]);
        // The classification reads every replica; the next read is the re-read.
        backend
            .flash_mock
            .borrow()
            .flip_read
            .set(Some((CONTROL_PLANE_COUNT, CP_OWN_NODE_ID_OFFSET)));

        assert!(matches!(
            backend.set_chain_configuration(&block_from_marker(57)),
            Err(StorageError::ControlPlaneCorrupted)
        ));
        assert_eq!(&backend.flash_mock.borrow().data[..control], &before[..]);
    }

    /// Story 12.2: a refused chain-config write still repairs the invalid
    /// replicas with the valid page (tail zeroed), as the record-level load
    /// did before the AlreadySet check.
    #[test]
    fn chain_config_already_set_still_repairs_invalid_replicas() {
        let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        assert!(
            backend
                .init([1u8; PRIVATE_KEY_SIZE], 1, [2u8; INIT_PARAMS_SIZE])
                .is_ok()
        );
        assert!(
            backend
                .set_chain_configuration(&block_from_marker(55))
                .is_ok()
        );
        let replica = |index: usize| index * FLASH_PAGE_SIZE;
        {
            let mut flash = backend.flash_mock.borrow_mut();
            flash.data[replica(0) + CP_OWN_NODE_ID_OFFSET] ^= 0xFF;
            flash.data[replica(1) + CONTROL_PLANE_ENTRY_SIZE..replica(1) + FLASH_PAGE_SIZE]
                .fill(0xA5);
        }

        let mut valid_before = [[0u8; FLASH_PAGE_SIZE]; 2];
        {
            let flash = backend.flash_mock.borrow();
            for (page, index) in valid_before.iter_mut().zip(1..) {
                page.copy_from_slice(&flash.data[replica(index)..replica(index) + FLASH_PAGE_SIZE]);
            }
        }

        assert!(matches!(
            backend.set_chain_configuration(&block_from_marker(56)),
            Err(StorageError::ChainConfigurationAlreadySet)
        ));

        let flash = backend.flash_mock.borrow();
        // The valid replicas are left as they were, tail garbage included.
        for (page, index) in valid_before.iter().zip(1..) {
            assert_eq!(
                &flash.data[replica(index)..replica(index) + FLASH_PAGE_SIZE],
                &page[..],
                "replica {index}"
            );
        }
        let mut expected = [0u8; FLASH_PAGE_SIZE];
        expected[..CONTROL_PLANE_ENTRY_SIZE]
            .copy_from_slice(&flash.data[replica(1)..replica(1) + CONTROL_PLANE_ENTRY_SIZE]);
        assert_eq!(
            &flash.data[replica(0)..replica(0) + FLASH_PAGE_SIZE],
            &expected[..]
        );
    }

    #[test]
    fn control_plane_load_repairs_corrupted_replica() {
        let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        assert!(
            backend
                .init([1u8; PRIVATE_KEY_SIZE], 2, [3u8; INIT_PARAMS_SIZE])
                .is_ok()
        );

        // Corrupt first replica header byte.
        let replica0_addr = backend.control_plane_page_address(0);
        backend.flash_mock.borrow_mut().data[replica0_addr] ^= 0xFF;

        assert!(backend.load_control_data().is_ok());

        // Re-read replica page and check CRC-valid deserialization.
        let mut repaired_page = [0u8; FLASH_PAGE_SIZE];
        assert!(backend.read_page(replica0_addr, &mut repaired_page).is_ok());
        let mut repaired_entry = [0u8; CONTROL_PLANE_ENTRY_SIZE];
        repaired_entry.copy_from_slice(&repaired_page[..CONTROL_PLANE_ENTRY_SIZE]);
        let repaired =
            Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::deserialize_control_record(&repaired_entry);
        assert!(repaired.is_ok());
    }

    #[test]
    fn load_private_key_reports_uninitialized_before_init() {
        let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        assert!(matches!(
            backend.load_private_key(),
            Err(StorageError::ControlPlaneUninitialized)
        ));
    }

    /// The key is not in `ControlPlaneData`, so the backend must carry it
    /// through `set_chain_configuration`'s rewrite and a replica repair.
    #[test]
    fn private_key_survives_chain_configuration_and_replica_repair() {
        let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        let mut key = [0u8; PRIVATE_KEY_SIZE];
        for (i, byte) in key.iter_mut().enumerate() {
            *byte = i as u8 + 1;
        }
        assert!(backend.init(key, 2, [3u8; INIT_PARAMS_SIZE]).is_ok());
        assert!(
            backend
                .set_chain_configuration(&block_from_marker(55))
                .is_ok()
        );

        // Corrupt a key byte of replica 0: the key must come from a good
        // replica, and the repair must rewrite replica 0's key.
        let replica0_addr = backend.control_plane_page_address(0);
        backend.flash_mock.borrow_mut().data[replica0_addr + CP_PRIVATE_KEY_OFFSET] ^= 0xFF;

        assert_eq!(backend.load_private_key().unwrap(), key);
        let repaired = backend
            .read_control_record_from_replica(0)
            .unwrap_or_else(|_| unreachable!());
        assert_eq!(repaired.private_key, key);
        assert!(repaired.data.chain_configuration.is_some());
        let loaded = backend.load_control_data().unwrap();
        assert_eq!(loaded.own_node_id, 2);
        assert!(loaded.chain_configuration.is_some());
    }

    /// The persisted layout is unchanged by Story 6.9. The stored CRC field is
    /// the CRC32 of every byte before it, so pinning it pins the whole record:
    /// key, node id, init params, capacity and chain-config block. Captured on
    /// `main` before the split; the value is the same under all three schemes
    /// and holds for the reference block-size tier only. Re-pinned for the
    /// 2015 B tier (Story 12.4): computed independently from the layout (the
    /// same computation reproduces the 2016 B tier's `0x9145_b0ec`).
    #[cfg(feature = "block-size-2015")]
    #[test]
    fn control_plane_layout_matches_pre_split_bytes() {
        let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        let mut key = [0u8; PRIVATE_KEY_SIZE];
        for (i, byte) in key.iter_mut().enumerate() {
            *byte = i as u8 + 1;
        }
        assert!(
            backend
                .init(key, 0x0102_0304, [9u8; INIT_PARAMS_SIZE])
                .is_ok()
        );
        assert!(
            backend
                .set_chain_configuration(&block_from_marker(55))
                .is_ok()
        );
        let mut page = [0u8; FLASH_PAGE_SIZE];
        assert!(
            backend
                .read_page(backend.control_plane_page_address(0), &mut page)
                .is_ok()
        );
        let mut stored_crc = [0u8; 4];
        stored_crc.copy_from_slice(&page[CP_CRC32_OFFSET..CP_CRC32_OFFSET + 4]);
        assert_eq!(u32::from_le_bytes(stored_crc), 0xed08_68aa);
    }

    /// Story 12.4 (DEC-430): a control plane written by the 2016 B tier's
    /// firmware — the same fields, a 2016 capacity and a one-byte-longer
    /// chain-config area, its CRC after them — fails this build's CRC and loads
    /// as `ControlPlaneCorrupted`, with the version still 1; the node then waits
    /// for re-initialization (the documented rollback).
    #[test]
    fn a_control_plane_of_the_2016_tier_loads_as_corrupted() {
        let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        assert!(
            backend
                .init([5u8; PRIVATE_KEY_SIZE], 9, [9u8; INIT_PARAMS_SIZE])
                .is_ok()
        );
        let mut page = [0u8; FLASH_PAGE_SIZE];
        assert!(
            backend
                .read_page(backend.control_plane_page_address(0), &mut page)
                .is_ok()
        );
        let mut old = [0u8; FLASH_PAGE_SIZE];
        old[..CP_MAX_BLOCK_SIZE_OFFSET].copy_from_slice(&page[..CP_MAX_BLOCK_SIZE_OFFSET]);
        old[CP_MAX_BLOCK_SIZE_OFFSET..CP_CHAIN_CONFIG_OFFSET]
            .copy_from_slice(&2016u32.to_le_bytes());
        let old_crc_offset = CP_CHAIN_CONFIG_OFFSET + 2016;
        let crc = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::crc32(&old[..old_crc_offset]);
        old[old_crc_offset..old_crc_offset + 4].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(old[CP_VERSION_OFFSET], 1);
        for replica in 0..CONTROL_PLANE_COUNT {
            let address = backend.control_plane_page_address(replica);
            backend.flash_mock.borrow_mut().data[address..address + FLASH_PAGE_SIZE]
                .copy_from_slice(&old);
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

    /// `load_private_key` reports the errors `load_control_data` reports.
    #[test]
    fn load_private_key_reports_incompatible_and_corrupted_like_control_data() {
        let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        assert!(
            backend
                .init([1u8; PRIVATE_KEY_SIZE], 1, [2u8; INIT_PARAMS_SIZE])
                .is_ok()
        );

        // Every replica a CRC-valid record of the next version: incompatible.
        for replica in 0..CONTROL_PLANE_COUNT {
            let address = backend.control_plane_page_address(replica);
            let mut flash = backend.flash_mock.borrow_mut();
            flash.data[address + CP_VERSION_OFFSET] = CONTROL_PLANE_VERSION.wrapping_add(1);
            let crc = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::crc32(
                &flash.data[address..address + CP_CRC32_OFFSET],
            );
            flash.data[address + CP_CRC32_OFFSET..address + CP_CRC32_OFFSET + 4]
                .copy_from_slice(&crc.to_le_bytes());
        }
        assert!(matches!(
            backend.load_control_data(),
            Err(StorageError::ControlPlaneIncompatible)
        ));
        assert!(matches!(
            backend.load_private_key(),
            Err(StorageError::ControlPlaneIncompatible)
        ));

        // Every replica failing its CRC: corrupted.
        for replica in 0..CONTROL_PLANE_COUNT {
            let address = backend.control_plane_page_address(replica);
            backend.flash_mock.borrow_mut().data[address + CP_OWN_NODE_ID_OFFSET] ^= 0xFF;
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

    #[test]
    fn init_returns_error_on_misaligned_start_address() {
        let mut backend = Rp2040Backend::<TEST_FLASH_ONE_BLOCK_PAGE>::new_for_tests(0)
            .unwrap_or_else(|_| unreachable!());
        backend.data_storage_start_address = 1;
        let init_result = backend.init([1u8; PRIVATE_KEY_SIZE], 1, [0u8; INIT_PARAMS_SIZE]);
        assert!(matches!(
            init_result,
            Err(StorageError::InvalidConfiguration)
        ));
    }
}
