/* SPDX-License-Identifier: MIT OR Apache-2.0
 * LocalNFS source interface for small, high-level callback filesystems.
 * This private layout only works with this project's static library.
 */
#ifndef LOCALNFS_FUSE_H
#define LOCALNFS_FUSE_H
#include <fcntl.h>
#include <stdint.h>
#include <stddef.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/types.h>
#include <time.h>

#ifndef FUSE_USE_VERSION
#define FUSE_USE_VERSION 29
#endif
#if FUSE_USE_VERSION != 29 && !(FUSE_USE_VERSION >= 30 && FUSE_USE_VERSION < 40) && !(FUSE_USE_VERSION >= 300 && FUSE_USE_VERSION < 400)
#error "Select FUSE_USE_VERSION 29 or a 3.x API"
#endif
#if FUSE_USE_VERSION == 29
#define FUSE_MAJOR_VERSION 2
#define FUSE_MINOR_VERSION 9
#else
#define FUSE_MAJOR_VERSION 3
#define FUSE_MINOR_VERSION (FUSE_USE_VERSION < 100 ? FUSE_USE_VERSION - 30 : FUSE_USE_VERSION - 300)
#endif
#define FUSE_VERSION FUSE_USE_VERSION
#ifdef __cplusplus
extern "C" {
#endif

struct fuse_file_info {
    int flags;
    int direct_io, keep_cache, nonseekable, flush, cache_readdir;
    uint64_t fh, lock_owner;
};
struct fuse_context {
    uid_t uid;
    gid_t gid;
    pid_t pid;
    mode_t umask;
    void *private_data;
};
struct fuse_conn_info {
    unsigned int proto_major, proto_minor, max_write, max_readahead, capable, want;
};
#if FUSE_USE_VERSION == 29
typedef int (*fuse_fill_dir_t)(void *, const char *, const struct stat *, off_t);
#else
struct fuse_config {
    int kernel_cache, auto_cache, use_ino, nullpath_ok;
    double entry_timeout, attr_timeout, negative_timeout;
};
enum fuse_readdir_flags { FUSE_READDIR_PLUS = 1 };
enum fuse_fill_dir_flags { FUSE_FILL_DIR_PLUS = 2 };
typedef int (*fuse_fill_dir_t)(void *, const char *, const struct stat *, off_t,
                               enum fuse_fill_dir_flags);
#endif

/* Use designated initializers. Return negative errno on error. The adapter
 * serializes callbacks on one worker. Pointers are borrowed for one call. */
struct fuse_operations {
    int (*open)(const char *, struct fuse_file_info *);
    int (*create)(const char *, mode_t, struct fuse_file_info *);
    int (*read)(const char *, char *, size_t, off_t, struct fuse_file_info *);
    int (*write)(const char *, const char *, size_t, off_t, struct fuse_file_info *);
    int (*flush)(const char *, struct fuse_file_info *);
    int (*fsync)(const char *, int, struct fuse_file_info *);
    int (*release)(const char *, struct fuse_file_info *);
    int (*mkdir)(const char *, mode_t);
    int (*unlink)(const char *);
    int (*rmdir)(const char *);
    int (*opendir)(const char *, struct fuse_file_info *);
    int (*releasedir)(const char *, struct fuse_file_info *);
    int (*statfs)(const char *, struct statvfs *);
    int (*readlink)(const char *, char *, size_t);
    int (*symlink)(const char *, const char *);
    int (*link)(const char *, const char *);
    int (*mknod)(const char *, mode_t, dev_t);
    void (*destroy)(void *);
    int (*fsyncdir)(const char *, int, struct fuse_file_info *);
    int (*listxattr)(const char *, char *, size_t);
    int (*removexattr)(const char *, const char *);
#ifdef __APPLE__
    int (*getxattr)(const char *, const char *, char *, size_t, uint32_t);
    int (*setxattr)(const char *, const char *, const char *, size_t, int, uint32_t);
#else
    int (*getxattr)(const char *, const char *, char *, size_t);
    int (*setxattr)(const char *, const char *, const char *, size_t, int);
#endif
#if FUSE_USE_VERSION == 29
    int (*getattr)(const char *, struct stat *);
    int (*fgetattr)(const char *, struct stat *, struct fuse_file_info *);
    int (*ftruncate)(const char *, off_t, struct fuse_file_info *);
    int (*rename)(const char *, const char *);
    int (*chmod)(const char *, mode_t);
    int (*truncate)(const char *, off_t);
    int (*utimens)(const char *, const struct timespec [2]);
    int (*readdir)(const char *, void *, fuse_fill_dir_t, off_t, struct fuse_file_info *);
    void *(*init)(struct fuse_conn_info *);
#else
    int (*getattr)(const char *, struct stat *, struct fuse_file_info *);
    int (*rename)(const char *, const char *, unsigned int);
    int (*chmod)(const char *, mode_t, struct fuse_file_info *);
    int (*truncate)(const char *, off_t, struct fuse_file_info *);
    int (*utimens)(const char *, const struct timespec [2], struct fuse_file_info *);
    int (*readdir)(const char *, void *, fuse_fill_dir_t, off_t, struct fuse_file_info *,
                   enum fuse_readdir_flags);
    void *(*init)(struct fuse_conn_info *, struct fuse_config *);
#endif
};

struct fuse_context *localnfs_fuse_get_context(void);
int localnfs_fuse_main(int, char **, const struct fuse_operations *, size_t, int, void *);

static inline struct fuse_context *fuse_get_context(void) {
    return localnfs_fuse_get_context();
}
static inline int fuse_main(int argc, char **argv, const struct fuse_operations *ops, void *data) {
    return localnfs_fuse_main(argc, argv, ops, sizeof(*ops), FUSE_USE_VERSION, data);
}
#ifdef __cplusplus
}
#endif
#endif
