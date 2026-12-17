/* Exercise the actual example with observable lifecycle and injected errors.
 * Resolve context through the test host without importing a system libfuse.
 */
#if FUSE_USE_VERSION == 29
#include <fuse.h>
#else
#include <fuse3/fuse.h>
#endif
static struct fuse_context *(*context_provider)(void);
#define fuse_get_context context_provider
#define main fixture_main
#define fuse_main(argc, argv, ops, data) ((void)(argc), (void)(argv), 1)
#include "../examples/ram.c"

struct counts {
    int init, destroy, open, release, flush, sync, data_only, opendir, releasedir;
    int entries, seeks, syncdir, truncates;
    int links, mknods, fstats, ftruncates, fchmods, ftimes;
};
static struct counts events;
enum {
    ZERO_OFFSETS = 4, OPAQUE_OFFSETS, MIXED_OFFSETS, REPEATED_OFFSETS,
    IGNORED_OFFSETS, REJECTED_OFFSETS, NO_CHMOD, NO_UTIMENS, NO_SYNCDIR,
    SYNCDIR_ERROR, RELEASEDIR_ERROR, NONSEEKABLE, SEEK_ERROR, INVALID_ENTRY,
    NO_LINK, PRELINKED, MKNOD_ONLY, HANDLE_ONLY, LONG_ENTRY, NULL_ENTRY
};
static int behavior;
static int missing_root;
static unsigned replacement;
static struct fuse_operations callbacks;

static void *setup(struct fuse_conn_info *conn
#if FUSE_USE_VERSION != 29
                   , struct fuse_config *config
#endif
) {
    events.init++;
    if (fuse_get_context()->private_data != &events || !conn->max_write) return NULL;
#if FUSE_USE_VERSION == 29
    return ram_init(conn);
#else
    return ram_init(conn, config);
#endif
}
static void teardown(void *p) {
    if (p == fuse_get_context()->private_data) events.destroy++;
    ram_destroy(p);
}
static int observed_open(const char *path, struct fuse_file_info *fi) {
    events.open++;
    return ram_open(path, fi);
}
static int observed_release(const char *path, struct fuse_file_info *fi) {
    events.release++;
    return ram_check(path, fi);
}
static int observed_flush(const char *path, struct fuse_file_info *fi) {
    events.flush++;
    if (!fi->flush) return -EINVAL;
    if (!strcmp(path, "/flush-error")) return -EIO;
    return ram_check(path, fi);
}
static int observed_sync(const char *path, int data_only, struct fuse_file_info *fi) {
    events.sync++;
    events.data_only += data_only;
    if (!strcmp(path, "/sync-error")) return -ENOSPC;
    if (!strcmp(path, "/buffered") && !events.flush) return -EIO;
    return ram_fsync(path, data_only, fi);
}
static int observed_opendir(const char *path, struct fuse_file_info *fi) {
    events.opendir++;
    fi->lock_owner = (uint64_t)events.opendir;
    fi->nonseekable = behavior == NONSEEKABLE;
    return ram_open(path, fi);
}
static int observed_releasedir(const char *path, struct fuse_file_info *fi) {
    events.releasedir++;
    if (behavior == RELEASEDIR_ERROR) return -EIO;
    return ram_check(path, fi);
}
static int observed_syncdir(const char *path, int data_only, struct fuse_file_info *fi) {
    events.syncdir++;
    if (behavior == SYNCDIR_ERROR && events.syncdir == 1) return -ENOSPC;
    return ram_fsync(path, data_only, fi);
}

