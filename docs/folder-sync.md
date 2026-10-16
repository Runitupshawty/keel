# Folder sync

Folder sync keeps one local folder in step with another. This first slice only
**previews**: it lists what a one-way copy or mirror from a source folder (SRC) to a
destination folder (DST) would do. Nothing is written, copied or deleted yet; running the
steps comes in a later slice. Two-way sync, archive and on-demand cache are not done.

```sh
keel folder-sync preview <SRC> <DST>            # copy mode
keel folder-sync preview <SRC> <DST> --mirror   # mirror mode
keel --json folder-sync preview <SRC> <DST>     # the preview as one JSON document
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
  neither may be inside the other (compared after resolving links).
- SRC is walked recursively. Links are never followed: a link on either side is skipped
  with the reason `link`.
- A file only in SRC is copied. A folder only in SRC is made, and its files copied.
- A file on both sides with the same size and modification times within 2 seconds (FAT's
  precision) is left alone and counted as the same.
- Otherwise, when the DST file is newer by more than 2 seconds: copy mode keeps it
  (`keep newer`, never overwritten); mirror mode updates it. In every other case the file
  is updated.
- A file on one side and a folder of the same name on the other is skipped with a reason.
- Mirror mode only: everything in DST that SRC lacks is deleted. A folder is listed once;
  its contents go with it. Copy mode never deletes.
- Entries that cannot be read are skipped with the error text.
- Names match by exact bytes. On a disk that ignores case, `A.txt` and `a.txt` show as a
  copy (and in mirror mode a delete).

## Exit codes

| Code | Meaning |
|---|---|
| 0 | The preview was listed. |
| 1 | The preview failed. |
| 2 | Usage error, including folders that cannot be synced (missing, not folders, the same, or nested). |
