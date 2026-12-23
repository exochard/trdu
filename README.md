# trdu

True Disk Usage: a disk browser for the Linux terminal, with the keys of ncdu.

![trdu started in a terminal: a folder opened, two marked, moved to the trash and put back, and the advanced view](docs/trdu.gif)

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

trdu starts in the simple view: what takes space, the largest first, and what deleting it frees.
Where a delete frees less than the size, the row says so, and the thin part of its bar is what
other files share. In a wide window a frame at the right shows what is in the selected
folder. `v` opens the advanced view and goes back again, and the next start has the view you used
last. `--simple` and `--advanced` choose one for that run.

| In both views | |
| --- | --- |
| `↑` `↓` `←` `→` or `h` `j` `k` `l` | move, open, go back |
| `space`, `d` | mark, move to the trash or delete |
| `z`, `T` | undo a move, open the trash |
| `/` | filter: `cache`, `*.iso`, `>1G`, `>30d`, `!word` |
| `r`, `?`, `q` | scan again, all keys, quit |

The advanced view has the columns and keys of ncdu. The strips at its top lead from the whole disk
to the folder you are in: each one is the blue part of the strip above, enlarged.

| In the advanced view | |
| --- | --- |
| `f` | all files below this folder, by size |
| `D` | where the space of the disk went |
| `n` `s` `C` `M` | sort by name, size, items, date |

`≥` and `≤` mean at least and at most. Without root, btrfs does not say whether a snapshot or a
file outside the scan holds the data too.

## Saved scans

```
trdu -o monday.json ~          # save a scan
trdu --since monday.json ~     # what grew since then
trdu -f monday.json            # open it again
```

With `--since` and `-o` on the same file, one command shows what grew since the last time and saves the
scan for the next.

`--since` puts what grew most first, in the list and in every folder you open. The files are in
ncdu's JSON format: `ncdu -f` opens them, and trdu opens what `ncdu -o` wrote. `trdu -o - ~` writes
the JSON to a pipe. A saved scan can be looked at, and nothing in it can be deleted.

## Deleting

`d` asks before anything goes. The question names what goes, what that **Frees**, what **Stays**
because another file uses it, what a program still has **Open** and what is **Locked** in a
folder you cannot write to. The answers are `no`, `trash` and `delete`. `trdu -r` switches all of
this off.

The trash is the one of your file manager. A move there frees nothing until the trash is emptied,
and `z` undoes it. `T` lists what is in the trash: there `z` puts an item back, `d` deletes it and
`e` empties the trash. trdu moves and never copies, so the question says "none" where a disk has
no trash of its own, such as a btrfs subvolume that is not mounted by itself.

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
