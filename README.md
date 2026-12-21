# trdu

True Disk Usage. A disk browser for the Linux terminal with the keys of ncdu, and one more
number for every file and folder: what you get back when you delete it.

[![trdu finds that deleting an 18 GiB backup frees 0 B, then frees 19.3 GiB elsewhere](docs/trdu.gif)](docs/trdu.mp4)

Sample files, and the waits are cut. [With sound, 39 s](docs/trdu.mp4).

On btrfs and XFS, `cp` does not copy the data (coreutils 9.0 and later). Both files point to
the same blocks until one of them changes, so a backup made this way takes no space, and
deleting it gives none back. `du` and ncdu count it in full. On one folder of 2.84 million
items `du` adds up 638.9 GiB, of which at most 309.0 GiB is on the disk.

## Install

You need Linux and Rust 1.88 or newer. In a copy of this repository:

```
cargo install --path .
trdu ~/Downloads
```

`trdu --plain` prints a list and exits, `trdu -r` cannot delete, and `trdu -x` stays on one
filesystem. `trdu --help` has the rest.

## On the screen

The first strip is the whole disk. Its yellow block is the folder you scanned, and the strip
below is that block enlarged. Every folder you open adds a strip. Red is marked for deletion.
Dark blocks hold data that other files share.

The list has two sizes. **On disk** is what an item occupies, **Frees** is what a delete
gives back. When they differ, a line below the list names who else holds the data.

`≥ 3.5 GiB` means at least that much. The folder in the video holds both copies of the
wedding, so 18 GiB more may come back when it goes, unless a snapshot or a file outside the
scan holds the data too. Only root can find that out on btrfs. `≤` means at most.

## Keys

| | |
| --- | --- |
| `↑` `↓` `←` `→` or `h` `j` `k` `l` | move, open, go back |
| `space`, `*` | mark, mark all |
| `d` | delete what is marked, or this one |
| `f` | all files below this folder, by size |
| `/` | filter: `cache`, `*.iso`, `>1G`, `>30d`, `!word` |
| `s` `F` `n` `C` `M` | sort by size, Frees, name, items, modified |
| `i`, `D` | details of an item, where the space of the disk went |
| `r`, `b` | scan again, shell here |
| `?`, `q` | all keys, quit |

Marks, `f`, `/`, `F` and `D` are new. The rest works as in ncdu.

## Deleting

Deleting is switched off for real files in this version. To try it, run `sandbox/play`: it
opens trdu on sample files, in a place where nothing else can be reached. It needs
bubblewrap. The video was made there.

The rules are ncdu's. Only names the scan saw are removed, a symlink goes without what it
points to, and the first error stops everything until you answer. trdu adds a check of its
own: each file and folder must still be the one that was scanned, by device and inode
number, or it stays. Other mounts and btrfs subvolumes are never entered.

`cargo test` runs in the same sandbox. `sandbox/faults` takes the safeguards out of the code
one at a time and fails if the tests do not notice.

## Speed

The same 2.84 million items on btrfs and NVMe, already in the cache, median of five runs:

| | |
| --- | --- |
| `trdu --no-shared` | 0.9 s |
| `ncdu -t 64` | 0.9 s |
| `trdu` | 1.5 s |
| `ncdu` | 6.5 s |
| `du -s` | 7.0 s |

Finding shared data is the difference between the first line and the third. ncdu is 2.9.2,
which scans with one thread unless told otherwise.

## Limits

- Only btrfs and tmpfs have been tried. [docs/filesystems.md](docs/filesystems.md) lists what
  the others report, read from their sources.
- btrfs tells the compressed size of a file only to root, so compressed files count in full
  and carry a `≤`.
- trdu does not use root rights yet, so sizes that need them stay a `≤` or a `≥`.
- Sizes are from the last scan. If files were copied, moved or removed since, **Frees** can be
  too high until you scan the whole folder again.

## Credits

[ncdu](https://dev.yorhel.nl/ncdu) by Yorhel. The keys, the layout of the list and the rules
for deleting come from there.

trdu is under the [MIT license](LICENSE).
