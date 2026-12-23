/*! MoonBlokz storage crate.

This crate targets embedded `no_std` environments. Implementation modules and
public API contracts are added incrementally by stories.
*/

#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
mod conformance;
pub mod error;
pub mod types;

#[cfg(feature = "backend-memory")]
pub mod backend_memory;
#[cfg(feature = "backend-rp2040")]
pub mod backend_rp2040;

// At most one backend. None is legal: a crate that only consumes `StorageTrait`
// (the blockchain) must not choose one, or its choice would unify with — and
// collide with — the backend the final binary selects.
#[cfg(all(feature = "backend-memory", feature = "backend-rp2040"))]
compile_error!("At most one backend feature may be enabled: backend-memory or backend-rp2040.");

use moonblokz_chain_types::{Block, MAX_BLOCK_SIZE};
use moonblokz_crypto::PRIVATE_KEY_SIZE;

#[cfg(feature = "backend-memory")]
pub use backend_memory::MemoryBackend;
#[cfg(feature = "backend-rp2040")]
pub use backend_rp2040::Rp2040Backend;
#[cfg(all(feature = "backend-memory", not(feature = "backend-rp2040")))]
/// Canonical storage backend alias for the selected `backend-memory` feature.
///
/// Parameters:
/// - `STORAGE_SIZE`: total storage bytes used by the memory backend.
///
/// Example:
/// ```
/// use moonblokz_chain_types::MAX_BLOCK_SIZE;
/// use moonblokz_storage::MoonblokzStorage;
///
/// let _storage = MoonblokzStorage::<{ 4 * MAX_BLOCK_SIZE }>::new();
/// ```
pub type MoonblokzStorage<const STORAGE_SIZE: usize> = MemoryBackend<STORAGE_SIZE>;
#[cfg(all(feature = "backend-rp2040", not(feature = "backend-memory")))]
/// Canonical storage backend alias for the selected `backend-rp2040` feature.
///
/// Parameters:
/// - `STORAGE_SIZE`: total RP2040 flash size in bytes used for geometry calculations.
///
/// Example:
/// ```ignore
/// use moonblokz_storage::MoonblokzStorage;
///
/// let storage = MoonblokzStorage::<{ 2 * 1024 * 1024 }>::new_for_tests(0).unwrap();
/// let _use_storage = storage;
/// ```
pub type MoonblokzStorage<const STORAGE_SIZE: usize> = Rp2040Backend<STORAGE_SIZE>;
pub use error::StorageError;
pub use types::StorageIndex;

/// Initialization parameter byte size.
pub const INIT_PARAMS_SIZE: usize = 100;
/// Number of replicated control-plane entries.
pub const CONTROL_PLANE_COUNT: usize = 3;
/// Storage-library control-plane schema version.
pub const CONTROL_PLANE_VERSION: u8 = 1;

// The control plane persists the build's block capacity as a `u32` (DEC-226);
// both backends cast `MAX_BLOCK_SIZE as u32`, which this keeps lossless.
const _: () = assert!(moonblokz_chain_types::MAX_BLOCK_SIZE <= u32::MAX as usize);

/// Canonical control-plane data returned by `load_control_data`.
///
/// It carries no private key (FR11): the node runtime reads the key with the
/// backend's own `load_private_key`, which is not part of `StorageTrait`, so a
/// consumer bound only by the trait never receives it (FR54; blockchain FR68).
/// The boundary is a type fact, pinned here:
///
/// ```compile_fail,E0599
/// use moonblokz_storage::StorageTrait;
///
/// fn key_of<S: StorageTrait>(storage: &mut S) {
///     let _ = storage.load_private_key();
/// }
/// ```
///
/// # Binary size
///
/// This struct intentionally omits `Debug` and `Clone` derives to minimize
/// binary size on embedded targets.
pub struct ControlPlaneData {
    /// Persisted own node id.
    pub own_node_id: u32,
    /// Persisted free-form init parameters.
    pub init_params: [u8; INIT_PARAMS_SIZE],
    /// Optional chain-configuration block.
    pub chain_configuration: Option<Block>,
}

/// A backend's control-plane record: `ControlPlaneData` plus the persisted
/// key. It is the unit that is serialized, repaired and rewritten, so the key
/// survives replica repair and `set_chain_configuration`.
#[cfg(any(feature = "backend-memory", feature = "backend-rp2040"))]
pub(crate) struct ControlRecord {
    pub(crate) private_key: [u8; PRIVATE_KEY_SIZE],
    pub(crate) data: ControlPlaneData,
}

