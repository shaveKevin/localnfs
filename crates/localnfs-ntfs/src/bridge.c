// SPDX-License-Identifier: GPL-2.0-or-later
// Only this translation unit depends on the layout of libntfs-3g structures.
// Return 0 or a positive errno. Mount also has distinct negative diagnostics.
#include "config.h"
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <sys/stat.h>
#include <sys/ioctl.h>
#include <sys/disk.h>
#include <unistd.h>
#include "volume.h"
#include "dir.h"
#include "logfile.h"
#include "param.h"
#include "unistr.h"

typedef struct {
    uint64_t read_bytes, write_bytes, barriers, barrier_ns;
} IoStats;

// The index walkers revisit the same records before insertion/deletion.
// Share only complete, exact-range reads within one synchronous operation.
// A single write (including an unaligned edge) ends reuse unconditionally.
typedef struct {
    unsigned used;
    s64 offsets[4], lengths[4];
    uint8_t pages[4][4096];
} IndexReads;

// One partial-sector read/modify/write during a direct native unlink.
// No other sector or sync may pass a pending write.
#define MAX_BLOCK 4096
typedef struct {
    s64 pos;
    int dirty;
    uint8_t data[MAX_BLOCK];
} Edge;

typedef struct {
    int fd;
    Edge *unlink_edge;
    void *journal;
    int staging, replay, committing;
    unsigned records;
    uint64_t epoch_started;
    struct ntfs_device_operations ops;
    ntfs_volume *vol;
    NTFS_BOOT_SECTOR boot;
    int64_t limit;
    uint32_t block;
    int media;
    le16 initial_flags;
    int owns_dirty, recovery_copy, setting_flag, failed;
    // sync_level selects the primitive for the next device sync hook call.
    // unflushed records an ordered sync whose data may still sit in a drive
    // cache. Every path outside rn_sync's ordered request stays FULL.
    int sync_level, unflushed;
    IoStats stats;
    IndexReads *index_reads;
    // Metadata probes share these slots. Direct unlink borrows the storage
    // with a fresh lifetime, never the content of an earlier probe.
    IndexReads metadata;
    uint64_t metadata_start;
} Drive;

#define RN_SYNC_FULL 0
#define RN_SYNC_ORDERED 1
// Like ORDERED, but a block device must also keep the order inside its
// cache: recovery records rely on each step reaching media before the next.
#define RN_SYNC_STEP 2
// Write library state back to the descriptor only. The next ordered or full
// sync, at most the background flush interval later, orders and flushes it.
#define RN_SYNC_WRITEBACK 3
#ifndef F_BARRIERFSYNC
#define F_BARRIERFSYNC 85
#endif

// The worker enters this scope for GETATTR/LOOKUP, named-attribute probes
// and READDIR attributes. No disk page survives a write, even a failed one.
// Expiry is measured from the start of the window, never extended by hits.
void rn_metadata_reads(Drive *d, uint64_t ttl_ns) {
    d->index_reads = NULL;
    if (!ttl_ns || d->failed || d->recovery_copy) return;
    uint64_t now = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
    if (!d->metadata.used || now - d->metadata_start >= ttl_ns) {
        d->metadata.used = 0;
        d->metadata_start = now;
    }
    d->index_reads = &d->metadata;
}

// Resolve, inspect and check both ends of a link against one fresh view
// on the exclusive worker. Never import a GETATTR/LOOKUP snapshot into an
// unlink. A failed operation, a slow-path fallback or a write ends reuse.
void rn_remove_reads(Drive *d, int begin) {
    d->metadata.used = 0;
    d->index_reads = begin && !d->failed && !d->recovery_copy ? &d->metadata : NULL;
}

void rn_stats(Drive *d, IoStats *out) {
    *out = d->stats;
}

typedef struct {
    uint64_t size, allocated;
    int64_t atime, mtime, ctime, birthtime;
    uint32_t kind, nlink, mode, opaque;
} Info;

typedef struct {
    uint64_t total, free, files, files_free;
} Space;

typedef struct {
    uint16_t units[256];
    uint16_t len;
} Name;

_Static_assert(sizeof(ntfschar) == sizeof(uint16_t), "UTF-16 ABI");
_Static_assert(offsetof(Drive, fd) == 0, "borrowed descriptor ABI");
_Static_assert(sizeof(NTFS_BOOT_SECTOR) == 512, "boot geometry ABI");
_Static_assert(sizeof(Name) == 514 && offsetof(Name, len) == 512, "Name ABI");
_Static_assert(sizeof(Info) == 64 && sizeof(Space) == 32 && sizeof(IoStats) == 32,
               "metadata ABI");

// Leave room for native cluster rounding, matching volume::MAX_FILE.
#define MAX_FILE_SIZE (INT64_MAX - NTFS_MAX_CLUSTER_SIZE + 1)
#define MAX_TARGET_UNITS 4096

static int failure(void) { return errno ? errno : EIO; }

static int finish(ntfs_inode *ni, int err) {
    Drive *d = ni->vol->dev->d_private;
    if (ntfs_inode_close(ni)) {
        d->failed = 1;
    }
    return d->failed ? EIO : err;
}

static uint64_t reference(ntfs_inode *ni) {
    return MK_MREF(ni->mft_no, le16_to_cpu(ni->mrec->sequence_number));
}

static int directory(ntfs_inode *ni) {
    return !!(ni->mrec->flags & MFT_RECORD_IS_DIRECTORY);
}

static int valid_name(const Name *name) {
    if (!name || !name->len || name->len > NTFS_MAX_NAME_LEN) return 0;
    if (name->units[0] == '.' && (name->len == 1 ||
        (name->len == 2 && name->units[1] == '.'))) return 0;
    for (unsigned i = 0; i < name->len; ++i)
        if (!name->units[i] || name->units[i] == '/') return 0;
    return 1;
}

// ntfs_mft_record_check already checks lengths against the containing
// record. Also exclude names overlapping a header/value, malformed sparse
// unit shifts, and sizes unsafe for the signed attribute I/O routines.
static int valid_attribute(const ATTR_RECORD *a, const ntfs_volume *v) {
    uint32_t length = le32_to_cpu(a->length);
    uint32_t header = offsetof(ATTR_RECORD, resident_end);
    uint32_t start;
    if (a->non_resident) {
        int compressed = a->flags & (ATTR_COMPRESSION_MASK | ATTR_IS_SPARSE);
        header = compressed ? offsetof(ATTR_RECORD, compressed_end)
                            : offsetof(ATTR_RECORD, non_resident_end);
        start = le16_to_cpu(a->mapping_pairs_offset);
        if (start < header || start >= length || (compressed && a->compression_unit &&
                                a->compression_unit != STANDARD_COMPRESSION_UNIT))
            return 0;
        if ((a->flags & ATTR_COMPRESSION_MASK) &&
            ((a->flags & ATTR_COMPRESSION_MASK) != ATTR_IS_COMPRESSED ||
             v->cluster_size > MAX_COMPRESSION_CLUSTER_SIZE)) return 0;
        if (!a->lowest_vcn) {
            int64_t bytes = sle64_to_cpu(a->data_size);
            int64_t init = sle64_to_cpu(a->initialized_size);
            int64_t alloc = sle64_to_cpu(a->allocated_size);
            int64_t physical = compressed ? sle64_to_cpu(a->compressed_size) : alloc;
            if (bytes < 0 || bytes > MAX_FILE_SIZE || init < 0 || init > bytes ||
                alloc < 0 || (alloc % v->cluster_size) || (!compressed && bytes > alloc) ||
                physical < 0 || physical > v->nr_clusters * v->cluster_size)
                return 0;
        }
    } else {
        start = le16_to_cpu(a->value_offset);
        uint32_t bytes = le32_to_cpu(a->value_length);
        if (start < header || start > length || bytes > length - start) return 0;
        if (a->type == AT_INDEX_ROOT) {
            if (bytes < sizeof(INDEX_ROOT)) return 0;
            const INDEX_ROOT *root = (const INDEX_ROOT *)((const u8 *)a + start);
            uint32_t block = le32_to_cpu(root->index_block_size);
            if (block < NTFS_BLOCK_SIZE || block > 65536 || (block & (block - 1)) ||
                le32_to_cpu(root->index.allocated_size) > bytes - offsetof(INDEX_ROOT, index))
                return 0;
        }
    }
    if (a->name_length) {
        uint32_t offset = le16_to_cpu(a->name_offset);
        if (offset < header || (offset & 1) || offset + 2u * a->name_length > start)
            return 0;
    }
    return 1;
}

enum Protection { ORDINARY, OPAQUE, REPARSE };

// An encrypted stream or an $EFS utility attribute is enough to prohibit
// all changes, even if STANDARD_INFORMATION lost its encrypted flag.
static int inspect_inode(ntfs_inode *ni, enum Protection *protection) {
    int encrypted = !!(ni->flags & FILE_ATTR_ENCRYPTED);
    int reparse = !!(ni->flags & FILE_ATTR_REPARSE_POINT);
    int points = 0;
    ntfs_attr_search_ctx *ctx = ntfs_attr_get_search_ctx(ni, NULL);
    if (!ctx) return failure();
    int e = 0;
    while (!ntfs_attrs_walk(ctx)) {
        ATTR_RECORD *a = ctx->attr;
        if (!valid_attribute(a, ni->vol)) { e = EIO; break; }
        if (a->flags & ATTR_IS_ENCRYPTED) encrypted = 1;
        if (a->type == AT_LOGGED_UTILITY_STREAM && a->name_length == 4) {
            ntfschar name[4];
            memcpy(name, (u8 *)a + le16_to_cpu(a->name_offset), sizeof(name));
            if (name[0] == '$' && (name[1] | 32) == 'e' &&
                (name[2] | 32) == 'f' && (name[3] | 32) == 's') encrypted = 1;
        }
        if (a->type == AT_REPARSE_POINT) {
            ++points;
            if (a->name_length || a->flags) reparse = 0;
        }
    }
    if (!e && errno != ENOENT) e = failure();
    ntfs_attr_put_search_ctx(ctx);
    if (e) return e;
    *protection = ORDINARY;
    if (encrypted || points || reparse)
        *protection = !encrypted && points == 1 && reparse ? REPARSE : OPAQUE;
    return 0;
}

// Never accept an unsequenced handle as a wildcard, even on an inode cache hit.
static int acquire_checked(Drive *d, uint64_t id, int need_dir,
                           ntfs_inode **out, enum Protection *protection) {
    uint64_t n = MREF(id);
    if (n < FILE_first_user && n != FILE_root) return EACCES;
    if (!(id >> 48) || n >= (uint64_t)d->vol->mft_na->initialized_size / d->vol->mft_record_size)
        return ESTALE;
    ntfs_inode *ni = ntfs_inode_open(d->vol, n);
    if (!ni) return errno == ENOENT ? ESTALE : failure();
    if (reference(ni) != id || ni->mrec->base_mft_record)
        return finish(ni, ESTALE);
    if (ni->mrec->flags & (MFT_RECORD_IS_4 | MFT_RECORD_IS_VIEW_INDEX))
        return finish(ni, EACCES);
    enum Protection access;
    int e = inspect_inode(ni, &access);
    if (e) return finish(ni, e);
    if (access != ORDINARY && !protection) return finish(ni, EOPNOTSUPP);
    if (protection) *protection = access;
    if (need_dir && !directory(ni)) return finish(ni, ENOTDIR);
    *out = ni;
    return 0;
}

