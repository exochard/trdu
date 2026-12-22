# trdu

True Disk Usage: a disk browser for the Linux terminal, with the keys of ncdu.

![trdu started in a terminal, moving through folders](docs/trdu.gif)

On btrfs and XFS, `cp` does not copy the data (coreutils 9.0 and later): both files use the same
blocks until one of them changes. `du` and ncdu count such data once per copy. trdu counts it
once, and shows what deleting an item would free. In the recording, each wedding folder is
18.0 GiB on disk and frees 0 B, because the other one still holds the data.

## Install

Linux, Rust 1.88 or newer. In a copy of this repository:

```
cargo install --path .
trdu ~/Downloads
```

cargo puts it in `~/.cargo/bin`, which has to be in your `PATH`. `trdu --plain` prints a list and
exits. `trdu --help` has the other options.

## Use

The strips at the top lead from the whole disk to the folder you are in: each one is the yellow
block of the strip above, enlarged. Dark blocks are data that other files share.

| | |
| --- | --- |
| `↑` `↓` `←` `→` or `h` `j` `k` `l` | move, open, go back |
| `space`, `d` | mark, delete |
| `f` | all files below this folder, by size |
| `/` | filter: `cache`, `*.iso`, `>1G`, `>30d`, `!word` |
| `D` | where the space of the disk went |
| `r`, `?`, `q` | scan again, all keys, quit |

`≥` and `≤` mean at least and at most. Without root, btrfs does not say whether a snapshot or a
file outside the scan holds the data too.

## Deleting

`d` asks before anything goes. The question names what goes, what that **Frees**, what **Stays**
because another file uses it, what a program still has **Open** and what is **Locked** in a
folder you cannot write to. There is no trash and no undo. `trdu -r` switches deleting off.

- Only what the scan listed goes. Files made since then stay, and so do mounts and btrfs
  subvolumes inside a folder.
- trdu looks at the files again before it asks, and at those that share their data once more
  right before each file is removed. If they are gone by then, the file stays: "now the last
  copy".
- If the other file changes a little after the question, the delete goes on: up to a thousandth
  of the data they share, and nothing for files under 4 MiB. The old version of that part is gone
  then. Otherwise a copy of a virtual machine's disk could never be deleted while it runs.

`sandbox/play` opens trdu on sample files, with nothing else in reach. It needs bubblewrap.

## Limits

- trdu is made on btrfs. Scanning and deleting were also tried on XFS and ext4, in a virtual
  machine. [docs/filesystems.md](docs/filesystems.md) lists what other filesystems report.
- Compressed files count in full on btrfs, marked with `≤`.
- The list shows the sizes of the last scan. If files were copied, moved or removed since,
  **Frees** can be too high there, and it includes what you have no right to delete. The question
  before a delete has the sizes of that moment.
- Looking for shared data takes time: 1.5 s for 2.84 million items, against 0.9 s for
  `ncdu -t 64` or `trdu --no-shared`.

## Credits

The keys, the layout of the list and the rules for deleting come from
[ncdu](https://dev.yorhel.nl/ncdu) by Yorhel. trdu is under the [MIT license](LICENSE).