/// A slot's flag byte as stored (DEC-581): bit 0 is the caller's flag, bits
/// 7..1 are the mark, all ones when the block is written. Marking programs them
/// to zero, which flash does without an erase.
#[cfg(any(feature = "backend-memory", feature = "backend-rp2040"))]
pub(crate) mod slot_flag {
    /// What marking programs over the byte. Its bit 0 is one, so the flag bit
    /// is never programmed again.
    pub(crate) const MARK: u8 = 0x01;

    /// The byte of a freshly written, unmarked slot.
    pub(crate) const fn unmarked(flag: bool) -> u8 {
        !MARK | flag as u8
    }

    /// The flag's own value, the one the slot hash covers.
    pub(crate) const fn flag_value(raw: u8) -> u8 {
        raw & MARK
    }

    /// At least four of the seven mark bits are zero: four flipped bits are
    /// needed to lose a mark, and four to gain one.
    pub(crate) const fn is_marked(raw: u8) -> bool {
        (raw | MARK).count_zeros() >= 4
    }
}

/// Synchronous, `no_std` storage API contract for MoonBlokz chain logic.
pub trait StorageTrait {
    /// Initializes backend storage state.
    ///
    /// The private key is persisted in plaintext: CRC32 detects bit rot only,
    /// and physical flash dumps are outside the threat model.
    ///
    /// Parameters:
    /// - `private_key`: node private key bytes.
    /// - `own_node_id`: local node identifier.
    /// - `init_params`: free-form control-plane initialization bytes.
    ///
    /// Example:
    /// ```
    /// use moonblokz_storage::{StorageError, StorageTrait};
    ///
    /// struct DummyStorage;
    ///
    /// impl StorageTrait for DummyStorage {
    ///     fn init(
    ///         &mut self,
    ///         _private_key: [u8; moonblokz_crypto::PRIVATE_KEY_SIZE],
    ///         _own_node_id: u32,
    ///         _init_params: [u8; moonblokz_storage::INIT_PARAMS_SIZE],
    ///     ) -> Result<(), StorageError> { Ok(()) }
    ///     fn save_block(&mut self, _storage_index: u32, _block: &moonblokz_chain_types::Block, _flag: bool) -> Result<(), StorageError> {
    ///         Ok(())
    ///     }
    ///     fn read_block_into(
    ///         &self,
    ///         _storage_index: u32,
    ///         _out: &mut [u8; moonblokz_chain_types::MAX_BLOCK_SIZE],
    ///     ) -> Result<bool, StorageError> {
    ///         Err(StorageError::BlockAbsent)
    ///     }
    ///     fn mark_block(&mut self, _storage_index: u32) -> Result<(), StorageError> {
    ///         Ok(())
    ///     }
    ///     fn is_marked(&self, _storage_index: u32) -> Result<bool, StorageError> {
    ///         Ok(false)
    ///     }
    ///     fn capacity(&self) -> u32 {
    ///         1
    ///     }
    ///     fn set_chain_configuration(&mut self, _block: &moonblokz_chain_types::Block) -> Result<(), StorageError> {
    ///         Ok(())
    ///     }
    ///     fn load_control_data(&mut self) -> Result<moonblokz_storage::ControlPlaneData, StorageError> {
    ///         Err(StorageError::ControlPlaneUninitialized)
    ///     }
    /// }
    ///
    /// let mut storage = DummyStorage;
    /// assert!(storage.init(
    ///     [1u8; moonblokz_crypto::PRIVATE_KEY_SIZE],
    ///     7,
    ///     [0u8; moonblokz_storage::INIT_PARAMS_SIZE]
    /// ).is_ok());
    /// ```
    fn init(
        &mut self,
        private_key: [u8; PRIVATE_KEY_SIZE],
        own_node_id: u32,
        init_params: [u8; INIT_PARAMS_SIZE],
    ) -> Result<(), StorageError>;

