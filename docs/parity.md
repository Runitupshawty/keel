# Feature parity with Spacedrive and Atlas

Date: 2026-10-12. Keel: 0.23.0 plus what is unreleased on `main` (commit `dd06c7f`). The design spec ([section 1](superpowers/specs/2026-10-08-keel-design.md#1-purpose)) names two references for feature parity: Atlas for how the window feels, and Spacedrive for the library across devices. This page lists every feature a user can reach in either app, says whether Keel has it, and ranks what Keel still lacks. The next cycle's plan is [Phase 13](superpowers/plans/2026-10-11-keel-phase13.md); earlier cycles: [Phase 12](superpowers/plans/2026-10-11-keel-phase12.md), [Phase 11](superpowers/plans/2026-10-11-keel-phase11.md), [Phase 10](superpowers/plans/2026-10-11-keel-phase10.md).

## How to read this

**Neither reference is a shipping product today.** Each table row says how far the reference has really got:

- **Atlas** has not been released. The free Windows alpha is planned for 2026-10-23, and until then only preorders are sold. The source is private until beta, and no docs, changelog or download exist. Every Atlas row comes from its two web pages and is a claim that cannot be checked yet.
- **Spacedrive** has two lines:
  - **v1** (0.x, a Tauri app). Its last release, 0.4.3, is still marked Latest on GitHub, and its notes say development is paused.
  - **v2**, a ground-up Rust rewrite. It has two alpha releases (2.0.0-alpha.1 for macOS and Linux, and alpha.2, which added Windows) and nightly builds of the CLI and daemon only. A 2.0 beta is planned for 2026-11-01.
  - Separately, spacedrive.com announces a paid, Mac-first native app under FSL-1.1-ALv2. It shows a mockup and says "demo coming soon".

Status words used in the Spacedrive table:

| Word | Meaning |
| --- | --- |
| v1 | Shipped in a 0.x release (the line is now paused) |
| alpha | In the v2 alpha release notes |
| landed | Marked done on `main` in `PROJECT_STATUS.md`, but not yet in a release |
| in progress | Being built, per `PROJECT_STATUS.md` |
| described | Written in the docs or README in the present tense, with no status given |
| planned | Stated as future |
| mockup | Only in the website's illustration |

Keel column: **Has** (where it is documented), **Part** (what is missing), **Lacks**, or **No (decision)** when the spec rules it out. Source links are listed at the end under short names such as [SD-README].

## Spacedrive

### Views and window

| Feature | Spacedrive | Source | Keel |
| --- | --- | --- | --- |
| Grid, list, columns and media views | v1 | [SD-B23] | **Has**: Details, Grid, Columns, Media ([features.md](features.md), [files.md](files.md#columns-view-and-drop-zone), [library.md](library.md#media-view)) |
| Size view (folders by size, kept per tab) | alpha (alpha.2) | [SD-REL] | **Has** (0.19.0): folder totals in the Size column, sorted by size and added up for a selection in the status bar, and a Sizes view with share bars ([files.md](files.md#folder-sizes-and-the-sizes-view)); not kept per tab |
| Tabs | v1 (0.2) | [SD-B02] | **Has** |
| Dual pane | planned (2023 list) | [SD-B23] | **Has**: two panes, one with Ctrl+Shift+D |
| Quick Preview of images, video, audio and PDF, with pinch to zoom | v1 | [SD-B23], [SD-REL] | **Has**: preview panel (F3), full-window media viewer, and audio with tags, cover, waveform and Play/Pause (0.19.0, needs `ffmpeg`; [features.md](features.md)); Quick Look on Space (0.23.0, [files.md](files.md#quick-look)); pinch zoom in the web client's phone layout |
| Inspector (identity, location, availability, provenance, actions) | described | [SD-DIR] | **Has**: the preview panel's Inspector tab (Ctrl+I) with source, volume, content id, first seen, last hashed, copies, history and tags ([files.md](files.md#inspector)) |
| Overview statistics | v1 (0.4.0) | [SD-REL] | **Has**: library Overview ([library.md](library.md#library)) |
| Drag and drop in and out of the OS | v1 (0.4.3; drag-out not on Linux) | [SD-REL] | **Has**: drag-out on Windows, macOS and Linux on X11 or XWayland, not from a native Wayland window ([files.md](files.md#dragging-files-to-other-apps)) |
| Keybinds (duplicate tab, zoom, sidebar toggle) | v1 | [SD-REL] | **Has** (0.23.0): every command's keys configurable per profile in Settings → Keyboard (record, remove, reset, conflicts, import and export), command palette ([files.md](files.md#changing-the-keys)) |
| 11+ interface languages | v1 (0.2) | [SD-B02] | **Part** (unreleased): English and Spanish (Settings → General → Language) for the panes' chrome, sidebar, status bar, context menu, command palette, Settings → General, Settings → Appearance, Settings → Search index, Settings → Devices, Settings → Icons, Settings → Keyboard, the Compress (NTFS) dialog, the Convert image dialog, the Convert video or audio dialog and the Split PDF, Rotate pages, Remove pages, Extract pages, Number pages and Stamp text dialogs, the Merge PDFs dialog, the Folder color, Folder icon and File icon menus, the crash report dialog, the update banner, the terminal pane's header, the Get Info windows, the Trash view, the Index journal window and the remote connections (Settings → Remotes, the host editor, the host-key prompt, the remote tab banner, the connection toasts and the FTP clear-text warning), Settings → Cloud and the cloud account dialogs (the account wizard, the Remove and Copy link questions, cloud delete confirmations and storage quotas), the folder operation dialogs (Merge into…, Flatten, Organize by…, Attributes…, Create link…, Remove empty folders, Set folder dates) and the search backend indicator with Settings → General's index rows (Index all drives, the index service) the Disk Usage window including its analysis tabs, the window's action messages (copy paths, open, view lock, trash, paste, file tool selection errors, zips and archives), the jobs panel's rows, the job titles and result notes in the Jobs panel, the Mount folder dialog with the mount confirmation and toasts, the Bulk rename result toast, the library's messages and confirmations with the copies badges and the Restore library offer and toasts, the Finder-style toolbar's toasts, the View options panel (columns, Group by and its headings, relative dates) and the device pairing window, share-folder dialog and device toasts, the preview panel, the Sizes view and its chart picker, the Delete permanently dialog, the global hotkey rows and the color themes in Settings → General, the plan preview lines, the update-check question, the Explorer menu settings, the Go to Folder and Jump to folder / Find a file popups, the Quick Search window, the Manage omissions window, the hard-link dedup dialog and the icon theme install messages, the gallery view controls, the tags popup and collection menu, the chart's empty-state texts, the library search chips' hints, the details view's expand/collapse and password note, the More options errors and the eject and library toasts, and the progress lines and errors of the PDF jobs (merge, split, pages as images, text, insert, images to PDF, rotate, remove, extract, number and stamp pages) and of the Convert video or audio, Join and Convert image jobs, and the copy and move planning messages, the library job rows with their failure and add-source toasts, and the Windows system cleanup results, the component store analysis summary and the Delete permanently and hard-link dedup job titles and results, the remote download and video download progress, the WSL delete question, the Compress (NTFS) results, the Open with and could-not-save toasts, the custom search filter checks and the Everything-not-running message, and the Replace with hard links and Delete permanently job errors, every keyboard command name with Settings → Keyboard's reserved-key reasons, the Windows tray menu and the drag-out error; the rest is English ([files.md](files.md#interface-language)) |
| Places, pinned folders, Spaces (custom sidebar layouts) | alpha (Spaces); described (Places) | [SD-REL], [SD-DIR] | **Has** (0.23.0): a user-arranged Favorites section (drag folders in or **Add to Sidebar** from a folder's context menu, drag to reorder, remove), kept per profile, beside library saved views; no Spaces ([files.md](files.md#sidebar)) |
| Collections or albums | alpha (Collections); 2023 announcement (albums) | [SD-REL], [SD-B23] | **Has** (unreleased): hand-ordered collections across sources, reordered by dragging, with tags and saved views ([library.md](library.md#library)); not synced between devices |
| Mobile explorer | alpha (alpha.2); v1 mobile alpha | [SD-REL] | **Part**: the installable web app (PWA) with a phone layout ([devices.md](devices.md#phones)); no native app |

### Search and understanding

| Feature | Spacedrive | Source | Keel |
| --- | --- | --- | --- |
| Search across every source, offline ones too | described | [SD-README] | **Has**: library search ([library.md](library.md#library)) |
| Filter UI with date range and kind | v1 (0.4.3) | [SD-REL] | **Has**: filter chips (Kind, Type, Tag, Source, Size, Modified, Favorites, Contents) that edit the query syntax (`ext:`, `dm:`, `size:`, `kind:`, `tag:`), in the window and the web client ([library.md](library.md#searching)) |
| Text inside documents, OCR | alpha (alpha.1 notes claim OCR); sidecars doc says only thumbnails exist | [SD-REL], [SD-SIDECARS] | **Has** for the text inside documents (text, PDF, Office, OpenDocument; [library.md](library.md#searching)); **Lacks** OCR of images and scans |
| On-device AI image labels | v1 (0.2, YOLO model) | [SD-B02] | **Lacks** |
| File System Intelligence (folder summaries, user context) | planned ("flagship direction") | [SD-DIR] | **Lacks** (not planned) |
| Transcripts, faces, embeddings | planned | [SD-SIDECARS], [SD-B23] | **Lacks** |
| Capture time and place in search | in progress | [SD-STATUS] | **Has**: `taken:`, `camera:`, `has:gps`, `w:`, `duration:` |
| Index of email, people, places | planned ("later") | [SD-WEB] | **Lacks** |

### Tags and organization

| Feature | Spacedrive | Source | Keel |
| --- | --- | --- | --- |
| Nested, colored tags that follow the content to every copy | described; v1 tags | [SD-TAGS], [SD-B23] | **Has** ([library.md](library.md#library)) |
| Tag assign mode (number keys) | v1 (0.4.0) | [SD-REL] | **Has**: Ctrl+Shift+A, then 1–9 (Shift: 10–18) toggle tags on the selection ([library.md](library.md#library)) |
| Favorites, recents | mockup; described | [SD-WEB] | **Has** |
| Saved views | described | [SD-LIB] | **Has** |

### Library, index and protection

| Feature | Spacedrive | Source | Keel |
| --- | --- | --- | --- |
| Sources: folder, drive, NAS, other node, cloud bucket | described | [SD-README] | **Has**: local, SFTP, cloud, `node://` ([library.md](library.md#library)) |
| Source adapters (Gmail, Obsidian, GitHub) | mockup | [SD-WEB] | **Part**: Obsidian note tags import (`keel tag import-obsidian`, [library.md](library.md#library)); no Gmail or GitHub |
| Live index kept current by watchers | described | [SD-README] | **Has**: local sources watched live; remote and cloud polled or change feeds |
| Stable identity across moves, BLAKE3 content ids, duplicates confirmed by full hash | described | [SD-README] | **Has** |
| Portable source store, kept on the source itself if wanted ("provider exit") | described | [SD-README], [SD-DIR] | **Part**: one store per source that can move between libraries; always under the data folder, never on the source |
| Point-in-time freezes, browsing an old state | described | [SD-README] | **Has** (unreleased): Freeze now, then browse a dated freeze read-only ([library.md](library.md#freezes)); the index only, not the files' bytes |
| Multiple libraries | described | [SD-LIB] | **Has** |
| Library backup and restore | landed (2026-10-07) | [SD-STATUS], [SD-LIB] | **Has**: a `.keelbackup` file, restored as a new library ([library.md](library.md#backup-and-restore)) |
| Locked or unmounted volumes, drive inventory | landed | [SD-STATUS], [SD-README] | **Has**: drive inventory with Archived, Lost, Retired ([library.md](library.md#protection)) |
| Redundancy by failure domain, backup state, integrity checks | described | [SD-README] | **Has** ([library.md](library.md#protection)) |
| "Last copy" warnings; validate, then preview, then execute | described | [SD-README] | **Has** |

### Operations and jobs

| Feature | Spacedrive | Source | Keel |
| --- | --- | --- | --- |
| Copy, move, delete, rename with previews | described | [SD-OPS] | **Has** |
| Batch rename | described (`files.rename_batch`) | [SD-OPS] | **Has**: Ctrl+F2 with a live preview |
| Undo | described (`files.undo`) | [SD-OPS] | **Has**: Ctrl+Z undoes the last 20 renames, moves, copies, new items, deletes to the Recycle Bin or Trash and folder operations ([getting-started.md](getting-started.md#copy-move-and-delete)); permanent deletes and remote changes are not undoable, and there is no redo |
| Folder merge, organize, flatten | described; merge landed | [SD-OPS], [SD-STATUS] | **Has**: previewed plans with undo ([files.md](files.md#folder-operations)) |
| Create and extract archives | described | [SD-OPS] | **Has**, plus archives open as folders ([files.md](files.md#archives)) |
| Set attributes, create links | described | [SD-OPS] | **Has**: hidden, read-only, Unix mode; symbolic links, junctions, hard links ([files.md](files.md#folder-operations)) |
| Trash list and empty | described | [SD-OPS] | **Has** ([files.md](files.md#recycle-bin-and-trash)) |
| Durable jobs: progress, cancel, restart recovery, logs | described; ETA in v1 (0.4.0), live copy speed in alpha.2 | [SD-README], [SD-REL] | **Has**: resume after restart ([library.md](library.md#library)); time left is not documented |
| File sync relationships: copy, mirror, two-way, archive, on-demand cache | described (no status) | [SD-SYNC] | **Part**: `keel folder-sync preview` lists what a one-way copy or mirror would do between two local folders, and `keel folder-sync run` carries out a one-way copy (new and changed files, no deletes) or, with `--mirror`, a mirror whose deletes go to the Trash, never deleted for good; `--exclude` name patterns leave entries out on both sides; `--checksum` (the window's Compare contents option) compares the contents of files whose size and time match; and `keel folder-sync preview --two-way` lists and `run --two-way` carries out a two-way sync (newer side wins both ways, a change on both sides is skipped, no deletes); `--archive` previews and runs a copy that then moves the copied source files to the Trash, and the window's Sync folders… has it as the Archive mode ([folder-sync.md](folder-sync.md)); no on-demand cache |

### Devices and sharing

| Feature | Spacedrive | Source | Keel |
| --- | --- | --- | --- |
| Pairing by short code, local discovery, relay fallback (iroh) | alpha | [SD-REL], [SD-DEV] | **Has**, plus a QR code ([devices.md](devices.md#devices-and-spacedrop)) |
| Proxy pairing (pair through an already paired device) | alpha (alpha.2) | [SD-REL] | **Lacks** |
| Browse and operate another device's granted sources; revocable shares | described | [SD-README] | **Has**: `node://`, read or read-write grants |
| Spacedrop | v1 (0.2) | [SD-B02] | **Has**: resumable and verified |
| Library sync between devices (index replication, library join) | alpha; landed in part | [SD-REL], [SD-STATUS] | **Part**: tags, favorites, folder colors and icons, and collections sync; another device's files are reached as `node://` sources, not by copying its index |
| Device status (LAN, relay, offline) with storage | mockup | [SD-WEB] | **Has** |
| Mounts on macOS, Windows and Linux, with range reads | described | [SD-README] | **Part**: the Linux release has them; on Windows and macOS you build them from source ([daemon.md](daemon.md#mounts)) |

### Cloud

| Feature | Spacedrive | Source | Keel |
| --- | --- | --- | --- |
| S3, Google Drive, Dropbox as sources | alpha | [SD-REL] | **Has**, plus WebDAV ([README](../README.md#cloud-accounts-bring-your-own-client-id)) |
| OneDrive | alpha | [SD-REL] | **No (decision)**: the spec says never OneDrive |
| "12+ services" through OpenDAL | alpha | [SD-REL] | **Part** (unreleased): S3 (including Backblaze B2 and Google Cloud Storage via HMAC), Drive, Dropbox, WebDAV, Azure Blob and SFTP; fewer than 12 backends |
| Optional encrypted cloud backup, a paid cloud service | planned; 2023 announcement | [SD-DIR], [SD-B23] | **No (decision)**: no accounts or hosted service |
| Cloud jobs (OCR, transcription) with spending limits | planned | [SD-DIR] | **Lacks** |

### Media

| Feature | Spacedrive | Source | Keel |
| --- | --- | --- | --- |
| Thumbnail sidecars | landed | [SD-SIDECARS] | **Has** |
| Video thumbstrips and proxies | not built ("thumbnails are the only sidecar so far") | [SD-SIDECARS] | **Has**: 20-frame strips with hover scrubbing |
| EXIF enrichment | in progress | [SD-STATUS] | **Has** |
| 129,000 photos at 60 fps | claimed for the paid app | [SD-WEB] | **Has**: measured on 129,000 tiles ([performance.md](performance.md)) |

### API, clients and platforms

| Feature | Spacedrive | Source | Keel |
| --- | --- | --- | --- |
| CLI and daemon | nightly | [SD-REL], [SD-CLI] | **Has**: `keel`, `keel-daemon` ([daemon.md](daemon.md)) |
| Call any registered operation by name (`sd op`) | described | [SD-CLI] | **Has**: `keel op <name> --params <json>`, preview first, `--execute` to apply ([api.md](api.md#keel-op-any-operation-by-name)) |
| MCP server | in progress (PR open) | [SD-STATUS] | **Has**, preview first |
| Agent skill | landed | [SD-STATUS] | **Has**: [agent-skill.md](agent-skill.md), installable from `skills/keel` |
| Generated TypeScript and Swift clients | described | [SD-README] | **Has** (unreleased): generated TypeScript and Swift types and JSON-RPC methods with registry drift tests ([TypeScript](api.md#generated-typescript-client), [Swift](api.md#generated-swift-client)); also a C SDK, `keel-sdk` ([api.md](api.md#sdk-c-abi-keel-sdk)) |
| Self-update and a nightly channel | nightly | [SD-REL] | **Part**: opt-in update check and Windows self-install; no nightly channel |
| Headless server with a web interface; Docker | described; v1 Docker | [SD-README], [SD-B23] | **Has**: `keel-daemon --web`; non-root Docker build recipe ([daemon.md](daemon.md#docker)); no published registry image |
| Extensions (WASM, SDK) | in progress | [SD-STATUS] | **Lacks** (spec 2.10 Extensions) |
| macOS, Windows, Linux desktop builds | v1 all three; v2 nightlies for macOS arm64 and Linux x64 only | [SD-README], [SD-REL] | **Has**: all three in every release |
| No telemetry, no account | v2 described; v1 had an opt-out | [SD-README], [SD-REL] | **Has**: never had any |

## Atlas

Every row is a claim from [AT] unless marked [AT-W11]. Nothing could be run.

| Feature | Atlas claim | Source | Keel |
| --- | --- | --- | --- |
| Fuzzy finder for files and folders | "Fast Fuzzy Finder" | [AT], [AT-W11] | **Has**: Ctrl+P over folders, the current folder's files and the library's files ([files.md](files.md#finding-folders-and-files-ctrlp)) |
| Miller columns | yes | [AT] | **Has**: Columns view ([files.md](files.md#columns-view-and-drop-zone)) |
| Tabs and split panes | "flexible tabbed and split-pane" | [AT] | **Has**: two panes with tabs; no tiling beyond two |
| Drop zone | yes | [AT] | **Has** ([files.md](files.md#columns-view-and-drop-zone)) |
| Drag and drop | yes | [AT] | **Has** (Atlas is Windows-only, where Keel's drag-out works) |
| Cloud integration | yes | [AT] | **Has** |
| Custom folder and file icons | "change folder and file icons" | [AT] | **Has** (unreleased, [files.md](files.md#folder-colors-and-icons)): a color and an emoji or icon-theme icon per folder, and an emoji or icon-theme icon per file, in a library source |
| Filter by typing | yes | [AT] | **Has** |
| Multiple profiles and sessions | yes | [AT] | **Has** (unreleased): profiles, each with a restored session and named sessions ([files.md](files.md#profiles)) |
| Rich color themes | yes | [AT] | **Has**: six built-in themes, your own TOML files and VS Code color themes from the Marketplace ([files.md](files.md#color-themes)) |
| Smooth animations | yes | [AT] | **Has**, with Reduce motion |
| Searchable context menus | yes | [AT] | **Has**: every context action is in the searchable command palette, and on Windows the native shell menu (0.19.0), whose commands the palette also searches as `Shell: …` ([files.md](files.md#windows-shell-menu)) |
| Cloud drives: SFTP | yes | [AT] | **Has** ([remotes.md](remotes.md)) |
| Cloud drives: FTP | yes | [AT] | **Has**: FTP and FTPS remotes ([remotes.md](remotes.md#ftp-and-ftps)) |
| Cloud drives: Google Drive | yes | [AT] | **Has** |
| Cloud drives: OneDrive | yes | [AT] | **No (decision)** |
| Cloud drives "without syncing everything" | yes | [AT] | **Has** inside Keel; as an OS drive only in the Linux release |
| Document preview: PDF, CSV, Word, PowerPoint | yes | [AT] | **Has**, plus xlsx, OpenDocument and code |
| File tools: convert, compress and edit PDFs, videos and images | yes | [AT] | **Part** (unreleased): image conversion to PNG/JPEG/WebP/TIFF/BMP/ICO/AVIF/GIF (ICO up to 256×256, GIF one frame), resizing, turning and flipping, from the context menu (Convert image…) and the command line (`keel image convert`, [files.md](files.md#file-tools)); video and audio conversion to MP4/M4A/MP3/Opus/FLAC, and to MKV with the streams kept (no re-encoding), via ffmpeg with an optional trim, and an optional smaller size, a 90° or 180° turn, a centred crop to a square, 4:3, 3:2 or 16:9 shape (also for WebM, GIF and the PNG frame) and leaving out the sound for MP4, a half, 1.5× or double speed for every format that re-encodes (`--speed`), and one frame of a video saved as a PNG image, and videos or audio files joined into one from the context menu (Join into one file) and the command line (`keel video join`); archive compression; PDF merge from the context menu (Merge PDFs…) and the command line, PDF split from the context menu (Split PDF…) and the command line (`keel pdf`, [files.md](files.md#pdf-merge-and-split)), PDF page rotation, page removal, page extraction, page numbering, text stamped on pages and page insertion from another PDF from the context menu (Rotate pages…, Remove pages…, Extract pages…, Number pages…, Stamp text…, Insert pages…) and the command line (`keel pdf rotate`, `keel pdf remove-pages`, `keel pdf extract`, `keel pdf number`, `keel pdf stamp`, `keel pdf insert`), PDF pages saved as PNG images from the context menu (Save pages as images…) and the command line (`keel pdf images`), a PDF made from images from the context menu (Make PDF from images…) and the command line (`keel pdf from-images`), the text of a PDF's pages saved as a .txt file from the context menu (Save text as .txt…) and the command line (`keel pdf text`); no other PDF editing (no compression, conversion to other formats or text editing) |
| Icon theme manager (VS Code themes) | yes | [AT] | **Has** ([files.md](files.md#icon-themes)) |
| Media playback and galleries | yes | [AT] | **Has**: media view and viewer with playback |
| A 5,000-file folder opens in 100 ms | benchmark claim | [AT] | **Has**: 100,000 files in 0.24 s warm ([performance.md](performance.md)) |
| 128 MiB copy in 39 ms (CopyFile2) | benchmark claim | [AT] | **Part**: copies use CopyFileExW; not measured |
| Small files: 2,000 x 4 KiB in 525 ms with 4 workers (3,800 files/s) | benchmark claim | [AT] | **Has**: a pool of up to eight workers copies 2,000 x 4 KiB in 0.62-0.74 s (2,700-3,250 files/s) and 3,000 one-byte files in 0.87-1.02 s; through a library plan 2.9 s ([performance.md](performance.md)) |
| Startup in 300 ms | claim | [AT] | **Part**: first frame in 0.62 s in the test harness; not compared like for like |
| Local-first, no telemetry | yes | [AT] | **Has** |
| Keyboard-friendly workflow | yes | [AT-W11] | **Has**, including screen readers ([README](../README.md#accessibility)) |
| Platforms | Windows 10/11; Linux in development; macOS on the roadmap | [AT] | **Has**: Windows, macOS and Linux |
| Price and license | free alpha; paid licenses from $9.79; open source at beta | [AT] | Free, MIT or Apache-2.0, open source now |

## What Keel has that neither reference offers

- An embedded terminal that follows the pane, with PowerShell, cmd and WSL shells; WSL distributions' files in the sidebar, and `keel` inside WSL opening the Windows window.
- Archives as folders: zip, 7z, tar and RAR, nested too, and zips editable in place.
- Everything, Spotlight and `locate` as search backends, plus its own NTFS index.
- Browsing and restoring the Recycle Bin or Trash.
- `~/.ssh/config` with jump hosts, WebDAV, cloud quotas and Copy link.
- Share → Keel from a phone's share sheet into Spacedrop.
- Accessibility: screen readers through AccessKit, contrast tested against WCAG.
- Privacy-scrubbed crash reports that never leave the machine, and an opt-in update check.
- A fuzz target for every parser of outside bytes.
- Shipped today on three platforms. Atlas has no release, and Spacedrive's current line has alphas, plus nightlies of the CLI and daemon only.

## voidtools Everything and WinDirStat

Added 2026-10-12 at the owner's request: every feature of voidtools Everything (1.4.1 and the 1.5 alpha) and WinDirStat (up to 2.9.3) is planned. The full checklist, verified against each project's own pages, and Keel's state for every item with file and line, are in [the audit](superpowers/plans/2026-10-12-everything-windirstat-audit.md). In short, at 0.23.0 (rows 29 to 32 of the ranked gaps):

| Area | Keel today | Plan |
| --- | --- | --- |
| Everything: index | **Has** (0.23.0): the NTFS file table read directly (**Index all drives**, or the Keel index service without an administrator prompt) with sizes, dates, attributes and folder totals kept current from the USN journal; FAT, exFAT, ReFS, removable and network drives and added folders walked; an index journal ([files.md](files.md#search-without-everything)) | [Phase 15](superpowers/plans/2026-10-12-keel-phase15.md) Task 70: full-metadata index, folder sizes, fast sort, ReFS/FAT/exFAT/network/folder indexes, an index service |
| Everything: search language | **Part**: the `keel-query` crate reads the whole language (every operator, the modifiers, constants, macros and the functions over names, paths, sizes, dates, attributes, trees and duplicates, file content, `line-count:` / `word-count:`, `file-signature:`, `crc32:` and the image functions `width:`, `height:`, `dimensions:`, `orientation:`, `bit-depth:` and `aspect-ratio:` and the MP3 and FLAC tag functions `artist:`, `album-artist:`, `album:`, `title:`, `genre:`, `comment:`, `track:` and `year:` read from disk; [search.md](search.md)), and file list tabs and the Keel index (the fallback searcher) evaluate it; the library search evaluates it for queries that use its operators or functions (plain library queries keep the library's syntax); Spotlight and locate evaluate it over a walk of the folder in scope, or over their own hits for the query's longest plain name word; the other backends (the NTFS index, folder indexes, ETP) still use their own simpler parsers | Phase 15 Tasks 71 to 74: one parser with every operator, all 49 modifiers and every search function, constants, macros, the journal |
| Everything: search window | **Has** (0.23.0): the five search toggles with Everything's keys, search as you type, highlighted matches, Load more (no 500 cap), filters, bookmarks, search history, result omissions, configurable keys, a Quick Search window, a notification-area icon and Always on top; no localization | [Phase 16](superpowers/plans/2026-10-12-keel-phase16.md) Task 76: toggles, no cap, column chooser, filters, bookmarks, history, omissions, configurable keys, Quick Search window, tray, localization |
| Everything: file lists | **Part**: open EFU, TXT, CSV, TSV, M3U as a searchable tab; export results as EFU, CSV, TSV, TXT, M3U, M3U8, JSON; `keel filelist create` and `export` ([File lists](files.md#file-lists)). A first File List Editor step (remove rows, save the list back); adding files; importing another list (merged by path, columns matched by name); removing rows whose files are gone; removing duplicate rows; updating sizes, dates and attributes from disk; `filelist:` (a whole-name list); removing, renaming, adding and reordering columns; setting a column's value for the selected rows; no editing of a single cell in place, file lists in the index, `filelist-filename:`/`filelist-full-path:` or `.metadata.efu` | Phase 16 Task 77 |
| Everything: HTTP and ETP servers, network indexes | **Part**: `keel-daemon --web` answers Everything's HTTP search over all files; `keel-daemon --etp` is an ETP/FTP server for Everything clients, and `keel search --etp` searches one; network indexes: a device answers paired devices' searches over its library's granted sources (`[devices] search`, `devices.search`); searching in a paired device's folder in the window asks that device; Settings → Devices has the per-device search switch | Phase 16 Task 78 |
| Everything: `es.exe`, command line, SDK, URL protocol | **Has** (0.23.0): `keel es` with `es.exe`'s switches, `keel:` links (`--register-url-protocol` on Windows) and `keel-sdk`, a C library with the call shape of Everything's SDK ([api.md](api.md#sdk-c-abi-keel-sdk)) | Phase 16 Task 79 |
| WinDirStat: scanning | **Part**: the scan engine (`keel du --scan`): several roots and all local drives in parallel, size on disk, hard links once, links followed only on request, filters, free and unknown space, scan files; phones and cameras on Windows (WPD, read-only); the Disk Usage window (files.md), with refresh of the selected item (rescans one folder or file and updates the totals above it); no MFT path, no file watcher, no MTP elsewhere than Windows | [Phase 17](superpowers/plans/2026-10-12-keel-phase17.md) Tasks 81 and 82 |
| WinDirStat: tree, file types, treemap, sunburst, flame graph | **Part**: the Disk Usage window has the tree (every column, subtree bars, logical or on-disk sizes) and the file types list, selection-linked; the treemap, sunburst and flame graph of the whole scan above them | Phase 17 Task 83 |
| WinDirStat: largest files, duplicates, search, storage analytics, permissions | **Part**: the five tabs over a scan ([files.md](files.md#disk-usage-analysis-tabs)): largest files, duplicates (BLAKE3 / xxHash3 / SHA-256, sparse hashing, keep one or hard-link through the plan preview, CSV/JSON), search with owners and totals, storage tiers by age with costs, permissions with CSV | Phase 17 Task 84 |
| WinDirStat: cleanups, compression, recovery | **Has** (0.23.0): Delete permanently, Replace with hard links, Windows system cleanups, your own Cleanups, Compress (NTFS), Remove empty folders, folder dates, an Explorer menu, and `keel recover` for deleted files on NTFS, exFAT and FAT ([files.md](files.md#delete-permanently-hard-links-and-system-cleanups)) | Phase 17 Task 85 |
| WinDirStat: export and command line | **Part**: `keel du` exports the tree, file types and largest files as CSV (BOM option) or JSON, writes an HTML report (with a mail draft), loads JSON scans back, takes every scan filter and link option as a flag, exits with codes for unattended runs; API `du.scan`, `du.result`, `du.export` (MCP tools); exports the duplicate files and permissions (CSV or JSON), also through `du.export`; Settings → Disk usage holds the window's options and its scan options (hard links once, follow symbolic links, junctions, mount points, leave links out, scan at low priority) and scan filters (names to leave out, smallest file size, hidden items, system items on Windows, folders to leave out, a path pattern, files older or newer than N days); an invalid filter stops the window's scans with its error | Phase 17 Task 86 |

The owner also asked for a macOS Finder-style interface: [Phase 14](superpowers/plans/2026-10-12-keel-phase14.md), planned first so the surfaces of Phases 15 to 17 are built in it.

Two rows above were found out of date by the audit and are now corrected: the Windows shell menu exists since 0.19.0 (Atlas table, "Searchable context menus"), and keyboard shortcuts are configurable since 0.23.0 (Spacedrive table, "Keybinds").

## Ranked gaps

The ranking weighs three things: the requirements in spec section 1 (**R**), daily-driver value, the spec's measure of success being a week without Explorer (**D**), and friends installing and using Keel (**F**). Effort is S, M or L.

| # | Gap | Reference | Why | Effort |
| --- | --- | --- | --- | --- |
| 1 | Native Windows shell context menu (installed handlers, Send to, Open with), searchable (**done**, 0.19.0: [files.md](files.md#windows-shell-menu)) | Atlas; README roadmap | D: the main thing still sending a user back to Explorer | M |
| 2 | Undo for file operations (Ctrl+Z) (**done**, 0.19.0: [Copy, move and delete](getting-started.md#copy-move-and-delete)) | Spacedrive `files.undo` | D: open since the 0.1.0 known gaps | M |
| 3 | Previews of HEIC and AVIF photos, camera RAW, audio and fonts (**done**, 0.19.0: [features.md](features.md); not CR3, RAF or woff) | Spacedrive Quick Preview; spec 2.3 | R: previews; iPhone photos are HEIC | M |
| 4 | Folder sizes and a Sizes view (**done**, 0.19.0: [files.md](files.md#folder-sizes-and-the-sizes-view)) | Spacedrive Size view | D: there was no way to see what fills a disk | M |
| 5 | Color themes beyond dark and light (built-ins plus VS Code color themes) (**done**, 0.19.0: [files.md](files.md#color-themes)) | Atlas | R: section 1 asks for color themes | S-M |
| 6 | FTP and FTPS remotes (**done**, Phase 11: [remotes.md](remotes.md#ftp-and-ftps); browsing and copies, not mounts) | Atlas | R: section 1 asks for "cloud and FTP mounts" | S |
| 7 | Faster copying of many small files (a parallel queue) | Atlas | **Done**: about 3,000 files/s, was 860, against a claimed 3,800 | S-M |
| 8 | **Done** (not yet checked on a machine with WSL, see [Checking](wsl.md#checking)): WSL: distributions' files in the sidebar; `keel` from inside WSL opens the window ([wsl.md](wsl.md)) | spec section 1 | R: CLI and WSL | S |
| 9 | Mounts in the Windows and macOS release builds | Spacedrive | R: cloud as folders for every program. Needs the owner (licensing, see the plan) | M |
| 10 | Signed builds and package channels (winget, Scoop, Homebrew, Flatpak or AppImage) | both are commercial | F. Needs the owner (certificates, account submissions) | M |
| 11 | Text inside documents in library search (OCR later) (**done**: [library.md](library.md#searching); text, PDF, Office and OpenDocument files; no OCR) | Spacedrive; spec 2.10 Search | D | M-L |
| 12 | Fuzzy finder over files, not only folders (**done**: Ctrl+P finds files, [files.md](files.md#finding-folders-and-files-ctrlp)) | Atlas | D | S |
| 13 | Folder sync or mirror between sources | Spacedrive File Sync | R: the owner's other machines | L |
| 14 | Library backup and restore | Spacedrive | D: a library that was hashed and tagged is worth keeping. **Done** ([library.md](library.md#backup-and-restore)) | S |
| 15 | Drag-out on macOS and Linux (**done**: [files.md](files.md#dragging-files-to-other-apps); Linux through X11 or XWayland) | Spacedrive v1; README roadmap | F | M |
| 16 | File tools: merge and split PDFs, transcode video (image conversion and resizing done, unreleased) | Atlas | D | M |
| 17 | An icon or color per folder, an icon per file (**done**, file icons unreleased: [files.md](files.md#folder-colors-and-icons); folders and files in library sources) | Atlas | D | S-M |
| 18 | Filter chips for library search (**done**: [Searching](library.md#searching), desktop and web client) | Spacedrive v1 | F: query syntax is a barrier for friends | S-M |
| 19 | Tag assign mode with number keys (**done**: Ctrl+Shift+A, [library.md](library.md#library)) | Spacedrive v1 | D | S |
| 20 | Interface translations | Spacedrive v1 | F | M-L |
| 21 | Inspector panel (copies, provenance, history in one place) | Spacedrive | D. **Done** ([files.md](files.md#inspector)) | S-M |
| 22 | Dated freezes and browsing a past state (**done**, unreleased: [library.md](library.md#freezes); the index only) | Spacedrive | — | L |
| 23 | Index replication between devices, proxy pairing | Spacedrive alpha | — | L |
| 24 | Extensions and source adapters (Gmail, Obsidian, GitHub) | Spacedrive (in progress, mockup) | spec Phase 9 stretch | L |
| 25 | Agent skill, `keel op <name>`, generated SDK (**done**: [agent-skill.md](agent-skill.md) and [`keel op`](api.md#keel-op-any-operation-by-name); generated TypeScript and Swift SDKs with drift tests, unreleased) | Spacedrive | — | S |
| 26 | Folder merge, organize, flatten, set attributes, create links | Spacedrive operations | **Done** ([files.md](files.md#folder-operations)) | S each |
| 27 | Docker image for `keel-daemon`; native phone apps | Spacedrive | the PWA covers phones | S; L |
| 28 | AI labels, folder summaries, transcription | Spacedrive (v1 labels; the rest planned) | out of scope for now | L |
| 29 | Finder-style interface (unified toolbar, sidebar sections, list with disclosure triangles, Gallery, Quick Look, Get Info, tag colors) | owner request | D, F | L (Phase 14). **Done** (0.23.0); the Windows title bar buttons and Mica backdrop are untested on real hardware |
| 30 | Everything parity: full-metadata index and the whole search language | voidtools Everything | D: the owner's daily search tool | L (Phase 15). **Done** (0.23.0): the index with metadata, the journal and the index service, and the `keel-query` and `keel-props` readers; the query language is not yet wired into the window's or the library's search |
| 31 | Everything parity: search window, file lists, servers, `es`, SDK | voidtools Everything | D | L (Phase 16). **Done** (0.23.0): toggles, filters, bookmarks, history, omissions, configurable keys, Quick Search window, file lists, HTTP and ETP servers, `keel es`, `keel-sdk`; not yet tried against a real Everything client; no localization |
| 32 | WinDirStat parity: scans, treemap, analysis tabs, cleanups, recovery | WinDirStat | D: "what fills this disk" | L (Phase 17). **Done** (0.23.0): scans, treemap, sunburst, flame graph, analysis tabs, cleanups, compression, recovery, exports; the window's picker lacks phones; cleanups and the Explorer menu are untested on real hardware |

Ruled out by the spec: OneDrive, hosted accounts and any cloud service of Keel's own.

## What could not be checked

- **docs.spacedrive.com** answered with a permanent redirect to itself (a loop), so its pages could not be read. The same pages were read as source from the repository's `docs/` folder instead.
- **Spacedrive's paid native app** exists only as a website mockup. Its features, platforms and price are not stated beyond "one-time purchase".
- **OCR**: Spacedrive's alpha.1 notes list OCR, while its sidecar doc says thumbnails are the only sidecar kind. Here it is treated as not shipped.
- **Spacedrive docs without status**: tagging, file sync, devices, library and the cloud adapter model are written in the present tense with no status. The table marks them "described", not shipped.
- **Atlas** has no build to run, and its GitHub link points to `#`. All of its features, the plugin system and the benchmark numbers are unverified. A search found no other Atlas pages; results were about AtlasOS, which is unrelated. Re-run this comparison after the alpha (2026-10-23).

## Sources

| Short name | URL |
| --- | --- |
| [SD-README] | https://github.com/spacedriveapp/spacedrive |
| [SD-STATUS] | https://github.com/spacedriveapp/spacedrive/blob/main/PROJECT_STATUS.md (updated 2026-10-09) |
| [SD-REL] | https://github.com/spacedriveapp/spacedrive/releases |
| [SD-WEB] | https://spacedrive.com |
| [SD-B02] | https://spacedrive.com/blog/alpha-zero-two-release |
| [SD-B23] | https://spacedrive.com/blog/october-alpha-release |
| [SD-DIR] | https://github.com/spacedriveapp/spacedrive/blob/main/docs/core/product-direction.mdx |
| [SD-OPS] | https://github.com/spacedriveapp/spacedrive/blob/main/docs/core/ops.mdx |
| [SD-SYNC] | https://github.com/spacedriveapp/spacedrive/blob/main/docs/core/file-sync.mdx |
| [SD-SIDECARS] | https://github.com/spacedriveapp/spacedrive/blob/main/docs/core/virtual-sidecars.mdx |
| [SD-TAGS] | https://github.com/spacedriveapp/spacedrive/blob/main/docs/core/tagging.mdx |
| [SD-LIB] | https://github.com/spacedriveapp/spacedrive/blob/main/docs/core/library.mdx |
| [SD-DEV] | https://github.com/spacedriveapp/spacedrive/blob/main/docs/core/devices.mdx |
| [SD-CLI] | https://github.com/spacedriveapp/spacedrive/blob/main/docs/core/cli.mdx |
| [SD-HIST] | https://github.com/spacedriveapp/spacedrive/blob/main/docs/overview/history.mdx |
| [AT] | https://atlasfm.modhyt.org |
| [AT-W11] | https://atlasfm.modhyt.org/windows-11-file-manager |
