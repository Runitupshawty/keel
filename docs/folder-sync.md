# Folder sync

Folder sync keeps one local folder in step with another. `preview` lists what a one-way
copy or mirror from a source folder (SRC) to a destination folder (DST) would do, and
writes nothing. `run` carries out a copy: new and changed files go across, nothing is
deleted (see [Running](#running)). Running a mirror, two-way sync, archive and on-demand
cache are not done.

```sh
keel folder-sync preview <SRC> <DST>            # copy mode
keel folder-sync preview <SRC> <DST> --mirror   # mirror mode
keel --json folder-sync preview <SRC> <DST>     # the preview as one JSON document
keel folder-sync run <SRC> <DST>                # copy new and changed files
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
  precision) is left alone and counted as the same.
- Otherwise, when the DST file is newer by more than 2 seconds: copy mode keeps it
  (`keep newer`, never overwritten); mirror mode updates it. In every other case the file
  is updated.
- A file on one side and a folder of the same name on the other is skipped with a reason.
- Mirror mode only: everything in DST that SRC lacks is deleted. A folder is listed once;
  its contents go with it. Copy mode never deletes.
- Entries inside the folders that cannot be read are skipped with the error text.
- Names match by exact bytes. When DST already has a SRC name in another spelling (a disk
  that ignores case or Unicode normalization, so `Read.txt` and `read.txt` are one file),
  it is skipped with the reason `the destination has this name in another spelling`:
  nothing is copied, and mirror mode never deletes the DST entry.

## Running

`keel folder-sync run <SRC> <DST>` makes a fresh copy-mode preview and runs it. Copy mode
only: it never deletes and never overwrites a DST file that is newer (`keep newer` and
`skip` steps are left alone). There is no mirror run yet.

- Steps run in path order, so a folder is made before its files.
- Each file is written to a temporary `.<name>.keel-sync-partial` in the destination
  folder, given the source's modification time, then renamed over the DST file. A
  file that fails leaves no temporary file behind, but Ctrl-C (which kills the run) can
  leave a `.keel-sync-partial` file; the next run into that folder removes it. A very
  long name is shortened in the temporary name to keep it within 255 bytes.
- Just before each file is written it is checked again: the source must still be a
  regular file (links are never followed); for a new file the DST name must still be
  free (a file that appeared since the preview is not overwritten, and is reported as a
  failure); for an update the DST file must still be a regular file, not a link, with
  the size and modification time it had at the preview (a changed file is not
  overwritten, and is reported as a failure). Every folder on the way, on both sides,
  must still be a real folder, not a link swapped in since the preview.
- If a folder cannot be made, nothing inside it is written; each step under it is
  reported as a failure.
- A step that fails is reported and the run goes on with the next one.

```text
mkdir   photos
copied  photos/beach.jpg
updated notes.txt
1 copied, 1 updated (1.2 MB written), 0 failed
```

Failures go to standard error with the path and the reason. With `--json` the output is
`{"copied": N, "updated": N, "folders": N, "bytes": N, "failed": [{"rel": ..., "error":
...}]}`.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | The preview was listed, or every step of the run was done. |
| 1 | The preview or run failed, or at least one step of the run failed. |
| 2 | Usage error, including folders that cannot be synced (missing, not folders, the same, or nested). |