    /// Persists a block at a specific `storage_index`, with its slot flag.
    ///
    /// The flag is one caller-owned bit stored in the same write as the block
    /// and read back with it; storage gives it no meaning (the blockchain
    /// stores its "signatures accepted" verdict in it, DEC-420). There is no
    /// other way to write it: a flag exists only with its block (DEC-426).
    ///
    /// Parameters:
    /// - `storage_index`: destination slot index.
    /// - `block`: canonical block reference to persist.
    /// - `flag`: the slot flag written with the block.
    ///
    /// Example:
    /// ```
    /// use moonblokz_storage::{StorageError, StorageTrait};
    ///
    /// struct DummyStorage;
    ///
    /// impl StorageTrait for DummyStorage {
    ///     fn init(
    ///         &mut self,
    ///         _private_key: [u8; moonblokz_crypto::PRIVATE_KEY_SIZE],
    ///         _own_node_id: u32,
    ///         _init_params: [u8; moonblokz_storage::INIT_PARAMS_SIZE],
    ///     ) -> Result<(), StorageError> { Ok(()) }
    ///     fn save_block(&mut self, storage_index: u32, _block: &moonblokz_chain_types::Block, _flag: bool) -> Result<(), StorageError> {
    ///         if storage_index != 0 {
    ///             return Err(StorageError::InvalidIndex);
    ///         }
    ///         Ok(())
    ///     }
    ///     fn read_block_into(
    ///         &self,
    ///         _storage_index: u32,
    ///         _out: &mut [u8; moonblokz_chain_types::MAX_BLOCK_SIZE],
    ///     ) -> Result<bool, StorageError> {
    ///         Err(StorageError::BlockAbsent)
    ///     }
    ///     fn mark_block(&mut self, _storage_index: u32) -> Result<(), StorageError> {
    ///         Ok(())
    ///     }
    ///     fn is_marked(&self, _storage_index: u32) -> Result<bool, StorageError> {
    ///         Ok(false)
    ///     }
    ///     fn capacity(&self) -> u32 {
    ///         1
    ///     }
    ///     fn set_chain_configuration(&mut self, _block: &moonblokz_chain_types::Block) -> Result<(), StorageError> {
    ///         Ok(())
    ///     }
    ///     fn load_control_data(&mut self) -> Result<moonblokz_storage::ControlPlaneData, StorageError> {
    ///         Err(StorageError::ControlPlaneUninitialized)
    ///     }
    /// }
    ///
    /// let mut storage = DummyStorage;
    /// let mut bytes = [0u8; moonblokz_chain_types::HEADER_SIZE];
    /// bytes[0] = 1;
    /// let block = match moonblokz_chain_types::Block::from_bytes(&bytes) {
    ///     Ok(b) => b,
    ///     Err(_) => panic!("block parse failed"),
    /// };
    /// assert!(storage.save_block(0, &block, false).is_ok());
    /// ```
    fn save_block(
        &mut self,
        storage_index: StorageIndex,
        block: &Block,
        flag: bool,
    ) -> Result<(), StorageError>;