static int acquire(Drive *d, uint64_t id, int need_dir, ntfs_inode **out) {
    return acquire_checked(d, id, need_dir, out, NULL);
}

// The vendored unix_io.c uses *(int *)d_private. Borrow the same descriptor
// Rust opened and locked, avoiding a second path resolution or early unlock.
// Keep the original seek/stat/ioctl ops and implement bounded transfers.
static int borrow_open(struct ntfs_device *dev, int flags) {
    struct stat st;
    int fd = *(int *)dev->d_private;
    if (fstat(fd, &st)) return -1;
    if (S_ISBLK(st.st_mode)) NDevSetBlock(dev);
    if ((flags & O_ACCMODE) == O_RDONLY) NDevSetReadOnly(dev);
    NDevSetOpen(dev);
    return 0;
}

static int borrow_close(struct ntfs_device *dev) {
    NDevClearOpen(dev);
    return 0;
}

// Darwin raw devices require whole logical blocks, even for boot reads.
// Refuse missing geometry or a volume extending beyond the supplied slice.
// Use the same transfer path for images, with their BPB sector size.
// Negative codes are powers of two in bytes, positive codes are cluster
// multiples. Bound both encodings before the library shifts signed ints.
static uint32_t record_size(int code, uint32_t cluster) {
    if (code >= -16 && code <= -9) return 1u << -code;
    if (code <= 0 || code > 64 || (code & (code - 1))) return 0;
    uint32_t bytes = (uint32_t)code * cluster;
    return bytes <= 65536 ? bytes : 0;
}

static int geometry(Drive *d) {
    struct stat st;
    if (fstat(d->fd, &st)) return failure();
    d->media = !S_ISREG(st.st_mode);
    uint64_t capacity;
    d->block = 512;
    if (d->media) {
        uint64_t count;
        if (ioctl(d->fd, DKIOCGETBLOCKSIZE, &d->block) ||
            ioctl(d->fd, DKIOCGETBLOCKCOUNT, &count)) return failure();
        if (d->block < 512 || d->block > MAX_BLOCK ||
            (d->block & (d->block - 1)) || !count ||
            count > INT64_MAX / d->block) return EOPNOTSUPP;
        capacity = count * d->block;
    } else {
        if (st.st_size < 0) return EIO;
        capacity = st.st_size;
    }
    uint8_t block[MAX_BLOCK];
    ssize_t bytes;
    do {
        bytes = pread(d->fd, block, d->block, 0);
    } while (bytes < 0 && errno == EINTR);
    if (bytes < 0) return failure();
    if (bytes >= 11 && !memcmp(block + 3, "-FVE-FS-", 8)) return -4;
    if (bytes != d->block || memcmp(block + 3, "NTFS    ", 8)) return -1;
    memcpy(&d->boot, block, sizeof(d->boot));
    int64_t sectors = sle64_to_cpu(d->boot.number_of_sectors);
    uint16_t size = le16_to_cpu(d->boot.bpb.bytes_per_sector);
    if (size < 512 || size > MAX_BLOCK || (size & (size - 1)) ||
        sectors <= 0 || sectors > INT64_MAX / size) return -1;
    if (size < d->block) return EOPNOTSUPP;
    if (!d->media) d->block = size;
    d->limit = sectors * size;
    if ((uint64_t)d->limit > capacity) return EIO;
    if (le16_to_cpu(d->boot.end_of_sector_marker) != 0xaa55) return -1;
    uint32_t spc = d->boot.bpb.sectors_per_cluster;
    if (spc > 128) {
        // The vendored parser stores this multiplier in an unsigned short.
        if (spc < 241 || spc > 253) return -1;
        spc = 1u << (256 - spc);
    }
    if (!spc || (spc & (spc - 1)) || spc > NTFS_MAX_CLUSTER_SIZE / size) return -1;
    uint32_t cluster = spc * size;
    uint32_t record = record_size(d->boot.clusters_per_mft_record, cluster);
    if (!record || !record_size(d->boot.clusters_per_index_record, cluster)) return -1;
    int64_t clusters = sectors / spc;
    int64_t mft = sle64_to_cpu(d->boot.mft_lcn);
    int64_t mirror = sle64_to_cpu(d->boot.mftmirr_lcn);
    // At least the initial mirrored records must fit at each location.
    int64_t span = (4 * record + cluster - 1) / cluster;
    if (mft <= 0 || mirror <= 0 || mft > clusters - span || mirror > clusters - span ||
        (mft < mirror ? mirror - mft : mft - mirror) < span) return -1;
    return 0;
}

// Log callbacks run synchronously on this drive's owner. The journal is
// pre-opened and never parsed with broker privileges.
extern int64_t rn_delete_log(void *, int, int, uint64_t, void *, size_t);
enum { LOG_OPEN, LOG_RECOVER, LOG_STAGE, LOG_READ, LOG_COMMIT, LOG_RETIRE, LOG_ROLLOVER, LOG_APPLY,
       LOG_FREE_FILE, LOG_BITMAP, LOG_COVERED };
static int log_error(Drive *d) {
    d->failed = 1;
    errno = EIO;
    return -1;
}

static int transfer(Drive *d, void *buf, size_t n, s64 pos, int writing) {
    if (writing && d->staging) {
        if (rn_delete_log(d->journal,d->fd,LOG_STAGE,pos,buf,n)<0) return log_error(d);
        return 0;
    }
    if (!writing && !d->failed && !d->replay && (d->records || d->staging)) {
        // Only an entirely covered range can avoid the base-device read.
        int64_t covered=rn_delete_log(d->journal,d->fd,LOG_COVERED,pos,buf,n);
        if (covered<0) return log_error(d);
        if (covered) return 0;
    }
    ssize_t result;
    do {
        result = writing ? pwrite(d->fd, buf, n, pos) : pread(d->fd, buf, n, pos);
    } while (result < 0 && errno == EINTR);
    if (result == (ssize_t)n) {
        if (writing) d->stats.write_bytes += n;
        else {
            d->stats.read_bytes += n;
            if ((d->staging || d->replay || d->records) &&
                rn_delete_log(d->journal,d->fd,LOG_READ,pos,buf,n)<0) return log_error(d);
        }
        return 0;
    }
    if (result >= 0) errno = EIO;
    d->failed = 1;
    return -1;
}

// The next access can reuse a partial sector only if it addresses
// this same block. In particular, an aligned read flushes it first.
// A failed write poisons the drive and is never retried at shutdown.
static int drain_edge(Drive *d) {
    Edge *edge = d->unlink_edge;
    if (!edge || edge->pos < 0) return 0;
    s64 pos = edge->pos;
    edge->pos = -1;
    if (!edge->dirty) return 0;
    edge->dirty = 0;
    if (d->failed) { errno = EIO; return -1; }
    return transfer(d, edge->data, d->block, pos, 1);
}

// The worker holds exclusive access. Preserve bytes on either edge of an
// unaligned request and never touch bytes outside the NTFS volume.
static int checkpoint(Drive *d);
static s64 positioned(struct ntfs_device *dev, void *buf, s64 n, s64 pos, int writing) {
    Drive *d = dev->d_private;
    if (n < 0 || pos < 0 || n > d->limit - pos || (n && !buf)) {
        d->failed = 1;
        errno = EIO;
        return -1;
    }
    if (writing) {
        d->metadata.used = 0;
        d->index_reads = NULL;
        if (NDevReadOnly(dev) || !(d->setting_flag || d->owns_dirty || d->recovery_copy)) {
            errno = EROFS;
            return -1;
        }
        if (d->failed && !d->setting_flag) {
            errno = EIO;
            return -1;
        }
        // Never mix a non-delete write with a recoverable epoch.
        if (!d->staging && d->records && checkpoint(d)) return log_error(d);
        NDevSetDirty(dev);
    }
    uint8_t edge[MAX_BLOCK];
    uint8_t *data = buf;
    for (s64 left = n; left > 0;) {
        size_t offset = pos % d->block;
        size_t chunk;
        if (offset || left < d->block) {
            chunk = d->block - offset;
            if (chunk > (uint64_t)left) chunk = left;
            Edge *slot = d->unlink_edge;
            uint8_t *bytes = slot ? slot->data : edge;
            s64 base = pos - (s64)offset;
            if (!slot || slot->pos != base) {
                if (drain_edge(d) || transfer(d, bytes, d->block, base, 0)) return -1;
                if (slot) slot->pos = base;
            }
            if (writing) {
                memcpy(bytes + offset, data, chunk);
                if (slot) slot->dirty = 1;
                else if (transfer(d, bytes, d->block, base, 1)) return -1;
            } else {
                memcpy(data, bytes + offset, chunk);
            }
        } else {
            if (drain_edge(d)) return -1;
            chunk = left > (1 << 20) ? (1 << 20) : left - left % d->block;
            if (transfer(d, data, chunk, pos, writing)) return -1;
        }
        left -= chunk;
        pos += chunk;
        data += chunk;
    }
    return n;
}

static s64 checked_pread(struct ntfs_device *dev, void *buf, s64 n, s64 pos) {
    Drive *d = dev->d_private;
    IndexReads *reads = d->index_reads;
    if (reads && !d->failed && buf && pos > 0 &&
        (n == 1024 || n == sizeof(reads->pages[0]))) {
        for (unsigned i = 0; i < reads->used; ++i) {
            if (reads->offsets[i] == pos && reads->lengths[i] == n) {
                memcpy(buf, reads->pages[i], (size_t)n);
                return n;
            }
        }
    } else {
        reads = NULL;
    }
    s64 result = positioned(dev, buf, n, pos, 0);
    if (reads && reads == &d->metadata && reads->used == 4) {
        // Rotate in batches; do not leave the first four inodes pinned
        // during a large attribute listing.
        reads->used = 0;
    }
    if (reads && result == n && reads->used < 4) {
        unsigned i = reads->used++;
        reads->offsets[i] = pos;
        reads->lengths[i] = n;
        memcpy(reads->pages[i], buf, (size_t)n);
    }
    // ntfs_device_mount re-reads the BPB. It must parse exactly the bytes
    // that passed geometry(), even if the underlying media changed.
    if (!pos && result >= (s64)sizeof(d->boot) && memcmp(buf, &d->boot, sizeof(d->boot))) {
        errno = EIO;
        d->failed = 1;
        return -1;
    }
    return result;
}

