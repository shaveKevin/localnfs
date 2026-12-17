/* SPDX-License-Identifier: MIT OR Apache-2.0
 * A volatile callback filesystem for both -DFUSE_USE_VERSION=29 and =31.
 * All storage is private process memory. Exiting discards the volume.
 */
#ifndef FUSE_USE_VERSION
#define FUSE_USE_VERSION 31
#endif
#include <fuse.h>
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define SLOTS 128
#define PATH_BYTES 2048
#define FILE_BYTES (1024 * 1024)

#define ATTRS 16
struct attribute {
    char name[256];
    char *bytes;
    size_t len;
};
struct node {
    struct attribute attrs[ATTRS];
    struct stat st;
    char *bytes;
};
struct entry {
    char path[PATH_BYTES];
    struct node *node;
};
struct volume {
    struct node nodes[SLOTS];
    struct entry entries[SLOTS];
    ino_t next;
};
static struct volume *volume(void) { return fuse_get_context()->private_data; }

#if defined(__APPLE__)
#define ATIME st_atimespec
#define MTIME st_mtimespec
#define CTIME st_ctimespec
#else
#define ATIME st_atim
#define MTIME st_mtim
#define CTIME st_ctim
#endif
#if FUSE_USE_VERSION == 29
#define MAYBE_FI
#define IGNORE_FI
#define FILL(name, next) fill(buf, name, NULL, next)
#else
#define MAYBE_FI , struct fuse_file_info *fi
#define IGNORE_FI (void)fi
#define FILL(name, next) fill(buf, name, NULL, next, 0)
#endif

static struct entry *entry(struct volume *v, const char *path) {
    if (!v) return NULL;
    for (int i = 0; i < SLOTS; i++)
        if (!strcmp(v->entries[i].path, path)) return &v->entries[i];
    return NULL;
}
static struct node *find(const char *path) {
    struct entry *e = entry(volume(), path);
    return e ? e->node : NULL;
}
static void touch_node(struct node *n) {
    clock_gettime(CLOCK_REALTIME, &n->st.MTIME);
    n->st.CTIME = n->st.MTIME;
}
static int add(struct volume *v, const char *path, mode_t mode, struct fuse_file_info *fi) {
    if (strlen(path) >= PATH_BYTES) return -ENAMETOOLONG;
    struct entry *e = entry(v, "");
    if (!e) return -ENOSPC;
    for (int i = 0; i < SLOTS; i++) {
        struct node *n = &v->nodes[i];
        if (n->st.st_nlink) continue;
        e->node = n;
        strcpy(e->path, path);
        n->st.st_ino = ++v->next;
        n->st.st_mode = mode;
        n->st.st_uid = geteuid();
        n->st.st_gid = getegid();
        n->st.st_nlink = S_ISDIR(mode) ? 2 : 1;
        touch_node(n);
        n->st.ATIME = n->st.MTIME;
#ifdef __APPLE__
        n->st.st_birthtimespec = n->st.MTIME;
#endif
        if (fi) fi->fh = n->st.st_ino;
        return 0;
    }
    return -ENOSPC;
}
static int resize(struct node *n, off_t size) {
    if (size < 0 || size > FILE_BYTES) return -EFBIG;
    if (!S_ISREG(n->st.st_mode)) return -EISDIR;
    if (size > n->st.st_size) {
        char *bytes = realloc(n->bytes, (size_t)size);
        if (!bytes) return -ENOMEM;
        n->bytes = bytes;
        memset(bytes + n->st.st_size, 0, (size_t)(size - n->st.st_size));
    }
    n->st.st_size = size;
    n->st.st_blocks = (size + 511) / 512;
    touch_node(n);
    return 0;
}

