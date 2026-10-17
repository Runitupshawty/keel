//! Command line (Task 24): `keel [FOLDER] [--new-window] [--profile NAME] [--search QUERY]`,
//! and the request a later `keel` hands to the running instance (`single_instance`).
//! Task 37: subcommands (`keel search`, `keel plan`, `keel mcp`, ...; see `commands`) run
//! without a window. Typed at a terminal, a lone argument that names an existing folder
//! opens it even when it is also a subcommand name (`keel devices` in a folder that has
//! `devices`), except `mcp`, `execute`, `daemon` and `search`, which are always the
//! subcommand; without a terminal (an agent starting `keel mcp`, a script) no name is
//! taken as a folder. `keel ./name` always means the folder.

use crate::keys::Action;
use crate::state::AppState;
use crate::tab::TabKind;
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use keel_vfs::VPath;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Parser, Debug, PartialEq)]
#[command(name = "keel", version, about = "Keel file manager")]
pub struct Cli {
    /// Folder to open in a new tab.
    pub folder: Option<PathBuf>,
    /// Open a separate window even when Keel is already running.
    #[arg(long)]
    pub new_window: bool,
    /// Settings profile: <config dir>/profiles/<NAME>.
    #[arg(long, global = true, value_name = "NAME", value_parser = profile_name)]
    pub profile: Option<String>,
    /// Open a search tab with this query (in FOLDER when given).
    #[arg(long, value_name = "QUERY")]
    pub search: Option<String>,
    /// Open this file list (EFU, TXT, CSV, TSV, M3U) as a search tab.
    #[arg(long, value_name = "FILE")]
    pub filelist: Option<PathBuf>,
    /// Open this folder in the Sizes view (disk usage), as Explorer's "Analyze disk usage
    /// with Keel" does.
    #[arg(long, value_name = "FOLDER", conflicts_with = "folder")]
    pub disk_usage: Option<PathBuf>,
    /// Internal: the elevated NTFS index service (`keel_search::request_full_index`).
    #[arg(long, value_name = "DIR", hide = true)]
    pub index_service: Option<PathBuf>,
    /// Windows: install the Keel index service for you (asks for administrator rights
    /// once; then the full drive index needs no prompt).
    #[arg(long, conflicts_with = "uninstall_service")]
    pub install_service: bool,
    /// Windows: remove the Keel index service (asks for administrator rights).
    #[arg(long)]
    pub uninstall_service: bool,
    /// Internal: the account the index service serves (`--install-service`,
    /// `--run-service`).
    #[arg(long, value_name = "SID", hide = true)]
    pub service_user: Option<String>,
    /// Internal: run as the KeelIndex service (only the Service Control Manager starts
    /// this).
    #[arg(long, hide = true, requires = "service_user")]
    pub run_service: bool,
    /// Internal (Task 85): run one system cleanup elevated (`system_cleanup::helper_main`).
    #[arg(long, value_name = "TASK", hide = true)]
    pub system_cleanup: Option<String>,
    /// Internal (Task 85): where `--system-cleanup` writes its report.
    #[arg(long, value_name = "FILE", hide = true)]
    pub cleanup_report: Option<PathBuf>,
    /// Check once whether a newer Keel release is out (one request to GitHub) and exit.
    #[arg(long)]
    pub check_update: bool,
    /// Linux inside WSL: open FOLDER in this Linux window, not in the Windows Keel.
    #[arg(long)]
    pub here: bool,
    /// Open a keel: link (keel:search?q=QUERY[&path=FOLDER], keel:open?path=FOLDER); takes
    /// no other argument.
    #[arg(long, value_name = "LINK", exclusive = true)]
    pub url: Option<String>,
    /// Windows: open keel: links with this Keel (per user).
    #[arg(long, conflicts_with = "unregister_url_protocol")]
    pub register_url_protocol: bool,
    /// Windows: stop opening keel: links with this Keel.
    #[arg(long)]
    pub unregister_url_protocol: bool,
    /// Subcommands: print machine-readable JSON.
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// `keel <subcommand>`: talks to keel-daemon when it runs for the profile, else opens the
/// library in this process. Exit codes: 0 ok, 1 operation error, 2 usage.
// Parsed once per run: `Du`'s many flags are not worth a box.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum Command {
    /// Search the system index (Everything, Keel's own index, Spotlight or locate) with
    /// es.exe's switches; `keel es -help` lists them.
    #[command(disable_help_flag = true)]
    Es {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
        args: Vec<String>,
    },
    /// Search the library index; with `--etp`, an ETP server (Everything's ETP/FTP server,
    /// or keel-daemon --etp) instead; with `--device`, a paired device's files.
    Search {
        query: String,
        /// At most N hits (default 100).
        #[arg(long, value_name = "N")]
        max: Option<usize>,
        /// Search this ETP server (`[USER@]HOST[:PORT]`, as Everything's `-connect`); without
        /// a value, the one `[search] etp` names in config.toml. The password comes from
        /// `KEEL_ETP_PASSWORD`, or the keychain of the FTP remote with that host and port.
        #[arg(long, value_name = "SERVER", num_args = 0..=1, default_missing_value = "")]
        etp: Option<String>,
        /// With --etp: explicit TLS (AUTH TLS), never falling back to plain FTP.
        #[arg(long, requires = "etp")]
        etp_tls: bool,
        /// Search a paired device's files (its id or name) with the library's query
        /// language; it must have search turned on for this device; needs keel-daemon.
        #[arg(long, value_name = "DEVICE", conflicts_with_all = ["etp", "etp_tls"])]
        device: Option<String>,
    },
    /// Folder sizes: each child of PATH by size, biggest first (from the library index;
    /// a folder outside the library is walked). With --scan, --all-drives or --load: the
    /// disk usage scanner (several roots walked in parallel, size on disk, hard links
    /// counted once, no library needed), with exports and an HTML report for unattended
    /// runs. Exit codes: 0 ok, 1 failed (not everything was written), 2 usage, 3 (with
    /// --strict) written, but some folders could not be read or the scan was cut short.
    Du {
        /// The folder whose children are listed.
        #[arg(
            required_unless_present_any = ["scan", "all_drives", "load"],
            conflicts_with_all = [
                "scan", "all_drives", "load", "save", "save_to", "save_types_to",
                "save_largest_to", "save_duplicates_to", "save_permissions_to", "report",
            ]
        )]
        path: Option<String>,
        #[command(flatten)]
        scan: DuArgs,
    },
    /// Tag or untag indexed files.
    #[command(subcommand)]
    Tag(TagCmd),
    /// Preview a file operation: prints the preview, its plan id and input hash.
    #[command(subcommand)]
    Plan(PlanCmd),
    /// Apply a previewed plan. Without PLAN, reads `keel plan` output from stdin.
    Execute {
        /// The plan id `keel plan` printed.
        plan: Option<String>,
        /// The input hash `keel plan` printed.
        #[arg(long, value_name = "HASH")]
        hash: Option<String>,
        /// Return once the job started instead of waiting for it.
        #[arg(long)]
        no_wait: bool,
    },
    /// Paired devices.
    Devices,
    /// Grants to paired devices.
    Shares,
    /// Library sources (lists them without a subcommand).
    Sources {
        #[command(subcommand)]
        action: Option<SourcesCmd>,
    },
    /// Mount a library source (or a folder in it) as a drive letter or folder; keel-daemon
    /// serves it until `keel unmount` or until the daemon stops.
    Mount {
        /// Source id or label (see `keel sources`).
        source: String,
        /// A drive letter (`K:`) or a folder to mount on.
        target: String,
        /// Mount only this folder of the source (relative to its root).
        #[arg(long, value_name = "PATH")]
        subtree: Option<String>,
    },
    /// Unmount a Keel mount (writes still in progress there are discarded).
    Unmount { target: String },
    /// Active Keel mounts.
    Mounts,
    /// Back up the library to a file, or restore one as a new library.
    #[command(subcommand)]
    Library(LibraryCmd),
    /// Start, stop or check keel-daemon for the profile.
    #[command(subcommand)]
    Daemon(DaemonCmd),
    /// Any API operation by name (`keel op list` lists them). One that changes something
    /// prints its preview; `--execute` applies that preview right after printing it.
    /// Output is JSON unless stdout is a terminal (`--json` forces it).
    Op {
        /// The operation's name (`search`, `tags.set`, ...); `list` without parameters, or
        /// nothing, lists every operation.
        name: Option<String>,
        /// The parameters, a JSON object (default `{}`). Paths are absolute.
        #[arg(long, value_name = "JSON", conflicts_with = "params_file")]
        params: Option<String>,
        /// Read the parameters from this JSON file.
        #[arg(long, value_name = "FILE")]
        params_file: Option<PathBuf>,
        /// Apply the preview at once (it is printed first).
        #[arg(long)]
        execute: bool,
    },
    /// File lists (Everything's EFU, and TXT, CSV, TSV, M3U): make one from a folder, or
    /// write one in another format. Runs without the library.
    #[command(subcommand)]
    Filelist(FilelistCmd),
    /// The index journal: what Keel's own index created, deleted, renamed, modified or
    /// changed the attributes of, oldest first. `--watch` keeps printing new entries.
    Journal {
        /// Keep printing new entries as the index applies them (until Ctrl+C).
        #[arg(long)]
        watch: bool,
        /// Only these actions: create, delete, rename, modify, attributes (repeat it or
        /// separate them with commas).
        #[arg(long, value_name = "ACTION", value_delimiter = ',')]
        action: Vec<String>,
        /// From this time: today, yesterday, 2h, 30m, 7d, 2026-10-12, "2026-10-12 14:00".
        #[arg(long, value_name = "WHEN")]
        since: Option<String>,
        /// Before this time (a date: until the end of that day).
        #[arg(long, value_name = "WHEN")]
        until: Option<String>,
        /// Only entries whose path (or old path) matches this regular expression.
        #[arg(long, value_name = "REGEX")]
        path: Option<String>,
        /// Only entries whose path (or old path) contains this text, in any case.
        #[arg(long, value_name = "TEXT")]
        search: Option<String>,
        /// The newest N entries (default 100; 0: all).
        #[arg(long, value_name = "N")]
        max: Option<usize>,
        /// CSV with a header line.
        #[arg(long)]
        csv: bool,
    },
    /// Recover deleted files: list what a drive, device or volume image still holds, and
    /// restore it to another drive (reading a drive needs administrator rights).
    #[command(subcommand)]
    Recover(RecoverCmd),
    /// Merge and split PDFs (pages copied whole; an existing file is never replaced).
    /// Exit codes: 0 ok, 1 failed, 2 usage.
    #[command(subcommand)]
    Pdf(PdfCmd),
    /// Convert pictures, as Convert image… does in the window. Exit codes: 0 ok, 1 failed
    /// (some file could not be converted; the others still are), 2 usage.
    #[command(subcommand)]
    Image(ImageCmd),
    /// Convert videos and audio with ffmpeg, as Convert video or audio… does in the window.
    /// Exit codes: 0 ok, 1 failed (some file could not be converted; the others still are),
    /// 2 usage.
    #[command(subcommand)]
    Video(VideoCmd),
    /// Folder sync between two local folders. `preview` lists what a one-way copy, mirror,
    /// two-way sync or archive would do and writes nothing; `run` carries one out. Exit codes: 0 ok, 1 failed, 2 usage (unusable folders).
    #[command(subcommand)]
    FolderSync(FolderSyncCmd),
    /// MCP server over stdio (for Claude Code, Codex and other MCP clients). `execute`
    /// asks the user to confirm each plan through the client (MCP elicitation).
    Mcp {
        /// Let clients that cannot ask the user (no elicitation) execute plans: each call
        /// must then repeat the preview's summary, which the client's approval shows.
        #[arg(long)]
        allow_execute: bool,
    },
}