static s64 checked_pwrite(struct ntfs_device *dev, const void *buf, s64 n, s64 pos) {
    return positioned(dev, (void *)buf, n, pos, 1);
}

static s64 sequential(struct ntfs_device *dev, void *buf, s64 n, int writing) {
    Drive *d = dev->d_private;
    off_t pos = lseek(d->fd, 0, SEEK_CUR);
    if (pos < 0 || positioned(dev, buf, n, pos, writing) < 0 ||
        lseek(d->fd, pos + n, SEEK_SET) < 0) {
        d->failed = 1;
        return -1;
    }
    return n;
}

static s64 checked_read(struct ntfs_device *dev, void *buf, s64 n) {
    return sequential(dev, buf, n, 0);
}

static s64 checked_write(struct ntfs_device *dev, const void *buf, s64 n) {
    return sequential(dev, (void *)buf, n, 1);
}

static int unsupported_barrier(int e) {
    return e == ENOTTY || e == ENOTSUP || e == EOPNOTSUPP ||
           e == EINVAL || e == ENOSYS;
}

static int checked_sync(struct ntfs_device *dev) {
    Drive *d = dev->d_private;
    if (drain_edge(d)) return -1;
    if (d->staging) {
        if (d->failed || !d->committing) return log_error(d);
        int64_t total = rn_delete_log(d->journal,d->fd,LOG_COMMIT,0,NULL,0);
        if (total < 0) return log_error(d);
        d->stats.write_bytes += total;
        d->records++;
        d->staging = 0;
    }
    int full = d->sync_level == RN_SYNC_FULL;
    // The portable log is already stable on both devices. Before the
    // next full barrier, write the final value of each home sector once.
    // Never enter this path for a failed or partly staged transaction.
    if (full && d->records && !d->failed && !d->staging) {
        int64_t bytes=rn_delete_log(d->journal,d->fd,LOG_APPLY,0,NULL,0);
        if (bytes<0) return log_error(d);
        d->stats.write_bytes+=bytes;
        if (bytes) NDevSetDirty(dev);
    }
    if (d->sync_level == RN_SYNC_WRITEBACK) {
        // Keep NDevDirty so the next real sync still covers these writes.
        if (!NDevReadOnly(dev) && NDevDirty(dev)) d->unflushed = 1;
        return 0;
    }
    // ntfs_umount calls the hook even if the last barrier already flushed
    // everything. Avoid a redundant media operation after clearing dirty.
    // A full request must still flush data that an ordered sync left in a
    // drive cache.
    if (NDevReadOnly(dev) || !(NDevDirty(dev) || (full && d->unflushed)))
        return 0;
    uint64_t began = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
    int ret;
    if (!full) {
        // Ordered: hand all prior writes to the device and keep their order
        // relative to later writes, without a drive cache flush. Regular
        // files on APFS support F_BARRIERFSYNC. Block devices reject it,
        // where this matches upstream libntfs-3g's fsync fallback.
        ret = d->media ? fsync(d->fd) : fcntl(d->fd, F_BARRIERFSYNC, 0);
        if (ret && !d->media && unsupported_barrier(errno)) ret = fsync(d->fd);
        if (!ret && d->media && d->sync_level == RN_SYNC_STEP) {
            // Ask the driver for a cache barrier. One that does not support
            // the option gets a complete cache flush instead.
            dk_synchronize_t sync = {0};
            sync.options = DK_SYNCHRONIZE_OPTION_BARRIER;
            ret = ioctl(d->fd, DKIOCSYNCHRONIZE, &sync);
            if (ret && unsupported_barrier(errno)) {
                memset(&sync, 0, sizeof(sync));
                ret = ioctl(d->fd, DKIOCSYNCHRONIZE, &sync);
                if (ret && unsupported_barrier(errno))
                    ret = ioctl(d->fd, DKIOCSYNCHRONIZECACHE);
            }
        }
        int saved_errno = errno;
        ++d->stats.barriers;
        d->stats.barrier_ns += clock_gettime_nsec_np(CLOCK_UPTIME_RAW) - began;
        errno = saved_errno;
        if (ret) d->failed = 1;
        else {
            NDevClearDirty(dev);
            d->unflushed = 1;
        }
        return ret;
    }
    // The upstream Darwin fallback also retries EIO with ordinary fsync.
    // Only fall back on an unsupported operation. Never mask a media error.
    ret = fcntl(d->fd, F_FULLFSYNC, 0);
    if (ret && unsupported_barrier(errno)) {
        ret = fsync(d->fd);
        if (!ret && d->media) {
            dk_synchronize_t sync = {0};
            ret = ioctl(d->fd, DKIOCSYNCHRONIZE, &sync);
            if (ret && unsupported_barrier(errno))
                ret = ioctl(d->fd, DKIOCSYNCHRONIZECACHE);
            // On media, a failed cache flush must fail the barrier.
        }
    }
    int saved_errno = errno;
    ++d->stats.barriers;
    d->stats.barrier_ns += clock_gettime_nsec_np(CLOCK_UPTIME_RAW) - began;
    errno = saved_errno;
    if (ret) d->failed = 1;
    else {
        NDevClearDirty(dev);
        d->unflushed = 0;
        if (d->records && !d->failed) {
            if (rn_delete_log(d->journal,d->fd,LOG_RETIRE,0,NULL,0)<0) return log_error(d);
            d->records = 0;
        }
    }
    return ret;
}

// Called only outside a staged transaction. Force the media cache out
// before any changes that are not part of the recorded sector chain.
static int checkpoint(Drive *d) {
    int level=d->sync_level;
    d->sync_level=RN_SYNC_FULL;
    int result=checked_sync(d->vol->dev);
    d->sync_level=level;
    return result;
}

static int valid_metadata(Drive *d) {
    ntfs_volume *v = d->vol;
    ntfs_attr *held[] = {v->mft_na, v->mftmirr_na, v->mftbmp_na, v->lcnbmp_na};
    for (size_t i = 0; i < sizeof(held)/sizeof(*held); ++i) {
        const ntfs_attr *na = held[i];
        if (!na || na->name_len || na->initialized_size <= 0 ||
            na->initialized_size > na->data_size || na->data_size > na->allocated_size ||
            na->allocated_size > d->limit || na->data_flags) return 0;
    }
    // Native free-space counting and MFT allocation shift bitmap sizes by 3.
    return v->mftmirr_size >= 4 &&
           v->mft_na->initialized_size % v->mft_record_size == 0 &&
           v->mft_na->initialized_size / v->mft_record_size >= FILE_first_user &&
           v->mftbmp_na->allocated_size <= INT64_MAX / 8 &&
           v->mftbmp_na->initialized_size * 8 >= v->mft_na->initialized_size / v->mft_record_size &&
           v->lcnbmp_na->allocated_size <= INT64_MAX / 8 &&
           v->lcnbmp_na->initialized_size * 8 >= v->nr_clusters;
}

static int open_volume(Drive *d, int ro) {
    // fd is the first field of Drive, as required by the borrowed unix ops.
    struct ntfs_device *dev = ntfs_device_alloc("localnfs-ntfs", 0, &d->ops, d);
    if (!dev) return ENOMEM;
    d->vol = ntfs_device_mount(dev, NTFS_MNT_FORENSIC |
                               (ro ? NTFS_MNT_RDONLY : NTFS_MNT_NONE));
    if (!d->vol) {
        int e = failure();
        ntfs_device_free(dev);
        return e;
    }
    if (d->failed || !valid_metadata(d)) {
        ntfs_umount(d->vol, FALSE);
        d->vol = NULL;
        return EIO;
    }
    return 0;
}

// The vendored flag writer checks the end of the advertised value, but
// still writes the flags field if the value itself is shorter than that.
static int valid_volume_info(ntfs_volume *v) {
    ntfs_attr_search_ctx *ctx = ntfs_attr_get_search_ctx(v->vol_ni, NULL);
    if (!ctx) return 0;
    int valid = 0;
    if (!ntfs_attr_lookup(AT_VOLUME_INFORMATION, AT_UNNAMED, 0,
                          CASE_SENSITIVE, 0, NULL, 0, ctx)) {
        ATTR_RECORD *a = ctx->attr;
        uint32_t off = le16_to_cpu(a->value_offset);
        uint32_t len = le32_to_cpu(a->length);
        valid = !a->non_resident && !a->name_length &&
                off >= offsetof(ATTR_RECORD, resident_end) && off <= len &&
                le32_to_cpu(a->value_length) == sizeof(VOLUME_INFORMATION) &&
                sizeof(VOLUME_INFORMATION) <= len - off;
    }
    ntfs_attr_put_search_ctx(ctx);
    return valid;
}

// Volume flag bits outside VOLUME_FLAGS_MASK that a writable mount keeps
// exactly as found. 0x0080 is set by default on Windows 8.1 and later
// non-boot volumes (8.3 short name creation disabled). This bridge never
// creates DOS names, which matches that state.
#define PRESERVED_FLAGS const_cpu_to_le16(0x0080)

// Same steps as the vendored ntfs_volume_write_flags, which also syncs
// the $Volume record and its $MFTMirr copy, but without its
// `flags & VOLUME_FLAGS_MASK`: that would silently clear preserved bits.
// valid_volume_info has already checked the resident value's bounds.
static int write_volume_flags(ntfs_volume *v, le16 flags) {
    ntfs_attr_search_ctx *ctx = ntfs_attr_get_search_ctx(v->vol_ni, NULL);
    if (!ctx) return -1;
    int ret = -1;
    if (!ntfs_attr_lookup(AT_VOLUME_INFORMATION, AT_UNNAMED, 0,
                          CASE_SENSITIVE, 0, NULL, 0, ctx)) {
        ATTR_RECORD *a = ctx->attr;
        VOLUME_INFORMATION *c =
            (VOLUME_INFORMATION *)((char *)a + le16_to_cpu(a->value_offset));
        v->flags = c->flags = flags;
        ntfs_inode_mark_dirty(v->vol_ni);
        ret = ntfs_inode_sync(v->vol_ni) ? -1 : 0;
    }
    ntfs_attr_put_search_ctx(ctx);
    return ret;
}

// Write the flags, then force the device too, before any user mutation can
// enter the write path.
static int set_flags(Drive *d, le16 flags) {
    if (!valid_volume_info(d->vol)) return EIO;
    d->setting_flag = 1;
    int e = write_volume_flags(d->vol, flags) ? failure() : 0;
    if (!e && ntfs_device_sync(d->vol->dev)) e = failure();
    d->setting_flag = 0;
    if (e) d->failed = 1;
    return e;
}

static int prepare_write(Drive *d) {
    if (NVolReadOnly(d->vol)) return EROFS;
    if (d->failed) return EIO;
    if (d->recovery_copy)
        return d->vol->flags == d->initial_flags && (d->initial_flags & VOLUME_IS_DIRTY)
             ? 0 : EIO;
    if (d->owns_dirty) return 0;
    if ((d->initial_flags & VOLUME_IS_DIRTY) || d->vol->flags != d->initial_flags)
        return EIO;
    int e = set_flags(d, d->initial_flags | VOLUME_IS_DIRTY);
    if (e || d->failed) return e ? e : EIO;
    d->owns_dirty = 1;
    return 0;
}