struct page {
    void *buf;
    fuse_fill_dir_t fill;
    off_t base;
};
static int observed_fill(void *buf, const char *name, const struct stat *st, off_t next
#if FUSE_USE_VERSION != 29
                         , enum fuse_fill_dir_flags flags
#endif
) {
    (void)st;
    struct page *p = buf;
    if (next > 2) events.entries++;
    /* Plausible but stale hints must not replace real identity checks. */
    struct stat hint = {.st_mode = S_IFDIR | 0700, .st_ino = 9000, .st_nlink = 2};
    if (behavior == ZERO_OFFSETS || (behavior == MIXED_OFFSETS && next == 4)) next = 0;
    if (behavior == REPEATED_OFFSETS) next = 17;
    if (behavior == OPAQUE_OFFSETS) next = p->base - 7 * next;
    if (behavior == INVALID_ENTRY && next > 2) name = "../escape";
    static const char too_long[767] = {[0 ... 765] = 'a'};
    if (behavior == LONG_ENTRY && next > 2) name = too_long;
    if (behavior == NULL_ENTRY && next > 2) name = NULL;
#if FUSE_USE_VERSION == 29
    return p->fill(p->buf, name, &hint, next);
#else
    (void)flags;
    return p->fill(p->buf, name, &hint, next, FUSE_FILL_DIR_PLUS);
#endif
}
static int observed_readdir(const char *path, void *buf, fuse_fill_dir_t fill,
                            off_t off, struct fuse_file_info *fi
#if FUSE_USE_VERSION != 29
                            , enum fuse_readdir_flags flags
#endif
) {
    if (ram_check(path, fi)) return -EBADF;
    struct page page = {buf, fill, (off_t)fi->lock_owner * 4096};
    if (off) {
        events.seeks++;
        if (behavior == IGNORED_OFFSETS) off = 0;
        if (behavior == REJECTED_OFFSETS) return -EINVAL;
        if (behavior == SEEK_ERROR) return -EIO;
        if (behavior == OPAQUE_OFFSETS) {
            /* Accept only offsets emitted on this very handle. */
            if (off > page.base || off < page.base - 7 * (SLOTS + 1)
                || (page.base - off) % 7) return -EIO;
            off = (page.base - off) / 7;
        }
    }
#if FUSE_USE_VERSION == 29
    return ram_readdir(path, &page, observed_fill, off, fi);
#else
    if (flags) return -EINVAL;
    return ram_readdir(path, &page, observed_fill, off, fi, flags);
#endif
}

static int observed_stat(const char *path, struct stat *st MAYBE_FI) {
    if (missing_root && !strcmp(path, "/")) return -ENOTDIR;
    if (!strcmp(path, "/denied")) return -EACCES;
    if (behavior == PRELINKED && !strcmp(path, "/") && !replacement++) {
        if (ram_link("/hello.txt", "/already")) return -EIO;
    }
    if (!strcmp(path, "/abandoned") && find(path) && replacement++ == 1) {
        if (ram_remove(path) || add(volume(), path, S_IFREG | 0600, NULL)) return -EIO;
    }
#if FUSE_USE_VERSION == 29
    int rc = ram_stat(path, st);
#else
    if (fi) {
        if (ram_check(path, fi)) return -EBADF;
        events.fstats++;
    }
    int rc = ram_stat(path, st, fi);
    if (!rc && fi && !strcmp(path, "/bad-handle")) st->st_ino++;
#endif
    if (!rc && !strcmp(path, "/replace") && replacement++ > 0) st->st_ino += 100;
    if (!rc && !strncmp(path, "/no-inode", 9)) st->st_ino = 0;
#ifdef __APPLE__
    if (!rc && !strcmp(path, "/no-birth")) st->st_birthtimespec = (struct timespec){0};
    if (!rc && !strcmp(path, "/bad-birth")) st->st_birthtimespec.tv_nsec = 1000000000;
#endif
    return rc;
}
static int observed_chmod(const char *path, mode_t mode MAYBE_FI) {
    if (!strcmp(path, "/deny-mode")) return -EACCES;
#if FUSE_USE_VERSION == 29
    return ram_chmod(path, mode);
#else
    if (fi) {
        if (ram_check(path, fi)) return -EBADF;
        events.fchmods++;
    }
    return ram_chmod(path, mode, fi);
#endif
}
static int observed_truncate(const char *path, off_t size MAYBE_FI) {
    events.truncates++;
#if FUSE_USE_VERSION == 29
    return ram_truncate(path, size);
#else
    if (fi) {
        if (ram_check(path, fi) || (fi->flags & O_ACCMODE) != O_RDWR) return -EBADF;
        events.ftruncates++;
    }
    return ram_truncate(path, size, fi);
#endif
}
#if FUSE_USE_VERSION == 29
static int observed_fgetattr(const char *path, struct stat *st, struct fuse_file_info *fi) {
    if (ram_check(path, fi)) return -EBADF;
    events.fstats++;
    int rc = observed_stat(path, st);
    if (!rc && !strcmp(path, "/bad-handle")) st->st_ino++;
    return rc;
}
static int observed_ftruncate(const char *path, off_t size, struct fuse_file_info *fi) {
    if (ram_check(path, fi) || (fi->flags & O_ACCMODE) != O_RDWR) return -EBADF;
    events.ftruncates++;
    return observed_truncate(path, size);
}
#else
static int observed_times(const char *path, const struct timespec ts[2], struct fuse_file_info *fi) {
    if (fi) {
        if (ram_check(path, fi)) return -EBADF;
        events.ftimes++;
    }
    return ram_times(path, ts, fi);
}
#endif