/// `keel du`'s disk usage scanner options (Phase 17 Tasks 81 and 86).
#[derive(clap::Args, Debug, Clone, PartialEq, Default)]
pub struct DuArgs {
    /// Scan these folders or drives with the disk usage scanner.
    #[arg(long, num_args = 1.., value_name = "PATH")]
    pub scan: Vec<String>,
    /// Scan every local fixed drive (with the disk usage scanner).
    #[arg(long)]
    pub all_drives: bool,
    /// At most N items of each folder or scanned root, biggest first (scans: 20); with
    /// --save-largest-to and --report also the number of largest files, top folders and
    /// file types (exports: 100, report: 20; 0: all).
    #[arg(long, value_name = "N")]
    pub top: Option<usize>,
    /// Save the whole scan to FILE (gzip-compressed JSON) to show again with --load.
    #[arg(long, value_name = "FILE")]
    pub save: Option<PathBuf>,
    /// Show a scan saved with --save or --save-to FILE.json instead of scanning.
    #[arg(
        long,
        visible_alias = "load-from",
        value_name = "FILE",
        conflicts_with_all = ["scan", "all_drives"]
    )]
    pub load: Option<PathBuf>,
    /// Export every item of the scan to FILE.csv or FILE.json (JSON is a scan file that
    /// --load-from reads).
    #[arg(long, value_name = "FILE")]
    pub save_to: Option<PathBuf>,
    /// Export the file types (one row per extension) to FILE.csv or FILE.json.
    #[arg(long, value_name = "FILE")]
    pub save_types_to: Option<PathBuf>,
    /// Export the largest files (--top, default 100) to FILE.csv or FILE.json.
    #[arg(long, value_name = "FILE")]
    pub save_largest_to: Option<PathBuf>,
    /// Export the duplicate files (one row per file, with its group, status, hash
    /// algorithm and digest) to FILE.csv or FILE.json.
    #[arg(long, value_name = "FILE")]
    pub save_duplicates_to: Option<PathBuf>,
    /// Export each file's and folder's owner and permissions to FILE.csv or FILE.json.
    #[arg(long, value_name = "FILE")]
    pub save_permissions_to: Option<PathBuf>,
    /// Write an HTML report (totals, top folders, file types, largest files, a chart).
    #[arg(long, value_name = "FILE.html")]
    pub report: Option<PathBuf>,
    /// Open a new mail in the default mail client with a summary and the report's location.
    #[arg(long, requires = "report")]
    pub mail: bool,
    /// Start CSV exports with a UTF-8 byte order mark (for spreadsheet programs).
    #[arg(long)]
    pub bom: bool,
    /// Rank by size on disk instead of size (listing, exports and report).
    #[arg(long)]
    pub size_on_disk: bool,
    /// Leave out files and folders whose name matches GLOB (`*`, `?`; repeatable).
    #[arg(long, value_name = "GLOB")]
    pub exclude: Vec<String>,
    /// Leave out this folder or file and what is below it (repeatable).
    #[arg(long, value_name = "PATH")]
    pub exclude_path: Vec<PathBuf>,
    /// Leave out items whose full path matches this regular expression.
    #[arg(long, value_name = "REGEX")]
    pub exclude_regex: Option<String>,
    /// Leave out files smaller than SIZE (500, 10k, 1.5MB, 2GiB).
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    pub min_size: Option<u64>,
    /// Leave out files last written more than AGE ago (90s, 30m, 12h, 30d, 2w, 1y; a bare
    /// number is days).
    #[arg(long, value_name = "AGE", value_parser = parse_age)]
    pub older_than: Option<u64>,
    /// Leave out files last written less than AGE ago.
    #[arg(long, value_name = "AGE", value_parser = parse_age)]
    pub newer_than: Option<u64>,
    /// Leave out hidden files and folders.
    #[arg(long)]
    pub no_hidden: bool,
    /// Leave out files and folders with the system attribute (Windows).
    #[arg(long)]
    pub no_system: bool,
    /// Follow symbolic links, junctions and mount points (not followed by default).
    #[arg(long)]
    pub follow_links: bool,
    /// Follow symbolic links.
    #[arg(long)]
    pub follow_symlinks: bool,
    /// Follow junctions (Windows).
    #[arg(long)]
    pub follow_junctions: bool,
    /// Follow mount points (another drive or filesystem mounted in a folder).
    #[arg(long)]
    pub follow_mount_points: bool,
    /// Count every name of a hard-linked file (by default a file counts once).
    #[arg(long)]
    pub count_hardlinks_each: bool,
    /// Scan at background CPU and disk priority.
    #[arg(long)]
    pub low_priority: bool,
    /// Exit 3 when the outputs were written but some folders could not be read or the
    /// scan was cut short.
    #[arg(long)]
    pub strict: bool,
    /// Print nothing but errors (for scheduled runs that only write files).
    #[arg(long, short)]
    pub quiet: bool,
}

impl DuArgs {
    /// Any option that changes how a scan walks (they do not apply to a loaded scan).
    pub fn walks_differently(&self) -> bool {
        !self.exclude.is_empty()
            || !self.exclude_path.is_empty()
            || self.exclude_regex.is_some()
            || self.min_size.is_some()
            || self.older_than.is_some()
            || self.newer_than.is_some()
            || self.no_hidden
            || self.no_system
            || self.follow_links
            || self.follow_symlinks
            || self.follow_junctions
            || self.follow_mount_points
            || self.count_hardlinks_each
    }
}

/// A size: a number with an optional unit, decimal (`k`, `kB`, `M`, `MB`, `G`, `T`) or
/// binary (`KiB`, `MiB`, `GiB`, `TiB`; `Ki` ...), any case; `B` or none for bytes.
pub fn parse_size(s: &str) -> Result<u64, String> {
    let bad = || format!("{s:?}: a size is a number with an optional unit (500, 10k, 1.5MB, 2GiB)");
    let t = s.trim();
    let split = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let num: f64 = num.parse().map_err(|_| bad())?;
    let unit = unit.trim().to_ascii_lowercase();
    let unit = unit.strip_suffix('b').unwrap_or(&unit);
    let mult: f64 = match unit {
        "" => 1.0,
        "k" => 1e3,
        "m" => 1e6,
        "g" => 1e9,
        "t" => 1e12,
        "ki" => 1024.0,
        "mi" => 1024f64.powi(2),
        "gi" => 1024f64.powi(3),
        "ti" => 1024f64.powi(4),
        _ => return Err(bad()),
    };
    let v = (num * mult).round();
    if !v.is_finite() || v >= u64::MAX as f64 {
        return Err(bad());
    }
    Ok(v as u64)
}

/// An age in seconds: a number with a unit `s`, `m` (minutes), `h`, `d`, `w` or `y` (365
/// days); a bare number is days.
pub fn parse_age(s: &str) -> Result<u64, String> {
    let bad = || format!("{s:?}: an age is a number with a unit (90s, 30m, 12h, 30d, 2w, 1y)");
    let t = s.trim().to_ascii_lowercase();
    let split = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let num: u64 = num.parse().map_err(|_| bad())?;
    let secs: u64 = match unit.trim() {
        "s" | "sec" | "secs" => 1,
        "m" | "min" | "mins" => 60,
        "h" | "hour" | "hours" => 3600,
        "" | "d" | "day" | "days" => 86_400,
        "w" | "week" | "weeks" => 7 * 86_400,
        "y" | "year" | "years" => 365 * 86_400,
        _ => return Err(bad()),
    };
    num.checked_mul(secs).ok_or_else(bad)
}

/// `keel filelist …` (Task 77).
#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum FilelistCmd {
    /// List FOLDER and everything below it (sizes, dates, attributes) into a file list.
    /// Links are listed, never followed. Wildcards: `*.mp3;*.flac` (a `/` or `\` in one
    /// matches the path below FOLDER).
    Create {
        folder: PathBuf,
        /// The file to write (`-`: standard output).
        #[arg(short, long, value_name = "FILE")]
        output: PathBuf,
        /// Only files matching these wildcards.
        #[arg(long, value_name = "WILDCARDS")]
        include_files: Option<String>,
        /// No files matching these wildcards.
        #[arg(long, value_name = "WILDCARDS")]
        exclude_files: Option<String>,
        /// Only what is in folders matching these wildcards.
        #[arg(long, value_name = "WILDCARDS")]
        include_folders: Option<String>,
        /// Leave out folders matching these wildcards, with everything in them.
        #[arg(long, value_name = "WILDCARDS")]
        exclude_folders: Option<String>,
        /// Only FOLDER's own files and folders.
        #[arg(long)]
        no_subfolders: bool,
        /// List no folders.
        #[arg(long)]
        no_folders: bool,
        /// List no files.
        #[arg(long)]
        no_files: bool,
        #[command(flatten)]
        format: ExportArgs,
    },
    /// Write the file list LIST (.efu, .txt, .csv, .tsv, .m3u) in another format.
    Export {
        list: PathBuf,
        /// The file to write (`-`: standard output).
        #[arg(short, long, value_name = "FILE")]
        output: PathBuf,
        /// Only the entries matching this search (a search tab's syntax: words, `*.ext`,
        /// `folder:`, `in:`, `regex:`).
        #[arg(long, value_name = "QUERY")]
        query: Option<String>,
        #[command(flatten)]
        format: ExportArgs,
    },
}