static ntfs_attr *unnamed(ntfs_inode *ni) {
    ntfs_attr *na = ntfs_attr_open(ni, AT_DATA, AT_UNNAMED, 0);
    // ntfs_attr_open can fall through to the first named stream when the
    // unnamed stream is missing. Never treat that stream as file contents.
    if (na && (na->name_len || na->data_size < 0)) {
        ntfs_attr_close(na);
        errno = EIO;
        return NULL;
    }
    return na;
}

// FORENSIC also suppresses the library's automatic $TXF_DATA conversion.
// Reproduce the journal safety checks explicitly, without any log reset.
static int check_journal(ntfs_volume *v, int expect_dirty) {
    if (!!(v->flags & VOLUME_IS_DIRTY) != expect_dirty) return -2;
    if (v->flags & (VOLUME_CHKDSK_UNDERWAY |
                    VOLUME_UPGRADE_ON_MOUNT | VOLUME_RESIZE_LOG_FILE)) return -2;
    ntfs_inode *ni = ntfs_inode_open(v, FILE_LogFile);
    if (!ni) return failure();
    enum Protection access;
    int e = inspect_inode(ni, &access);
    if (e || access != ORDINARY) return finish(ni, e ? e : EIO);
    ntfs_attr *na = unnamed(ni);
    if (!na) return finish(ni, failure());
    RESTART_PAGE_HEADER *page = NULL;
    int clean = ntfs_check_logfile(na, &page) && ntfs_is_logfile_clean(na, page);
    int cached = page && le16_to_cpu(page->major_ver) == 2 && !page->minor_ver;
    free(page);
    ntfs_attr_close(na);
    return finish(ni, cached ? -3 : (clean ? 0 : -2));
}

static int mount_drive(int fd, int ro, int remove_hiber, int recovery_copy, void *journal,
                       Drive **out, uint64_t *root, uint64_t *serial, int *hibernated) {
    *out = NULL;
    *hibernated = 0;
    if (recovery_copy) {
        struct stat st;
        if (fstat(fd, &st)) return failure();
        if (!S_ISREG(st.st_mode) || st.st_nlink != 1 || st.st_uid != geteuid() ||
            (st.st_mode & 0777) != 0600)
            return EACCES;
        int flags = fcntl(fd, F_GETFL);
        if (flags < 0) return failure();
        if ((flags & (O_ACCMODE | O_APPEND)) != O_RDWR) return EACCES;
    }
    Drive *d = calloc(1, sizeof(*d));
    if (!d) return ENOMEM;
    d->fd = fd;
    int e = geometry(d);
    if (e) { free(d); return e; }
    if (journal) {
        d->journal=journal;
        int64_t active=rn_delete_log(journal,fd,ro ? LOG_RECOVER : LOG_OPEN,d->limit,NULL,d->block);
        if (active < 0) { free(d); return ro ? EIO : -2; }
        d->replay=active!=0;
    }
    *serial = le64_to_cpu(d->boot.volume_serial_number);
    d->ops = ntfs_device_unix_io_ops;
    d->ops.open = borrow_open;
    d->ops.close = borrow_close;
    d->ops.read = checked_read;
    d->ops.pread = checked_pread;
    d->ops.pwrite = checked_pwrite;
    d->ops.write = checked_write;
    d->ops.sync = checked_sync;
    e = open_volume(d, ro);
    if (e) { free(d); return e == EINVAL ? -1 : e; }
    ntfs_volume *v = d->vol;
    d->initial_flags = v->flags;
    if (d->replay && !(v->flags & VOLUME_IS_DIRTY)) e=EIO;
    // Refuse writes for unknown flag bits: their meaning, and whether our
    // changes keep them valid, is unknown. Preserved bits are rewritten as is.
    if (!ro && (v->flags & ~(VOLUME_FLAGS_MASK | PRESERVED_FLAGS))) e = EOPNOTSUPP;
    if (!ro && !valid_volume_info(v)) e = EIO;
    if (ntfs_version_is_supported(v)) e = EOPNOTSUPP;
    if (!ro && NVolReadOnly(v)) e = EROFS;
    if (!e) {
        ntfs_inode *ni = ntfs_inode_open(v, FILE_root);
        if (!ni) e = failure();
        else {
            *root = reference(ni);
            enum Protection access;
            e = inspect_inode(ni, &access);
            if (!e && (!directory(ni) || !(*root >> 48) || access != ORDINARY)) e = EIO;
            // Report this before the generic dirty-volume check. The helper
            // must not fall back to a native mount past a portable log.
            if (!e && !ro && journal && (v->flags & VOLUME_IS_DIRTY)) {
                static const char name[] = "LocalNFS.Delete.v23";
                ntfschar stream[sizeof(name)-1];
                for (size_t i=0; i<sizeof(name)-1; ++i)
                    stream[i]=cpu_to_le16(name[i]);
                ntfs_attr_search_ctx *ctx = ntfs_attr_get_search_ctx(ni,NULL);
                if (!ctx) e=EIO;
                else {
                    if (!ntfs_attr_lookup(AT_DATA,stream,sizeof(name)-1,
                                         IGNORE_CASE,0,NULL,0,ctx)) e=-5;
                    else if (errno!=ENOENT) e=EIO;
                    ntfs_attr_put_search_ctx(ctx);
                }
            }
            e = finish(ni, e);
        }
    }
    if (!e && !ro) {
        e = check_journal(v, recovery_copy);
        if (!e) {
            NVolClearCaseSensitive(v);
            if (ntfs_volume_check_hiberfile(v, 0)) {
                if (errno != EPERM) e = failure();
                else if (!remove_hiber) e = -3;
                else *hibernated = 1;
            }
            NVolSetCaseSensitive(v);
        }
    }
    if (!e && ntfs_volume_get_free_space(v)) e = failure();
    if (!e && (d->failed || v->free_clusters > v->nr_clusters)) e = EIO;
    if (e) {
        ntfs_umount(v, FALSE);
        free(d);
        return e;
    }
    NVolClearShowSysFiles(v);
    NVolSetShowHidFiles(v);
    // Enable writes only after the full preflight. An inherited dirty marker
    // never belongs to us, so rn_unmount must not enter its flag-clear path.
    d->recovery_copy = recovery_copy;
    *out = d;
    return 0;
}

int rn_mount(int fd, int ro, int remove_hiber, void *journal, Drive **out, uint64_t *root,
             uint64_t *serial, int *hibernated) {
    return mount_drive(fd, ro, remove_hiber, 0, journal, out, root, serial, hibernated);
}

int rn_mount_recovery_copy(int fd, Drive **out, uint64_t *root, uint64_t *serial,
                           int *hibernated) {
    return mount_drive(fd, 0, 0, 1, NULL, out, root, serial, hibernated);
}

static int dirty_inode(ntfs_inode *ni) {
    if (NInoDirty(ni) || NInoAttrListDirty(ni) || NInoFileNameDirty(ni)) return 1;
    for (int i = 0; i < ni->nr_extents; ++i)
        if (NInoDirty(ni->extent_nis[i])) return 1;
    return 0;
}

static int sync_drive(Drive *d, uint64_t id, int single);

// level: RN_SYNC_FULL flushes the drive cache. RN_SYNC_ORDERED only orders
// and hands off writes; a later full sync still flushes them. RN_SYNC_STEP
// also orders a block device's cache. RN_SYNC_WRITEBACK only writes library
// state to the descriptor and leaves ordering to the next sync.
int rn_sync(Drive *d, uint64_t id, int single, int level) {
    if (level < RN_SYNC_FULL || level > RN_SYNC_WRITEBACK) return EINVAL;
    // ntfs_device_sync only calls the hook for a dirty device. An ordered
    // sync cleared that flag but left data in the drive cache.
    if (level == RN_SYNC_FULL && d->unflushed && !NVolReadOnly(d->vol))
        NDevSetDirty(d->vol->dev);
    d->sync_level = level;
    d->committing=1;
    int e = sync_drive(d, id, single);
    d->committing=0;
    d->sync_level = RN_SYNC_FULL;
    return e;
}

int rn_is_dirty(Drive *d) { return !!(d->initial_flags & VOLUME_IS_DIRTY); }

int rn_unflushed(Drive *d) {
    return d->unflushed && !d->failed && !NVolReadOnly(d->vol);
}

static int sync_drive(Drive *d, uint64_t id, int single) {
    if (d->failed) return EIO;
    ntfs_volume *v = d->vol;
    if (single) {
        ntfs_inode *ni;
        int e = acquire(d, id, 0, &ni);
        if (e) return e;
        // ntfs_inode_sync itself writes STANDARD_INFORMATION, even on a
        // pristine inode. No writes on an untouched or read-only mount.
        e = finish(ni, (d->owns_dirty || d->recovery_copy) && dirty_inode(ni) &&
                       ntfs_inode_sync(ni) ? failure() : 0);
        if (e) { d->failed = 1; return e; }
    }
    if (NVolReadOnly(v)) return 0;
    // All ordinary inodes close at the end of their operation. The library
    // retains these metadata inodes until umount, including bitmap extents.
    ntfs_inode *held[] = {v->lcnbmp_ni, v->mft_ni, v->mftmirr_ni,
                         v->secure_ni, v->vol_ni};
    int e = 0;
    for (size_t i = 0; i < sizeof(held)/sizeof(*held); ++i) {
        ntfs_inode *ni = held[i];
        if (ni && dirty_inode(ni) &&
            ntfs_inode_sync(ni) && !e) e = failure();
    }
    // Do not publish a transaction whose native inode sync failed.
    if (e && d->staging) d->failed = 1;
    if (ntfs_device_sync(v->dev) && !e) e = failure();
    if (e || d->staging) d->failed = 1;
    return d->failed ? EIO : 0;
}

// Keep the marker through the complete first ntfs_umount, which can still
// flush metadata. Re-read through the same exclusively locked descriptor.
// Never clear an inherited flag or one that changed outside our ownership.
int rn_unmount(Drive *d, int clean) {
    // A failed or unwound transaction must never be committed by Drop.
    if (d->staging) d->failed=1;
    int e = rn_sync(d, 0, 0, RN_SYNC_FULL);
    if (ntfs_umount(d->vol, FALSE) && !e) e = failure();
    if (!e && (d->failed || (d->owns_dirty && !clean))) e = EIO;
    if (!e && d->owns_dirty) {
        d->owns_dirty = 0;
        Drive current = { .fd = d->fd };
        if (geometry(&current) || current.block != d->block ||
            memcmp(&current.boot, &d->boot, sizeof(d->boot))) e = EIO;
        else e = open_volume(d, 0);
        if (!e) {
            le16 expected = d->initial_flags | VOLUME_IS_DIRTY;
            if (d->vol->flags != expected || NVolReadOnly(d->vol) ||
                check_journal(d->vol, 1)) e = EIO;
            else {
                e = set_flags(d, d->initial_flags);
                if (e || d->failed) {
                    // Best effort reassertion after a failed final barrier.
                    (void)set_flags(d, expected);
                    if (!e) e = EIO;
                }
            }
            if (ntfs_umount(d->vol, FALSE) && !e) e = failure();
        }
    }
    free(d);
    return e;
}

