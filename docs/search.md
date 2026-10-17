# The search language

Keel reads voidtools Everything's search syntax: operators, groups, wildcards, regular
expressions, path terms, ranges, lists, modifiers, search functions, date and size constants,
and filter macros. This page lists what Keel's own engine (the `keel-query` crate) understands
today. Everything still receives the text unchanged when it is Keel's search backend, so
everything Everything supports keeps working there.

> **Status.** The `keel-query` crate parses and evaluates this language and is covered by a
> conformance test per operator, modifier, constant and function
> (`crates/keel-query/tests/everything.rs`). File list tabs (and the search of
> `keel filelist export`) use it, against the list's own names, paths, sizes, dates and
> attributes. The Keel index (the walk index, the fallback searcher when Everything and the
> NTFS index are not there) reads the full language too: a query with a function (`size:`,
> `dm:`, `ext:`, ...), `|`, `!` or `< >` is evaluated by `keel-query` against the index's names,
> paths, sizes, modified and created dates and attributes, while plain words, wildcards, `folder:`,
> `in:` and `regex:` keep the faster matcher. There a typed `in:` replaces the pane's folder and is
> resolved like one (links followed, case ignored), and results are listed by path. The folder
> walk (the last resort when no index is there, and the search of a pane folder or typed `in:`
> outside every index) reads the same language through `keel-query`, against each walked entry's name, path,
> size, modified and created dates and attributes (read from the disk only when the query asks
> for them); results come in walk order, and a query it cannot read shows its error in the status
> bar, as does a folder it cannot read (offline, deleted, no permission). A plain `count:` stops
> walking once it has enough; `dupe:`, `unique:` and `distinct:` there need every match at once and
> stop past 250,000 matches: index the folder for those. The library
> search evaluates the full language too when a query uses an operator (`|`, `!`, `< >`) or a
> function its own syntax does not have (`dupe:`, `startwith:`, `dc:`, ...), over each source's
> names, paths, sizes and dates; `in:` and `source:` still name a library source (`in:` a full
> folder path searches that folder, replacing the pane's), and the library's
> own filters (`tag:`, `camera:`, `taken:`, `has:gps`, `w:`, `h:`, `duration:`, `modified:`,
> `content:`) narrow the records first but cannot sit inside `|`, `!` or `< >`. A word with an
> unknown `key:` (`Re: invoice`, `http://a`) stays a plain library word. The library daemon's
> `search` op reads the same language, so a window attached to the daemon finds the same hits. Other library
> queries keep the syntax described in [Library](library.md). Spotlight (macOS) and locate
> (Linux) evaluate it too: with a folder in scope (a typed `in:` or the pane's folder) they walk
> that folder; otherwise they ask `mdfind -name` or `locate -i` for the longest plain name word
> every match must contain (`report` in `report ext:pdf`, `.pdf` in `*.pdf size:>1mb`) and keep the
> paths that match the whole query. A query with no such word (`ext:pdf`, `a|b ext:pdf`) and no
> folder says so, and a word matching more than 200,000 paths asks for a longer word or a folder.
> Plain Spotlight and locate queries keep each tool's own matching. The other backends (the NTFS
> index, folder indexes, ETP) do not use it yet; they move over in a following change.

## Terms and operators

| Syntax | Meaning |
|---|---|
| `a b` | both (space is AND) |
| `a\|b` | either (OR); spaces around `\|` are ignored |
| `!a` | not |
| `<a b>\|c` | grouping |
| `"a b"` | quotes: spaces, `\|`, `!`, `<`, `>` and `;` inside are text |
| `*`, `?` | wildcards: any run of characters, one character; neither crosses `\`. `**` crosses `\` |
| `C:\work`, `\work` | a term with `\` matches the full path instead of the name |
| `work\` | a trailing `\` names a folder: the items inside folders whose name ends in `work` |
| `regex:^a.*z$` | a regular expression |
| `function:value` | a search function (below) |
| `function*:text` | the rest of the query, as typed, is the function's text (`name*:a b\|c`) |

**Precedence.** OR binds before AND, like Everything: `a b|c` is `a <b|c>`. The option
**Operator precedence** (AND first) or the modifier `and-precedence:` anywhere in the query
makes it `<a b>|c`; `or-precedence:` switches back. `!` binds tightest: `!a|b` is `<!a>|b`.

**Wildcards** match the whole name (`*.txt` does not match `a.txt.bak`) while **Match whole
filename when using wildcards** is on (the default); off, they match anywhere in the name. In a
path term they match the whole path (`C:\work\**.txt`).

**Options** (Everything's Search menu and Options → Search): Match Case, Match Diacritics, Match
Whole Words, Match Path, Match Prefix, Match Suffix, Ignore Punctuation, Ignore White-space,
Regular Expressions, Match whole filename when using wildcards, **Allow literal operators**
(`AND`, `OR` and `NOT` in capitals are operators), **Replace forward slashes with
backslashes** (`work/` is a path term), operator precedence, and the size unit (1,024 or
1,000 bytes). Modifiers override them per term.

**Errors** carry the range of the query they are about, so the search field can mark it: an
unclosed `<`, an unknown `name:` (quote the text to search for it: `"foo:bar"`), a value that
does not parse (`size:big`, `dm:soon`), a regular expression that does not compile or is too
large (over 1 MiB compiled), and a function that is not supported yet. Groups nest at most 32
deep and macros 8 deep.

## Function values

| Syntax | Meaning |
|---|---|
| `size:1mb` | equal within the value's granularity: `1kb` is 1,024..2,047 bytes, `2024` the whole year |
| `size:>1mb`, `>=`, `<`, `<=` | compared with the value (`>1mb` is over 1,048,576 bytes); dates compare with the whole period (`dm:>2024` is after 2024) |
| `=`, `==` | equal (for text: the whole value) |
| `!=`, `!` | not equal (for text: does not contain) |
| `size:1mb..10mb`, `size:1mb-10mb` | a range, both ends included; `..10mb` and `1mb..` are open |
| `ext:jpg;png` | a list: any of the values (quote a `;` that is text) |
| `size:unknown` | the property is not known (not indexed or not readable); `!unknown` is known |
| `run-count:` | no value: any non-zero number or non-empty text |
| `stem:$parent-name:` | `$property:` is the item's own value (`no-substitute:` turns it off) |
| `regex:^(.)  $1:` | `$0:`..`$9:` are the last regular expression's captures; a query that uses them keeps its terms in order |

Character macros put a character into a term: `quot:` (`"`), `apos:` (`'`), `amp:` (`&`), `lt:`
(`<`), `gt:` (`>`), `#65:` (by code, decimal) and `#x41:` (hex).

## Modifiers

Modifiers prefix a term or a function and combine: `case:regex:^Read`, `nopath:ww:report`,
`metric:size:>1.5gb`, `file:report`. Global modifiers change the whole query wherever they are
typed.

| Modifier | Meaning |
|---|---|
| `all-strings:` | every `;`-separated value of the property must match |
| `and-filter:` | global: combine the selected filters with AND |
| `and-precedence:` | global: AND binds before OR |
| `binary:` | compare bytes exactly (no case or accent folding) |
| `case:` | match case |
| `no-case:`, `nocase:` | ignore case (the default) |
| `diacritics:`, `diac:` | match accents (é is not e) |
| `no-diacritics:`, `nodiacritics:`, `no-diac:`, `nodiac:` | ignore accents (the default) |
| `dot-all:` | regex: `.` also matches a line break |
| `each-line:` | match each line of the value on its own |
| `end-with:`, `endwith:`, `$:` | the name (or value) ends with the text |
| `no-fast-regex:` | accepted; Keel's regex engine has no separate fast path |
| `file:`, `files:` | files only |
| `folder:`, `folders:` | folders only |
| `global:` | accepted; affects highlighting of every regex match (Phase 16) |
| `hex:` | the text is two-digit hex codes (`hex:4b65656c`) |
| `hex-to-number:` | read the name or value as a hex number and compare numerically |
| `no-highlight:` | accepted; the term is not highlighted (Phase 16) |
| `from-disk:`, `fromdisk:` | accepted; read the property from disk rather than the index (the caller decides) |
| `len:` | compare the length of the name (or value) in UTF-16 units: `len:>20`, `len:stem:4` |
| `menu-break:` | global: start a new filter-menu column (Phase 16) |
| `menu-separator:` | global: show the filter as a menu separator (Phase 16) |
| `metric:` | 1 KB = 1,000 bytes |
| `no-metric:`, `nometric:` | 1 KB = 1,024 bytes (the default) |
| `multi-line:`, `multiline:` | regex: `^` and `$` match at every line |
| `multi-string:`, `multistring:` | split the value on `;` and match any part |
| `no-multi-string:`, `nomultistring:` | match the value as one string |
| `no-!:` | `!` in this term is text |
| `or-filter:` | global: combine the selected filters with OR |
| `or-precedence:` | global: OR binds before AND (the default) |
| `path:`, `\:` | match the full path |
| `no-path:`, `nopath:` | match the name only |
| `pinyin:`, `py:` | not yet supported: needs a Pinyin table |
| `no-pinyin:`, `nopinyin:` | no Pinyin matching (the default) |
| `pinyin-jian:`, `pyj:` | not yet supported: Chinese characters by Pinyin initials |
| `pinyin-quan:`, `pyq:` | not yet supported: Chinese characters by full Pinyin |
| `prefix:` | the text starts a word |
| `no-prefix:`, `noprefix:` | match anywhere (the default) |
| `ignore-punctuation:`, `nopunc:` | ignore punctuation on both sides |
| `no-ignore-punctuation:` | punctuation counts (the default) |
| `regex:` | the text is a regular expression |
| `no-regex:`, `noregex:` | the text is not a regular expression |
| `enable-result-omissions:` | global: result omissions on |
| `disable-result-omissions:` | global: result omissions off |
| `no-reorder:` | global: evaluate terms in the order typed |
| `search-current-results:` | global: search within the current results |
| `no-search-current-results:` | global: always search everything |
| `soundex:` | the name sounds like the text (American Soundex of the name without its extension) |
| `star-all:` | `*` also matches `\` |
| `start-with:`, `startwith:`, `^:` | the name (or value) starts with the text |
| `no-substitute:` | `$property:` is text |
| `suffix:` | the text ends a word |
| `no-suffix:`, `nosuffix:` | match anywhere (the default) |
| `enable-temp-result-omissions:` | global: temporary result omissions on |
| `disable-temp-result-omissions:` | global: temporary result omissions off |
| `to-integer:` | read the name (or value) as an integer and compare numerically: `to-integer:>100` |
| `to-number:`, `#:` | read the name (or value) as a number and compare numerically |
| `to-string:` | compare a number property as text: `to-string:size:5000` |
| `ungreedy:` | regex: quantifiers are lazy |
| `whole:`, `whole-filename:`, `wholefilename:`, `wfn:`, `entire:` | the whole name (or value) equals the text |
| `no-whole:`, `no-whole-filename:`, `nowholefilename:`, `nowfn:` | match part of the name (the default) |
| `ignore-whitespace:`, `nows:` | ignore spaces on both sides |
| `no-ignore-whitespace:` | spaces count (the default) |
| `whole-words:`, `ww:`, `wholeword:`, `wholewords:`, `whole-word:` | match whole words |
| `no-whole-words:`, `noww:`, `no-ww:`, `nowholeword:`, `nowholewords:` | match inside words (the default) |
| `wildcards:` | `*` and `?` are wildcards (the default) |
| `no-wildcards:`, `nowildcards:` | `*` and `?` are text |

Accent folding covers Latin-1 and Latin Extended-A letters and combining marks; other scripts
compare as typed (case still folds).

## Search functions

### Name, path and type

| Function | Matches |
|---|---|
| `name:` | the name contains the text (wildcards: the whole name) |
| `stem:` | the name without its extension (folders: the whole name) |
| `extension:` | the extension contains the text |
| `ext:` | the whole extension, `;` lists (`ext:jpg;png`), leading `.` ignored; `ext:` alone: has an extension |
| `full-path:`, `fullpath:` | the full path contains the text |
| `full-path-length:`, `fullpathlen:` | length of the full path in UTF-16 units |
| `name-length:`, `namelen:` | length of the name in UTF-16 units |
| `parent:`, `infolder:`, `nosubfolders:` | the exact parent folder (no subfolders); a trailing `\` is ignored |
| `parent-name:`, `parentname:` | the parent folder's name contains the text |
| `parent-count:`, `depth:`, `parents:` | the number of folders above the item (`C:\a\b.txt` is 2) |
| `parent-file-id:`, `parentfrn:` | the parent folder's file id (when the source has one) |
| `file-id:`, `frn:` | the file id (NTFS file reference number, inode) |
| `root:` | items with no parent folder (drives, `/`) |
| `type:` | the file type description (`Text Document`, `File folder`); Keel's table by extension, or the platform's when the source provides it |
| `kind:` | Keel: `folder`, `file`, `audio`, `video`, `image`, `document`, `executable`, `archive` |
| `in:` | Keel: the item is inside this folder, at any depth |
| `ancestor:` | a folder above the item has this full path (`ancestor:C:\work` is anything inside it; wildcards: `ancestor:**\photos`, where `**` crosses folders) |
| `ancestor-name:` | a folder above the item has a name containing the text |
| `pathlist:` | the full path is one of a `;` list (`pathlist:C:\a.txt;C:\b.txt`); any case |
| `filelist:` | the whole name is one of a list (`filelist:"a.txt\|b.txt\|c d.pdf"`, quoted since a bare `\|` is OR; `;` also separates); case, diacritics and wildcards apply per name |

Paths are compared with `/` read as `\`, so the same terms work on Windows, macOS and Linux
(`\home\me` matches `/home/me`).

### Size, counts and attributes

| Function | Matches |
|---|---|
| `size:` | size in bytes; units and constants (below) |
| `size-on-disk:`, `sizeondisk:` | allocated size in bytes |
| `child-count:`, `childcount:` | files and folders directly inside a folder (`child-count:0` is `empty:`) |
| `child-file-count:`, `childfilecount:` | files directly inside a folder |
| `child-folder-count:`, `childfoldercount:` | folders directly inside a folder |
| `empty:` | folders with no files and no subfolders |
| `attributes:`, `attr:`, `attrib:`, `attribute:` | has all these attributes: letters (`attrib:RHS`) or a hex mask (`attrib:0x20`) |
| `run-count:`, `runcount:` | how many times Keel opened the item |
| `descendant-count:` | files and folders anywhere below a folder |
| `descendant-file-count:` | files anywhere below a folder |
| `descendant-folder-count:` | folders anywhere below a folder |
| `hard-link-count:` | how many names (hard links) a file has; `unknown` when the source does not read them |
| `hard-link-filenames:` | any of the file's names (full paths) matches: `hard-link-filenames:**\backup\*` |
| `alternate-data-stream-count:`, `adscount:` | how many alternate data streams (NTFS named streams) a file has |
| `alternate-data-stream-names:`, `adsnames:` | any stream name matches: `adsnames:Zone.Identifier` |
| `container-file-count:` | how many files an archive holds |
| `container-filenames:` | any path inside an archive matches: `container-filenames:*.pdf` |

Child and descendant counts come from the index's folder totals when it keeps them; otherwise
they are counted through the index's parent links, visiting at most 100,000 items per folder
(past that the count is `unknown`). Hard links, streams and archive contents are read only for
items that passed the cheaper terms, and are `unknown` where the source cannot read them.

Attribute letters: `A` archive, `C` compressed, `D` directory, `E` encrypted, `H` hidden, `I` not
content indexed, `L` reparse point, `M` recall on data access, `N` normal, `O` offline, `P` sparse,
`R` read-only, `S` system, `T` temporary, `U` recall on open, `V` integrity stream, `X` no scrub data.

### File content

| Function | Matches |
|---|---|
| `content:` | the file's text contains the value: UTF-8, or UTF-16 when the file starts with a UTF-16 byte order mark |
| `utf8content:` | the file's text, read as UTF-8, contains the value |
| `ansicontent:` | the file's text, read one character per byte (Latin-1), contains the value: `ansicontent:café` |
| `utf16content:` | the file's text, read as UTF-16 little-endian, contains the value |
| `utf16becontent:` | the file's text, read as UTF-16 big-endian, contains the value |
| `line-count:` | the number of lines in the file's text: `line-count:>100`, `line-count:0` (an empty file); a last line without a newline counts |
| `word-count:` | the number of words (runs of non-space characters, the text read as UTF-8) in the file's text: `word-count:10..50` |
| `file-signature:` | the file's first bytes are that type's signature, whatever its extension: `file-signature:jpg;png`; alone, any known signature. Types: `jpg` (`jpeg`), `png`, `gif`, `bmp`, `tif` (`tiff`), `webp`, `wav`, `pdf`, `zip`, `7z`, `rar`, `gz`, `exe` (`dll`), `elf`, `mp3` (an ID3 tag), `flac`, `ogg`, `mp4`, `sqlite`, `class` |
| `crc32:` | the CRC-32 of the file's bytes (as zip computes it), 8 hex digits: `crc32:cbf43926`, `crc32:0xCBF43926` |
| `width:` (`wide:`) | the image's width in pixels, read from its header: `width:1920`, `width:>1000`, `width:800..1024` |
| `height:` (`high:`) | the image's height in pixels, read from its header: `height:>1000` |
| `dimensions:` | the image's width and height, each compared: `dimensions:1920x1080`, `dimensions:>=1920x1080` (both sides at least that), `dimensions:640x480..1920x1080` |
| `orientation:` | `landscape` (wider than tall), `portrait` or `square` |
| `bit-depth:` (`bpp:`) | the image's bits per pixel, read from its header: `bit-depth:24`, `bpp:>=32`, `bit-depth:8..24` |
| `aspect-ratio:` | the image's width divided by its height: `aspect-ratio:16:9`, `aspect-ratio:16/9`, `aspect-ratio:1.78`, `aspect-ratio:>1.5`, `aspect-ratio:1..1.5`; `=` matches within 0.01 |
| `artist:` | the MP3 (ID3) or FLAC artist tag contains the text: `artist:beatles` |
| `album-artist:` | the album artist tag (ID3 `TPE2`, FLAC `ALBUMARTIST`) contains the text |
| `album:` | the album tag contains the text |
| `title:` | the title tag contains the text: `title:"hey jude"` |
| `genre:` | the genre tag contains the text: `genre:rock`; ID3v1 genre numbers (`(17)`) read as their names |
| `comment:` | the comment tag (FLAC `COMMENT` or `DESCRIPTION`) contains the text |
| `track:` | the track number (`3/12` is 3): `track:<5`, `track:1..3` |
| `year:` | the year (the first 4 digits of the date): `year:1995`, `year:1990..1999` |

The value is a plain piece of text (quote it for spaces or `;`); `*` and `?` are ordinary
characters here, not wildcards. It follows the term's case and diacritics settings like a name
(`case:content:Invoice`). `content:` alone matches every file Keel can read. Only regular files
are read, from the local disk, in 1 MiB chunks, stopping at the first match; folders, special
files (pipes, devices) and files that cannot be read never match. Content terms run after every
other term of the query, so `ext:txt content:invoice` reads only the text files. Cloud-only
placeholder files (iCloud Drive, OneDrive files not downloaded) and files over 256 MiB never
match and are never opened, so a search never downloads them. A file list tab refuses content
functions: it would open the listed files.

`line-count:` and `word-count:` take a number, a comparison or a range like `size:` (no
units); alone they match files with at least one line or word. They read the whole file under
the same limits as `content:`, and a file with a NUL byte in its first 8 KiB counts as binary:
it never matches, like a file that cannot be read.

`file-signature:` reads only the first 16 bytes of a file, so it has no size limit; an unknown
type name is an error. `crc32:` reads the whole file under the same limits as `content:`.
Neither ever matches a folder.

`width:`, `height:`, `dimensions:`, `orientation:`, `bit-depth:` and `aspect-ratio:` read at
most the first 1 MiB of a file:
the header of a PNG, GIF, BMP, JPEG (the first frame header after any EXIF or ICC segments) or
WebP image, whatever its extension, so they have no size limit. The stored size is reported:
a JPEG's EXIF rotation is not applied. Folders, other files and images whose header cannot be
read never match. `width:` and `height:` alone match any image Keel can read the size of, and
`dimensions:` and `aspect-ratio:` alone match the same. Bits per pixel are the bit depth times
the channels for a PNG (a palette PNG counts its index depth), the color table depth for a
GIF, the header's bit count for a BMP, the precision times the components for a JPEG, and 24
or 32 (with alpha) for a WebP; `bit-depth:` alone matches images whose depth is known. An
image 0 pixels tall never matches `aspect-ratio:`. A file list tab refuses them, like content
functions.

`artist:`, `album-artist:`, `album:`, `title:`, `genre:`, `comment:`, `track:` and `year:` read
the tags of an MP3 (an ID3v2.2, 2.3 or 2.4 tag at the start, then the ID3v1 tag in the last 128
bytes for fields ID3v2 did not give) or a FLAC file (its Vorbis comment), whatever its
extension. At most 1 MiB of an ID3v2 tag or of FLAC metadata is read, so they have no size
limit. The text functions match like a name (contains the text; wildcards, `case:`,
`diacritics:` and `ww:` apply); a tag with several values (two artists) reads as the values
joined with `; `. `track:` and `year:` take a number, a comparison or a range like `size:`.
Alone, each matches files that have that tag. A folder, any other file, a file without that
tag and an unsynchronised, compressed or encrypted ID3 frame never match, even with `!=`. A
file list tab refuses them, like content functions.

### Tree functions

These look at other items of the index through its parent links. The value is a name, matched
like a plain term (contains the text; with wildcards, the whole name); `;` lists any of
several names.

| Function | Matches |
|---|---|
| `child:` | folders with a file or folder directly inside whose name matches (`child:desktop.ini`); `child:` alone: folders that are not empty |
| `child-file:` | folders with a matching file directly inside |
| `child-folder:` | folders with a matching folder directly inside |
| `descendant:` | folders with a matching file or folder anywhere below (`descendant:*.psd`) |
| `descendant-file:` | folders with a matching file anywhere below |
| `descendant-folder:` | folders with a matching folder anywhere below |
| `sibling:` | items with another item of a matching name in the same folder (`*.jpg sibling:*.xmp`) |
| `sibling-file:` | ... another file |
| `sibling-folder:` | ... another folder |
| `parent-sibling:` | items whose parent folder has a sibling of a matching name |
| `ancestor-sibling:` | items with a folder above them that has a sibling of a matching name |
| `exists:` | a name next to the item exists in the index; `..` goes up and `\` into subfolders (`exists:..\README`), a full path is looked up as is; with substitution: `*.raw !exists:$stem:.jpg` is every raw file without a JPEG of the same name |
| `file-exists:` | like `exists:`, and it is a file |
| `folder-exists:` | like `exists:`, and it is a folder |
| `parentsize:` | the parent folder's size, with the size values below (`parentsize:>1gb`) |
| `parentdm:` | the parent folder's date modified, with the date values below (`parentdm:today`) |

`root:`, `empty:`, `parent:`, `parent-name:`, `parent-count:` and the `child-count:` family are
in the tables above; they need no other items. Every tree function is bounded: each item visits
at most 100,000 other items (children, descendants, siblings); a search that runs past that
treats the item as `unknown` for that term, never as a wrong answer. Without an index (a folder
listing searched as it is), tree functions are `unknown`.

### Dates

| Function | Date |
|---|---|
| `date-modified:`, `dm:`, `datemodified:` | modified |
| `date-created:`, `dc:`, `datecreated:` | created |
| `date-accessed:`, `da:`, `dateaccessed:` | accessed |
| `date-recently-changed:`, `rc:`, `recentchange:`, `recentlychanged:` | the last change Keel's index saw (created, modified, moved or renamed) |
| `date-run:`, `dr:`, `daterun:` | the last time Keel opened the item |
| `date-deleted:` | deleted (Recycle Bin items) |
| `date-saved:`, `date-printed:`, `date-received:`, `date-sent:`, `date-released:`, `date-acquired:`, `date-changed:`, `date-content-created:`, `date-taken:`, `date-encoded:`, `date-media-created:` | read from the file's properties when the source provides them; otherwise `unknown` |

Every date function has component forms: the long name plus `-date`, `-day`, `-day-of-week`
(or `-dow`), `-hour`, `-month`, `-time`, `-year` (`date-created-year:2024`), and the short
forms `dm`, `dc`, `da`, `rc`, `dr` take the suffix without the dash (`dmyear:2024`,
`dcdow:monday`, `rcday:11`):

| Component | Values |
|---|---|
| `-date` | a date, ignoring the time: `dmdate:yesterday`, `dmdate:2024-02-29` |
| `-day` | day of the month, 1..31 |
| `-day-of-week` | `monday`, `mon`, or 0 (Sunday)..6; ranges `monday..friday` |
| `-hour` | 0..23 or `2pm` |
| `-month` | `january`, `jan`, or 1..12 |
| `-time` | a time of day: `10am..2pm`, `17:30`, `17:30:15` |
| `-year` | a year: `2024`, `2000..2010` |

### Date values

Dates are local time (Keel's time zone at the moment of the search). Constants:

| Value | Period |
|---|---|
| `today`, `yesterday`, `tomorrow` | that day |
| `thisweek`, `currentweek`, `thismonth`, `thisyear`, `thishour`, ... | the current calendar period (weeks start on Monday, or Sunday by the option) |
| `lastweek`, `prevweek`, `previousweek`, `lastmonth`, `lastyear`, ... | the previous calendar period |
| `nextweek`, `comingweek`, `nextmonth`, `nextyear`, ... | the next calendar period |
| `pastweek`, `pastmonth`, `pastyear`, `pastday`, `pasthour` | the last week, month, ... up to now |
| `past3days`, `last2weeks`, `prev6months`, `7days`, `12hours`, `30minutes`, `10secs` | the last N units up to now |
| `next2days`, `coming3weeks` | the next N units from now |
| `mtd`, `qtd`, `ytd` | month, quarter, year to date |
| `january`..`december`, `jan`..`dec` | that month this year |
| `sunday`..`saturday`, `sun`..`sat` | the most recent such day (today counts) |
| `unknown` | no date |

Formats: ISO 8601 `2024`, `2024-05`, `2024-05-31`, `2024-05-31T13`, `…T13:05`, `…T13:05:09`,
`…T13:05:09.250` (the period the value names), with `*` for any field (`dm:*-10-*` is any
October; `dm:*-*-*T9:00..*-*-*T17:00` any day between 9:00 and 17:00); ISO basic `20240531` and
`20240531T1305`; `YYMMDD` (`240531`); `YY` (`24`); `MM/YYYY` and `YYYY/MM`; `MM/DD/YYYY`,
`DD/MM/YYYY` or `YY/MM/DD` by the date-order setting, with `/` or `.`; Excel serial days
(`45000`, five digits); FILETIME (nine digits or more, or `0x` hex); a time of day today
(`10am`, `17:30`).

### Size values

Units: `b`, `kb`/`k`, `mb`/`m`, `gb`/`g`, `tb`/`t`, `pb`/`p` (1,024 by default, 1,000 with
`metric:` or the option) and `kib`..`pib` (always 1,024); decimals are allowed (`1.5gb`).
Constants, with Everything's bounds:

| Constant | Size |
|---|---|
| `empty` | 0 |
| `tiny` | 1 byte .. 10 KB |
| `small` | 10 KB + 1 .. 100 KB |
| `medium` | 100 KB + 1 .. 1 MB |
| `large` | 1 MB + 1 .. 16 MB |
| `huge` | 16 MB + 1 .. 128 MB |
| `gigantic` | over 128 MB |
| `unknown` | not known |

## Duplicates and set functions

These work on the whole result, after every other term: `dupe:size ext:jpg` is the JPEG files
that have the same size as another JPEG file. They go anywhere in the query that is ANDed
(also inside a `< >` group), not inside `|` or after `!`. The value of `dupe:`, `distinct:`
and `unique:` is a `;` list of properties, named like their functions: `name`, `stem`, `ext`,
`path` (`full-path`), `parent`, `type`, `size`, `size-on-disk`, `dm`, `dc`, `da`, date
components (`dmyear`, `dcdate`), `attributes`, `child-count`, `run-count` and the other number
and text functions. Text compares by the search's case and accent settings (`case:dupe:name`).
Items whose value is `unknown` are left out.

| Function | Result |
|---|---|
| `dupe:` | items that share the values with another result (`dupe:size;name`); `dupe:` alone compares names |
| `dupe-count:` | only duplicate groups of this many items (`dupe-count:3`, `dupe-count:>=3`) |
| `dupe-min:` | only duplicate groups of at least this many items (2 by default) |
| `dupe-max:` | only duplicate groups of at most this many items |
| `dupe-from:` | only duplicate groups with an item inside one of these folders (`dupe:size dupe-from:D:\incoming`) |
| `distinct:` | the first result for each distinct value (`distinct:ext`) |
| `distinct-sort:` | like `distinct:`, sorted by the value |
| `unique:` | results whose value no other result has |
| `count:` | at most this many results (`count:100`) |
| `sizedupe:` | Everything 1.4: `dupe:size` |
| `namepartdupe:` | Everything 1.4: `dupe:stem` |
| `dmdupe:`, `dcdupe:`, `dadupe:` | Everything 1.4: `dupe:dm`, `dupe:dc`, `dupe:da` |
| `attribdupe:` | Everything 1.4: `dupe:attributes` |

`dupe-count:`, `dupe-min:`, `dupe-max:` and `dupe-from:` without `dupe:` mean `dupe:name`. Only
one of `dupe:`, `distinct:` and `unique:` can be used in a search. Duplicates come grouped and
the groups in order of their value (smallest size first); within a group, and for `unique:` and
`distinct:`, items keep the search's order. Memory is bounded: a duplicate search keeps a small
row and the compared values of each candidate, and stops with "too many results for this
function" past 512 MB instead of growing; narrow it with other terms (`dupe:size size:>1mb`).

## Macros

Filter macros keep files by extension, Everything's default lists; a value after the colon is
ANDed (`audio:abba`):

| Macro | Extensions |
|---|---|
| `audio:` | aac ac3 aif aifc aiff au cda dts fla flac it m1a m2a m3u m4a mid midi mka mod mp2 mp3 mpa ogg opus ra rmi snd spc umx voc wav wma xm |
| `zip:` | 7z ace arj bz2 cab gz gzip jar r00..r29 rar tar tgz xz z zip zst |
| `doc:` | c chm cpp csv cxx doc docm docx dot dotm dotx h hpp htm html hxx ini java lua md mht mhtml odp ods odt pdf potm potx ppam pps ppsm ppsx ppt pptm pptx rtf sldm sldx thmx txt vsd wpd wps wri xlam xls xlsb xlsm xlsx xltm xltx xml |
| `exe:` | bat cmd com exe msi msp ps1 scr |
| `pic:`, `image:` | ani avif bmp gif heic heif ico jfif jpe jpeg jpg pcx png psd svg tga tif tiff webp wmf |
| `video:` | 3g2 3gp 3gp2 3gpp amr amv asf avi bdmv bik d2v divx drc dsa dsm dss dsv evo f4v flc fli flic flv hdmov ifo ivf m1v m2p m2t m2ts m2v m4b m4p m4v mkv mov mp2v mp4 mp4v mpe mpeg mpg mpls mpv2 mpv4 mts ogm ogv pss pva qt ram ratdvd rm rmm rmvb roq rpm smil smk swf tp tpr ts vob vp6 webm wm wmp wmv |

User macros (and, in Phase 16, saved filters and bookmarks) map a name to search text:
`mine:` expands to its text as a group, and a value after it is ANDed. A user macro may replace
a built-in filter macro; it cannot replace a function.

## UI-state functions

These set up the result list (Phase 16) and never filter. The query keeps them for the search
UI: `columns:`, `add-columns:`, `addcol:`, `remove-columns:`, `layout:`, `add-layout:`,
`remove-layout:`, `sort:`, `sort-ascending:`, `sort-descending:`, `sort-mix:`, `no-sort-mix:`,
`folders-first:`, `no-folders-first:`, `folders-first-ascending:`, `folders-first-descending:`,
`alternate-row-color:`, `no-alternate-row-color:`, `on-top:`, `no-on-top:`, `folders-sidebar:`,
`no-folders-sidebar:`, `bookmarks-sidebar:`, `no-bookmarks-sidebar:`, `filters-sidebar:`,
`no-filters-sidebar:`, `preview:`, `no-preview:`, `thumbnails:`, `max-threads:`,
`regular-expression-match0:`..`9:` (`regmatch0:`..`9:`).

## Not yet supported

These Everything functions are recognised and refused with "not yet supported" and the reason,
so a query never silently matches the wrong thing:

| Functions | Why |
|---|---|
| `textplain:` | text read through a Windows IFilter (Task 73) |
| `perceived-type:`, `content-type:`, `document-content-type:`, `shortcut-target:`, `volume-label:`, `location:`, `loc:`, `computer:`, `url:`, `owner:`, `protected:`, `offline:`, `online:`, `offline-availability:`, `offline-status:`, `is-running:`, `shared-with:`, `status:`, `content-status:`, `character-encoding:`, `page-count:`, `slide-count:`, `total-editing-time:`, `md5:`, `sha1:`, `sha256:`, `crc64:`, `crc:`, `digital-signature-name:`, `digital-signature-timestamp:`, `version:`, `product-name:`, `product-version:`, `company:`, `copyright:`, `trademarks:`, `description:`, `details:`, `system-index:`, `si:` | file properties read from disk (Task 73) |
| `horizontal-resolution:`, `vertical-resolution:`, `camera-maker:`, `camera-model:`, `lens-model:`, `aperture:`, `f-stop:`, `max-aperture:`, `exposure-time:`, `exposure-bias:`, `exposure-program:`, `exif-version:`, `flash-mode:`, `focal-length:`, `35mm-focal-length:`, `iso-speed:`, `light-source:`, `metering-mode:`, `brightness:`, `contrast:`, `saturation:`, `white-balance:`, `subject-distance:`, `latitude:`, `longitude:`, `altitude:` | image properties (Task 73) |
| `authors:`, `composer:`, `conductor:`, `director:`, `producer:`, `writer:`, `mood:`, `subtitle:`, `beats-per-minute:`, `bpm:`, `initial-key:`, `length:`, `duration:`, `audio-bitrate:`, `audio-bits-per-sample:`, `audio-channels:`, `audio-format:`, `audio-sample-rate:`, `audio-track-count:`, `video-bitrate:`, `video-format:`, `video-track-count:`, `subtitle-track-count:`, `total-bitrate:`, `frame-count:`, `frame-rate:`, `fps:`, `language:`, `part-of-a-compilation:`, `part-of-set:`, `period:`, `encoded-by:`, `publisher:`, `parental-rating:`, `parental-rating-reason:` | audio and video properties (Task 73) |
| `subject:`, `category:`, `tags:`, `tag:`, `rating:`, `people:`, `last-author:`, `software:`, `from:`, `to:` | document properties (Task 73) |
| `filelist-filename:`, `filelist-full-path:`, `network-index-host:` | file lists (Phase 16) |
| `camera:`, `taken:`, `has:`, `contents:`, `source:`, `is:`, `w:`, `h:` | library search terms; the library keeps its own parser ([Library](library.md#searching)) until it moves to this language |
| `pinyin:`, `pinyin-jian:`, `pinyin-quan:` | Pinyin matching needs a Pinyin table Keel does not ship yet |

## Where Keel differs from Everything

- `in:` (a folder, at any depth) and `kind:` are Keel's own.
- `exists:` looks in Keel's index, not on disk; `dupe-from:` keeps whole duplicate groups that
  have an item in the folder; set functions skip items whose compared value is `unknown`; tree
  functions and duplicate searches are bounded (above) where Everything is not.
- Duplicates by content hash (`dupe:sha256`) wait for the hash functions (Phase 15, Task 73);
  the library's duplicate finder compares content today.
- Size comparisons use the value itself (`size:>1mb` is more than 1,048,576 bytes); equality uses
  the unit's granularity like Everything (`size:1mb` is 1 MB up to 2 MB minus one byte).
- `pastweek` is the last seven days up to now; `lastweek` is the previous calendar week.
- `type:` uses Keel's table by extension unless the item's source reads the platform's type
  description.
- Evaluation order: cheap terms (name, size, indexed dates) run before costly ones (type, dates
  read from file properties, `$property:` terms), unless `no-reorder:` is typed or the query uses
  regex captures.
