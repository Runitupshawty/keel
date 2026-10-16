# Folder sync

Folder sync keeps one local folder in step with another. `preview` lists what a one-way
copy or mirror from a source folder (SRC) to a destination folder (DST), or a two-way
sync between them, would do, and writes nothing. `run` carries out a copy (new and
changed files go across, nothing is deleted) or, with `--mirror`, a mirror whose deletes
go to the Trash (see [Running](#running)), or, with `--two-way`, a two-way sync that never
deletes (see [Running two-way](#running-two-way)), or, with `--archive`, a copy that then
moves the copied SRC files to the Trash (see [Archive](#archive); the window has it too);
on-demand cache is not done.

```sh
keel folder-sync preview <SRC> <DST>            # copy mode
keel folder-sync preview <SRC> <DST> --mirror   # mirror mode
keel folder-sync preview <SRC> <DST> --two-way  # two-way
keel --json folder-sync preview <SRC> <DST>     # the preview as one JSON document
keel folder-sync run <SRC> <DST>                # copy new and changed files
keel folder-sync run <SRC> <DST> --mirror       # mirror; what SRC lacks goes to the Trash
keel folder-sync run <SRC> <DST> --two-way      # both ways, newer side wins, no deletes
keel folder-sync run <SRC> <DST> --archive      # copy, then SRC files that match go to the Trash
keel folder-sync run <SRC> <DST> --exclude node_modules --exclude '*.tmp'
```

## Output

One line per step, sorted by path relative to both folders, then a summary:

```text
copy        docs/report.pdf (1.2 MB)
update      notes.txt (5 B)
mkdir       photos
delete      old.txt
keep newer  todo.txt
skip        linked: link
2 to copy, 1 to update (1.2 MB to write), 1 to delete, 4 the same
```

The size in the summary is what the copies and updates would write. With `--json` the
output is `{"steps": [...], "copy_bytes": N, "same": N}`; each step has a `step` kind
(`copy`, `update`, `make_folder`, `delete`, `keep_newer`, `skip`) and a `rel` path, plus
`bytes` (copy, update), `folder` (delete) or `why` (skip). Names that are not valid UTF-8
are shown with replacement characters.

## Rules

- Both folders must exist and be local folders. They may not be the same folder, and
  neither may be inside the other (compared after resolving links and, on macOS and
  Linux, by the folders' identity on disk, so a folder reached through a firmlink or bind
  mount is still caught).
- A folder that cannot be read (SRC or DST itself) is an error and the command fails; it
  is never shown as an empty plan.
- SRC is walked recursively. Links are never followed: a link on either side is skipped
  with the reason `link`.
- Special files (FIFOs, sockets, devices) on either side are skipped with the reason
  `not a regular file`; they are never copied, overwritten or deleted.
- A file only in SRC is copied. A folder only in SRC is made, and its files copied.
- A file on both sides with the same size and modification times within 2 seconds (FAT's
  precision) is left alone and counted as the same, unless [`--checksum`](#comparing-contents)
  finds different bytes.
- Otherwise, when the DST file is newer by more than 2 seconds: copy mode keeps it
  (`keep newer`, never overwritten); mirror mode updates it. In every other case the file
  is updated.
- A file on one side and a folder of the same name on the other is skipped with a reason.
- Mirror mode only: everything in DST that SRC lacks is deleted (a run moves it to the
  Trash). A folder is listed once; its contents go with it. Copy mode never deletes.
- Entries inside the folders that cannot be read are skipped with the error text.
- Names match by exact bytes. When DST already has a SRC name in another spelling (a disk
  that ignores case or Unicode normalization, so `Read.txt` and `read.txt` are one file),
  it is skipped with the reason `the destination has this name in another spelling`:
  nothing is copied, and mirror mode never deletes the DST entry. A DST hard link to that
  entry under a name SRC lacks is skipped with the reason `a hard link to an entry listed
  under another spelling`, so it is reported and never deleted.

## Two-way preview

`keel folder-sync preview <SRC> <DST> --two-way` lists what a two-way sync would do. It
cannot be combined with `--mirror`.

- New and changed files go both ways. A file or folder only in SRC is copied to DST
  (`copy`, `mkdir`); one only in DST is copied back to SRC (`copy back`, `mkdir back`).
- When a file is on both sides and differs, the newer side wins: a newer SRC file is
  `update`, a newer DST file is `update back`. There is no `keep newer` step.
- A file whose sizes differ but whose modification times are within 2 seconds was
  changed on both sides; neither side is newer, so it is skipped with the reason
  `changed on both sides`.
- Nothing is deleted, on either side. Without a record of the last sync, a file missing
  on one side cannot be told apart from a new file on the other, so a two-way sync
  copies it back rather than deleting it.
- `--exclude` and the other [rules](#rules) (links, special files, other spellings)
  apply in both directions.

```text
copy        docs/report.pdf (1.2 MB)
update back notes.txt (5 B)
mkdir back  photos
copy back   photos/beach.jpg (2.1 MB)
skip        todo.txt: changed on both sides
1 to copy, 0 to update, 1 to copy back, 1 to update back (3.3 MB to write), 4 the same
```

The size in the summary counts both directions. In JSON the extra step kinds are
`copy_back` and `update_back` (with `bytes`) and `make_folder_back`.

## Excluding names

`--exclude PATTERN` (on `preview` and `run`, repeatable) leaves out every entry whose name
matches, on either side and at any depth: it gets no step at all, a matching folder is not
walked, nothing is copied to or over it, and mirror mode never deletes it from DST even
when SRC lacks it.
A folder only DST has is kept, with its excluded entries, when anything inside it is
excluded: mirror mode deletes only the rest of what is in it.

- A pattern matches a name, not a path: `*` matches any run of characters, `?` one, and
  everything else itself. A pattern with `/` or `\` is a usage error (exit code 2).
- Case is ignored on Windows and macOS, and matters elsewhere. There, accents are ignored
  too (`Résumé*` matches `resume.pdf` and a `Résumé.pdf` stored in either Unicode form), so a
  pattern may leave out more names than it spells, never fewer.
- An empty pattern is ignored.

## Comparing contents

`--checksum` (on `preview` and `run`, any mode) also reads both copies of every file whose
size and modification time match, and treats one whose bytes differ as changed: copy,
mirror and archive update DST from SRC, and two-way skips it as changed on both sides,
since neither side is newer. A file that cannot be opened or read for the check is skipped
with the error, and one that is no longer a regular file is skipped as one. Without it, a file edited in place with its time kept is never synced.

The cost: every matching file is read in full on both sides, so a preview takes about as
long as reading both trees. Cancel stops the preview with an error. The window's
**Sync folders…** has it as the **Compare contents** checkbox.

## Running

`keel folder-sync run <SRC> <DST>` makes a fresh copy-mode preview and runs it. Copy mode
only: it never deletes and never overwrites a DST file that is newer (`keep newer` and
`skip` steps are left alone).

`keel folder-sync run <SRC> <DST> --mirror` makes a fresh mirror-mode preview and runs it:
newer DST files are replaced too, and each `delete` step moves the DST entry to the Trash
(the Recycle Bin on Windows). Nothing is ever deleted for good.

- Steps run in path order, so a folder is made before its files.
- Each file is written to a temporary `.<name>.keel-sync-partial` in the destination
  folder, given the source's modification time, then renamed over the DST file. A
  file that fails leaves no temporary file behind, but Ctrl-C (which kills the run) can
  leave a `.keel-sync-partial` file; the next run into that folder removes it. A very
  long name is shortened in the temporary name to keep it within 255 bytes.
  A preview never lists keel's own `.<name>.keel-sync-partial` files, on either side:
  they are never copied, and mirror mode never deletes them.
- On macOS and Linux an update keeps the mode of the DST file it replaces, and a new
  file gets the source's mode without group and other write (a source with mode 0777,
  as exFAT, FAT and SMB report every file, becomes 0644).
- Just before each file is written it is checked again: the source must still be a
  regular file (links are never followed); for a new file the DST name must still be
  free (a file that appeared since the preview is not overwritten, and is reported as a
  failure); for an update the DST file must still be a regular file, not a link, with
  the size and modification time it had at the preview (a changed file is not
  overwritten, and is reported as a failure). Every folder on the way, on both sides,
  must still be a real folder, not a link swapped in since the preview.
- If a folder cannot be made, nothing inside it is written; each step under it is
  reported as a failure.
- A folder to make whose name is taken by the time it runs (by anything, even a folder,
  such as `A/` just made for SRC's `a/` on a disk that ignores case) fails with
  `something appeared at this name since the preview`, so two SRC folders never merge.
- Mirror deletes run in path order with the other steps. Just before each one, DST's
  entry must still be what the preview saw (a folder, or not a folder) and every folder
  on the way must still be a real folder; an entry that changed or is gone since the
  preview is not removed, and is reported as a failure. A link is moved to the Trash as
  itself; what it points to is never touched. A folder goes to the Trash with whatever it
  holds at that moment.
- A place with no Trash (a network share or removable disk on Windows, for example)
  fails those delete steps; nothing is deleted permanently instead.
- A step that fails is reported and the run goes on with the next one.

```text
mkdir   photos
copied  photos/beach.jpg
updated notes.txt
1 copied, 1 updated (1.2 MB written), 0 failed
```

A mirror run also prints `trashed <path>` for each entry moved to the Trash and, when
there were any, a `moved to Trash: N` line before the totals.

Failures go to standard error with the path and the reason. With `--json` the output is
`{"copied": N, "updated": N, "folders": N, "deleted": N, "bytes": N, "failed": [{"rel":
..., "error": ...}]}`; `deleted` counts the entries moved to the Trash.

## Running two-way

`keel folder-sync run <SRC> <DST> --two-way [--exclude ...]` takes the two-way preview and
carries it out as two copy runs: first SRC to DST (`copy`, `update`, `mkdir`), then DST to
SRC (`copy back`, `update back`, `mkdir back`). No last-sync record is kept or needed.

- Nothing is deleted, on either side. A file missing on one side is copied back from the
  other, not deleted.
- The newer side wins: its file replaces the older one, keeping its modification time.
- A file `changed on both sides` is skipped; both copies are left as they are.
- Each pass has every check of a copy run (see [Running](#running)): a file written or
  changed on either side since the preview is not overwritten, files go through a
  temporary file renamed into place, and a folder swapped for a link is never written
  through.
- The output lists `copied`, `updated`, `mkdir`, `copied back`, `updated back` and
  `mkdir back` lines, then the totals of both passes. A failure in the DST-to-SRC pass
  reads `to SRC: ...`. Exit codes are as for a copy run: 0 ok, 1 when any step failed, 2
  usage. `--two-way` with `--mirror` is a usage error. The library call is
  `folder_sync::apply_two_way`; `apply` and `apply_with` refuse a two-way preview.

## Archive

`keel folder-sync preview|run <SRC> <DST> --archive [--exclude ...]` moves files out of
SRC into DST. The preview lists exactly a copy's steps, then one `to Trash    <path>` line
for each SRC file that will go (after all the copy lines), and the summary ends with
`N source files to the Trash`. With `--json` these are `archive` steps with `rel` and
`bytes`.

- First the copy runs, with every check of a copy run (see [Running](#running)): new and
  changed files go across, a newer DST file is kept, and nothing in DST is deleted.
- Then each SRC file that was copied, updated or already the same goes to the Trash
  (never deleted for good), but only when it is still the regular file the preview saw
  (same size and modification time; otherwise `the source changed since the preview`) and
  DST's copy is a regular file of the same size and a modification time within 2 seconds
  (otherwise `the destination copy does not match`). A file whose copy failed stays.
- A SRC file whose DST file is newer (`keep newer`), a skipped entry, a link and anything
  that is not a regular file stay in SRC. Excluded names are never moved.
- Folders stay in SRC, even when they end up empty.
- The run prints `to Trash <path>` for each file moved and a `moved N source files to the
  Trash` line before the totals; `--json` adds `archived`. `--archive` with `--mirror` or
  `--two-way` is a usage error. The window's **Sync folders…** has it as the Archive
  mode (see [In the window](#in-the-window)). The library call is `folder_sync::apply_archive`; `apply` and `apply_with`
  refuse an archive preview.

## In the window

With two panes open, each on a local folder, run **Sync folders…** from the command
palette (it has no default key). SRC is the active pane's folder and DST the other
pane's; **Swap** turns them round. Pick Copy, Mirror, Two-way or Archive, optionally type names to
exclude (separated by spaces or commas, as `--exclude` takes them), optionally tick
**Compare contents** (the CLI's [`--checksum`](#comparing-contents): slower, as files whose
size and time match are read on both sides), and press
**Preview**. The preview runs in the background (with a Cancel button) and shows the
totals and up to 1,000 steps. **Sync** runs exactly that preview as a job you can cancel
from the jobs list; changing the mode, the folders, the excludes or Compare contents clears the preview
first. A mirror asks "Move N items to the Trash?" before it runs, and an archive asks
"Move N source files to the Trash after they are copied?" (the rules of
[Archive](#archive) apply). When the job ends, a toast gives the counts (with the source
files moved to the Trash, for an archive) and, if any step failed, the first error.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | The preview was listed, or every step of the run was done. |
| 1 | The preview or run failed, or at least one step of the run failed. |
| 2 | Usage error, including folders that cannot be synced (missing, not folders, the same, or nested) and an `--exclude` pattern with a path separator. |