void rn_space(Drive *d, Space *s) {
    ntfs_volume *v = d->vol;
    s->total = (uint64_t)v->nr_clusters * v->cluster_size;
    s->free = v->free_clusters > 0 ? (uint64_t)v->free_clusters * v->cluster_size : 0;
    uint64_t possible = s->free / v->mft_record_size;
    s->files = possible + (uint64_t)v->mftbmp_na->allocated_size * 8;
    s->files_free = possible + (v->free_mft_records > 0 ? v->free_mft_records : 0);
}

void rn_upcase(Drive *d, uint16_t *name, uint32_t len) {
    ntfs_name_upcase(name, len, d->vol->upcase, d->vol->upcase_len);
}

int rn_lookup(Drive *d, uint64_t parent, const Name *name, uint64_t *id) {
    if (!valid_name(name)) return EINVAL;
    ntfs_inode *dir;
    int e = acquire(d, parent, 1, &dir);
    if (e) return e;
    *id = ntfs_inode_lookup_by_name(dir, name->units, name->len);
    if (*id == UINT64_MAX) e = failure();
    else if (MREF(*id) < FILE_first_user) e = EACCES;
    else if (!(*id >> 48)) e = ESTALE;
    return finish(dir, e);
}

int rn_parent(Drive *d, uint64_t id, uint64_t *parent) {
    ntfs_inode *ni;
    int e = acquire(d, id, 0, &ni);
    if (e) return e;
    // ntfs_dir_parent_inode discards the recorded sequence number. Retain
    // it and reject stale, self-referential or protected parent records.
    ntfs_attr_search_ctx *ctx = ntfs_attr_get_search_ctx(ni, NULL);
    if (!ctx) return finish(ni, failure());
    if (ntfs_attr_lookup(AT_FILE_NAME, AT_UNNAMED, 0, CASE_SENSITIVE,
                         0, NULL, 0, ctx)) e = failure();
    else {
        const ATTR_RECORD *a = ctx->attr;
        if (a->non_resident || le32_to_cpu(a->value_length) < sizeof(FILE_NAME_ATTR)) e = EIO;
        else {
            const FILE_NAME_ATTR *fn = (const FILE_NAME_ATTR *)((const u8 *)a +
                                        le16_to_cpu(a->value_offset));
            *parent = le64_to_cpu(fn->parent_directory);
            if (MREF(*parent) == MREF(id)) e = EIO;
        }
    }
    ntfs_attr_put_search_ctx(ctx);
    e = finish(ni, e);
    if (e) return e;
    ntfs_inode *dir;
    e = acquire(d, *parent, 1, &dir);
    return e ? e : finish(dir, 0);
}

// Keep the callback synchronous. The UTF-16 slice belongs to ntfs_readdir
// and is only valid during the callback. Positive stops are intentional.
typedef int (*Visitor)(void *, const uint16_t *, uint32_t, uint64_t, uint64_t, int);
typedef struct { Visitor visit; void *ctx; int stopped; } Scan;

static int visit_entry(void *opaque, const ntfschar *name, int len, int ns,
                       s64 pos, MFT_REF ref, unsigned type) {
    (void)type;
    Scan *scan = opaque;
    if (pos < 2 || MREF(ref) < FILE_first_user) return 0;
    if (!name || len < 1 || len > 255 || ns < 0 || ns > FILE_NAME_WIN32_AND_DOS ||
        !(ref >> 48) || pos > INT64_MAX - 3) { errno = EIO; return -1; }
    // Never form an unaligned Rust slice from a packed on-disk entry.
    ntfschar units[255];
    memcpy(units, name, len * sizeof(ntfschar));
    for (int i = 0; i < len; ++i)
        if (!units[i] || units[i] == '/') { errno = EIO; return -1; }
    scan->stopped = scan->visit(scan->ctx, units, len, ref,
                                (uint64_t)pos + 3, ns == FILE_NAME_DOS);
    return scan->stopped;
}

int rn_scan(Drive *d, uint64_t parent, uint64_t start, Visitor visit, void *ctx) {
    if (!visit || !ctx || start > INT64_MAX - 3) return EINVAL;
    ntfs_inode *dir;
    int e = acquire(d, parent, 1, &dir);
    if (e) return e;
    Scan scan = { visit, ctx, 0 };
    s64 pos = 0;
    if (start >= d->vol->mft_record_size) {
        // This version of ntfs_readdir starts at bit zero of the bitmap
        // *byte* that contains its starting index block. Resume on a byte
        // boundary, then let Rust discard entries through the exact cookie.
        INDEX_ROOT root;
        ntfs_attr *idx = ntfs_attr_open(dir, AT_INDEX_ROOT, NTFS_INDEX_I30, 4);
        if (!idx) return finish(dir, failure());
        s64 got = ntfs_attr_pread(idx, 0, sizeof(root), &root);
        ntfs_attr_close(idx);
        if (got != sizeof(root)) return finish(dir, EIO);
        uint64_t span = (uint64_t)le32_to_cpu(root.index_block_size) * 8;
        if (!span || span > 8u * 65536) return finish(dir, EIO);
        pos = start - ((start - d->vol->mft_record_size) % span);
    }
    if (ntfs_readdir(dir, &pos, &scan, visit_entry) && !scan.stopped) e = failure();
    return finish(dir, e);
}

// The permissions stream is distinct from all user-visible xattr streams.
// Windows read-only remains authoritative for regular files.
static ntfschar mode_name[] = u"LocalNFS.mode";
#define MODE_LEN (sizeof(mode_name) / sizeof(ntfschar) - 1)

static int read_mode(ntfs_inode *ni, Info *info) {
    info->mode = info->kind == NTFS_DT_DIR ? 0755 :
                 info->kind == NTFS_DT_LNK ? 0777 : 0644;
    ntfs_attr *na = ntfs_attr_open(ni, AT_DATA, mode_name, MODE_LEN);
    if (na) {
        uint16_t mode;
        int ok = na->data_size == sizeof(mode) &&
                 ntfs_attr_pread(na, 0, sizeof(mode), &mode) == sizeof(mode);
        ntfs_attr_close(na);
        if (!ok || le16_to_cpu(mode) > 0777) return EIO;
        info->mode = le16_to_cpu(mode);
    } else if (errno != ENOENT) return failure();
    if (!directory(ni) && (ni->flags & FILE_ATTR_READONLY)) info->mode &= ~0222;
    return 0;
}

static int store_mode(ntfs_inode *ni, int mode) {
    uint16_t val = cpu_to_le16(mode & 0777);
    ntfs_attr *na = ntfs_attr_open(ni, AT_DATA, mode_name, MODE_LEN);
    if (na) {
        int e = 0;
        if (na->data_size != sizeof(val)) e = EIO;
        else {
            s64 n = ntfs_attr_pwrite(na, 0, sizeof(val), &val);
            if (n != sizeof(val)) e = n < 0 ? failure() : EIO;
            if (ntfs_attr_pclose(na)) e = EIO;
        }
        ntfs_attr_close(na);
        if (e) return e;
    } else {
        if (errno != ENOENT) return failure();
        if (mode != (directory(ni) ? 0755 : 0644) &&
            ntfs_attr_add(ni, AT_DATA, mode_name, MODE_LEN, (u8 *)&val, sizeof(val)))
            return failure();
    }
    if (!directory(ni)) {
        if (mode & 0222) ni->flags &= ~FILE_ATTR_READONLY;
        else ni->flags |= FILE_ATTR_READONLY;
    }
    return 0;
}

static int kind(ntfs_inode *ni) {
    if (directory(ni)) return NTFS_DT_DIR;
    if ((ni->flags & FILE_ATTR_SYSTEM) && ntfs_interix_types(ni) == NTFS_DT_LNK)
        return NTFS_DT_LNK;
    return NTFS_DT_REG;
}

extern int rn_decode_windows_symlink(const uint8_t *, uint32_t, uint16_t *,
                                     uint32_t, uint32_t *);

// Bounded read of a single unnamed, uncompressed, unencrypted reparse point.
// Never call host path translation or the library's junction resolver.
static int windows_link(ntfs_inode *ni, uint16_t *target, uint32_t cap, uint32_t *len) {
    uint8_t data[16384];
    ntfs_attr *na = ntfs_attr_open(ni, AT_REPARSE_POINT, AT_UNNAMED, 0);
    if (!na) return errno == ENOENT ? EOPNOTSUPP : failure();
    int64_t size = na->data_size;
    int e;
    if (na->name_len || na->data_flags || size < 20 ||
        size > (int64_t)sizeof(data) || na->initialized_size != size) e = EOPNOTSUPP;
    else if (ntfs_attr_pread(na, 0, size, data) != size) e = EIO;
    else e = rn_decode_windows_symlink(data, (uint32_t)size, target, cap, len);
    ntfs_attr_close(na);
    return e;
}

int rn_stat(Drive *d, uint64_t id, Info *info, int listing, int removing) {
    ntfs_inode *ni;
    enum Protection access;
    int e = acquire_checked(d, id, 0, &ni, &access);
    if (e) return e;
    if (ni->data_size < 0 || ni->allocated_size < 0) return finish(ni, EIO);
    if (access == REPARSE) {
        e = windows_link(ni, NULL, 0, NULL);
        if (e == EOPNOTSUPP) access = OPAQUE;
        else if (e) return finish(ni, e);
    }
    if (access == OPAQUE && !listing) return finish(ni, EOPNOTSUPP);
    info->opaque = access == OPAQUE;
    info->kind = access == REPARSE ? NTFS_DT_LNK :
                 access == OPAQUE ? (directory(ni) ? NTFS_DT_DIR : NTFS_DT_REG) : kind(ni);
    info->size = ni->data_size;
    info->allocated = ni->allocated_size;
    info->atime = sle64_to_cpu(ni->last_access_time);
    info->mtime = sle64_to_cpu(ni->last_data_change_time);
    info->ctime = sle64_to_cpu(ni->last_mft_change_time);
    info->birthtime = sle64_to_cpu(ni->creation_time);
    info->nlink = le16_to_cpu(ni->mrec->link_count);
    if (access != ORDINARY) {
        // Read-only link metadata or opaque listing. Never read mode ADS.
        info->mode = access == REPARSE ? 0555 : 0;
        return finish(ni, 0);
    }
    if (directory(ni)) {
        // Finder commonly tries rmdir on a nonempty package first. Answer
        // from the same validated inode; never recursively remove children.
        if (removing && ntfs_check_empty_dir(ni)) return finish(ni, failure());
        ntfs_attr *idx = ntfs_attr_open(ni, AT_INDEX_ALLOCATION, NTFS_INDEX_I30, 4);
        if (!idx && errno == ENOENT)
            idx = ntfs_attr_open(ni, AT_INDEX_ROOT, NTFS_INDEX_I30, 4);
        if (!idx) return finish(ni, failure());
        info->size = idx->data_size;
        info->allocated = idx->allocated_size;
        ntfs_attr_close(idx);
    }
    return finish(ni, read_mode(ni, info));
}