static int observed_link(const char *from, const char *to) {
    events.links++;
    if (!strcmp(to, "/link-error")) return -ENOSPC;
    if (!strcmp(to, "/bad-link")) return add(volume(), to, S_IFREG | 0600, NULL);
    return ram_link(from, to);
}
static int observed_mknod(const char *path, mode_t mode, dev_t dev) {
    events.mknods++;
    if (!S_ISREG(mode) || dev != 0) return -EINVAL;
    if (!strcmp(path, "/full")) return -ENOSPC;
    return add(volume(), path, mode, NULL);
}
static int observed_getxattr(const char *path, const char *name, char *buf, size_t size POSITION) {
    CHECK_POSITION;
    if (!strcmp(name, "query-only")) return size || buf ? -EIO : 4096;
    if (!strcmp(name, "oversize")) return 16 * 1024 * 1024 + 1;
#ifdef __APPLE__
    return ram_getxattr(path, name, buf, size, position);
#else
    return ram_getxattr(path, name, buf, size);
#endif
}
static int observed_read(const char *p, char *buf, size_t size, off_t pos, struct fuse_file_info *fi) {
    if (!strcmp(p, "/overflow")) return (int)size + 1;
    if (pos < 0 || size > (uint64_t)(INT64_MAX - pos)) return -EOVERFLOW;
    return ram_read(p, buf, size, pos, fi);
}
static int observed_write(const char *p, const char *buf, size_t size, off_t pos, struct fuse_file_info *fi) {
    if (!strcmp(p, "/overflow")) return (int)size + 1;
    return ram_write(p, buf, size, pos, fi);
}

static int test_readlink(const char *path, char *buf, size_t size) {
    if (!strcmp(path, "/unterminated")) { buf[0] = 'x'; return 0; }
    if (!strcmp(path, "/truncated")) { memset(buf, 'y', size - 1); buf[size - 1] = 0; return 0; }
    if (!strcmp(path, "/empty")) { buf[0] = 0; return 0; }
    if (!strcmp(path, "/invalid")) { buf[0] = (char)0xff; buf[1] = 0; return 0; }
    return ram_readlink(path, buf, size);
}

const struct fuse_operations *fixture(struct fuse_context *(*get)(void), int mode,
                                      size_t *size, struct counts **out) {
    context_provider = get;
    behavior = mode;
    *out = &events;
    *size = sizeof(callbacks);
    callbacks = ops;
    callbacks.init = setup;
    callbacks.destroy = teardown;
    callbacks.getattr = observed_stat;
    callbacks.chmod = observed_chmod;
    callbacks.truncate = observed_truncate;
#if FUSE_USE_VERSION == 29
    callbacks.fgetattr = observed_fgetattr;
    callbacks.ftruncate = observed_ftruncate;
    if (mode == HANDLE_ONLY) callbacks.truncate = NULL;
#else
    callbacks.utimens = observed_times;
#endif
    callbacks.link = observed_link;
    callbacks.mknod = observed_mknod;
    callbacks.getxattr = observed_getxattr;
    if (mode == NO_LINK) callbacks.link = NULL;
    if (mode == MKNOD_ONLY) callbacks.create = NULL;
    callbacks.open = observed_open;
    callbacks.release = observed_release;
    callbacks.flush = observed_flush;
    callbacks.fsync = observed_sync;
    callbacks.opendir = observed_opendir;
    callbacks.readdir = observed_readdir;
    callbacks.fsyncdir = observed_syncdir;
    callbacks.releasedir = observed_releasedir;
    callbacks.read = observed_read;
    callbacks.write = observed_write;
    callbacks.readlink = test_readlink;
    if (mode == 1) missing_root = 1;
    if (mode == 2) {
        callbacks.fsync = NULL;
        callbacks.chmod = NULL;
        callbacks.statfs = NULL;
        callbacks.readdir = NULL;
        callbacks.readlink = NULL;
    }
    if (mode == 3) {
        callbacks = (struct fuse_operations){
            .init = setup, .destroy = teardown, .getattr = observed_stat,
            .open = ram_open, .read = ram_read, .readdir = ram_readdir,
        };
    }
    if (mode == NO_CHMOD) callbacks.chmod = NULL;
    if (mode == NO_UTIMENS) callbacks.utimens = NULL;
    if (mode == NO_SYNCDIR) callbacks.fsyncdir = NULL;
    return &callbacks;
}
