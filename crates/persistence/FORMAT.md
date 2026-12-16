# Persistence formats

The default storage directory is `%LOCALAPPDATA%\Atalho`.
`FilePersistence::from_dir` can select another directory for tests or portable
installations.

## Application index: `index.bin.zst`

The index starts with an eight-byte `ATIDX001` magic value and an unsigned
little-endian 64-bit entry count. The remaining bytes are a zstd-compressed
bincode serialization of `Vec<AppEntry>`. Older files without this header are
read as the original compressed bincode format when they match the current
`AppEntry` schema. Since bincode is positional and non-self-describing, legacy
records missing fields added to `AppEntry` cannot be migrated using
`#[serde(default)]`; those caches are treated as invalid and rebuilt by
reindexing. Reads are limited to 64 MiB of compressed data and 256 MiB of
decompressed data, with an additional bound on entry count to prevent
untrusted length fields from triggering excessive allocation. Updates larger
than these limits are rejected. Valid updates are written to a uniquely named
`index.bin.zst.<uuid>.tmp` file, synced, and renamed into place only after the
complete index has been written.

## Launch history: `history.bin`

History is an append-only sequence of fixed-width 24-byte records. Each record
contains an unsigned little-endian Unix timestamp in seconds followed by the
16 raw bytes of the application UUID. At 10,000 records, the current file is
renamed to `history.1.bin` and a new `history.bin` is started. Only the current
and immediately preceding segment are retained.

## Configuration: `config.toml`

Configuration is UTF-8 TOML so users can edit it directly. Missing settings
use `AppConfig::default()`. Updates are written to a unique `config.toml.<uuid>.tmp`
file and renamed into place after the full TOML document has been written and synced.