int rn_readlink(Drive *d, uint64_t id, uint16_t *target, uint32_t cap, uint32_t *len) {
    if (!target || !len) return EINVAL;
    *len = 0;
    ntfs_inode *ni;
    enum Protection access;
    int e = acquire_checked(d, id, 0, &ni, &access);
    if (e) return e;
    if (access == OPAQUE) return finish(ni, EOPNOTSUPP);
    if (access == REPARSE) return finish(ni, windows_link(ni, target, cap, len));
    if (kind(ni) != NTFS_DT_LNK) return finish(ni, EINVAL);
    ntfs_attr *na = unnamed(ni);
    if (!na) return finish(ni, failure());
    int64_t off = offsetof(INTX_FILE, target);
    int64_t size = na->data_size - off;
    if (size <= 0 || size % 2) e = EIO;
    else if (size / 2 > cap || size / 2 > MAX_TARGET_UNITS) e = ENAMETOOLONG;
    else if (ntfs_attr_pread(na, off, size, target) != size) e = EIO;
    else {
        for (int64_t i = 0; i < size / 2; ++i)
            if (!target[i]) { e = EOPNOTSUPP; break; }
        if (!e) *len = size / 2;
    }
    ntfs_attr_close(na);
    return finish(ni, e);
}

static int regular(ntfs_inode *ni) {
    if (directory(ni)) return EISDIR;
    if (kind(ni) == NTFS_DT_LNK) return EINVAL;
    return 0;
}

int rn_read(Drive *d, uint64_t id, int64_t offset, uint8_t *data,
            uint32_t cap, uint32_t *len, int *eof) {
    *len = 0;
    *eof = 0;
    if (offset < 0 || (!data && cap)) return EINVAL;
    ntfs_inode *ni;
    int e = acquire(d, id, 0, &ni);
    if (e) return e;
    if ((e = regular(ni))) return finish(ni, e);
    ntfs_attr *na = unnamed(ni);
    if (!na) return finish(ni, failure());
    while (*len < cap && offset < na->data_size) {
        int64_t count = cap - *len;
        if (count > na->data_size - offset) count = na->data_size - offset;
        int64_t n = ntfs_attr_pread(na, offset, count, data + *len);
        if (n <= 0 || n > count) { e = n < 0 ? failure() : EIO; break; }
        *len += n;
        offset += n;
    }
    *eof = offset >= na->data_size;
    ntfs_attr_close(na);
    // No atime writes during reads, including read-only and forensic access.
    return finish(ni, e);
}

static int write_all(ntfs_attr *na, int64_t offset, const uint8_t *data,
                     uint32_t count, uint32_t *written) {
    *written = 0;
    while (*written < count) {
        int64_t n = ntfs_attr_pwrite(na, offset, count - *written, data + *written);
        if (n <= 0 || n > count - *written) return n < 0 ? failure() : EIO;
        *written += n;
        offset += n;
    }
    return 0;
}

int rn_write(Drive *d, uint64_t id, int64_t offset, const uint8_t *data,
             uint32_t count, uint32_t *written) {
    *written = 0;
    if (offset < 0 || (!data && count)) return EINVAL;
    if (offset > MAX_FILE_SIZE - count) return EFBIG;
    ntfs_inode *ni;
    int e = acquire(d, id, 0, &ni);
    if (e) return e;
    if ((e = regular(ni))) return finish(ni, e);
    if (ni->flags & FILE_ATTR_READONLY) return finish(ni, EACCES);
    if (!count) return finish(ni, 0);
    if ((e = prepare_write(d))) return finish(ni, e);
    ntfs_attr *na = unnamed(ni);
    if (!na) return finish(ni, failure());
    e = write_all(na, offset, data, count, written);
    if (*written) {
        // Only resource exhaustion can be returned as a short write.
        if (e == ENOSPC || e == EDQUOT) e = 0;
        else if (e) d->failed = 1;
        ni->flags |= FILE_ATTR_ARCHIVE;
        ntfs_inode_update_times(ni, NTFS_UPDATE_MCTIME);
    }
    if (ntfs_attr_pclose(na)) d->failed = 1;
    ntfs_attr_close(na);
    return finish(ni, e);
}

// Negative fields mean unchanged. All ranges are validated in Rust before
// beginning a compound update. NTFS times use 100 ns ticks since 1601.
int rn_setattr(Drive *d, uint64_t id, int64_t size, int mode,
               int64_t atime, int64_t mtime, int64_t birthtime) {
    if (mode < -1 || mode > 0777) return EOPNOTSUPP;
    if (size < -1 || atime < -1 || mtime < -1 || birthtime < -1) return EINVAL;
    if (size > MAX_FILE_SIZE) return EFBIG;
    ntfs_inode *ni;
    int e = acquire(d, id, 0, &ni);
    if (e) return e;
    if (size >= 0) {
        if ((e = regular(ni))) return finish(ni, e);
        if ((ni->flags & FILE_ATTR_READONLY) && (mode < 0 || !(mode & 0222)))
            return finish(ni, EACCES);
    }
    // A pre-existing foreign stream may share our private mode spelling.
    // Reject malformed metadata before truncation or a mode overwrite.
    Info previous = {0};
    if ((e = read_mode(ni, &previous))) return finish(ni, e);
    if ((e = prepare_write(d))) return finish(ni, e);
    if (size >= 0) {
        ntfs_attr *na = unnamed(ni);
        if (!na) return finish(ni, failure());
        if (ntfs_attr_truncate(na, size)) e = failure();
        if (ntfs_attr_pclose(na)) d->failed = 1;
        ntfs_attr_close(na);
        if (e || d->failed) return finish(ni, e);
        ni->flags |= FILE_ATTR_ARCHIVE;
        ntfs_inode_update_times(ni, NTFS_UPDATE_MCTIME);
    }
    if (mode >= 0 && (e = store_mode(ni, mode))) return finish(ni, e);
    if (atime >= 0) ni->last_access_time = cpu_to_sle64(atime);
    if (mtime >= 0) ni->last_data_change_time = cpu_to_sle64(mtime);
    if (birthtime >= 0) ni->creation_time = cpu_to_sle64(birthtime);
    ntfs_inode_update_times(ni, NTFS_UPDATE_CTIME);
    return finish(ni, 0);
}

int rn_create(Drive *d, uint64_t parent, const Name *name, int dir, int mode,
              const uint16_t *target, int length, int64_t birthtime, uint64_t *out) {
    if (birthtime < -1) return EINVAL;
    if (!valid_name(name) || mode < 0 || mode > 0777 || length < 0 ||
        (length && (!target || dir))) return EINVAL;
    if (length > MAX_TARGET_UNITS) return ENAMETOOLONG;
    for (int i = 0; i < length; ++i)
        if (!target[i]) return EINVAL;
    ntfs_inode *p;
    int e = acquire(d, parent, 1, &p);
    if (e) return e;
    if ((e = prepare_write(d))) return finish(p, e);
    IndexReads reads;
    reads.used = 0;
    d->index_reads = &reads;
    ntfs_inode *ni = length
        ? ntfs_create_symlink(p, 0, name->units, name->len, target, length)
        : ntfs_create(p, 0, name->units, name->len, dir ? S_IFDIR : S_IFREG);
    d->index_reads = NULL;
    if (!ni) return finish(p, failure());
    *out = reference(ni);
    if (!length && (e = store_mode(ni, mode))) {
        // ntfs_delete consumes both open inodes, also on failure.
        if (ntfs_delete(d->vol, NULL, ni, p, name->units, name->len)) d->failed = 1;
        return d->failed ? EIO : e;
    }
    if (birthtime >= 0) ni->creation_time = cpu_to_sle64(birthtime);
    ntfs_inode_update_times(ni, NTFS_UPDATE_CTIME);
    ntfs_inode_update_times(p, NTFS_UPDATE_MCTIME);
    // Flush parent first so the child's filename sync sees its new entry.
    e = finish(p, 0);
    return finish(ni, e);
}

int rn_check_empty(Drive *d, uint64_t id) {
    ntfs_inode *ni;
    int e = acquire(d, id, 1, &ni);
    if (e) return e;
    return finish(ni, ntfs_check_empty_dir(ni) ? failure() : 0);
}

int rn_link(Drive *d, uint64_t id, uint64_t parent, const Name *name) {
    if (!valid_name(name)) return EINVAL;
    if (MREF(id) == FILE_root || MREF(id) == MREF(parent)) return EACCES;
    ntfs_inode *ni, *p;
    int e = acquire(d, id, 0, &ni);
    if (e) return e;
    if (le16_to_cpu(ni->mrec->link_count) >= 1024) return finish(ni, EMLINK);
    e = acquire(d, parent, 1, &p);
    if (e) return finish(ni, e);
    if ((e = prepare_write(d))) return finish(ni, finish(p, e));
    if (ntfs_link(ni, p, name->units, name->len)) e = failure();
    else {
        ntfs_inode_update_times(ni, NTFS_UPDATE_CTIME);
        ntfs_inode_update_times(p, NTFS_UPDATE_MCTIME);
    }
    e = finish(p, e);
    return finish(ni, e);
}