    /// Reads the block at `storage_index` into the caller's buffer.
    ///
    /// On `Ok`, every byte of `out` is written: the slot's whole
    /// `MAX_BLOCK_SIZE` bytes as stored, so a shorter block comes back
    /// zero-padded and the caller recovers its length structurally — a caller
    /// may reuse one buffer across reads. On `Err` the content of `out` is
    /// unspecified. The bytes are checked to frame a block. This is
    /// the one read a backend implements; it holds no block-sized copy of
    /// its own, so a reader on a small stack pays for exactly one buffer.
    ///
    /// Returns the slot flag written with the block ([`Self::save_block`]),
    /// only after the slot passed its integrity check.
    ///
    /// Parameters:
    /// - `storage_index`: slot index to read.
    /// - `out`: destination buffer.
    ///
    /// Example:
    /// ```
    /// use moonblokz_storage::{StorageError, StorageTrait};
    ///
    /// struct DummyStorage;
    ///
    /// impl StorageTrait for DummyStorage {
    ///     fn init(
    ///         &mut self,
    ///         _private_key: [u8; moonblokz_crypto::PRIVATE_KEY_SIZE],
    ///         _own_node_id: u32,
    ///         _init_params: [u8; moonblokz_storage::INIT_PARAMS_SIZE],
    ///     ) -> Result<(), StorageError> { Ok(()) }
    ///     fn save_block(&mut self, _storage_index: u32, _block: &moonblokz_chain_types::Block, _flag: bool) -> Result<(), StorageError> {
    ///         Ok(())
    ///     }
    ///     fn read_block_into(
    ///         &self,
    ///         _storage_index: u32,
    ///         _out: &mut [u8; moonblokz_chain_types::MAX_BLOCK_SIZE],
    ///     ) -> Result<bool, StorageError> {
    ///         Err(StorageError::BlockAbsent)
    ///     }
    ///     fn mark_block(&mut self, _storage_index: u32) -> Result<(), StorageError> {
    ///         Ok(())
    ///     }
    ///     fn is_marked(&self, _storage_index: u32) -> Result<bool, StorageError> {
    ///         Ok(false)
    ///     }
    ///     fn capacity(&self) -> u32 {
    ///         1
    ///     }
    ///     fn set_chain_configuration(&mut self, _block: &moonblokz_chain_types::Block) -> Result<(), StorageError> {
    ///         Ok(())
    ///     }
    ///     fn load_control_data(&mut self) -> Result<moonblokz_storage::ControlPlaneData, StorageError> {
    ///         Err(StorageError::ControlPlaneUninitialized)
    ///     }
    /// }
    ///
    /// let storage = DummyStorage;
    /// let mut out = [0u8; moonblokz_chain_types::MAX_BLOCK_SIZE];
    /// let result = storage.read_block_into(0, &mut out);
    /// assert!(matches!(result, Err(StorageError::BlockAbsent)));
    /// ```
    fn read_block_into(
        &self,
        storage_index: StorageIndex,
        out: &mut [u8; MAX_BLOCK_SIZE],
    ) -> Result<bool, StorageError>;

    /// Reads the block at `storage_index` as an owned [`Block`] — the
    /// convenience form of [`Self::read_block_into`] for callers that need to
    /// keep or re-save the block. It costs two block-sized buffers on the
    /// caller's stack; a hot path reads into its own buffer instead.
    fn read_block(&self, storage_index: StorageIndex) -> Result<Block, StorageError> {
        let mut out = [0u8; MAX_BLOCK_SIZE];
        self.read_block_into(storage_index, &mut out)?;
        // The backend already checked that `out` frames a block, and
        // `Block::from_bytes` applies the same check, so this cannot fail; were
        // it to, the bytes failed verification.
        Block::from_bytes(&out).map_err(|_| StorageError::IntegrityFailure)
    }

    /// Marks the block at `storage_index`, in place: no erase, and the block,
    /// its flag and its integrity check stay as they are (DEC-581). Storage
    /// gives the mark no meaning; the blockchain marks the blocks that were its
    /// active head (DEC-467). A save of the slot clears it, a save of another
    /// slot does not. The slot must hold a block. Marking twice is harmless.
    ///
    /// Parameters:
    /// - `storage_index`: slot index to mark.
    ///
    /// Example:
    /// ```
    /// use moonblokz_chain_types::{Block, HEADER_SIZE, MAX_BLOCK_SIZE};
    /// use moonblokz_storage::StorageTrait;
    ///
    /// fn mark<S: StorageTrait>(storage: &mut S) {
    ///     let mut bytes = [0u8; HEADER_SIZE];
    ///     bytes[0] = 1;
    ///     let Ok(block) = Block::from_bytes(&bytes) else {
    ///         return;
    ///     };
    ///     assert!(storage.save_block(0, &block, true).is_ok());
    ///     assert!(matches!(storage.is_marked(0), Ok(false)));
    ///     assert!(storage.mark_block(0).is_ok());
    ///     assert!(matches!(storage.is_marked(0), Ok(true)));
    /// }
    /// ```
    fn mark_block(&mut self, storage_index: StorageIndex) -> Result<(), StorageError>;

    /// Whether the slot at `storage_index` is marked ([`Self::mark_block`]);
    /// `false` for a slot that never held a block. It reads one byte and checks
    /// no hash: the mark is outside the integrity check, and is read by
    /// majority instead (DEC-486, DEC-581).
    ///
    /// Parameters:
    /// - `storage_index`: slot index to read.
    ///
    /// The example of [`Self::mark_block`] reads a mark back.
    fn is_marked(&self, storage_index: StorageIndex) -> Result<bool, StorageError>;

