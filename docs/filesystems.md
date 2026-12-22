# What each filesystem reports

`st_blocks` is the size a filesystem gives for one file. This is what it counts,
read from the kernel, OpenZFS, bcachefs and ntfs-3g sources on 2026-12-21. trdu
has been tried on btrfs, tmpfs, XFS and ext4.

| Filesystem | Size of one file | Shared data | Better source |
| --- | --- | --- | --- |
| ext4, exFAT, vfat | right | none | |
| XFS | right, preallocation included | counted in every file | FIEMAP; owners through GETFSMAP as root |
| btrfs | before compression | counted in every file | FIEMAP for sharing; tree search as root for compression |
| ZFS | right, without raidz parity; late until the next sync | clones counted in every file | pool totals; `zdb` as root |
| bcachefs | before compression, one replica | counted in every file | accounting ioctl, per file as root |
| F2FS | saved space stays reserved and counted | none | `F2FS_IOC_GET_COMPRESS_BLOCKS` |
| NTFS (`ntfs3`, `ntfs`, ntfs-3g) | right, named streams left out | none | stream lists from Linux 7.4 |
| squashfs | before compression | not visible | size of the image |
| erofs | right when compressed | not visible | size of the image |
| tmpfs | memory and swap | none | |
| SMB, NFS, 9p, virtiofs | whatever the server says | not visible | |

## Traps

- FIEMAP addresses do not always identify data. SMB returns the offset in the
  file, bcachefs lists each replica without its device, and overlayfs passes on
  the addresses of the layer below.
- FIEMAP never gives a compressed length. On btrfs a compressed extent has its
  real start and its uncompressed length, so neighbours seem to overlap.
- btrfs has no way to read compressed sizes without root. `BTRFS_IOC_GET_CSUMS`
  (Linux 7.2) flags compressed ranges and gives no size.
- XFS needs root and the reverse mapping btree for GETFSMAP to name owners.

## Comparing with `df`

| Filesystem | Already left out of the total | Used, but in no file |
| --- | --- | --- |
| ext4 | superblocks, bitmaps, inode tables, journal | quota and orphan files |
| XFS | the log | allocation groups, inode chunks, reserve pool |
| btrfs | nothing | metadata, second copies, snapshots, global reserve |
| ZFS | the rest of the pool | snapshots and parity are outside the dataset's total |
| F2FS | the superblock area | checkpoint and node tables, over-provisioning |

Deleted files that are still open use space on every filesystem. They are listed
under `/proc/*/fd`; without root only the user's own processes can be read.