// A directory index entry alone does not prove that the inode contains
// the corresponding FILE_NAME. ntfs_delete also has a case-insensitive
// fallback, and may remove a paired DOS alias. Validate both directions,
// including the parent's sequence number and any alias pairing, first.
static int verify_link(ntfs_inode *ni, ntfs_inode *dir, const Name *name) {
    if (ntfs_inode_lookup_by_name(dir, name->units, name->len) != reference(ni))
        return EIO;
    ntfs_attr_search_ctx *ctx = ntfs_attr_get_search_ctx(ni, NULL);
    if (!ctx) return failure();
    unsigned names = 0, matches = 0, dos = 0, win32 = 0;
    int e = 0, paired = 0, needs_pair = 0;
    while (!ntfs_attr_lookup(AT_FILE_NAME, AT_UNNAMED, 0, CASE_SENSITIVE,
                             0, NULL, 0, ctx)) {
        ATTR_RECORD *a = ctx->attr;
        uint32_t off = le16_to_cpu(a->value_offset);
        uint32_t size = le32_to_cpu(a->value_length);
        uint32_t len = le32_to_cpu(a->length);
        if (a->non_resident || off < offsetof(ATTR_RECORD, resident_end) ||
            off > len || size > len - off || size < sizeof(FILE_NAME_ATTR)) {
            e = EIO;
            break;
        }
        FILE_NAME_ATTR *fn = (FILE_NAME_ATTR *)((u8 *)a + off);
        if (!fn->file_name_length || fn->file_name_type > FILE_NAME_WIN32_AND_DOS ||
            size != sizeof(*fn) + 2u * fn->file_name_length) {
            e = EIO;
            break;
        }
        ++names;
        if (fn->file_name_type == FILE_NAME_DOS) ++dos;
        if (fn->file_name_type == FILE_NAME_WIN32) ++win32;
        if (le64_to_cpu(fn->parent_directory) != reference(dir)) continue;
        if (fn->file_name_type == FILE_NAME_DOS || fn->file_name_type == FILE_NAME_WIN32)
            ++paired;
        if (fn->file_name_length == name->len &&
            !memcmp(fn->file_name, name->units, 2u * name->len)) {
            ++matches;
            needs_pair = fn->file_name_type == FILE_NAME_WIN32;
            if (fn->file_name_type == FILE_NAME_DOS) {
                e = EOPNOTSUPP; // never use a short alias for deletion
                break;
            }
        }
    }
    if (!e && errno != ENOENT) e = failure();
    if (!e && (matches != 1 || names != le16_to_cpu(ni->mrec->link_count))) e = EIO;
    // libntfs-3g searches the whole inode for the first DOS/WIN32 pair.
    if (!e && needs_pair && (paired != 2 || dos != 1 || win32 != 1)) e = EOPNOTSUPP;
    ntfs_attr_put_search_ctx(ctx);
    return e;
}

int rn_verify_link(Drive *d, uint64_t id, uint64_t parent, const Name *name) {
    if (!valid_name(name)) return EINVAL;
    if (MREF(id) == FILE_root || MREF(id) == MREF(parent)) return EACCES;
    ntfs_inode *ni, *p;
    int e = acquire(d, id, 0, &ni);
    if (e) return e;
    e = acquire(d, parent, 1, &p);
    if (e) return finish(ni, e);
    e = verify_link(ni, p, name);
    return finish(ni, finish(p, e));
}

int rn_create_intent(Drive *d, uint64_t root, Name *name,
                     const uint8_t *value, uint32_t len) {
    if (MREF(root) != FILE_root || !valid_name(name) || !value || !len || len > 2400)
        return EINVAL;
    ntfs_inode *ni;
    int e = acquire(d, root, 1, &ni);
    if (e) return e;
    ntfs_attr *na = ntfs_attr_open(ni, AT_DATA, name->units, name->len);
    if (na) {
        ntfs_attr_close(na);
        return finish(ni, EEXIST);
    }
    if (errno != ENOENT) return finish(ni, failure());
    if ((e = prepare_write(d))) return finish(ni, e);
    if (ntfs_attr_add(ni, AT_DATA, name->units, name->len, value, len))
        e = failure();
    return finish(ni, e);
}

// Caller holds the live creation token and just compared the bytes. Avoid
// the archive bit and user xattr timestamp side effects of rn_set_stream.
int rn_remove_intent(Drive *d, uint64_t root, Name *name) {
    if (MREF(root) != FILE_root || !valid_name(name) || !(d->owns_dirty || d->recovery_copy))
        return EINVAL;
    ntfs_inode *ni;
    int e = acquire(d, root, 1, &ni);
    if (e) return e;
    if ((e = prepare_write(d))) return finish(ni, e);
    if (ntfs_attr_remove(ni, AT_DATA, name->units, name->len)) e = failure();
    return finish(ni, e);
}

// Supply physical ranges from the mounted volume, never from log contents.
// The checkpoint writes the directory before it can release its children.
static int mark_bitmap(Drive *d, ntfs_attr *na) {
    if (!na || !NAttrNonResident(na) || ntfs_attr_map_whole_runlist(na) || !na->rl)
        return EIO;
    uint64_t cluster=d->vol->cluster_size;
    for (const runlist_element *r=na->rl; r->length; ++r) {
        if (r->lcn<=0 || r->length<0 || r->lcn>d->vol->nr_clusters-r->length ||
                rn_delete_log(d->journal,d->fd,LOG_BITMAP,
                              r->lcn*cluster,NULL,r->length*cluster)<0) return EIO;
    }
    return 0;
}

static int mark_released_record(Drive *d, uint64_t record) {
    ntfs_volume *v=d->vol;
    uint64_t size=v->mft_record_size, cluster=v->cluster_size;
    if (!size || size%d->block || record<FILE_first_user ||
            record>((uint64_t)d->limit-size)/size) return EIO;
    for (uint64_t pos=record*size, left=size; left;) {
        LCN lcn=ntfs_attr_vcn_to_lcn(v->mft_na,pos/cluster);
        if (lcn<=0 || lcn>=v->nr_clusters) return EIO;
        uint64_t n=cluster-pos%cluster;
        if (n>left) n=left;
        if (rn_delete_log(d->journal,d->fd,LOG_FREE_FILE,
                          lcn*cluster+pos%cluster,NULL,n)<0) return EIO;
        pos+=n;
        left-=n;
    }
    return 0;
}

extern int localnfs_delete_direct(ntfs_volume *, ntfs_inode *, ntfs_inode *,
                                   const ntfschar *, u8);

int rn_unlink(Drive *d, uint64_t id, uint64_t parent, const Name *name, int direct) {
    if (!valid_name(name)) return EINVAL;
    if (MREF(id) == FILE_root || MREF(id) == MREF(parent)) return EACCES;
    ntfs_inode *ni, *p;
    int e = acquire(d, id, 0, &ni);
    if (e) return e;
    e = acquire(d, parent, 1, &p);
    if (e) return finish(ni, e);
    // Direct removal already read the exact parent, child and index
    // records in this operation. Recovery and rename enter without them.
    IndexReads reads;
    if (!d->index_reads) {
        reads.used = 0;
        d->index_reads = &reads;
    }
    if ((e = verify_link(ni, p, name)) || (e = prepare_write(d))) {
        d->index_reads = NULL;
        return finish(ni, finish(p, e));
    }
    // Only the ordered direct path enters with the private metadata
    // window. Do not change intent/backup, rename, or recovery writes.
    if (direct && d->journal && !d->staging) {
        // Size and age both bound the recovery window. Do not add an
        // extra media flush every 32 files on top of the 500 ms flusher.
        // Even if the queue is saturated, the next delete must checkpoint
        // an expired epoch before it changes the volume.
        uint64_t now = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
        int rollover = !d->records || d->records >= 128 ||
            now - d->epoch_started >= 500000000ULL ||
            rn_delete_log(d->journal, d->fd, LOG_ROLLOVER, 0, NULL, 0) != 0;
        if (rollover) {
            if (rn_sync(d, 0, 0, RN_SYNC_FULL) || d->records) {
                d->index_reads = NULL;
                d->failed = 1;
                return finish(ni, finish(p, EIO));
            }
            d->epoch_started = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
        }
        if (mark_bitmap(d,d->vol->lcnbmp_na) || mark_bitmap(d,d->vol->mftbmp_na)) {
            log_error(d);
            d->index_reads=NULL;
            return finish(ni,finish(p,EIO));
        }
        d->staging = 1;
    }
    if (direct && d->journal) {
        e=ntfs_inode_attach_all_extents(ni) ? EIO : mark_released_record(d,ni->mft_no);
        for (int i=0; !e && i<ni->nr_extents; ++i)
            e=mark_released_record(d,ni->extent_nis[i]->mft_no);
        if (e) {
            log_error(d);
            d->index_reads=NULL;
            return finish(ni,finish(p,EIO));
        }
    }
    Edge slot = { .pos = -1 };
    if (direct && !d->failed && d->owns_dirty) d->unlink_edge = &slot;
    // Do not close either pointer after this call.
    int result = direct && d->journal
        ? localnfs_delete_direct(d->vol, ni, p, name->units, name->len)
        : ntfs_delete(d->vol, NULL, ni, p, name->units, name->len);
    if (drain_edge(d)) result = -1;
    d->unlink_edge = NULL;
    d->index_reads = NULL; // post-unlink verification always reads afresh
    if (result) {
        d->failed = 1; // the index may already have changed
        return EIO;
    }
    return d->failed ? EIO : 0;
}

int rn_streams(Drive *d, uint64_t id, Visitor visit, void *ctx) {
    if (!visit || !ctx) return EINVAL;
    ntfs_inode *ni;
    enum Protection access;
    int e = acquire_checked(d, id, 0, &ni, &access);
    if (e) return e;
    if (access == OPAQUE) return finish(ni, EOPNOTSUPP);
    // Listing asks whether a visible symlink has exported named attributes.
    // None are exposed, including when the underlying inode has streams.
    if (access == REPARSE) return finish(ni, windows_link(ni, NULL, 0, NULL));
    ntfs_attr_search_ctx *search = ntfs_attr_get_search_ctx(ni, NULL);
    if (!search) return finish(ni, failure());
    for (;;) {
        if (ntfs_attr_lookup(AT_DATA, NULL, 0, CASE_SENSITIVE, 0, NULL, 0, search)) {
            if (errno != ENOENT) e = failure();
            break;
        }
        ATTR_RECORD *a = search->attr;
        if (!a->name_length || (a->non_resident && a->lowest_vcn)) continue;
        uint32_t offset = le16_to_cpu(a->name_offset);
        if ((offset & 1) || offset + a->name_length * 2 > le32_to_cpu(a->length)) {
            e = EIO;
            break;
        }
        ntfschar units[255];
        memcpy(units, (u8 *)a + offset, a->name_length * sizeof(ntfschar));
        if (visit(ctx, units, a->name_length, id, 0, 0))
            break;
    }
    ntfs_attr_put_search_ctx(search);
    return finish(ni, e);
}

static int read_stream(Drive *d, uint64_t id, Name *name, uint64_t offset,
                       uint8_t *buf, uint32_t cap, uint32_t max_size,
                       uint32_t *size, int whole) {
    *size = 0;
    if (!valid_name(name) || (!buf && cap)) return EINVAL;
    ntfs_inode *ni;
    int e = acquire(d, id, 0, &ni);
    if (e) return e;
    ntfs_attr *na = ntfs_attr_open(ni, AT_DATA, name->units, name->len);
    if (!na) return finish(ni, failure());
    if (na->data_size < 0) e = EIO;
    else if (na->data_size > max_size) e = EFBIG;
    else {
        *size = na->data_size;
        if (whole && *size > cap) e = ERANGE;
        else if (cap && offset < *size) {
            uint32_t n = *size - offset;
            if (n > cap) n = cap;
            if (ntfs_attr_pread(na, offset, n, buf) != n) e = EIO;
        }
    }
    ntfs_attr_close(na);
    return finish(ni, e);
}