static void *ram_init(struct fuse_conn_info *conn
#if FUSE_USE_VERSION != 29
                      , struct fuse_config *config
#endif
) {
    (void)conn;
#if FUSE_USE_VERSION != 29
    (void)config;
#endif
    struct volume *v = calloc(1, sizeof(*v));
    if (!v) return NULL;
    add(v, "/", S_IFDIR | 0755, NULL);
    add(v, "/hello.txt", S_IFREG | 0644, NULL);
    const char text[] = "Hello from LocalNFS!\n";
    if (resize(&v->nodes[1], sizeof(text) - 1) != 0) {
        free(v);
        return NULL;
    }
    memcpy(v->nodes[1].bytes, text, sizeof(text) - 1);
    return v;
}
static void clear_node(struct node *n) {
    for (int i = 0; i < ATTRS; ++i) free(n->attrs[i].bytes);
    free(n->bytes);
    *n = (struct node){0};
}
static void ram_destroy(void *data) {
    struct volume *v = data;
    if (!v) return;
    for (int i = 0; i < SLOTS; i++) clear_node(&v->nodes[i]);
    free(v);
}
static int ram_stat(const char *path, struct stat *st MAYBE_FI) {
    IGNORE_FI;
    struct node *n = find(path);
    if (!n) return -ENOENT;
    *st = n->st;
    return 0;
}
static int ram_statfs(const char *path, struct statvfs *st) {
    (void)path;
    st->f_bsize = st->f_frsize = 4096;
    st->f_files = SLOTS;
    for (int i = 0; i < SLOTS; i++)
        if (!volume()->entries[i].node) st->f_ffree++;
    st->f_favail = st->f_ffree;
    st->f_blocks = SLOTS * (FILE_BYTES / 4096);
    st->f_bavail = st->f_bfree = st->f_ffree * (FILE_BYTES / 4096);
    return 0;
}
static int ram_readdir(const char *path, void *buf, fuse_fill_dir_t fill,
                       off_t off, struct fuse_file_info *fi
#if FUSE_USE_VERSION != 29
                       , enum fuse_readdir_flags flags
#endif
) {
    (void)fi;
#if FUSE_USE_VERSION != 29
    (void)flags;
#endif
    /* Offsets 1 and 2 follow the dot entries. Slot i has cookie i+2,
     * independent of empty slots and names in other directories. */
    if (off < 0 || off > SLOTS + 1) return -EINVAL;
    if ((off == 0 && FILL(".", 1)) || (off <= 1 && FILL("..", 2))) return 0;
    size_t prefix = !strcmp(path, "/") ? 0 : strlen(path);
    for (int i = off <= 2 ? 1 : (int)off - 1; i < SLOTS; i++) {
        const char *p = volume()->entries[i].path;
        if (!strncmp(p, path, prefix) && p[prefix] == '/' &&
            !strchr(p + prefix + 1, '/') && FILL(p + prefix + 1, i + 2)) break;
    }
    return 0;
}
static int ram_open(const char *path, struct fuse_file_info *fi) {
    struct node *n = find(path);
    if (!n) return -ENOENT;
    fi->fh = n->st.st_ino;
    return 0;
}
static int ram_create(const char *path, mode_t mode, struct fuse_file_info *fi) {
    return find(path) ? -EEXIST : add(volume(), path, mode | S_IFREG, fi);
}
static int ram_mkdir(const char *path, mode_t mode) {
    return find(path) ? -EEXIST : add(volume(), path, mode | S_IFDIR, NULL);
}
static int ram_check(const char *path, struct fuse_file_info *fi) {
    struct node *n = find(path);
    return n && fi->fh == n->st.st_ino ? 0 : -EBADF;
}
static int ram_fsync(const char *path, int data_only, struct fuse_file_info *fi) {
    (void)data_only;
    return ram_check(path, fi);
}
static int ram_read(const char *path, char *buf, size_t len, off_t off, struct fuse_file_info *fi) {
    if (ram_check(path, fi)) return -EBADF;
    if (off < 0) return -EINVAL;
    struct node *n = find(path);
    if (off >= n->st.st_size) return 0;
    size_t left = (size_t)(n->st.st_size - off);
    if (len > left) len = left;
    memcpy(buf, n->bytes + off, len);
    return (int)len;
}
static int ram_write(const char *path, const char *buf, size_t len, off_t off, struct fuse_file_info *fi) {
    if (ram_check(path, fi)) return -EBADF;
    if (off < 0 || off > FILE_BYTES || len > (size_t)(FILE_BYTES - off)) return -EFBIG;
    if (!len) return 0;
    struct node *n = find(path);
    off_t end = off + (off_t)len;
    if (end > n->st.st_size) {
        int err = resize(n, end);
        if (err) return err;
    }
    memcpy(n->bytes + off, buf, len);
    touch_node(n);
    return (int)len;
}
static int ram_truncate(const char *path, off_t size MAYBE_FI) {
    IGNORE_FI;
    struct node *n = find(path);
    return n ? resize(n, size) : -ENOENT;
}
static int ram_chmod(const char *path, mode_t mode MAYBE_FI) {
    IGNORE_FI;
    struct node *n = find(path);
    if (!n) return -ENOENT;
    n->st.st_mode = (n->st.st_mode & S_IFMT) | (mode & 07777);
    return 0;
}
static int ram_times(const char *path, const struct timespec times[2] MAYBE_FI) {
    IGNORE_FI;
    struct node *n = find(path);
    if (!n) return -ENOENT;
    n->st.ATIME = times[0];
    n->st.MTIME = times[1];
    return 0;
}
static int descendant(const char *p, const char *base) {
    size_t len = strlen(base);
    return !strncmp(p, base, len) && p[len] == '/';
}
static int ram_remove(const char *path) {
    struct entry *e = entry(volume(), path);
    if (!e || !e->node) return -ENOENT;
    struct node *n = e->node;
    for (int i = 1; i < SLOTS; i++)
        if (descendant(volume()->entries[i].path, path)) return -ENOTEMPTY;
    *e = (struct entry){0};
    if (S_ISDIR(n->st.st_mode) || --n->st.st_nlink == 0) clear_node(n);
    else clock_gettime(CLOCK_REALTIME, &n->st.CTIME);
    return 0;
}
static int ram_link(const char *from, const char *to) {
    struct node *n = find(from);
    if (!n) return -ENOENT;
    if (S_ISDIR(n->st.st_mode)) return -EPERM;
    if (find(to)) return -EEXIST;
    if (strlen(to) >= PATH_BYTES) return -ENAMETOOLONG;
    struct entry *e = entry(volume(), "");
    if (!e) return -ENOSPC;
    e->node = n;
    strcpy(e->path, to);
    ++n->st.st_nlink;
    clock_gettime(CLOCK_REALTIME, &n->st.CTIME);
    return 0;
}
static int ram_symlink(const char *target, const char *path) {
    if (find(path)) return -EEXIST;
    size_t len = strlen(target);
    if (!len) return -EINVAL;
    if (len > FILE_BYTES) return -ENAMETOOLONG;
    char *copy = strdup(target);
    if (!copy) return -ENOMEM;
    int rc = add(volume(), path, S_IFLNK | 0777, NULL);
    if (rc) {
        free(copy);
        return rc;
    }
    struct node *n = find(path);
    n->bytes = copy;
    n->st.st_size = (off_t)len;
    n->st.st_blocks = (blkcnt_t)((len + 511) / 512);
    return 0;
}
static int ram_readlink(const char *path, char *buf, size_t size) {
    struct node *n = find(path);
    if (!n) return -ENOENT;
    if (!S_ISLNK(n->st.st_mode) || !size) return -EINVAL;
    size_t len = (size_t)n->st.st_size;
    if (len >= size) len = size - 1;
    memcpy(buf, n->bytes, len);
    buf[len] = 0;
    return 0;
}
static int ram_rename(const char *from, const char *to
#if FUSE_USE_VERSION != 29
                      , unsigned flags
#endif
) {
#if FUSE_USE_VERSION != 29
    if (flags) return -EINVAL;
#endif
    struct node *src = find(from), *dst = find(to);
    if (!src) return -ENOENT;
    if (src == dst) return 0;
    if (dst && S_ISDIR(src->st.st_mode) != S_ISDIR(dst->st.st_mode)) return -EINVAL;
    for (int i = 1; i < SLOTS; i++) {
        const char *p = volume()->entries[i].path;
        if ((!strcmp(p, from) || descendant(p, from)) &&
            strlen(to) + strlen(p + strlen(from)) >= PATH_BYTES) return -ENAMETOOLONG;
    }
    if (dst) {
        int err = ram_remove(to);
        if (err) return err;
    }
    for (int i = 1; i < SLOTS; i++) {
        char *p = volume()->entries[i].path;
        if (!strcmp(p, from) || descendant(p, from)) {
            const char *tail = p + strlen(from);
            memmove(p + strlen(to), tail, strlen(tail) + 1);
            memcpy(p, to, strlen(to));
        }
    }
    return 0;
}

