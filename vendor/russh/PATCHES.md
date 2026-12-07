# Local patches to russh

Upstream: russh 0.65.4 from crates.io, checksum
`569d8c45e20c123af2fc5ecb4803fde0a98572449ba4c24ed97741d7b02fedf7`, built from
https://github.com/warp-tech/russh at `4977b1afba8802137ac93f3e2c8bf916c35f437c`
(`russh/`). The files are the published crate without `Cargo.toml.orig`,
`Cargo.lock` and `.cargo_vcs_info.json`. `LICENSE.txt` is the upstream
repository's license file at that commit.

The root `Cargo.toml` points `[patch.crates-io]` at this directory. Drop the
patch once upstream ships an equivalent API, and delete this directory.

## Patches

### Allow the unused decompression limit without `flate2`

File: `src/cipher/mod.rs`. Reason: the build of this repository.

`MAXIMUM_DECOMPRESSED_PACKET_LEN` is read only by code behind the `flate2`
feature, which `tauminus-ssh` leaves off. Cargo does not cap lints for a
path dependency, so CI's `RUSTFLAGS=-D warnings` turns the `dead_code`
warning into an error. One `cfg_attr` allows it when `flate2` is off.

### `ChannelWriteHalf::try_data_bytes` and `max_packet_size`

File: `src/channels/mod.rs`. Reason: issue #160, review finding 2 on PR #366.

Tauminus decides whether an automatic write may go to a shell at the
moment the write is queued. Upstream offers only `data` and `data_bytes`,
which spend window credit and then await a place in the session queue. The
sender and the window are `pub(crate)`, and the queue (10 messages) is
shared by every channel of the connection. A caller cannot learn that a
write will be queued at once, and a dropped send loses the credit it spent.

`try_data_bytes` reserves a queue slot with `try_reserve`, spends window
credit only with the slot in hand, and sends through the slot, with no
await between the steps. When the queue is full, the window is short or
its lock is held, it fails with `WouldBlock`, spends nothing and queues
nothing. Data longer than one packet fails with `InvalidInput`.
`max_packet_size` exposes the channel's packet limit, so the caller knows
how much one call can carry. Tests: `try_data_bytes_*` in the same file.
