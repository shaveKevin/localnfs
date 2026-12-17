//! Exercise the production Rust worker, C bridge and synchronous callbacks.
use localnfs_ntfs::{MountOptions, NtfsVfs};
use localnfs_vfs::{SetAttr, SetTime, Timestamp, Vfs, VfsError, VfsResult, MAX_IO, MAX_XATTR_SIZE};

#[allow(dead_code)]
mod common;
use common::Image;

const KEY: &str = "user.流🍂";
const SEED: u64 = 0x4e54_4653_494f_0001;

#[tokio::test]
async fn seeded_file_and_stream_follow_the_same_byte_model() -> VfsResult<()> {
    for sector in [512, 4096] {
        let image = Image::with_sector(sector);
        let fs = image.mount();
        let root = fs.root_id();
        let name = format!("{}a", "🌱".repeat(127)); // 255 UTF-16 units
        let id = fs.create_file(root, &name, 0o644).await?;
        fs.setxattr(id, KEY, &[]).await?;
        let mut model = Vec::new();
        let mut state = SEED;
        let mut next = || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            (state >> 32) as usize
        };
        for step in 0..128 {
            let offset = match step % 8 {
                0 => 0,
                1 => 511,
                2 => 4095,
                3 => 8193,
                4 => model.len(),
                _ => next() % 16385,
            };
            if step % 5 == 4 {
                fs.setattr(
                    id,
                    SetAttr {
                        size: Some(offset as u64),
                        ..Default::default()
                    },
                )
                .await?;
                fs.truncatexattr(id, KEY, offset as u64).await?;
                model.resize(offset, 0);
            } else {
                let len = [0, 1, 3, 511, 512, 513, 4095, 4096, 4097][next() % 9];
                let bytes: Vec<_> = (0..len).map(|_| next() as u8).collect();
                assert_eq!(fs.write(id, offset as u64, &bytes).await? as usize, len);
                fs.writexattr(id, KEY, offset as u64, &bytes).await?;
                if len > 0 {
                    model.resize(model.len().max(offset + len), 0);
                    model[offset..offset + len].copy_from_slice(&bytes);
                }
            }
            let start = next() % (model.len() + 256);
            let count = next() % 4097;
            let end = (start + count).min(model.len());
            let expected = &model[start.min(end)..end];
            for (bytes, eof) in [
                fs.read(id, start as u64, count as u32).await?,
                fs.readxattr(id, KEY, start as u64, count as u32).await?,
            ] {
                assert_eq!(bytes, expected, "sector {sector}, step {step}");
                assert_eq!(eof, end == model.len(), "sector {sector}, step {step}");
            }
            assert_eq!(fs.getattr(id).await?.size, model.len() as u64);
            assert_eq!(fs.xattr_size(id, KEY).await?, model.len() as u64);
        }
        fs.fsync(id, false).await?;
        fs.unmount().await?;

        let ro = image.ro();
        assert_eq!(ro.lookup(root, &name).await?, id);
        let rows = ro.readdir(root, 0, 1).await?.0;
        assert_eq!((&rows[0].name, rows[0].id), (&name, id));
        assert_eq!(ro.listxattr(id).await?, [KEY]);
        assert_eq!(ro.read(id, 0, u32::MAX).await?.0, model);
        assert_eq!(ro.getxattr(id, KEY).await?, model);
        ro.unmount().await?;
    }
    Ok(())
}

#[tokio::test]
async fn invalid_lengths_and_times_preserve_existing_data() -> VfsResult<()> {
    let image = Image::new();
    let fs = image.mount();
    let root = fs.root_id();
    let id = fs.create_file(root, "keep", 0o644).await?;
    fs.write(id, 0, b"original").await?;
    fs.setxattr(id, KEY, b"stream").await?;
    let oversized = vec![1; MAX_IO + 1];
    assert_eq!(
        fs.write(id, 0, &oversized).await,
        Err(VfsError::InvalidArgument)
    );
    assert_eq!(
        fs.write(id, u64::MAX, b"x").await,
        Err(VfsError::FileTooBig)
    );
    assert_eq!(
        fs.writexattr(id, KEY, u64::MAX, b"x").await,
        Err(VfsError::FileTooBig)
    );
    assert_eq!(
        fs.writexattr(id, KEY, MAX_XATTR_SIZE - 1, b"ab").await,
        Err(VfsError::FileTooBig)
    );
    assert_eq!(
        fs.setxattr(id, "a:b", b"x").await,
        Err(VfsError::InvalidArgument)
    );
    assert_eq!(
        fs.setxattr(id, &"x".repeat(241), b"x").await,
        Err(VfsError::NameTooLong)
    );
    assert_eq!(
        fs.rename(root, "keep", root, "lpt².txt").await,
        Err(VfsError::InvalidArgument)
    );

    // Reference calculation in wider integers at both NTFS epoch limits.
    const EPOCH: i64 = 11_644_473_600;
    let last = i64::MAX / 10_000_000 - EPOCH;
    for secs in [i64::MIN, -EPOCH - 1, -EPOCH, 0, last, last + 1, i64::MAX] {
        for nsecs in [
            0,
            99,
            477_580_799,
            477_580_800,
            999_999_999,
            1_000_000_000,
            u32::MAX,
        ] {
            let time = Timestamp { secs, nsecs };
            let ticks =
                (i128::from(secs) + i128::from(EPOCH)) * 10_000_000 + i128::from(nsecs / 100);
            let valid = nsecs < 1_000_000_000 && (0..=i128::from(i64::MAX)).contains(&ticks);
            let changes = SetAttr {
                size: Some(0),
                mtime: Some(SetTime::Exact(time)),
                ..Default::default()
            };
            assert_eq!(fs.validate_birthtime(time).is_ok(), valid, "{time:?}");
            assert_eq!(fs.validate_setattr(changes).is_ok(), valid, "{time:?}");
            if !valid {
                assert_eq!(
                    fs.setattr(id, changes).await.unwrap_err(),
                    VfsError::InvalidArgument
                );
            }
        }
    }
    fs.unmount().await?;
    let ro = image.ro();
    assert_eq!(ro.lookup(root, "keep").await?, id);
    assert_eq!(ro.read(id, 0, 64).await?.0, b"original");
    assert_eq!(ro.getxattr(id, KEY).await?, b"stream");
    ro.unmount().await
}