#ifdef __APPLE__
#define POSITION , uint32_t position
#define CHECK_POSITION if (position) return -EINVAL
#define MISSING_ATTR ENOATTR
#else
#define POSITION
#define CHECK_POSITION ((void)0)
#define MISSING_ATTR ENODATA
#endif

static struct attribute *attribute(struct node *n, const char *name) {
    for (int i = 0; i < ATTRS; ++i)
        if (!strcmp(n->attrs[i].name, name)) return &n->attrs[i];
    return NULL;
}

static int ram_listxattr(const char *path, char *buf, size_t size) {
    struct node *n = find(path);
    if (!n) return -ENOENT;
    size_t used = 0;
    for (int i = 0; i < ATTRS; ++i) {
        const char *name = n->attrs[i].name;
        if (!*name) continue;
        size_t len = strlen(name) + 1;
        if (size) {
            if (used + len > size) return -ERANGE;
            memcpy(buf + used, name, len);
        }
        used += len;
    }
    return (int)used;
}

static int ram_getxattr(const char *path, const char *name, char *buf, size_t size POSITION) {
    CHECK_POSITION;
    struct node *n = find(path);
    if (!n) return -ENOENT;
    struct attribute *a = attribute(n, name);
    if (!a) return -MISSING_ATTR;
    if (size) {
        if (size < a->len) return -ERANGE;
        if (a->len) memcpy(buf, a->bytes, a->len);
    }
    return (int)a->len;
}