    /// Returns deterministic storage slot capacity (`storage_index` upper bound).
    ///
    /// Parameters:
    /// - none.
    ///
    /// Example:
    /// ```
    /// use moonblokz_storage::{StorageError, StorageTrait};
    ///
    /// struct DummyStorage;
    ///
    /// impl StorageTrait for DummyStorage {
    ///     fn init(
    ///         &mut self,
    ///         _private_key: [u8; moonblokz_crypto::PRIVATE_KEY_SIZE],
    ///         _own_node_id: u32,
    ///         _init_params: [u8; moonblokz_storage::INIT_PARAMS_SIZE],
    ///     ) -> Result<(), StorageError> { Ok(()) }
    ///     fn save_block(&mut self, _storage_index: u32, _block: &moonblokz_chain_types::Block, _flag: bool) -> Result<(), StorageError> {
    ///         Ok(())
    ///     }
    ///     fn read_block_into(
    ///         &self,
    ///         _storage_index: u32,
    ///         _out: &mut [u8; moonblokz_chain_types::MAX_BLOCK_SIZE],
    ///     ) -> Result<bool, StorageError> {
    ///         Err(StorageError::BlockAbsent)
    ///     }
    ///     fn mark_block(&mut self, _storage_index: u32) -> Result<(), StorageError> {
    ///         Ok(())
    ///     }
    ///     fn is_marked(&self, _storage_index: u32) -> Result<bool, StorageError> {
    ///         Ok(false)
    ///     }
    ///     fn capacity(&self) -> u32 {
    ///         4
    ///     }
    ///     fn set_chain_configuration(&mut self, _block: &moonblokz_chain_types::Block) -> Result<(), StorageError> {
    ///         Ok(())
    ///     }
    ///     fn load_control_data(&mut self) -> Result<moonblokz_storage::ControlPlaneData, StorageError> {
    ///         Err(StorageError::ControlPlaneUninitialized)
    ///     }
    /// }
    ///
    /// let storage = DummyStorage;
    /// assert_eq!(storage.capacity(), 4);
    /// ```
    fn capacity(&self) -> StorageIndex;

    /// Persists the chain-configuration block once after initialization.
    ///
    /// Parameters:
    /// - `block`: chain-configuration block to persist.
    fn set_chain_configuration(&mut self, block: &Block) -> Result<(), StorageError>;

    /// Loads control-plane data and performs best-effort replica repair.
    /// The private key is not part of it (FR11).
    ///
    /// Parameters:
    /// - none.
    fn load_control_data(&mut self) -> Result<ControlPlaneData, StorageError>;
}

/// A mutable borrow of a storage is a storage: the node runtime hands the
/// blockchain `&mut` its backend, so the backend (with its 4 KB page buffer)
/// lives once, in the task that owns it, instead of being moved into every
/// async layer (Story 12.1 AC7). Every method forwards unchanged.
impl<T: StorageTrait + ?Sized> StorageTrait for &mut T {
    fn init(
        &mut self,
        private_key: [u8; PRIVATE_KEY_SIZE],
        own_node_id: u32,
        init_params: [u8; INIT_PARAMS_SIZE],
    ) -> Result<(), StorageError> {
        (**self).init(private_key, own_node_id, init_params)
    }

    fn save_block(
        &mut self,
        storage_index: StorageIndex,
        block: &Block,
        flag: bool,
    ) -> Result<(), StorageError> {
        (**self).save_block(storage_index, block, flag)
    }

    fn read_block_into(
        &self,
        storage_index: StorageIndex,
        out: &mut [u8; MAX_BLOCK_SIZE],
    ) -> Result<bool, StorageError> {
        (**self).read_block_into(storage_index, out)
    }

    fn read_block(&self, storage_index: StorageIndex) -> Result<Block, StorageError> {
        (**self).read_block(storage_index)
    }

    fn mark_block(&mut self, storage_index: StorageIndex) -> Result<(), StorageError> {
        (**self).mark_block(storage_index)
    }

    fn is_marked(&self, storage_index: StorageIndex) -> Result<bool, StorageError> {
        (**self).is_marked(storage_index)
    }

    fn capacity(&self) -> StorageIndex {
        (**self).capacity()
    }

    fn set_chain_configuration(&mut self, block: &Block) -> Result<(), StorageError> {
        (**self).set_chain_configuration(block)
    }

    fn load_control_data(&mut self) -> Result<ControlPlaneData, StorageError> {
        (**self).load_control_data()
    }
}