int rn_get_stream(Drive *d, uint64_t id, Name *name, uint8_t *buf, uint32_t cap,
                  uint32_t *len) {
    return read_stream(d, id, name, 0, buf, cap, UINT32_MAX, len, 1);
}

int rn_read_stream(Drive *d, uint64_t id, Name *name, uint64_t offset,
                   uint8_t *buf, uint32_t cap, uint32_t max_size, uint32_t *size) {
    return read_stream(d, id, name, offset, buf, cap, max_size, size, 0);
}

static int resize_stream(ntfs_attr *na, uint32_t size) {
    if (na->data_size == size) return 0;
    if (size > na->data_size && (na->data_flags & ATTR_COMPRESSION_MASK)) {
        // libntfs truncate rounds compressed growth to a compression unit.
        // Its positioned writer zero-fills the gap and sets the exact EOF.
        uint32_t written;
        const uint8_t zero = 0;
        return write_all(na, size - 1, &zero, 1, &written);
    }
    return ntfs_attr_truncate(na, size) ? failure() : 0;
}

static int update_stream(ntfs_attr *na, uint32_t offset, const uint8_t *data,
                         uint32_t len, uint32_t size) {
    uint32_t written;
    int e = write_all(na, offset, data, len, &written);
    if (!e) e = resize_stream(na, size);
    if (ntfs_attr_pclose(na) && !e) e = failure();
    if (!e && na->data_size != size) e = EIO;
    return e;
}

// A failed write can overwrite an allocated prefix before running out of
// space in a hole. Replaying unchanged zeros would allocate that hole and
// fail again. Compare within cluster boundaries before restoring bytes.
static int restore_stream(ntfs_attr *na, uint32_t offset, const uint8_t *old,
                          uint32_t len, uint32_t size) {
    if (resize_stream(na, size)) return EIO;
    uint8_t current[MAX_BLOCK];
    uint32_t cluster = na->ni->vol->cluster_size;
    while (len) {
        uint32_t n = cluster - offset % cluster;
        if (n > sizeof(current)) n = sizeof(current);
        if (n > len) n = len;
        if (ntfs_attr_pread(na, offset, n, current) != n) return EIO;
        uint32_t written;
        if (memcmp(current, old, n) && write_all(na, offset, old, n, &written))
            return EIO;
        offset += n;
        old += n;
        len -= n;
    }
    return ntfs_attr_pclose(na) || na->data_size != size ? EIO : 0;
}

// Snapshot only what can be destroyed. Appends and extensions need only the
// original length. Shrinks save the discarded tail, bounded by max_size.
static int patch_stream(ntfs_attr *na, uint32_t offset, const uint8_t *data,
                        uint32_t len, uint32_t size) {
    uint32_t old_size = na->data_size;
    uint32_t saved = offset < old_size ? old_size - offset : 0;
    if (size >= old_size && saved > len) saved = len;
    uint8_t *old = saved ? malloc(saved) : NULL;
    if (saved && !old) return ENOMEM;
    int e;
    if (saved && ntfs_attr_pread(na, offset, saved, old) != saved) e = EIO;
    else {
        e = update_stream(na, offset, data, len, size);
        if (e && restore_stream(na, offset, old, saved, old_size)) e = EIO;
    }
    free(old);
    return e;
}

// Unlike setxattr, range operations must never recreate a missing stream.
// NULL data truncates to offset. A non-NULL empty write is a no-op at any
// offset, but still validates the handle and stream size.
int rn_patch_stream(Drive *d, uint64_t id, Name *name, uint64_t offset,
                    const uint8_t *data, uint32_t len, uint32_t max_size) {
    if (!valid_name(name) || (!data && len)) return EINVAL;
    if (len > max_size) return EFBIG;
    ntfs_inode *ni;
    int e = acquire(d, id, 0, &ni);
    if (e) return e;
    if (!directory(ni) && (ni->flags & FILE_ATTR_READONLY)) return finish(ni, EACCES);
    ntfs_attr *na = ntfs_attr_open(ni, AT_DATA, name->units, name->len);
    if (!na) return finish(ni, failure());
    if (na->data_size < 0) e = EIO;
    else if (na->data_size > max_size) e = EFBIG;
    else if (data ? len != 0 : offset != (uint64_t)na->data_size) {
        if (offset > max_size || len > max_size - offset) e = EFBIG;
        else if (!(e = prepare_write(d))) {
            uint32_t size = offset + len;
            if (data && size < na->data_size) size = na->data_size;
            e = patch_stream(na, offset, data, len, size);
            if (!e) {
                ni->flags |= FILE_ATTR_ARCHIVE;
                ntfs_inode_update_times(ni, NTFS_UPDATE_CTIME);
            }
        }
    }
    ntfs_attr_close(na);
    return finish(ni, e);
}

int rn_set_stream(Drive *d, uint64_t id, Name *name, const uint8_t *data,
                  uint32_t len, uint32_t max_size) {
    if (!valid_name(name) || (!data && len)) return EINVAL;
    if (len > max_size) return EFBIG;
    ntfs_inode *ni;
    int e = acquire(d, id, 0, &ni);
    if (e) return e;
    if (!directory(ni) && (ni->flags & FILE_ATTR_READONLY)) return finish(ni, EACCES);
    if ((e = prepare_write(d))) return finish(ni, e);
    if (!data) {
        if (ntfs_attr_remove(ni, AT_DATA, name->units, name->len)) e = failure();
    } else {
        ntfs_attr *na = ntfs_attr_open(ni, AT_DATA, name->units, name->len);
        if (!na) {
            if (errno != ENOENT) return finish(ni, failure());
            if (ntfs_attr_add(ni, AT_DATA, name->units, name->len, data, len))
                e = failure();
        } else {
            if (na->data_size < 0 || na->data_size > max_size) e = EFBIG;
            else e = patch_stream(na, 0, data, len, len);
            ntfs_attr_close(na);
        }
    }
    if (!e) {
        ni->flags |= FILE_ATTR_ARCHIVE;
        ntfs_inode_update_times(ni, NTFS_UPDATE_CTIME);
    }
    return finish(ni, e);
}

// Portable deletion journal. Only allocate a fresh root stream after the
// normal write preflight. The caller never supplies an LCN or a runlist.
// A stream from a previous mount may be read for recovery but never rented
// for writing, replaced, resized, or removed on that mount.
#define PN_BYTES (16U << 20)
#define PN_PAGE 4096U
static int portable_map(Drive *d, ntfs_attr *na, uint64_t *map, int verify) {
    const uint64_t cluster = d->vol->cluster_size;
    if (!NAttrNonResident(na) || na->data_flags || cluster < PN_PAGE ||
            cluster % PN_PAGE || na->initialized_size != PN_BYTES ||
            na->data_size != PN_BYTES || na->allocated_size != PN_BYTES ||
            ntfs_attr_map_whole_runlist(na)) return EIO;
    for (uint64_t pos=0; pos<PN_BYTES; pos+=PN_PAGE) {
        LCN lcn = ntfs_attr_vcn_to_lcn(na, pos / cluster);
        if (lcn <= 0 || lcn >= d->vol->nr_clusters ||
                (uint64_t)lcn >= (uint64_t)d->limit / cluster) return EIO;
        uint64_t offset = (uint64_t)lcn * cluster + pos % cluster;
        if (verify && map[pos / PN_PAGE] != offset) return EIO;
        map[pos / PN_PAGE] = offset;
    }
    return 0;
}

int rn_portable_stream(Drive *d, uint64_t root, Name *name, uint64_t *map,
                       const uint8_t *initial) {
    if (!d->journal || MREF(root)!=FILE_root || !valid_name(name) ||
            !map || d->failed || d->staging || d->records ||
            NVolReadOnly(d->vol) || d->recovery_copy) return EINVAL;
    ntfs_inode *ni;
    int e=acquire(d,root,1,&ni);
    if (e) return e;
    ntfs_attr *na=ntfs_attr_open(ni,AT_DATA,name->units,name->len);
    if (initial) {
        if (na) {
            ntfs_attr_close(na);
            return finish(ni,EEXIST);
        }
        if (errno!=ENOENT) return finish(ni,failure());
        // Respect case-insensitive Windows aliases as well. Refuse on
        // lookup errors even if the exact spelling was absent.
        ntfs_attr_search_ctx *ctx = ntfs_attr_get_search_ctx(ni,NULL);
        if (!ctx) return finish(ni,failure());
        int found = !ntfs_attr_lookup(AT_DATA,name->units,name->len,
                                      IGNORE_CASE,0,NULL,0,ctx);
        int lookup_errno=errno;
        ntfs_attr_put_search_ctx(ctx);
        if (found || lookup_errno!=ENOENT) return finish(ni,found ? EEXIST : EIO);
        if (d->vol->cluster_size < PN_PAGE || (ni->flags & FILE_ATTR_COMPRESSED))
            return finish(ni,EOPNOTSUPP);
        if (d->vol->free_clusters < (int64_t)(PN_BYTES/d->vol->cluster_size)+128)
            return finish(ni,ENOSPC);
        if ((e=prepare_write(d))) return finish(ni,e);
        if (ntfs_attr_add(ni,AT_DATA,name->units,name->len,initial,PN_BYTES))
            return finish(ni,failure());
        na=ntfs_attr_open(ni,AT_DATA,name->units,name->len);
    }
    if (!na) return finish(ni,EIO);
    if (na->name_len != name->len ||
            memcmp(na->name,name->units,name->len*sizeof(ntfschar))) e=EIO;
    else e=portable_map(d,na,map,!initial);
    ntfs_attr_close(na);
    if (!e && !initial && (!d->owns_dirty ||
            ntfs_attr_remove(ni,AT_DATA,name->units,name->len))) e=EIO;
    e=finish(ni,e);
    if (!e) e=rn_sync(d,0,0,RN_SYNC_FULL);
    if (!e && !initial) {
        // Confirm absence through a fresh native lookup before the
        // normal shutdown path is allowed to clear the dirty flag.
        e=acquire(d,root,1,&ni);
        if (e) return e;
        na=ntfs_attr_open(ni,AT_DATA,name->units,name->len);
        e=na || errno!=ENOENT ? EIO : 0;
        if (na) ntfs_attr_close(na);
        e=finish(ni,e);
    }
    return e;
}

// A successful write to the ordinary Darwin block descriptor only reaches
// the controller. Never hand off NTFS home writes on an unsupported barrier.
int rn_portable_barrier(int fd) {
    struct stat st;
    if (fstat(fd,&st)) return failure();
    if (!fcntl(fd,F_FULLFSYNC,0)) return 0;
    if (!unsupported_barrier(errno) || S_ISREG(st.st_mode)) return failure();
    if (fsync(fd)) return failure();
    dk_synchronize_t sync={0};
    if (!ioctl(fd,DKIOCSYNCHRONIZE,&sync)) return 0;
    if (!unsupported_barrier(errno)) return failure();
    return ioctl(fd,DKIOCSYNCHRONIZECACHE) ? failure() : 0;
}