static int ram_setxattr(const char *path, const char *name, const char *buf, size_t size,
                        int flags POSITION) {
    CHECK_POSITION;
    struct node *n = find(path);
    if (!n) return -ENOENT;
    if (!*name || flags) return -EINVAL;
    if (strlen(name) >= sizeof(n->attrs[0].name)) return -ENAMETOOLONG;
    if (size > 65536) return -EFBIG;
    struct attribute *a = attribute(n, name);
    if (!a) a = attribute(n, "");
    if (!a) return -ENOSPC;
    char *copy = size ? malloc(size) : NULL;
    if (size && !copy) return -ENOMEM;
    if (size) memcpy(copy, buf, size);
    free(a->bytes);
    a->bytes = copy;
    a->len = size;
    strcpy(a->name, name);
    clock_gettime(CLOCK_REALTIME, &n->st.CTIME);
    return 0;
}

static int ram_removexattr(const char *path, const char *name) {
    struct node *n = find(path);
    if (!n) return -ENOENT;
    struct attribute *a = attribute(n, name);
    if (!a) return -MISSING_ATTR;
    free(a->bytes);
    *a = (struct attribute){0};
    clock_gettime(CLOCK_REALTIME, &n->st.CTIME);
    return 0;
}

static const struct fuse_operations ops = {
    .opendir = ram_open, .fsyncdir = ram_fsync, .releasedir = ram_check,
    .getxattr = ram_getxattr, .setxattr = ram_setxattr,
    .listxattr = ram_listxattr, .removexattr = ram_removexattr,
    .init = ram_init, .destroy = ram_destroy,
    .getattr = ram_stat, .statfs = ram_statfs, .readdir = ram_readdir,
    .open = ram_open, .create = ram_create, .read = ram_read, .write = ram_write,
    .flush = ram_check, .fsync = ram_fsync, .release = ram_check,
    .truncate = ram_truncate, .chmod = ram_chmod, .utimens = ram_times,
    .mkdir = ram_mkdir, .rmdir = ram_remove, .unlink = ram_remove, .rename = ram_rename,
    .link = ram_link, .symlink = ram_symlink, .readlink = ram_readlink,
};

int main(int argc, char **argv) {
    return fuse_main(argc, argv, &ops, NULL);
}
