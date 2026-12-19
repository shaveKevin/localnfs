# VFS export and Darwin AppleDouble

`ExportFs` exposes xattrs as NFSv4 named attributes. Enable compatibility with the Darwin AppleDouble v2 files produced by FUSE-T on a backend that the export owns exclusively.

```rust
use std::{sync::Arc, time::Duration};
use localnfs_vfs::{ExportFs, MemFs, Vfs, VfsResult};

async fn example() -> VfsResult<()> {
    let backend = Arc::new(MemFs::new());
    let fs = ExportFs::new(backend, true, false, Duration::ZERO)
        .with_legacy_appledouble(true);
    let parent = fs.root_id();
    let file = fs.create_file(parent, "report", 0o600).await?;
    fs.setxattr(file, "org.example.key", b"one\0two").await?;
    assert_eq!(fs.export_appledouble(parent, "report").await?, 1);
    assert_eq!(fs.getxattr(file, "org.example.key").await?, b"one\0two");
    assert_eq!(fs.import_appledouble(parent, "report").await?, 1);
    Ok(())
}
```

The second constructor argument hides raw `._*` entries. Both visibility settings expose recognized values through `has_xattrs`, `listxattr`, direct reads, `OPENATTR`, attribute handles and batched directory metadata. Compatibility defaults to off for generic backends. Keep every mutation on the same export. In particular, the directory absence cache assumes no external writer. A backend with data streams outside `listxattr` must implement `Vfs::has_named_streams` to protect those streams from deletion. Multi-step mutations require a running Tokio runtime.

## Storage rules

| Operation | Result |
| --- | --- |
| Read an owner or its attributes | The original companion remains in place, including on a read-only export. Range reads of a legacy fork fetch only the requested data after header validation. |
| Modify a named attribute | The export first imports the entire companion. Later writes go to native streams. A failure in the requested mutation after a successful conversion can leave the previous values in native storage. |
| Rename to a free name | The companion moves with the owner, retaining its inode and bytes. Moving a pair requires backend hard links. A spelling-only rename requires both aliases to resolve to the original objects. |
| Replace an existing owner | An operation involving a paired source or target fails. Explicitly import any affected companions before replacement. Occupied companion names are never overwritten. |
| Remove an owner | Import first so open handles retain their metadata. A later unlink failure can leave the surviving owner in native form. |
| Create, link or rename onto a name with an orphan companion | Refuse to adopt another file's metadata. |
| Import explicitly | Check for conflicts, install missing streams, verify the bytes and names, sync the owner, recheck both identities and retire the companion. Existing unrelated native attributes survive. |
| Export explicitly | Stage a private companion, read it back, sync and publish it. Verify all values before removing the corresponding native attributes. Export before handing a native file back to an older engine. |

Both conversion methods take an exported parent ID and a single owner filename. They return the number of attributes converted, including identical values already present during import. A repeated conversion with no source values left returns zero. An existing companion that lacks a native attribute blocks export. Import first to merge the nonconflicting sets. A conflicting value, a normalization collision or an unrepresentable attribute requires inspection. No timestamp selects a winner.

A plain `._name` without AppleDouble magic remains an independent user file. Archive tools may stage unmatched companions when the raw namespace is visible. Direct raw writes, truncation, link and rename of an attached companion are denied. Unlinking one first imports its values into the owner's native streams, exactly as the first attribute change would, and fails without changes if the import cannot complete. `rm -rf`, which reaches `._name` before `name`, therefore removes a tree written by FUSE-T without losing or refusing anything. Only single-link regular files and directories can own converted attributes. The companion must be a single-link regular file. For an ordinary multiply linked owner, native attribute changes require all hard links to be accounted for in the one parent exposed by the backend. Unresolved or cross-directory aliases block such changes. Extra data streams on the companion block conversion. Symlinks are never followed.

## Format and limits

The decoder accepts the two-entry Darwin v2 layout with the `Mac OS X` tag, a 32-byte FinderInfo field, optional packed `ATTR` records and a resource fork. It verifies file length, descriptor offsets, record boundaries, names, flags, padding and value placement. All-zero FinderInfo and Darwin's exact 286-byte placeholder mean absent. Export refuses native values that would be indistinguishable from absence. Unrecognized layouts with AppleDouble magic remain in place and block automatic conversion.

- The header including packed data is limited to 64 KiB. At most 1,024 packed keys may appear, each a safe UTF-8 component of up to 127 bytes. Merging checks at most 1,026 native keys.
- Each resource fork is limited to 16 MiB. A transfer uses requests of at most 1 MiB and stops after 4,096 backend calls even on short I/O.
- Two rotating batches of 8,192 paths and a 1,024-directory cache avoid repeated lookups on ordinary trees. A cold identity search uses at most 512 pages of 4,096 entries. An inconclusive directory absence scan falls back to direct probes. Unresolved identities fail closed.

## Interrupted operations

An in-flight conversion or paired rename keeps its export lock even if the requesting RPC is cancelled. The lock also excludes teardown. This does not provide a cross-file disk transaction. A crash, runtime shutdown or backend failure can leave a staged `.localnfs-appledouble-*` file, matching duplicates, or an extra hard link. During a paired move the new companion link is synced before the owner moves. The old link is removed only after the owner is verified and synced at its destination.

Preserve the affected image and inspect a copy. Retry the same conversion for verified identical duplicates. If the two values differ, preserve both and resolve the difference before converting. For an interrupted rename, inspect both owner names and both companion identities before resolving an extra link. Never identify a disposable file by prefix alone.

Run `cargo test -p localnfs-vfs` for fixture round trips, malformed input, aliases, stream and namespace conflicts, cancellation, fault injection and cache rotation. The test fixtures come from FUSE-T with the machine-specific provenance bytes replaced by deterministic test data.

## ZIP extraction

On an exclusive NTFS export with legacy support and filtering enabled, macOS
`ditto` can rename a single-link regular `.BC.T_*` file to `._name__` in the
same directory under `__MACOSX`. The export validates the Darwin v2 descriptor
table and attribute layout before the rename and refuses to replace any existing
target or attach to an existing owner. The archiver reads the temporary record
by name, restores attributes on the destination, then removes the record.
Directory listings still omit it. Only records staged by this export can be
looked up or unlinked, with the original directory, spelling and file ID.
Interrupted extractions may leave hidden records on disk. There is no automatic
deletion on remount. The limit is 1,024 simultaneous records per export and
128 directories to the staging ancestor. Direct raw creation, other archive
layouts and FUSE callback exports receive no exception.
