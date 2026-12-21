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

`trdu --plain` prints a list and exits. `trdu --help` has the other options.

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

Deleting is switched off for real files in this version. `sandbox/play` opens trdu on sample
files, where it is on and nothing else can be reached. It needs bubblewrap.

## Limits

- Only btrfs and tmpfs have been tried. [docs/filesystems.md](docs/filesystems.md) lists what
  other filesystems report.
- Compressed files count in full on btrfs, marked with `≤`.
- Sizes are from the last scan. If files were copied, moved or removed since, **Frees** can be
  too high until you scan the whole folder again.
- Looking for shared data takes time: 1.5 s for 2.84 million items, against 0.9 s for
  `ncdu -t 64` or `trdu --no-shared`.

## Credits

The keys, the layout of the list and the rules for deleting come from
[ncdu](https://dev.yorhel.nl/ncdu) by Yorhel. trdu is under the [MIT license](LICENSE).