/// How `keel filelist` writes its output.
#[derive(clap::Args, Debug, Clone, Default, PartialEq)]
pub struct ExportArgs {
    /// efu, csv, tsv, txt, m3u, m3u8 or json (default: OUTPUT's extension, else efu).
    #[arg(long, value_name = "FORMAT")]
    pub format: Option<String>,
    /// CSV and TSV without the column names; M3U without `#EXTM3U`.
    #[arg(long)]
    pub no_header: bool,
    /// Start with a UTF-8 byte order mark.
    #[arg(long)]
    pub bom: bool,
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum RecoverCmd {
    /// List the deleted files on a drive (`E:`; needs administrator), a device (needs
    /// root) or a volume image (NTFS, exFAT, FAT12/16/32), with ids for `restore`; a
    /// Recycle Bin folder lists its items instead.
    Scan {
        /// A drive letter, a device or an image file.
        source: String,
        /// Save the list here (a file on another drive) instead of in Keel's data folder.
        #[arg(long, value_name = "FILE")]
        save: Option<String>,
    },
    /// Restore files from the last scan into a folder on another drive (never onto the
    /// drive scanned); the drive is read again to find them.
    Restore {
        /// Ids from `keel recover scan`.
        #[arg(required = true)]
        ids: Vec<usize>,
        /// An existing folder on another drive.
        #[arg(long, value_name = "DIR")]
        to: String,
        /// The list `keel recover scan --save` wrote (default: the last scan's).
        #[arg(long, value_name = "FILE")]
        from: Option<String>,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum ImageCmd {
    /// Write a converted copy beside each picture: `<name>.<ext>`, or
    /// `<name> - converted 1.<ext>` and so on when that name is taken, so no existing file
    /// is replaced. Prints `Wrote <path>` per file (with --json one
    /// `{"written": [...], "failed": [{"path", "error"}]}`). Ctrl-C ends keel at once: a
    /// picture being written then leaves an empty `<name>.<ext>` and a hidden
    /// `.<name>.<ext>.keel-partial` beside it.
    Convert {
        /// The pictures to convert.
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// The new format.
        #[arg(long, value_enum)]
        to: crate::image_convert::Format,
        /// Scale pictures down to fit within PIXELS x PIXELS (never enlarged).
        #[arg(long, value_name = "PIXELS", value_parser = clap::value_parser!(u32).range(1..))]
        max: Option<u32>,
        /// JPEG and AVIF compression: a smaller file or a better picture.
        #[arg(long, value_enum, default_value = "standard")]
        quality: crate::image_convert::JpegQuality,
        /// Turn 90° right (clockwise), 90° left or 180°.
        #[arg(long, value_enum)]
        turn: Option<crate::image_convert::Turn>,
        /// Flip after the turn.
        #[arg(long, value_enum)]
        flip: Option<crate::image_convert::Flip>,
        /// Cut the centre to this shape (it follows the picture: portrait gives 3:4 and so on).
        #[arg(long, value_enum)]
        crop: Option<crate::image_convert::Crop>,
        /// Make the picture grey (transparency is kept).
        #[arg(long)]
        black_and_white: bool,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum VideoCmd {
    /// Write a converted copy beside each file: `<name>.<ext>`, or
    /// `<name> - converted 1.<ext>` and so on when that name is taken, so no existing file
    /// is replaced. Needs ffmpeg on the PATH. Prints `Wrote <path>` per file (with --json one
    /// `{"written": [...], "failed": [{"path", "error"}]}`). Ctrl-C ends keel at once: a
    /// file being written may then be left unfinished under its new name.
    Convert {
        /// The videos and audio files to convert.
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// The new format (png is one frame, at --start; mkv copies the streams as they are).
        #[arg(long, value_enum)]
        to: VideoFormat,
        /// Scale taller videos down to this height, keeping their shape (mp4, webm, gif).
        #[arg(long, value_enum, default_value = "original")]
        size: VideoSize,
        /// Keep from this time: SS, MM:SS or HH:MM:SS, seconds with up to three decimals.
        #[arg(long, value_name = "TIME")]
        start: Option<String>,
        /// Keep up to this time (not for png).
        #[arg(long, value_name = "TIME")]
        end: Option<String>,
        /// Turn the picture 90° right (clockwise), 90° left or half way round (mp4, webm, gif, png).
        #[arg(long, value_enum)]
        turn: Option<crate::video_convert::Turn>,
        /// Smaller file, standard, or better picture and sound (mp4, webm, m4a, mp3, opus).
        #[arg(long, value_enum, default_value = "standard")]
        quality: crate::video_convert::Quality,
        /// Cut the centre of the picture to this shape (mp4, webm, gif, png).
        #[arg(long, value_enum)]
        crop: Option<crate::image_convert::Crop>,
        /// Leave out the sound (mp4, webm, mkv).
        #[arg(long)]
        mute: bool,
        /// Bring the sound to a common loudness (mp4, m4a, mp3, opus, flac, wav, webm).
        #[arg(long)]
        even_volume: bool,
        /// Play 0.5, 1.5 or 2 times as fast; the sound keeps its pitch (not for mkv or png).
        #[arg(long, value_enum, default_value = "1")]
        speed: crate::video_convert::Speed,
    },
    /// Join the files, in this order, into one file beside the first: `<first name> -
    /// joined.<ext>`, or `<first name> - joined 2.<ext>` and so on when that name is taken,
    /// so no existing file is replaced. Needs ffmpeg and ffprobe on the PATH. Prints
    /// `Wrote <path>` (with --json `{"written": "<path>"}`). Ctrl-C ends keel at once: the
    /// joined file may then be left unfinished.
    Join {
        /// The videos or audio files to join, in order.
        #[arg(required = true, num_args = 2..)]
        files: Vec<PathBuf>,
    },
}

/// `keel video convert --to`: the formats the window offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum VideoFormat {
    Mp4,
    M4a,
    Mp3,
    Opus,
    Flac,
    Wav,
    Webm,
    Gif,
    Png,
    Mkv,
}

impl VideoFormat {
    pub fn format(self) -> crate::video_convert::Format {
        use crate::video_convert::Format;
        match self {
            Self::Mp4 => Format::Mp4,
            Self::M4a => Format::M4a,
            Self::Mp3 => Format::Mp3,
            Self::Opus => Format::Opus,
            Self::Flac => Format::Flac,
            Self::Wav => Format::Wav,
            Self::Webm => Format::Webm,
            Self::Gif => Format::Gif,
            Self::Png => Format::Png,
            Self::Mkv => Format::Mkv,
        }
    }
}

/// `keel video convert --size`: the window's Size choices.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum VideoSize {
    Original,
    #[value(name = "1080")]
    P1080,
    #[value(name = "720")]
    P720,
    #[value(name = "480")]
    P480,
}

impl VideoSize {
    pub fn max_height(self) -> Option<u32> {
        match self {
            Self::Original => None,
            Self::P1080 => Some(1080),
            Self::P720 => Some(720),
            Self::P480 => Some(480),
        }
    }
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum PdfCmd {
    /// Write the pages of two or more PDFs, in order, to a new PDF.
    Merge {
        /// The PDFs to merge, in order.
        #[arg(required = true, num_args = 2..)]
        inputs: Vec<PathBuf>,
        /// The new PDF.
        #[arg(short, long, value_name = "OUT")]
        output: PathBuf,
    },
    /// Write a new PDF with one page per image, in order, each page the image's size at
    /// 96 dpi.
    FromImages {
        /// The images (PNG, JPEG, GIF, WebP, BMP, TIFF and more), one page each, in
        /// order.
        #[arg(required = true)]
        images: Vec<PathBuf>,
        /// The new PDF.
        #[arg(short, long, value_name = "OUT")]
        output: PathBuf,
    },
    /// Split a PDF into new files in a folder: one per range of --pages, else one per page
    /// (`<name> - pages 1-3.pdf`, `<name> - page 5.pdf`).
    Split {
        input: PathBuf,
        /// Page ranges, 1-based, each one a file: `1-3,5,7-` (7- runs to the last page).
        #[arg(long, value_name = "SPEC")]
        pages: Option<String>,
        /// The folder the files are written to.
        #[arg(short, long, value_name = "DIR")]
        output: PathBuf,
    },
    /// Save pages of a PDF as PNG images in a folder: the pages of --pages, else every page
    /// (`<name> - page 5.png`).
    Images {
        input: PathBuf,
        /// Page ranges, 1-based: `1-3,5,7-` (7- runs to the last page).
        #[arg(long, value_name = "SPEC")]
        pages: Option<String>,
        /// Resolution in dots per inch, 36 to 600.
        #[arg(long, default_value_t = 150)]
        dpi: u32,
        /// The folder the images are written to.
        #[arg(short, long, value_name = "DIR")]
        output: PathBuf,
    },
    /// Save the text of a PDF's pages to a new UTF-8 text file: the pages of --pages, else
    /// every page, each followed by a form feed.
    Text {
        input: PathBuf,
        /// Page ranges, 1-based: `1-3,5,7-` (7- runs to the last page).
        #[arg(long, value_name = "SPEC")]
        pages: Option<String>,
        /// The new text file.
        #[arg(short, long, value_name = "OUT")]
        output: PathBuf,
    },
    /// Write a PDF to a new PDF with pages turned clockwise, on top of their current
    /// rotation: the pages of --pages, else every page.
    Rotate {
        input: PathBuf,
        /// Degrees to turn each page clockwise: 90, 180 or 270.
        #[arg(long)]
        by: u32,
        /// Page ranges to turn, 1-based: `1-3,5,7-` (7- runs to the last page).
        #[arg(long, value_name = "SPEC")]
        pages: Option<String>,
        /// The new PDF.
        #[arg(short, long, value_name = "OUT")]
        output: PathBuf,
    },
    /// Write a PDF to a new PDF with a page number at the bottom of each page: the pages of
    /// --pages, else every page.
    Number {
        input: PathBuf,
        /// Page ranges to number, 1-based: `1-3,5,7-` (7- runs to the last page). A page's
        /// number is its place in the PDF, so `--pages 3-` puts 3 on page 3.
        #[arg(long, value_name = "SPEC")]
        pages: Option<String>,
        /// The number of the first page.
        #[arg(long, default_value_t = 1)]
        start: u32,
        /// The new PDF.
        #[arg(short, long, value_name = "OUT")]
        output: PathBuf,
    },
    /// Write a PDF to a new PDF with text stamped in Helvetica on each page: the pages of
    /// --pages, else every page.
    Stamp {
        input: PathBuf,
        /// The text to stamp: up to 200 characters the built-in font can draw (Latin-1).
        #[arg(long)]
        text: String,
        /// Page ranges to stamp, 1-based: `1-3,5,7-` (7- runs to the last page).
        #[arg(long, value_name = "SPEC")]
        pages: Option<String>,
        /// Where on the page, as a viewer shows it: top, center or bottom.
        #[arg(long, default_value = "center", value_parser = ["top", "center", "bottom"])]
        at: String,
        /// The text size in points, 4 to 200.
        #[arg(long, default_value_t = 24, value_parser = clap::value_parser!(u32).range(4..=200))]
        size: u32,
        /// The new PDF.
        #[arg(short, long, value_name = "OUT")]
        output: PathBuf,
    },
    /// Write a PDF to a new PDF without the pages of --pages (at least one page must stay).
    RemovePages {
        input: PathBuf,
        /// Page ranges to remove, 1-based: `1-3,5,7-` (7- runs to the last page).
        #[arg(long, value_name = "SPEC", required = true)]
        pages: String,
        /// The new PDF.
        #[arg(short, long, value_name = "OUT")]
        output: PathBuf,
    },
    /// Write a new PDF with the listed pages, in the order given (repeats allowed).
    Extract {
        input: PathBuf,
        /// Pages to keep, 1-based, in order: `3,1-2,5` (7- runs to the last page).
        #[arg(long, value_name = "SPEC", required = true)]
        pages: String,
        /// The new PDF.
        #[arg(short, long, value_name = "OUT")]
        output: PathBuf,
    },
    /// Write a new PDF: INPUT's pages with another PDF's pages inserted after page --at.
    Insert {
        input: PathBuf,
        /// The PDF whose pages are inserted.
        #[arg(long)]
        from: PathBuf,
        /// Insert after this page of INPUT (0: before the first page).
        #[arg(long, value_name = "N")]
        at: u32,
        /// Pages of --from to insert, 1-based, in order: `3,1-2,5` (default: every page).
        #[arg(long, value_name = "SPEC")]
        pages: Option<String>,
        /// The new PDF.
        #[arg(short, long, value_name = "OUT")]
        output: PathBuf,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum FolderSyncCmd {
    /// List what syncing SRC into DST would do (copy, update, make folder, delete, keep
    /// newer, skip, move to the Trash); nothing is written.
    Preview {
        /// The folder files come from.
        src: PathBuf,
        /// The folder they go to.
        dst: PathBuf,
        /// Mirror: also replace newer files in DST and delete what SRC lacks.
        #[arg(long)]
        mirror: bool,
        /// Two-way: new and changed files go both ways, the newer side wins, nothing is
        /// deleted.
        #[arg(long, conflicts_with = "mirror")]
        two_way: bool,
        /// Archive: copy as without --mirror, then move each SRC file whose copy in DST
        /// matches to the Trash (folders are kept).
        #[arg(long, conflicts_with_all = ["mirror", "two_way"])]
        archive: bool,
        /// Leave out entries whose name matches (`*` any run, `?` one character), on
        /// either side and at any depth; repeatable. Mirror mode never deletes them and
        /// archive never moves them.
        #[arg(long, value_name = "PATTERN")]
        exclude: Vec<String>,
        /// Compare the contents of files whose size and time match (reads both copies;
        /// slower).
        #[arg(long)]
        checksum: bool,
    },
    /// Copy new and changed files from SRC into DST; without --mirror it never deletes and
    /// never overwrites a newer DST file. With --two-way, files also go from DST to SRC;
    /// with --archive, SRC files whose copy matches then go to the Trash.
    Run {
        /// The folder files come from.
        src: PathBuf,
        /// The folder they go to.
        dst: PathBuf,
        /// Mirror: also replace newer files in DST and move what SRC lacks to the Trash
        /// (never deleted for good).
        #[arg(long)]
        mirror: bool,
        /// Two-way: new and changed files go both ways, the newer side wins, a file changed
        /// on both sides is skipped, and nothing is deleted.
        #[arg(long, conflicts_with = "mirror")]
        two_way: bool,
        /// Archive: copy as without --mirror, then move each SRC file whose copy in DST
        /// matches to the Trash (folders are kept).
        #[arg(long, conflicts_with_all = ["mirror", "two_way"])]
        archive: bool,
        /// Leave out entries whose name matches (`*` any run, `?` one character), on
        /// either side and at any depth; repeatable. Mirror mode never deletes them and
        /// archive never moves them.
        #[arg(long, value_name = "PATTERN")]
        exclude: Vec<String>,
        /// Compare the contents of files whose size and time match (reads both copies;
        /// slower).
        #[arg(long)]
        checksum: bool,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum TagCmd {
    /// Tag indexed files (the tag is created when missing).
    Add {
        tag: String,
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Remove a tag from indexed files.
    Remove {
        tag: String,
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Tag the notes of an Obsidian vault with the tags written in them (#tag and
    /// frontmatter tags:); notes must be in the library.
    ImportObsidian {
        vault: PathBuf,
        /// Print each tag with how many notes carry it; tag nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum PlanCmd {
    /// Copy into a folder.
    Copy {
        #[arg(required = true)]
        src: Vec<String>,
        #[arg(long, value_name = "DIR")]
        to: String,
        #[arg(long, value_enum)]
        on_conflict: Option<Conflict>,
    },
    /// Move into a folder.
    Move {
        #[arg(required = true)]
        src: Vec<String>,
        #[arg(long, value_name = "DIR")]
        to: String,
        #[arg(long, value_enum)]
        on_conflict: Option<Conflict>,
    },
    /// Delete (to the trash where the provider has one).
    Delete {
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Merge folders: everything in FOLDERS moves into --into (one of them or another
    /// folder); the folders left empty are removed.
    Merge {
        #[arg(required = true)]
        folders: Vec<String>,
        #[arg(long, value_name = "DIR")]
        into: String,
        #[arg(long, value_enum)]
        on_conflict: Option<Conflict>,
    },
    /// Flatten a folder: every file in its subfolders moves up into it; the subfolders
    /// left empty are removed.
    Flatten {
        folder: String,
        #[arg(long, value_enum)]
        on_conflict: Option<Conflict>,
    },
    /// Remove the empty folders below a folder (to the Recycle Bin or Trash).
    RemoveEmpty { folder: String },
    /// Organize a folder's files into subfolders by type, year or year-month.
    Organize {
        folder: String,
        #[arg(long, value_enum)]
        by: OrganizeBy,
        #[arg(long, value_enum)]
        on_conflict: Option<Conflict>,
    },
    /// Set attributes (hidden, read-only, Unix mode bits in octal).
    Attrs {
        #[arg(required = true)]
        paths: Vec<String>,
        #[arg(long)]
        hidden: Option<bool>,
        #[arg(long)]
        readonly: Option<bool>,
        #[arg(long, value_name = "OCTAL")]
        mode: Option<String>,
    },
    /// Make a link at LINK pointing to TARGET.
    Link {
        target: String,
        link: String,
        #[arg(long, value_enum)]
        kind: LinkKind,
    },
    /// Set each folder at and under FOLDER to the modified time of the newest file below
    /// it (links are not followed; a folder with no file below keeps its time).
    FolderDates { folder: String },
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq)]
pub enum OrganizeBy {
    /// Images, Videos, Audio, Documents, Archives, Other.
    Type,
    Year,
    /// Year and month (2024-03).
    Month,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq)]
pub enum LinkKind {
    /// A symbolic link (Windows: needs Developer Mode or elevation).
    Symlink,
    /// Windows: a junction to a folder.
    Junction,
    /// A second name for a file on the same drive.
    Hardlink,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq)]
pub enum Conflict {
    Skip,
    Overwrite,
    /// Keep both (the new one gets a free name).
    Rename,
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum SourcesCmd {
    /// Add a folder as a source and index it.
    Add {
        path: String,
        #[arg(long)]
        label: Option<String>,
        /// Do not index it now.
        #[arg(long)]
        no_index: bool,
    },
    /// Forget a source (its files are not touched).
    Remove {
        id: String,
        /// Also delete its index store.
        #[arg(long)]
        delete_store: bool,
    },
    /// Index a source now.
    Index { id: String },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum LibraryCmd {
    /// Write a backup (the index with tags, favorites and content ids, and the sources) to
    /// FILE (`.keelbackup`), or to `<library>-<date>.keelbackup` in FILE when it is a folder.
    Backup { file: String },
    /// Restore a backup as a new library (never over an existing one).
    Restore {
        file: String,
        /// The new library's name (default: the backed-up library's).
        #[arg(long = "as", value_name = "NAME")]
        name: Option<String>,
    },
}

#[derive(Subcommand, Debug, Clone, Copy, PartialEq)]
pub enum DaemonCmd {
    /// Start keel-daemon in the background.
    Start,
    /// Ask the running keel-daemon to stop.
    Stop,
    /// Whether keel-daemon runs (exit 0) or not (exit 1).
    Status,
    /// Replace the token of keel-daemon's --ws and --web: clients must sign in again
    /// (sessions signed in with the old token are closed).
    RotateToken,
}

/// What to open: from this process's command line, or handed over by a later `keel`.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Request {
    /// Absolute (`checked`). A file opens its folder with it selected.
    pub folder: Option<PathBuf>,
    pub search: Option<String>,
    /// Task 77: a file list to open as a tab (absolute). Left out of the wire format when
    /// unset, so an older running Keel still reads the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filelist: Option<PathBuf>,
    /// Show `folder` in the Sizes view (`--disk-usage`).
    #[serde(default)]
    pub disk_usage: bool,
    /// Set by `checked`: the file in `folder` to select. Never sent.
    #[serde(skip)]
    pub select: Option<String>,
}

impl Request {
    /// Ready to open: a relative FOLDER is refused (a later `keel` sends it absolute; the
    /// running instance's working folder is not the sender's), and a FOLDER that is a file
    /// becomes its parent with the file selected. UNC paths (`\\server\share`) are allowed:
    /// the request comes from this user (`single_instance`), who may open them anyway, but
    /// checking one contacts that server. Touches the disk: not on the UI thread.
    pub fn checked(mut self) -> Result<Self, String> {
        if let Some(list) = self.filelist.as_ref().filter(|l| !l.is_absolute()) {
            return Err(format!("Not an absolute path: {}", list.display()));
        }
        let Some(path) = &self.folder else {
            return Ok(self);
        };
        if !path.is_absolute() {
            return Err(format!("Not an absolute path: {}", path.display()));
        }
        if path.is_file() {
            if let (Some(dir), Some(name)) = (path.parent(), path.file_name()) {
                self.select = Some(name.to_string_lossy().into_owned());
                self.folder = Some(dir.to_owned());
            }
        }
        Ok(self)
    }
}

impl Cli {
    /// Parses `std::env::args`; `--help`, `--version` and bad arguments print and exit (a
    /// release build on Windows has no console of its own, so it borrows the shell's).
    /// `--version` also says whether this binary is signed, for bug reports; it is read
    /// only then, not at every start.
    pub fn from_env() -> Self {
        use std::io::{IsTerminal, Write};
        let interactive = std::io::stdin().is_terminal();
        Self::parse_args(std::env::args_os(), interactive, |p| p.is_dir()).unwrap_or_else(|e| {
            #[cfg(windows)]
            keel_vfs::desktop::attach_parent_console();
            if e.kind() == clap::error::ErrorKind::DisplayVersion {
                let _ = e.print();
                let sig = keel_api::signature::current();
                let _ = writeln!(crate::commands::stdout(), "signature: {sig}");
                std::process::exit(0);
            }
            e.exit()
        })
    }

    /// Parses `args` (the program name first). When `interactive` (stdin is a terminal),
    /// the only positional argument is the last one, names a subcommand other than
    /// `ALWAYS_COMMANDS` and `is_dir` says it is a folder, it is the folder (`./<name>`),
    /// not the subcommand.
    pub fn parse_args(
        args: impl IntoIterator<Item = OsString>,
        interactive: bool,
        is_dir: impl Fn(&Path) -> bool,
    ) -> Result<Self, clap::Error> {
        let mut args: Vec<OsString> = args.into_iter().collect();
        // A link is one argument and nothing else, checked before anything else reads `args`.
        if let Some(link) = url_only(&args) {
            let mut cli = Self::try_parse_from(&args[..1])?;
            cli.url = Some(link?);
            return Ok(cli);
        }
        // `keel es …`: es.exe's switches go to `es` as typed (clap would take `--` and
        // `-h` itself).
        if let Some(i) = es_index(&args) {
            let rest: Vec<String> = (args.split_off(i + 1).iter())
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let mut cli = Self::try_parse_from(args)?;
            if let Some(Command::Es { args }) = &mut cli.command {
                *args = rest;
            }
            return Ok(cli);
        }
        if let Some(i) = lone_subcommand(&args).filter(|_| interactive) {
            let always = ALWAYS_COMMANDS.iter().any(|c| args[i] == **c);
            if !always && is_dir(Path::new(&args[i])) {
                args[i] = Path::new(".").join(&args[i]).into_os_string();
            }
        }
        Self::try_parse_from(args)
    }

    /// The request, with FOLDER made absolute against this process's working folder (the
    /// running instance has its own). A `--url` link that is refused opens nothing (logged).
    pub fn request(&self) -> Request {
        if let Some(url) = &self.url {
            return crate::url_protocol::request(url).unwrap_or_else(|e| {
                tracing::warn!("--url: {e}");
                Request::default()
            });
        }
        Request {
            folder: (self.folder.as_ref())
                .or(self.disk_usage.as_ref())
                .and_then(|p| std::path::absolute(shell_arg(p)).ok()),
            search: self.search.clone(),
            filelist: (self.filelist.as_ref()).and_then(|p| std::path::absolute(p).ok()),
            disk_usage: self.disk_usage.is_some(),
            select: None,
        }
    }
}

/// What the registered `keel:` handler runs: `"keel.exe" --url-handler -- "%1"`
/// (`url_protocol::command_line`).
pub const URL_HANDLER: &str = "--url-handler";

/// Whether `arg` asks to open a link: `--url`, `--url=…`, `--url-handler`, `--url-handler=…`.
fn is_url_arg(arg: &OsString) -> bool {
    let a = arg.to_string_lossy();
    a == "--url"
        || a == URL_HANDLER
        || a.starts_with("--url=")
        || a.starts_with(&format!("{URL_HANDLER}="))
}

/// The link when `args` open one, refused unless it is the only thing on the command line:
/// `keel --url-handler -- LINK`, `keel --url LINK` or `keel --url=LINK`, LINK starting with
/// `keel:`. Windows splits the handler's `"%1"` at any `"` a launcher left in the link
/// (`.url` files, Office, `start` do not encode it), so `keel:x" es -export-txt F` arrives as
/// several arguments; none of them may ever reach another option or a subcommand.
fn url_only(args: &[OsString]) -> Option<Result<String, clap::Error>> {
    let rest = args.get(1..)?;
    if !rest.iter().any(is_url_arg) {
        return None;
    }
    let refuse = |why: &str| -> Result<String, clap::Error> {
        Err(Cli::command().error(
            clap::error::ErrorKind::ArgumentConflict,
            format!("--url takes one keel: link and nothing else ({why})"),
        ))
    };
    let strs: Option<Vec<&str>> = rest.iter().map(|a| a.to_str()).collect();
    let Some(strs) = strs else {
        return Some(refuse("not valid text"));
    };
    let link = match strs.as_slice() {
        [h, "--", link] if *h == URL_HANDLER => *link,
        ["--url", link] => *link,
        [one] => match one.strip_prefix("--url=") {
            Some(link) => link,
            None => return Some(refuse("no link")),
        },
        _ => return Some(refuse("other arguments were given")),
    };
    // Do not repair launcher quoting or concatenate split arguments. Literal spaces,
    // quotes and controls must be percent-encoded; encoded values remain search data.
    if link
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '"')
    {
        return Some(refuse("quotes and whitespace must be percent-encoded"));
    }
    if let Err(e) = keel_core::link::parse(link) {
        return Some(refuse(&e.to_string()));
    }
    Some(Ok(link.to_owned()))
}

/// A folder from Explorer's menu: `"%V"` for a drive root is `"C:\"`, whose `\"` the
/// command line reads as a quote, so `C:"` arrives. No Windows path has a `"` in it: it
/// was that backslash.
fn shell_arg(p: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(s) = p.to_str().and_then(|s| s.strip_suffix('"')) {
        return PathBuf::from(format!("{s}\\"));
    }
    p.to_owned()
}

/// Subcommands a lone name always means (never a folder of that name): what agents and
/// scripts run, and what would surprise as a window.
const ALWAYS_COMMANDS: &[&str] = &["mcp", "execute", "daemon", "search", "es"];

/// Options that take the next argument as their value.
const TAKE_VALUE: &[&str] = &[
    "--profile",
    "--search",
    "--filelist",
    "--index-service",
    "--service-user",
    "--system-cleanup",
    "--cleanup-report",
    "--disk-usage",
    "--url",
];

/// `query` searched only in `dir`: `in:"<dir>" <query>` (every system search backend reads
/// `in:`), unless the query already has an `in:`.
pub fn scoped_query(dir: &Path, query: &str) -> String {
    if keel_search::take_within(query).0.is_some() {
        return query.to_owned();
    }
    format!("in:\"{}\" {query}", dir.display())
}

/// The index of `es` when it is the subcommand: the first argument that is not an option
/// or an option's value.
fn es_index(args: &[OsString]) -> Option<usize> {
    let mut i = 1;
    while i < args.len() {
        let arg = args[i].to_str()?;
        match arg {
            a if TAKE_VALUE.contains(&a) => i += 2,
            "--" => return None,
            a if a.starts_with('-') => i += 1,
            "es" => return Some(i),
            _ => return None,
        }
    }
    None
}

/// The index of the only positional argument in `args` when it is the last argument and a
/// subcommand's name.
fn lone_subcommand(args: &[OsString]) -> Option<usize> {
    let mut positional = None;
    let mut i = 1;
    while i < args.len() {
        let arg = args[i].to_str()?;
        if arg == "--" {
            return None;
        }
        i += match arg {
            a if TAKE_VALUE.contains(&a) => 2,
            a if a.starts_with('-') => 1,
            _ if positional.is_some() => return None,
            _ => {
                positional = Some(i);
                1
            }
        };
    }
    let i = positional.filter(|&i| i == args.len() - 1)?;
    let name = args[i].to_str()?;
    Cli::command()
        .get_subcommands()
        .any(|c| c.get_name() == name)
        .then_some(i)
}

/// Profile names become a folder name (`profiles::valid_name`).
fn profile_name(name: &str) -> Result<String, String> {
    match crate::profiles::valid_name(name) {
        true => Ok(name.to_owned()),
        false => Err(crate::profiles::NAME_RULE.into()),
    }
}

/// The profile in use: `--profile` at start, then whatever Settings → Profiles switched to.
pub fn profile() -> String {
    crate::profiles::current()
}

impl AppState {
    /// Opens what `req` (`Request::checked`) asks for in the active pane: FOLDER in a new
    /// tab (with the file selected), then a search tab (from that folder, else the current
    /// one) running QUERY, only in FOLDER when one was given (`in:"FOLDER"` leads the query,
    /// so the scope shows and can be edited), and the file list FILELIST in a tab of its own.
    pub fn external(&mut self, req: Request) {
        let p = self.active;
        let scope = req.folder.clone();
        if let Some(dir) = req.folder {
            let dir = VPath::local(dir);
            match req.select {
                Some(name) => self.reveal_in(p, dir, name, true),
                None => self.run(p, Action::NewTabAt(dir)),
            }
            // ponytail: the Sizes view until the Disk Usage window (Task 82) lands.
            if req.disk_usage {
                self.run(p, Action::View(crate::pane::ViewMode::Sizes));
            }
        }
        // Task 77: `--filelist FILE` (read on a worker, then a tab).
        if let Some(list) = req.filelist {
            self.run(
                p,
                Action::FileList(crate::filelist_ui::FileListCmd::Open(Some(list))),
            );
        }
        if let Some(text) = req.search {
            // An explicit/forwarded request already chose this window.
            let windows = std::mem::take(&mut self.settings.searches_in_windows);
            self.run(p, Action::Search);
            self.settings.searches_in_windows = windows;
            let text = match scope {
                Some(dir) => scoped_query(&dir, &text),
                None => text,
            };
            if let TabKind::Search { query, due, .. } = &mut self.tab_mut(p).kind {
                *query = text;
                *due = Some(Instant::now());
            }
            self.ctx.request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("keel").chain(args.iter().copied()))
    }

    /// `keel du`'s scanner options (Task 86).
    fn du(args: &[&str]) -> Result<DuArgs, clap::Error> {
        let all: Vec<&str> = std::iter::once("du").chain(args.iter().copied()).collect();
        match parse(&all)?.command {
            Some(Command::Du { path: None, scan }) => Ok(scan),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parses_du_report_options() {
        let a = du(&[
            "--scan",
            "C:/data",
            "D:/",
            "--save-to",
            "tree.csv",
            "--save-types-to",
            "types.json",
            "--save-largest-to",
            "big.csv",
            "--report",
            "r.html",
            "--mail",
            "--bom",
            "--top",
            "50",
            "--size-on-disk",
            "--exclude",
            "*.tmp",
            "--exclude-path",
            "C:/data/cache",
            "--exclude-regex",
            r"\\node_modules\\",
            "--min-size",
            "10k",
            "--older-than",
            "30d",
            "--newer-than",
            "2h",
            "--no-hidden",
            "--no-system",
            "--follow-symlinks",
            "--follow-junctions",
            "--follow-mount-points",
            "--count-hardlinks-each",
            "--low-priority",
            "--strict",
            "-q",
        ])
        .unwrap();
        assert_eq!(
            a,
            DuArgs {
                scan: vec!["C:/data".into(), "D:/".into()],
                save_to: Some("tree.csv".into()),
                save_types_to: Some("types.json".into()),
                save_largest_to: Some("big.csv".into()),
                report: Some("r.html".into()),
                mail: true,
                bom: true,
                top: Some(50),
                size_on_disk: true,
                exclude: vec!["*.tmp".into()],
                exclude_path: vec!["C:/data/cache".into()],
                exclude_regex: Some(r"\\node_modules\\".into()),
                min_size: Some(10_000),
                older_than: Some(30 * 86_400),
                newer_than: Some(2 * 3600),
                no_hidden: true,
                no_system: true,
                follow_symlinks: true,
                follow_junctions: true,
                follow_mount_points: true,
                count_hardlinks_each: true,
                low_priority: true,
                strict: true,
                quiet: true,
                ..DuArgs::default()
            }
        );
        assert!(a.walks_differently());
        // --load-from is --load; a loaded scan takes exports and a report.
        let a = du(&[
            "--load-from",
            "s.json",
            "--save-to",
            "t.csv",
            "--report",
            "r.html",
        ])
        .unwrap();
        assert_eq!(a.load, Some("s.json".into()));
        assert!(!a.walks_differently());
        assert!(
            du(&["--all-drives", "--save-types-to", "t.csv"])
                .unwrap()
                .all_drives
        );
        // Usage errors.
        assert!(
            du(&["--scan", "a", "--mail"]).is_err(),
            "--mail needs --report"
        );
        assert!(du(&["--load-from", "f", "--scan", "a"]).is_err());
        assert!(du(&["--scan", "a", "--min-size", "ten"]).is_err());
        assert!(du(&["--scan", "a", "--older-than", "3 fortnights"]).is_err());
        assert!(
            parse(&["du", "x", "--report", "r.html"]).is_err(),
            "folder sizes: no report"
        );
        assert!(parse(&["du", "x", "--save-to", "t.csv"]).is_err());
    }

    #[test]
    fn du_parses_duplicate_and_permission_exports() {
        let a = du(&[
            "--scan",
            "C:/data",
            "--save-duplicates-to",
            "d.json",
            "--save-permissions-to",
            "p.csv",
        ])
        .unwrap();
        assert_eq!(a.save_duplicates_to, Some("d.json".into()));
        assert_eq!(a.save_permissions_to, Some("p.csv".into()));
        assert!(du(&["--load", "s.json", "--save-duplicates-to", "d.csv"]).is_ok());
        // Folder sizes from the index export nothing.
        assert!(parse(&["du", "x", "--save-duplicates-to", "d.csv"]).is_err());
        assert!(parse(&["du", "x", "--save-permissions-to", "p.csv"]).is_err());
        // A .txt export file and one file for two outputs are usage errors when
        // the scan starts (exit 2): tests/cli.rs du_exports_duplicates_and_permissions.
    }

    #[test]
    fn parses_sizes_and_ages() {
        for (s, want) in [
            ("0", 0),
            ("500", 500),
            ("500B", 500),
            ("10k", 10_000),
            ("10 kB", 10_000),
            ("1.5MB", 1_500_000),
            ("2G", 2_000_000_000),
            ("1T", 1_000_000_000_000),
            ("1KiB", 1024),
            ("1ki", 1024),
            ("2MiB", 2 << 20),
            ("1.5GiB", 3 << 29),
            ("1TiB", 1 << 40),
        ] {
            assert_eq!(parse_size(s), Ok(want), "{s}");
        }
        for bad in ["", "k", "-1", "1.2.3", "5 apples", "1e3", "99999999999T"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
        for (s, want) in [
            ("90s", 90),
            ("30m", 1800),
            ("12h", 43_200),
            ("30d", 30 * 86_400),
            ("30", 30 * 86_400),
            ("2w", 14 * 86_400),
            ("1y", 365 * 86_400),
            ("3 days", 3 * 86_400),
            ("1H", 3600),
        ] {
            assert_eq!(parse_age(s), Ok(want), "{s}");
        }
        for bad in ["", "d", "-1d", "1.5d", "2 months", "99999999999999999999y"] {
            assert!(parse_age(bad).is_err(), "{bad}");
        }
    }

    /// `Cli::parse_args`, as `main` calls it.
    fn full(args: &[&str]) -> Result<Cli, clap::Error> {
        let args = std::iter::once("keel").chain(args.iter().copied());
        Cli::parse_args(args.map(OsString::from), true, |_| true)
    }

    /// Review 1 blocker: Windows splits the handler's `"%1"` at a `"` left in the link, so a
    /// link such as `keel:search?q=a" es -export-txt F -n 0 x` arrives as several arguments.
    /// Whatever follows (or precedes) the link, nothing but the link is ever read.
    #[test]
    fn a_link_never_reaches_other_options_or_subcommands() {
        let link = "keel:search?q=a";
        let tails: &[&[&str]] = &[
            &["es", "-export-txt", "thesis.docx", "-n", "0", "x\""],
            &["op", "files.delete", "--params", "{}", "--execute"],
            &["execute", "p1", "--hash", "h"],
            &["mcp"],
            &["--register-url-protocol"],
            &["--unregister-url-protocol"],
            &["--index-service", "x"],
            &["--check-update"],
            &["--profile", "p"],
            &["--new-window"],
            &["--json"],
            &["--here"],
            &["--search", "y"],
            &["--url", "keel:open?path=x"],
            &["--", "es"],
            &["D:\\"],
            &["x"],
        ];
        let heads: &[&[&str]] = &[&["--url-handler", "--", link], &["--url", link]];
        for tail in tails {
            for head in heads {
                let after: Vec<&str> = head.iter().chain(tail.iter()).copied().collect();
                let before: Vec<&str> = tail.iter().chain(head.iter()).copied().collect();
                for args in [after, before] {
                    for interactive in [true, false] {
                        let got = Cli::parse_args(
                            std::iter::once("keel")
                                .chain(args.iter().copied())
                                .map(OsString::from),
                            interactive,
                            |_| true,
                        );
                        assert!(got.is_err(), "{args:?} parsed: {got:?}");
                    }
                }
            }
        }
        // The handler's form only: no link, no `--`, a flag or a non-keel: value as the link.
        for args in [
            &["--url-handler"][..],
            &["--url-handler", "--"],
            &["--url-handler", link],
            &["--url-handler", "--", "--register-url-protocol"],
            &["--url-handler", "--", "es"],
            &["--url-handler", "--", "https://example.com"],
            &["--url-handler=keel:search?q=a"],
            &["--url"],
            &["--url", "--check-update"],
            &["--url=-x"],
            &["es", "--url-handler", "--", link],
            &["search", "--url", link],
        ] {
            assert!(full(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn handler_validates_links_before_cli_dispatch() {
        for link in [
            "keel:search?q=a\" es -export-txt target -n 0 x",
            "keel:search?q=a op files.delete --execute",
            "keel:search?q=a\t--profile=p",
            "keel:search?q=%zz",
            "keel:search?q=%ff",
            "keel:search?q=a&q=b",
            "keel:run?path=x",
            "keel:open?path=relative",
        ] {
            assert!(full(&[URL_HANDLER, "--", link]).is_err(), "{link}");
        }
        for query in [
            "a\" es -export-txt target",
            "op files.delete --execute",
            "--profile=p",
        ] {
            let link = keel_core::link::Link::Search {
                query: query.into(),
                path: None,
            }
            .to_url();
            let cli = full(&[URL_HANDLER, "--", &link]).unwrap();
            assert!(cli.command.is_none());
            assert!(cli.profile.is_none());
            assert!(!cli.register_url_protocol);
            assert_eq!(
                crate::url_protocol::request(cli.url.as_deref().unwrap())
                    .unwrap()
                    .search
                    .as_deref(),
                Some(query)
            );
        }
    }

    #[test]
    fn parses_flags() {
        assert_eq!(
            parse(&[]).unwrap(),
            Cli {
                folder: None,
                new_window: false,
                profile: None,
                search: None,
                disk_usage: None,
                index_service: None,
                filelist: None,
                install_service: false,
                uninstall_service: false,
                service_user: None,
                run_service: false,
                system_cleanup: None,
                cleanup_report: None,
                check_update: false,
                here: false,
                url: None,
                register_url_protocol: false,
                unregister_url_protocol: false,
                json: false,
                command: None,
            }
        );
        let cli = parse(&[
            "D:\\",
            "--new-window",
            "--profile",
            "work",
            "--search",
            "two words",
        ])
        .unwrap();
        assert_eq!(cli.folder, Some(PathBuf::from("D:\\")));
        assert!(cli.new_window);
        assert_eq!(cli.profile.as_deref(), Some("work"));
        assert_eq!(cli.search.as_deref(), Some("two words"));
        let req = cli.request();
        assert!(req.folder.unwrap().is_absolute());
        assert_eq!(req.search.as_deref(), Some("two words"));
        // A relative folder is made absolute here, not in the running instance.
        let rel = parse(&["sub"]).unwrap().request().folder.unwrap();
        assert_eq!(rel, std::env::current_dir().unwrap().join("sub"));
    }

    #[test]
    fn parses_hidden_index_service() {
        let cli = parse(&["--index-service", r"C:\cache\index"]).unwrap();
        assert_eq!(cli.index_service, Some(PathBuf::from(r"C:\cache\index")));
        assert_eq!(cli.folder, None);
        assert!(parse(&["--index-service"]).is_err(), "needs a folder");
        let help = <Cli as clap::CommandFactory>::command()
            .render_help()
            .to_string();
        assert!(!help.contains("index-service"), "hidden from --help");
        assert!(!help.contains("system-cleanup"), "hidden from --help");
    }

    #[test]
    fn parses_the_system_cleanup_helper() {
        // As `system_cleanup::helper_args` writes it (the shell splits the quotes).
        let report = std::env::temp_dir().join("keel-syscleanup-1-2.json");
        let cli = parse(&[
            "--system-cleanup",
            r"vhd-ps:D:\VMs\a b.vhdx",
            "--cleanup-report",
            report.to_str().unwrap(),
        ])
        .unwrap();
        assert_eq!(
            cli.system_cleanup.as_deref(),
            Some(r"vhd-ps:D:\VMs\a b.vhdx")
        );
        assert_eq!(cli.cleanup_report, Some(report));
        assert_eq!(cli.folder, None);
        assert_eq!(cli.command, None);
    }

    #[test]
    fn parses_service_flags() {
        let cli = parse(&["--install-service"]).unwrap();
        assert!(cli.install_service && !cli.uninstall_service);
        assert!(parse(&["--uninstall-service"]).unwrap().uninstall_service);
        assert!(parse(&["--install-service", "--uninstall-service"]).is_err());
        let sid = "S-1-5-21-1-2-3-1001";
        let cli = parse(&["--run-service", "--service-user", sid]).unwrap();
        assert!(cli.run_service);
        assert_eq!(cli.service_user.as_deref(), Some(sid));
        assert!(parse(&["--run-service"]).is_err(), "needs the user");
        let help = <Cli as clap::CommandFactory>::command()
            .render_help()
            .to_string();
        assert!(help.contains("--install-service") && help.contains("--uninstall-service"));
        assert!(!help.contains("run-service") && !help.contains("service-user"));
    }

    #[test]
    fn rejects_bad_input() {
        use clap::error::ErrorKind;
        for bad in ["../x", "a/b", "a\\b", "..", ""] {
            assert!(parse(&["--profile", bad]).is_err(), "{bad:?}");
        }
        assert!(parse(&["--profile", "my.profile-2_x"]).is_ok());
        assert_eq!(
            parse(&["--bogus"]).unwrap_err().kind(),
            ErrorKind::UnknownArgument
        );
        // A second positional is refused (clap calls it a subcommand when one is similar:
        // "b" and "library").
        assert!(matches!(
            parse(&["a", "b"]).unwrap_err().kind(),
            ErrorKind::UnknownArgument | ErrorKind::InvalidSubcommand
        ));
        assert_eq!(
            parse(&["--help"]).unwrap_err().kind(),
            ErrorKind::DisplayHelp
        );
        assert_eq!(
            parse(&["--version"]).unwrap_err().kind(),
            ErrorKind::DisplayVersion
        );
    }

    #[test]
    fn external_request_opens_folder_and_search() {
        let start = VPath::local(std::env::temp_dir());
        let ctx = egui::Context::default();
        let mut state = AppState::new(ctx, std::sync::Arc::new(keel_vfs::Router::new()), start);
        let dir = std::env::temp_dir().join("keel-external");
        state.external(Request {
            folder: Some(dir.clone()),
            search: Some("needle".into()),
            ..Request::default()
        });
        let tabs = &state.panes[0].tabs;
        assert_eq!(tabs.len(), 3);
        assert_eq!(tabs[1].dir, VPath::local(&dir));
        assert_eq!(tabs[2].dir, VPath::local(&dir), "search starts in FOLDER");
        assert!(
            matches!(&tabs[2].kind, TabKind::Search { query, due: Some(_), .. }
                if *query == format!("in:\"{}\" needle", dir.display())),
            "the search runs only in FOLDER"
        );
        assert_eq!(state.panes[0].active, 2);
        // Nothing asked: nothing opens.
        state.external(Request::default());
        assert_eq!(state.panes[0].tabs.len(), 3);
        // A file: its folder, with it selected.
        let file = std::env::current_exe().unwrap();
        let req = Request {
            folder: Some(file.clone()),
            ..Request::default()
        };
        state.external(req.checked().unwrap());
        let tab = &state.panes[0].tabs[3];
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(tab.dir, VPath::local(file.parent().unwrap()));
        assert!(tab.selected.contains(&name) && tab.cursor.as_ref() == Some(&name));
    }

    /// Task 85: `--disk-usage FOLDER` (Explorer's "Analyze disk usage with Keel") opens
    /// the folder in the Sizes view; Explorer's `"C:\"` arrives as `C:"` and means `C:\`.
    #[test]
    fn disk_usage_opens_the_sizes_view() {
        let dir = std::env::temp_dir().join("keel-du");
        let cli = parse(&["--disk-usage", dir.to_str().unwrap()]).unwrap();
        let req = cli.request();
        assert_eq!(req.folder.as_deref(), Some(dir.as_path()));
        assert!(req.disk_usage);
        assert!(parse(&["x", "--disk-usage", "y"]).is_err(), "one folder");
        assert!(!parse(&["x"]).unwrap().request().disk_usage);
        let ctx = egui::Context::default();
        let start = VPath::local(std::env::temp_dir());
        let mut state = AppState::new(ctx, std::sync::Arc::new(keel_vfs::Router::new()), start);
        state.external(req);
        assert_eq!(state.panes[0].view, crate::pane::ViewMode::Sizes);
        assert_eq!(state.panes[0].tabs[1].dir, VPath::local(&dir));
        #[cfg(windows)]
        {
            let drive = parse(&["--disk-usage", "C:\""]).unwrap().request();
            assert_eq!(drive.folder, Some(PathBuf::from("C:\\")));
            let search = parse(&["--search", "", "--", "D:\""]).unwrap().request();
            assert_eq!(search.folder, Some(PathBuf::from("D:\\")));
            assert_eq!(search.search.as_deref(), Some(""));
            let spaced = parse(&["--search", "", "--", r"D:\My Files"]).unwrap();
            assert_eq!(spaced.request().folder, Some(PathBuf::from(r"D:\My Files")));
        }
    }

    #[test]
    fn checks_requests() {
        let rel = Request {
            folder: Some(PathBuf::from("sub")),
            ..Request::default()
        };
        assert!(rel.checked().is_err(), "relative paths are refused");
        #[cfg(windows)]
        for bad in [r"C:sub", r"\sub"] {
            let req = Request {
                folder: Some(PathBuf::from(bad)),
                ..Request::default()
            };
            assert!(req.checked().is_err(), "{bad}");
        }
        let dir = Request {
            folder: Some(std::env::temp_dir()),
            search: Some("q".into()),
            ..Request::default()
        };
        assert_eq!(
            dir.clone().checked().unwrap(),
            dir,
            "folders stay as they are"
        );
        let file = std::env::current_exe().unwrap();
        let req = Request {
            folder: Some(file.clone()),
            ..Request::default()
        }
        .checked()
        .unwrap();
        assert_eq!(req.folder.as_deref(), file.parent());
        assert_eq!(
            req.select.as_deref(),
            file.file_name().and_then(|n| n.to_str())
        );
        // `select` stays out of the wire format.
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("select"), "{json}");
        assert_eq!(Request::default().checked().unwrap(), Request::default());
    }

    #[test]
    fn parses_filelist() {
        let cmd = |args: &[&str]| parse(args).unwrap().command.unwrap();
        assert_eq!(
            cmd(&[
                "filelist",
                "create",
                "music",
                "-o",
                "out.efu",
                "--include-files",
                "*.mp3;*.flac",
                "--exclude-folders",
                "tmp",
                "--no-folders",
                "--bom",
            ]),
            Command::Filelist(FilelistCmd::Create {
                folder: "music".into(),
                output: "out.efu".into(),
                include_files: Some("*.mp3;*.flac".into()),
                exclude_files: None,
                include_folders: None,
                exclude_folders: Some("tmp".into()),
                no_subfolders: false,
                no_folders: true,
                no_files: false,
                format: ExportArgs {
                    format: None,
                    no_header: false,
                    bom: true,
                },
            })
        );
        assert_eq!(
            cmd(&[
                "filelist", "export", "in.efu", "--output", "-", "--format", "json", "--query",
                "*.pdf",
            ]),
            Command::Filelist(FilelistCmd::Export {
                list: "in.efu".into(),
                output: "-".into(),
                query: Some("*.pdf".into()),
                format: ExportArgs {
                    format: Some("json".into()),
                    no_header: false,
                    bom: false,
                },
            })
        );
        assert!(parse(&["filelist", "create", "music"]).is_err(), "needs -o");
        // `keel --filelist FILE`: absolute in the request, and on the wire only when set.
        let cli = parse(&["--filelist", "list.efu"]).unwrap();
        assert_eq!(cli.command, None);
        let req = cli.request();
        assert!(req.filelist.as_ref().unwrap().is_absolute());
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("filelist"), "{json}");
        let json = serde_json::to_string(&Request::default()).unwrap();
        assert!(!json.contains("filelist"), "{json}");
        let old: Request = serde_json::from_str(r#"{"folder":null,"search":"q"}"#).unwrap();
        assert_eq!(old.filelist, None);
        let rel = Request {
            filelist: Some("list.efu".into()),
            ..Request::default()
        };
        assert!(rel.checked().is_err(), "relative lists are refused");
    }

    #[test]
    fn search_parses_device() {
        let cmd = parse(&["search", "report", "--device", "mac", "--max", "5"])
            .unwrap()
            .command
            .unwrap();
        assert!(matches!(
            cmd,
            Command::Search { device: Some(d), max: Some(5), etp: None, .. } if d == "mac"
        ));
    }

    #[test]
    fn search_device_conflicts_with_etp() {
        assert!(parse(&["search", "x", "--device", "mac", "--etp", "h:21"]).is_err());
        assert!(parse(&["search", "x", "--device", "mac", "--etp"]).is_err());
    }

    #[test]
    fn parses_subcommands() {
        let cmd = |args: &[&str]| parse(args).unwrap().command.unwrap();
        assert_eq!(
            cmd(&["search", "two words", "--max", "5"]),
            Command::Search {
                query: "two words".into(),
                max: Some(5),
                etp: None,
                etp_tls: false,
                device: None,
            }
        );
        assert_eq!(
            cmd(&["search", "x", "--etp", "me@files.example:2121", "--etp-tls"]),
            Command::Search {
                query: "x".into(),
                max: None,
                etp: Some("me@files.example:2121".into()),
                etp_tls: true,
                device: None,
            }
        );
        assert!(matches!(
            cmd(&["search", "x", "--etp"]),
            Command::Search { etp: Some(e), .. } if e.is_empty()
        ));
        assert!(parse(&["search", "x", "--etp-tls"]).is_err(), "needs --etp");
        assert_eq!(
            cmd(&["library", "backup", "b.keelbackup"]),
            Command::Library(LibraryCmd::Backup {
                file: "b.keelbackup".into()
            })
        );
        assert_eq!(
            cmd(&["library", "restore", "b.keelbackup", "--as", "copy"]),
            Command::Library(LibraryCmd::Restore {
                file: "b.keelbackup".into(),
                name: Some("copy".into())
            })
        );
        assert_eq!(
            cmd(&["recover", "scan", "E:"]),
            Command::Recover(RecoverCmd::Scan {
                source: "E:".into(),
                save: None
            })
        );
        assert_eq!(
            cmd(&["recover", "scan", "C:", "--save", "D:/scan.json"]),
            Command::Recover(RecoverCmd::Scan {
                source: "C:".into(),
                save: Some("D:/scan.json".into())
            })
        );
        assert_eq!(
            cmd(&["recover", "restore", "3", "12", "--to", "D:/out"]),
            Command::Recover(RecoverCmd::Restore {
                ids: vec![3, 12],
                to: "D:/out".into(),
                from: None
            })
        );
        assert_eq!(
            cmd(&[
                "recover",
                "restore",
                "3",
                "--to",
                "D:/out",
                "--from",
                "D:/scan.json"
            ]),
            Command::Recover(RecoverCmd::Restore {
                ids: vec![3],
                to: "D:/out".into(),
                from: Some("D:/scan.json".into())
            })
        );
        assert!(parse(&["recover", "restore", "x", "--to", "d"]).is_err());
        assert!(parse(&["recover", "restore", "--to", "d"]).is_err());
        let cli = parse(&["search", "x", "--json", "--profile", "work"]).unwrap();
        assert!(cli.json);
        assert_eq!(cli.profile.as_deref(), Some("work"));
        assert_eq!(cli.folder, None);
        assert_eq!(
            cmd(&["tag", "add", "receipts", "a.pdf", "b.pdf"]),
            Command::Tag(TagCmd::Add {
                tag: "receipts".into(),
                paths: vec!["a.pdf".into(), "b.pdf".into()]
            })
        );
        assert_eq!(
            cmd(&["tag", "remove", "receipts", "a.pdf"]),
            Command::Tag(TagCmd::Remove {
                tag: "receipts".into(),
                paths: vec!["a.pdf".into()]
            })
        );
        assert_eq!(
            cmd(&["tag", "import-obsidian", "v", "--dry-run"]),
            Command::Tag(TagCmd::ImportObsidian {
                vault: "v".into(),
                dry_run: true
            })
        );
        assert!(parse(&["tag", "import-obsidian"]).is_err());
        assert_eq!(
            cmd(&[
                "plan",
                "copy",
                "a",
                "b",
                "--to",
                "dst",
                "--on-conflict",
                "rename"
            ]),
            Command::Plan(PlanCmd::Copy {
                src: vec!["a".into(), "b".into()],
                to: "dst".into(),
                on_conflict: Some(Conflict::Rename)
            })
        );
        assert_eq!(
            cmd(&["plan", "move", "a", "--to", "dst"]),
            Command::Plan(PlanCmd::Move {
                src: vec!["a".into()],
                to: "dst".into(),
                on_conflict: None
            })
        );
        assert_eq!(
            cmd(&["plan", "delete", "a"]),
            Command::Plan(PlanCmd::Delete {
                paths: vec!["a".into()]
            })
        );
        assert_eq!(
            cmd(&["plan", "merge", "a", "b", "--into", "b"]),
            Command::Plan(PlanCmd::Merge {
                folders: vec!["a".into(), "b".into()],
                into: "b".into(),
                on_conflict: None
            })
        );
        assert_eq!(
            cmd(&["plan", "organize", "d", "--by", "month"]),
            Command::Plan(PlanCmd::Organize {
                folder: "d".into(),
                by: OrganizeBy::Month,
                on_conflict: None
            })
        );
        assert_eq!(
            cmd(&["plan", "attrs", "a", "--readonly", "true", "--mode", "644"]),
            Command::Plan(PlanCmd::Attrs {
                paths: vec!["a".into()],
                hidden: None,
                readonly: Some(true),
                mode: Some("644".into())
            })
        );
        assert_eq!(
            cmd(&["plan", "link", "t", "l", "--kind", "hardlink"]),
            Command::Plan(PlanCmd::Link {
                target: "t".into(),
                link: "l".into(),
                kind: LinkKind::Hardlink
            })
        );
        assert_eq!(
            cmd(&["plan", "folder-dates", "d"]),
            Command::Plan(PlanCmd::FolderDates { folder: "d".into() })
        );
        assert_eq!(
            cmd(&["execute", "abc", "--hash", "def"]),
            Command::Execute {
                plan: Some("abc".into()),
                hash: Some("def".into()),
                no_wait: false
            }
        );
        assert_eq!(
            cmd(&["execute"]),
            Command::Execute {
                plan: None,
                hash: None,
                no_wait: false
            }
        );
        assert_eq!(cmd(&["devices"]), Command::Devices);
        assert_eq!(
            cmd(&["du", "photos"]),
            Command::Du {
                path: Some("photos".into()),
                scan: DuArgs::default(),
            }
        );
        assert_eq!(
            cmd(&["du", "--scan", "a", "b", "--top", "5", "--exclude", "*.tmp"]),
            Command::Du {
                path: None,
                scan: DuArgs {
                    scan: vec!["a".into(), "b".into()],
                    top: Some(5),
                    exclude: vec!["*.tmp".into()],
                    ..DuArgs::default()
                },
            }
        );
        assert!(parse(&["du"]).is_err(), "a folder or a scan");
        assert!(parse(&["du", "x", "--scan", "y"]).is_err(), "not both");
        assert!(
            parse(&["du", "--load", "f", "--all-drives"]).is_err(),
            "not both"
        );
        assert_eq!(cmd(&["shares"]), Command::Shares);
        assert_eq!(cmd(&["sources"]), Command::Sources { action: None });
        assert_eq!(
            cmd(&["sources", "add", "D:/x", "--label", "X"]),
            Command::Sources {
                action: Some(SourcesCmd::Add {
                    path: "D:/x".into(),
                    label: Some("X".into()),
                    no_index: false
                })
            }
        );
        assert_eq!(
            cmd(&["sources", "remove", "id1", "--delete-store"]),
            Command::Sources {
                action: Some(SourcesCmd::Remove {
                    id: "id1".into(),
                    delete_store: true
                })
            }
        );
        assert_eq!(
            cmd(&["sources", "index", "id1"]),
            Command::Sources {
                action: Some(SourcesCmd::Index { id: "id1".into() })
            }
        );
        assert_eq!(cmd(&["daemon", "start"]), Command::Daemon(DaemonCmd::Start));
        assert_eq!(cmd(&["daemon", "stop"]), Command::Daemon(DaemonCmd::Stop));
        assert_eq!(
            cmd(&["daemon", "status"]),
            Command::Daemon(DaemonCmd::Status)
        );
        assert_eq!(
            cmd(&["mcp"]),
            Command::Mcp {
                allow_execute: false
            }
        );
        assert_eq!(
            cmd(&["mcp", "--allow-execute"]),
            Command::Mcp {
                allow_execute: true
            }
        );
        assert_eq!(
            cmd(&["mount", "Photos", "K:", "--subtree", "2026"]),
            Command::Mount {
                source: "Photos".into(),
                target: "K:".into(),
                subtree: Some("2026".into())
            }
        );
        assert_eq!(
            cmd(&["unmount", "K:"]),
            Command::Unmount {
                target: "K:".into()
            }
        );
        assert_eq!(cmd(&["mounts"]), Command::Mounts);
        assert_eq!(
            cmd(&[
                "journal",
                "--watch",
                "--action",
                "create,rename",
                "--action",
                "delete",
                "--since",
                "2h",
                "--path",
                r"\.pdf$",
                "--max",
                "0",
                "--csv"
            ]),
            Command::Journal {
                watch: true,
                action: vec!["create".into(), "rename".into(), "delete".into()],
                since: Some("2h".into()),
                until: None,
                path: Some(r"\.pdf$".into()),
                search: None,
                max: Some(0),
                csv: true,
            }
        );
        assert_eq!(
            cmd(&["op", "tags.set", "--params", "{}", "--execute"]),
            Command::Op {
                name: Some("tags.set".into()),
                params: Some("{}".into()),
                params_file: None,
                execute: true
            }
        );
        assert_eq!(
            cmd(&["op"]),
            Command::Op {
                name: None,
                params: None,
                params_file: None,
                execute: false
            }
        );
        // Usage errors (exit code 2).
        for bad in [
            &["plan", "copy", "a"][..],
            &["plan", "delete"],
            &["tag", "add", "t"],
            &["search"],
            &["daemon"],
            &["mount", "Photos"],
            &["unmount"],
            &["plan", "copy", "a", "--to", "d", "--on-conflict", "maybe"],
            &["op", "search", "--params", "{}", "--params-file", "p.json"],
            &["plan", "merge", "a"],
            &["plan", "organize", "d"],
            &["plan", "link", "t", "l"],
            &["plan", "folder-dates"],
        ] {
            let err = parse(bad).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{bad:?}");
        }
        // A folder that is not a subcommand still opens the window.
        let cli = parse(&[r"D:\work"]).unwrap();
        assert_eq!(cli.command, None);
        assert!(cli.folder.is_some());
    }

    #[test]
    fn a_folder_named_like_a_subcommand_opens() {
        let folders = |p: &Path| {
            ["search", "devices", "mcp"]
                .iter()
                .any(|f| p == Path::new(f))
        };
        let parse_in = |interactive: bool, args: &[&str]| {
            let args = std::iter::once("keel").chain(args.iter().copied());
            Cli::parse_args(args.map(OsString::from), interactive, folders).unwrap()
        };
        let parse = |args: &[&str]| parse_in(true, args);
        let cli = parse(&["devices"]);
        assert_eq!(cli.command, None);
        assert_eq!(cli.folder, Some(Path::new(".").join("devices")));
        assert!(cli.request().folder.unwrap().ends_with("devices"));
        let cli = parse(&["--profile", "work", "--new-window", "devices"]);
        assert_eq!((cli.command, cli.profile.as_deref()), (None, Some("work")));
        // `mcp` (and execute, daemon, search) is always the subcommand, folder or not.
        assert_eq!(
            parse(&["mcp"]).command,
            Some(Command::Mcp {
                allow_execute: false
            })
        );
        // Without a terminal (an agent, a script) no name opens a folder.
        let piped = parse_in(false, &["mcp"]);
        assert_eq!(
            (piped.command, piped.folder),
            (
                Some(Command::Mcp {
                    allow_execute: false
                }),
                None
            )
        );
        assert_eq!(
            parse_in(false, &["devices"]).command,
            Some(Command::Devices)
        );
        // Not a folder here, or followed by anything: the subcommand.
        assert_eq!(parse(&["shares"]).command, Some(Command::Shares));
        assert_eq!(
            parse(&["devices", "--json"]).command,
            Some(Command::Devices)
        );
        assert!(matches!(
            parse(&["search", "x"]).command,
            Some(Command::Search { .. })
        ));
        assert!(matches!(
            parse(&["mcp", "--allow-execute"]).command,
            Some(Command::Mcp { .. })
        ));
        // `./name` is always the folder.
        let cli = parse(&["./shares"]);
        assert_eq!(
            (cli.command, cli.folder),
            (None, Some(PathBuf::from("./shares")))
        );
    }

    #[test]
    fn es_takes_its_switches_as_typed() {
        let parse = |args: &[&str]| {
            let args = std::iter::once("keel").chain(args.iter().copied());
            Cli::parse_args(args.map(OsString::from), true, |_| true).unwrap()
        };
        let es = |cli: Cli| match cli.command {
            Some(Command::Es { args }) => args,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            es(parse(&["es", "-n", "5", "--", "-h", "/ad", "two words"])),
            ["-n", "5", "--", "-h", "/ad", "two words"]
        );
        assert_eq!(es(parse(&["es"])), Vec::<String>::new());
        assert_eq!(es(parse(&["es", "-help"])), ["-help"]);
        let cli = parse(&["--profile", "work", "--json", "es", "-csv", "--json", "x"]);
        assert_eq!((cli.profile.as_deref(), cli.json), (Some("work"), true));
        assert_eq!(es(cli), ["-csv", "--json", "x"]);
        // A folder named es is not opened by `keel es` (it is always the subcommand), and
        // `es` as an option's value is not the subcommand.
        assert_eq!(es(parse(&["es"])), Vec::<String>::new());
        let cli = parse(&["--search", "es"]);
        assert_eq!((cli.command, cli.search.as_deref()), (None, Some("es")));
        // Plain clap parsing (no `parse_args`) keeps hyphenated values too.
        let cli = Cli::try_parse_from(["keel", "es", "-n", "5", "x"]).unwrap();
        assert_eq!(es(cli), ["-n", "5", "x"]);
    }

    #[test]
    fn url_opens_a_keel_link() {
        let (dir, enc) = if cfg!(windows) {
            (PathBuf::from(r"C:\Users\Public"), r"C:\Users\Public")
        } else {
            (PathBuf::from("/tmp"), "/tmp")
        };
        let cli = parse(&["--url", &format!("keel:search?q=a+b&path={enc}")]).unwrap();
        assert_eq!(
            cli.request(),
            Request {
                folder: Some(dir.clone()),
                search: Some("a b".into()),
                ..Request::default()
            }
        );
        let cli = parse(&["--url", &format!("keel:open?path={enc}")]).unwrap();
        assert_eq!(cli.request().folder, Some(dir));
        // A refused link opens nothing.
        let cli = parse(&["--url", "keel:open?path=%5C%5Chost%5Cshare"]).unwrap();
        assert_eq!(cli.request(), Request::default());
        // Not with a folder or a search of its own.
        assert!(parse(&["--url", "keel:search?q=x", "D:\\"]).is_err());
        assert!(parse(&["--url", "keel:search?q=x", "--search", "y"]).is_err());
        // What the registered handler runs.
        let cli = full(&["--url-handler", "--", "keel:search?q=a+b"]).unwrap();
        assert_eq!(cli.url.as_deref(), Some("keel:search?q=a+b"));
        assert_eq!(cli.command, None);
        let cli = full(&["--url=KEEL:search?q=x"]).unwrap();
        assert_eq!(cli.url.as_deref(), Some("KEEL:search?q=x"));
        let cli = parse(&["--register-url-protocol"]).unwrap();
        assert!(cli.register_url_protocol && !cli.unregister_url_protocol);
        assert!(parse(&["--register-url-protocol", "--unregister-url-protocol"]).is_err());
    }

    #[test]
    fn scoped_queries_lead_with_the_folder() {
        let dir = Path::new("/x y");
        assert_eq!(scoped_query(dir, "a b"), "in:\"/x y\" a b");
        assert_eq!(scoped_query(dir, "in:/other a"), "in:/other a");
    }

    #[test]
    fn folder_sync_preview_parses() {
        let cmd = |args: &[&str]| parse(args).unwrap().command.unwrap();
        assert_eq!(
            cmd(&["folder-sync", "preview", "a", "b", "--mirror"]),
            Command::FolderSync(FolderSyncCmd::Preview {
                src: "a".into(),
                dst: "b".into(),
                mirror: true,
                two_way: false,
                archive: false,
                exclude: vec![],
                checksum: false,
            })
        );
        assert_eq!(
            cmd(&["folder-sync", "preview", "a", "b"]),
            Command::FolderSync(FolderSyncCmd::Preview {
                src: "a".into(),
                dst: "b".into(),
                mirror: false,
                two_way: false,
                archive: false,
                exclude: vec![],
                checksum: false,
            })
        );
        assert_eq!(
            cmd(&["folder-sync", "preview", "a", "b", "--two-way"]),
            Command::FolderSync(FolderSyncCmd::Preview {
                src: "a".into(),
                dst: "b".into(),
                mirror: false,
                two_way: true,
                archive: false,
                exclude: vec![],
                checksum: false,
            })
        );
        assert!(parse(&["folder-sync", "preview", "a", "b", "--two-way", "--mirror"]).is_err());
        assert_eq!(
            cmd(&["folder-sync", "run", "a", "b", "--two-way"]),
            Command::FolderSync(FolderSyncCmd::Run {
                src: "a".into(),
                dst: "b".into(),
                mirror: false,
                two_way: true,
                archive: false,
                exclude: vec![],
                checksum: false,
            })
        );
        assert!(parse(&["folder-sync", "run", "a", "b", "--two-way", "--mirror"]).is_err());
        assert!(parse(&["folder-sync", "preview", "a"]).is_err());
        assert_eq!(
            cmd(&["folder-sync", "run", "a", "b"]),
            Command::FolderSync(FolderSyncCmd::Run {
                src: "a".into(),
                dst: "b".into(),
                mirror: false,
                two_way: false,
                archive: false,
                exclude: vec![],
                checksum: false,
            })
        );
        let x = vec!["a".to_string(), "*.b".to_string()];
        assert_eq!(
            cmd(&[
                "folder-sync",
                "preview",
                "a",
                "b",
                "--exclude",
                "a",
                "--exclude",
                "*.b"
            ]),
            Command::FolderSync(FolderSyncCmd::Preview {
                src: "a".into(),
                dst: "b".into(),
                mirror: false,
                two_way: false,
                archive: false,
                exclude: x.clone(),
                checksum: false,
            })
        );
        assert_eq!(
            cmd(&[
                "folder-sync",
                "run",
                "a",
                "b",
                "--exclude",
                "a",
                "--exclude",
                "*.b",
                "--checksum"
            ]),
            Command::FolderSync(FolderSyncCmd::Run {
                src: "a".into(),
                dst: "b".into(),
                mirror: false,
                two_way: false,
                archive: false,
                exclude: x,
                checksum: true,
            })
        );
    }

    #[test]
    fn folder_sync_archive_parses() {
        let cmd = |args: &[&str]| parse(args).unwrap().command.unwrap();
        assert_eq!(
            cmd(&["folder-sync", "preview", "a", "b", "--archive"]),
            Command::FolderSync(FolderSyncCmd::Preview {
                src: "a".into(),
                dst: "b".into(),
                mirror: false,
                two_way: false,
                archive: true,
                exclude: vec![],
                checksum: false,
            })
        );
        assert_eq!(
            cmd(&["folder-sync", "run", "a", "b", "--archive"]),
            Command::FolderSync(FolderSyncCmd::Run {
                src: "a".into(),
                dst: "b".into(),
                mirror: false,
                two_way: false,
                archive: true,
                exclude: vec![],
                checksum: false,
            })
        );
        for other in ["--mirror", "--two-way"] {
            assert!(parse(&["folder-sync", "preview", "a", "b", "--archive", other]).is_err());
            assert!(parse(&["folder-sync", "run", "a", "b", other, "--archive"]).is_err());
        }
    }

    #[test]
    fn folder_sync_run_parses_mirror() {
        assert_eq!(
            parse(&["folder-sync", "run", "a", "b", "--mirror"])
                .unwrap()
                .command
                .unwrap(),
            Command::FolderSync(FolderSyncCmd::Run {
                src: "a".into(),
                dst: "b".into(),
                mirror: true,
                two_way: false,
                archive: false,
                exclude: vec![],
                checksum: false,
            })
        );
    }

    #[test]
    fn image_convert_parses() {
        use crate::image_convert::{Crop, Flip, Format, JpegQuality, Turn};
        let cmd = |args: &[&str]| parse(args).unwrap().command.unwrap();
        assert_eq!(
            cmd(&[
                "image",
                "convert",
                "a.png",
                "b.tiff",
                "--to",
                "jpg",
                "--max",
                "800",
                "--quality",
                "better",
                "--turn",
                "180",
                "--flip",
                "horizontal",
                "--crop",
                "4:3",
                "--black-and-white",
            ]),
            Command::Image(ImageCmd::Convert {
                files: vec!["a.png".into(), "b.tiff".into()],
                to: Format::Jpeg,
                max: Some(800),
                quality: JpegQuality::Better,
                turn: Some(Turn::Half),
                flip: Some(Flip::Horizontal),
                crop: Some(Crop::FourThree),
                black_and_white: true,
            })
        );
        assert_eq!(
            cmd(&["image", "convert", "a.png", "--to", "webp", "--turn", "left"]),
            Command::Image(ImageCmd::Convert {
                files: vec!["a.png".into()],
                to: Format::WebP,
                max: None,
                quality: JpegQuality::Standard,
                turn: Some(Turn::Left),
                flip: None,
                crop: None,
                black_and_white: false,
            })
        );
        assert!(parse(&["image", "convert", "a.png", "--to", "jpeg"]).is_ok());
        assert!(parse(&["image", "convert", "a.png", "--to", "heic"]).is_err());
        assert!(parse(&["image", "convert", "a.png", "--to", "png", "--max", "0"]).is_err());
        assert!(parse(&["image", "convert", "a.png", "--to", "png", "--turn", "none"]).is_err());
        assert!(parse(&["image", "convert", "--to", "png"]).is_err());
    }

    #[test]
    fn video_convert_parses() {
        use crate::image_convert::Crop;
        use crate::video_convert::{Quality, Speed, Turn};
        let cmd = |args: &[&str]| parse(args).unwrap().command.unwrap();
        assert_eq!(
            cmd(&[
                "video",
                "convert",
                "a.mov",
                "b.mkv",
                "--to",
                "mp4",
                "--size",
                "720",
                "--start",
                "1:05",
                "--end",
                "2:00",
                "--turn",
                "half",
                "--quality",
                "better",
                "--crop",
                "16:9",
                "--mute",
                "--even-volume",
            ]),
            Command::Video(VideoCmd::Convert {
                files: vec!["a.mov".into(), "b.mkv".into()],
                to: VideoFormat::Mp4,
                size: VideoSize::P720,
                start: Some("1:05".into()),
                end: Some("2:00".into()),
                turn: Some(Turn::Half),
                quality: Quality::Better,
                crop: Some(Crop::SixteenNine),
                mute: true,
                even_volume: true,
                speed: Speed::Normal,
            })
        );
        assert_eq!(
            cmd(&["video", "convert", "a.mov", "--to", "m4a"]),
            Command::Video(VideoCmd::Convert {
                files: vec!["a.mov".into()],
                to: VideoFormat::M4a,
                size: VideoSize::Original,
                start: None,
                end: None,
                turn: None,
                quality: Quality::Standard,
                crop: None,
                mute: false,
                even_volume: false,
                speed: Speed::Normal,
            })
        );
        assert_eq!(VideoSize::Original.max_height(), None);
        assert_eq!(VideoSize::P480.max_height(), Some(480));
        assert!(parse(&["video", "convert", "a.mov", "--to", "avi"]).is_err());
        assert!(parse(&["video", "convert", "--to", "mp4"]).is_err());
        assert!(parse(&["video", "convert", "a.mov", "--to", "mp4", "--size", "900"]).is_err());
        assert!(parse(&["video", "convert", "a.mov", "--to", "mp4", "--turn", "none"]).is_err());
    }

    #[test]
    fn video_convert_parses_speed() {
        use crate::video_convert::Speed;
        let speed = |value: &str| match parse(&[
            "video", "convert", "a.mov", "--to", "mp4", "--speed", value,
        ])
        .map(|c| c.command)
        {
            Ok(Some(Command::Video(VideoCmd::Convert { speed, .. }))) => Some(speed),
            _ => None,
        };
        assert_eq!(speed("0.5"), Some(Speed::Half));
        assert_eq!(speed("1"), Some(Speed::Normal));
        assert_eq!(speed("1.5"), Some(Speed::OneAndHalf));
        assert_eq!(speed("2"), Some(Speed::Double));
        for bad in ["3", "0", "double", "-1"] {
            assert_eq!(speed(bad), None, "{bad}");
        }
    }

    #[test]
    fn video_join_parses_files_in_order() {
        assert_eq!(
            parse(&["video", "join", "b.mp4", "a.mp4"]).unwrap().command,
            Some(Command::Video(VideoCmd::Join {
                files: vec!["b.mp4".into(), "a.mp4".into()],
            }))
        );
    }

    #[test]
    fn video_join_needs_two_files() {
        assert!(parse(&["video", "join", "a.mp4"]).is_err());
        assert!(parse(&["video", "join"]).is_err());
    }

    #[test]
    fn pdf_parses_merge_and_split() {
        let cmd = |args: &[&str]| parse(args).unwrap().command.unwrap();
        assert_eq!(
            cmd(&["pdf", "merge", "a.pdf", "b.pdf", "c.pdf", "-o", "all.pdf"]),
            Command::Pdf(PdfCmd::Merge {
                inputs: vec!["a.pdf".into(), "b.pdf".into(), "c.pdf".into()],
                output: "all.pdf".into()
            })
        );
        assert_eq!(
            cmd(&["pdf", "split", "a.pdf", "--pages", "1-3,5,7-", "--output", "out"]),
            Command::Pdf(PdfCmd::Split {
                input: "a.pdf".into(),
                pages: Some("1-3,5,7-".into()),
                output: "out".into()
            })
        );
        assert_eq!(
            cmd(&["pdf", "split", "a.pdf", "-o", "out"]),
            Command::Pdf(PdfCmd::Split {
                input: "a.pdf".into(),
                pages: None,
                output: "out".into()
            })
        );
        // Usage errors: one input to merge, no output.
        assert!(parse(&["pdf", "merge", "a.pdf", "-o", "all.pdf"]).is_err());
        assert!(parse(&["pdf", "merge", "a.pdf", "b.pdf"]).is_err());
        assert!(parse(&["pdf", "split", "a.pdf"]).is_err());
    }

    #[test]
    fn pdf_parses_rotate_and_remove_pages() {
        let cmd = |args: &[&str]| parse(args).unwrap().command.unwrap();
        assert_eq!(
            cmd(&["pdf", "rotate", "a.pdf", "--by", "90", "--pages", "1,3-", "-o", "b.pdf"]),
            Command::Pdf(PdfCmd::Rotate {
                input: "a.pdf".into(),
                by: 90,
                pages: Some("1,3-".into()),
                output: "b.pdf".into()
            })
        );
        assert_eq!(
            cmd(&["pdf", "rotate", "a.pdf", "--by", "180", "--output", "b.pdf"]),
            Command::Pdf(PdfCmd::Rotate {
                input: "a.pdf".into(),
                by: 180,
                pages: None,
                output: "b.pdf".into()
            })
        );
        assert_eq!(
            cmd(&["pdf", "number", "a.pdf", "--pages", "2-", "--start", "10", "-o", "b.pdf"]),
            Command::Pdf(PdfCmd::Number {
                input: "a.pdf".into(),
                pages: Some("2-".into()),
                start: 10,
                output: "b.pdf".into()
            })
        );
        assert_eq!(
            cmd(&["pdf", "number", "a.pdf", "-o", "b.pdf"]),
            Command::Pdf(PdfCmd::Number {
                input: "a.pdf".into(),
                pages: None,
                start: 1,
                output: "b.pdf".into()
            })
        );
        assert_eq!(
            cmd(&["pdf", "stamp", "a.pdf", "--text", "DRAFT", "-o", "b.pdf"]),
            Command::Pdf(PdfCmd::Stamp {
                input: "a.pdf".into(),
                text: "DRAFT".into(),
                pages: None,
                at: "center".into(),
                size: 24,
                output: "b.pdf".into()
            })
        );
        assert_eq!(
            cmd(&[
                "pdf", "stamp", "a.pdf", "--text", "Copy", "--pages", "2-", "--at", "top",
                "--size", "12", "-o", "b.pdf"
            ]),
            Command::Pdf(PdfCmd::Stamp {
                input: "a.pdf".into(),
                text: "Copy".into(),
                pages: Some("2-".into()),
                at: "top".into(),
                size: 12,
                output: "b.pdf".into()
            })
        );
        // Usage errors: no text, a place or size out of range.
        assert!(parse(&["pdf", "stamp", "a.pdf", "-o", "b.pdf"]).is_err());
        let stamp = |flag: &str, value: &str| {
            parse(&[
                "pdf", "stamp", "a.pdf", "--text", "x", flag, value, "-o", "b.pdf",
            ])
        };
        assert!(stamp("--at", "left").is_err());
        assert!(stamp("--size", "3").is_err());
        assert!(stamp("--size", "201").is_err());
        assert!(stamp("--size", "200").is_ok());
        assert_eq!(
            cmd(&[
                "pdf",
                "remove-pages",
                "a.pdf",
                "--pages",
                "2-4",
                "-o",
                "b.pdf"
            ]),
            Command::Pdf(PdfCmd::RemovePages {
                input: "a.pdf".into(),
                pages: "2-4".into(),
                output: "b.pdf".into()
            })
        );
        // Usage errors: no angle, no pages to remove, no output.
        assert!(parse(&["pdf", "rotate", "a.pdf", "-o", "b.pdf"]).is_err());
        assert!(parse(&["pdf", "remove-pages", "a.pdf", "-o", "b.pdf"]).is_err());
        assert!(parse(&["pdf", "remove-pages", "a.pdf", "--pages", "1"]).is_err());
    }

    #[test]
    fn pdf_extract_parses() {
        let cmd = |args: &[&str]| parse(args).unwrap().command.unwrap();
        assert_eq!(
            cmd(&["pdf", "extract", "a.pdf", "--pages", "3,1-2,2", "-o", "b.pdf"]),
            Command::Pdf(PdfCmd::Extract {
                input: "a.pdf".into(),
                pages: "3,1-2,2".into(),
                output: "b.pdf".into()
            })
        );
        assert!(parse(&["pdf", "extract", "a.pdf", "-o", "b.pdf"]).is_err());
        assert!(parse(&["pdf", "extract", "a.pdf", "--pages", "1"]).is_err());
    }

    #[test]
    fn pdf_insert_parses() {
        let cmd = |args: &[&str]| parse(args).unwrap().command.unwrap();
        assert_eq!(
            cmd(&["pdf", "insert", "a.pdf", "--from", "c.pdf", "--at", "0", "-o", "b.pdf"]),
            Command::Pdf(PdfCmd::Insert {
                input: "a.pdf".into(),
                from: "c.pdf".into(),
                at: 0,
                pages: None,
                output: "b.pdf".into()
            })
        );
        assert_eq!(
            cmd(&[
                "pdf", "insert", "a.pdf", "--from", "c.pdf", "--at", "2", "--pages", "3,1", "-o",
                "b.pdf"
            ]),
            Command::Pdf(PdfCmd::Insert {
                input: "a.pdf".into(),
                from: "c.pdf".into(),
                at: 2,
                pages: Some("3,1".into()),
                output: "b.pdf".into()
            })
        );
        assert!(parse(&["pdf", "insert", "a.pdf", "--from", "c.pdf", "-o", "b.pdf"]).is_err());
        assert!(parse(&["pdf", "insert", "a.pdf", "--at", "1", "-o", "b.pdf"]).is_err());
        assert!(parse(&["pdf", "insert", "a.pdf", "--from", "c.pdf", "--at", "1"]).is_err());
    }

    #[test]
    fn pdf_images_parses() {
        let cmd = |args: &[&str]| parse(args).unwrap().command.unwrap();
        assert_eq!(
            cmd(&["pdf", "images", "a.pdf", "--pages", "2,4-", "--dpi", "300", "-o", "pics"]),
            Command::Pdf(PdfCmd::Images {
                input: "a.pdf".into(),
                pages: Some("2,4-".into()),
                dpi: 300,
                output: "pics".into()
            })
        );
        assert_eq!(
            cmd(&["pdf", "images", "a.pdf", "--output", "pics"]),
            Command::Pdf(PdfCmd::Images {
                input: "a.pdf".into(),
                pages: None,
                dpi: 150,
                output: "pics".into()
            })
        );
        // Usage errors: no output, a dpi that is not a number.
        assert!(parse(&["pdf", "images", "a.pdf"]).is_err());
        assert!(parse(&["pdf", "images", "a.pdf", "--dpi", "x", "-o", "pics"]).is_err());
    }

    #[test]
    fn pdf_text_parses() {
        let cmd = |args: &[&str]| parse(args).unwrap().command.unwrap();
        assert_eq!(
            cmd(&["pdf", "text", "a.pdf", "--pages", "2,4-", "-o", "a.txt"]),
            Command::Pdf(PdfCmd::Text {
                input: "a.pdf".into(),
                pages: Some("2,4-".into()),
                output: "a.txt".into()
            })
        );
        assert_eq!(
            cmd(&["pdf", "text", "a.pdf", "--output", "a.txt"]),
            Command::Pdf(PdfCmd::Text {
                input: "a.pdf".into(),
                pages: None,
                output: "a.txt".into()
            })
        );
        assert!(parse(&["pdf", "text", "a.pdf"]).is_err());
    }

    #[test]
    fn pdf_parses_from_images() {
        let cmd = |args: &[&str]| parse(args).unwrap().command.unwrap();
        assert_eq!(
            cmd(&["pdf", "from-images", "a.png", "b.jpg", "-o", "x.pdf"]),
            Command::Pdf(PdfCmd::FromImages {
                images: vec!["a.png".into(), "b.jpg".into()],
                output: "x.pdf".into()
            })
        );
        // Usage errors: no output, no images.
        assert!(parse(&["pdf", "from-images", "a.png", "b.jpg"]).is_err());
        assert!(parse(&["pdf", "from-images", "-o", "x.pdf"]).is_err());
    }
}
