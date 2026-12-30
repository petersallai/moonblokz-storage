> **This repository has moved.** MoonBlokz is developed in one repository now: [moonblokz/moonblokz](https://github.com/moonblokz/moonblokz). The content of this one is in [`crates/moonblokz-storage`](https://github.com/moonblokz/moonblokz/tree/main/crates/moonblokz-storage), with its history. This copy is archived and no longer changes.

# moonblokz-storage

MoonBlokz storage contract crate for embedded `no_std` environments.

## Integration and Distribution

Inside the MoonBlokz workspace every sibling crate links storage by path
(`path = "../moonblokz-storage"`). Outside it, the current integration model is
a Git dependency; the crates.io release model is documented below for later
phase adoption.

A runtime can lend its backend: `StorageTrait` is also implemented for `&mut T`
of any storage, so the blockchain can hold a borrow while the backend lives in
the task that owns it.

### Current: Git Dependencies

`moonblokz-storage`:

```toml
[dependencies]
moonblokz-storage = { git = "https://github.com/petersallai/moonblokz-storage", default-features = false, features = ["backend-memory"] }
```

`moonblokz-chain-types`:

```toml
[dependencies]
moonblokz-chain-types = { git = "https://github.com/petersallai/moonblokz-chain-types" }
```

### Future: crates.io Dependencies

After crates.io publication, dependency wiring should switch to versioned crates:

```toml
[dependencies]
moonblokz-storage = { version = "0.1", default-features = false, features = ["backend-memory"] }
moonblokz-chain-types = "0.1"
```

Release expectations for crates.io phase:
- Keep backend feature exclusivity behavior unchanged.
- Keep `no_std` compatibility unchanged.
- Publish semver-compatible updates with changelog notes for API/contract changes.

## Developer Guides

- `docs/add-new-device-support.md`: checklist and workflow for adding a new backend feature while preserving storage contract semantics.
- `docs/release-process.md`: versioning, changelog, tagging, and release checklist.
- `CHANGELOG.md`: user-visible release history.

## Backend Feature Selection

At most one backend feature may be enabled at compile time:

- `backend-memory`
- `backend-rp2040`

Default feature is `backend-memory`. A crate that only consumes `StorageTrait` (such as `moonblokz-blockchain`) enables **none**, so the backend is chosen once, by the final binary — the node firmware selects `backend-rp2040`, a host test or simulator selects `backend-memory`. A library that picked one would unify with, and collide with, the binary's choice.

### Examples

```sh
# Default (backend-memory)
cargo check

# Explicit memory backend (a crypto backend and a block-size tier are required
# once default features are off)
cargo check --no-default-features --features backend-memory,schnorr,block-size-2015

# Explicit RP2040 backend (the 2015 tier: the rp2040 backend fits blocks up to 3949 B)
cargo check --no-default-features --features backend-rp2040,schnorr,block-size-2015

# No backend (the blockchain builds this way and supplies its own)
cargo check --no-default-features --features schnorr,block-size-2015
```

These combinations must fail:

```sh
# Multiple backends selected
cargo check --no-default-features --features backend-memory,backend-rp2040,schnorr,block-size-2015

# The rp2040 backend with a tier above its page
cargo check --no-default-features --features backend-rp2040,schnorr,block-size-65536
```

## `BackendIo` Error Codes

`StorageError::BackendIo { code }` uses the following code map:

- Runtime:
- `1`: memory backend save-path received an oversized block input.
- `2`: memory backend read-path block parse failed for stored slot bytes.
- `210`: RP2040 flash page read failed.
- `211`: RP2040 flash page erase failed.
- `212`: RP2040 flash page write failed.
- `213`: RP2040 save path reached an unexpected backend branch.
- `220`: RP2040 flash page read failed during retrieve path.
- Test-only (`backend-rp2040` unit tests with mock flash):
- `230`: mock flash read out of bounds.
- `231`: mock flash erase range invalid/out of bounds.
- `232`: mock flash write out of bounds.

## Storage API

`StorageTrait` exposes synchronous APIs for initialization, indexed block
persistence/retrieval, and control-plane management:

- `init(private_key, own_node_id, init_params)`
- `save_block(storage_index, block, flag)` — `flag` is one caller-owned bit
  stored in the same write as the block (the blockchain's "signatures accepted"
  verdict, DEC-420 / DEC-426); there is no other way to write it
- `read_block_into(storage_index, out)` — the read each backend implements; it
  fills the caller's `MAX_BLOCK_SIZE` buffer and returns the slot's flag after
  the integrity check (`read_block(storage_index)` is a provided method
  returning an owned `Block`)
- `mark_block(storage_index)` — marks a stored block in place, without an erase
  (the blockchain marks the blocks that were its active head, DEC-467 /
  DEC-581); the slot's next save clears it
- `is_marked(storage_index)` — a one-byte read, by majority, outside the
  integrity check
- `capacity()`
- `set_chain_configuration(block)`
- `load_control_data()`

One call is a method of each backend struct, not of `StorageTrait`:

- `load_private_key()` — returns the persisted private key for the node
  runtime to hand to the crypto module. A consumer bound only by
  `StorageTrait`, such as the blockchain, cannot call it, so it never receives
  the key.

The key is persisted in plaintext: the control plane's CRC32 detects bit rot
only, and physical flash dumps are outside the threat model.

Minimal index-boundary usage:

```rust
let capacity = storage.capacity();
if storage_index >= capacity {
    return Err(StorageError::InvalidIndex);
}
```

`load_control_data()` returns `ControlPlaneData` with:

- `own_node_id: u32`
- `init_params: [u8; INIT_PARAMS_SIZE]`
- `chain_configuration: Option<Block>`

## Example Projects

Two standalone example projects are available under `examples/`:

- `examples/moonblokz-storage-std-example`: host (`std`) flow example.
- `examples/moonblokz-storage-embedded-example`: RP2040 embedded flow example.

Shared behavior contract in both examples:
- Check initialization status via `load_control_data()`.
- If uninitialized, call `init(...)`.
- Save a block and read it back from indexed storage.

Embedded LED signaling behavior:
- Success: one blink for 0.5 seconds.
- Failure: three blinks.

### Build/Run Commands

`std` example:

```sh
cd examples/moonblokz-storage-std-example
cargo run
```

RP2040 embedded example (build):

```sh
cd examples/moonblokz-storage-embedded-example
cargo build --target thumbv6m-none-eabi
```

## Memory Backend Capacity Rule

For `backend-memory`, `STORAGE_SIZE` is interpreted as total storage bytes.

- Control-plane reserves `CONTROL_PLANE_COUNT * CONTROL_PLANE_ENTRY_SIZE` bytes at the start.
- A slot is `MAX_BLOCK_SIZE + 1` bytes: the zero-padded block, then its flag byte: bit 0 the flag, the other seven the mark (as on the RP2040 backend).
- Effective slot count is `(STORAGE_SIZE - control_plane_reserved_bytes) / (MAX_BLOCK_SIZE + 1)` (integer division, saturating at zero).
- Any remainder bytes after control-plane reservation and slot packing are intentionally unused.
- Empty slot is identified by first byte `0` (version byte `0` means empty).
