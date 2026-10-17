#![cfg(all(feature = "sevenz", feature = "tar"))]
use keel_vfs::ops::add_to_archive;
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

fn read(archive: &Path, inner: &str) -> String {
    let mut body = String::new();
    keel_vfs::archive::open_archive(archive)
        .unwrap()
        .read(inner)
        .unwrap()
        .read_to_string(&mut body)
        .unwrap();
    body
}

fn names(archive: &Path) -> Vec<String> {
    let mut v: Vec<_> = keel_vfs::archive::open_archive(archive)
        .unwrap()
        .entries()
        .unwrap()
        .into_iter()
        .map(|e| e.inner.trim_end_matches('/').to_owned())
        .collect();
    v.sort();
    v
}

fn add(archive: &Path, src: &[PathBuf], at: &str) -> anyhow::Result<()> {
    add_to_archive(archive, src, at, &|_| {}, &AtomicBool::new(false))
}

fn leftovers(dir: &Path) -> usize {
    fs::read_dir(dir)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("keel-partial")
        })
        .count()
}

fn roundtrip(name: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let archive = tmp.path().join(name);
    let a = tmp.path().join("a.txt");
    fs::write(&a, "first").unwrap();
    let folder = tmp.path().join("folder");
    fs::create_dir_all(folder.join("sub")).unwrap();
    fs::write(folder.join("sub").join("deep.txt"), "deep").unwrap();
    fs::write(folder.join("empty.txt"), "").unwrap();
    // Creates the archive, then adds to it, then replaces one entry.
    add(&archive, std::slice::from_ref(&a), "dir").unwrap();
    add(&archive, &[folder], "").unwrap();
    fs::write(&a, "updated").unwrap();
    add(&archive, &[a], "dir").unwrap();
    assert_eq!(
        names(&archive),
        [
            "dir/a.txt",
            "folder",
            "folder/empty.txt",
            "folder/sub",
            "folder/sub/deep.txt"
        ]
    );
    assert_eq!(read(&archive, "dir/a.txt"), "updated");
    assert_eq!(read(&archive, "folder/sub/deep.txt"), "deep");
    assert_eq!(read(&archive, "folder/empty.txt"), "");
    assert_eq!(leftovers(tmp.path()), 0);
}

#[test]
fn add_to_7z_creates_extends_and_replaces() {
    roundtrip("out.7z");
}

#[test]
fn add_to_tar_gz_creates_extends_and_replaces() {
    roundtrip("out.tar.gz");
    roundtrip("out.tar");
}

#[test]
fn tar_gz_stays_gzip() {
    let tmp = tempfile::tempdir().unwrap();
    let archive = tmp.path().join("x.tar.gz");
    let a = tmp.path().join("a.txt");
    fs::write(&a, "x").unwrap();
    add(&archive, &[a], "").unwrap();
    assert_eq!(fs::read(&archive).unwrap()[..2], [0x1f, 0x8b]);
}

#[test]
fn cancel_leaves_the_original_and_no_staging_file() {
    for name in ["c.7z", "c.tar.gz"] {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join(name);
        let a = tmp.path().join("a.txt");
        fs::write(&a, "first").unwrap();
        add(&archive, std::slice::from_ref(&a), "").unwrap();
        let original = fs::read(&archive).unwrap();
        fs::write(&a, vec![42u8; 2 << 20]).unwrap();
        let cancel = AtomicBool::new(false);
        let result = add_to_archive(
            &archive,
            &[tmp.path().join("a.txt")],
            "big",
            &|p| {
                if p.done_bytes > 0 {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            &cancel,
        );
        assert!(result.is_err(), "{name}");
        assert_eq!(fs::read(&archive).unwrap(), original, "{name}");
        assert_eq!(leftovers(tmp.path()), 0, "{name}");
    }
}

#[test]
fn adding_an_archive_into_itself_is_refused() {
    for name in ["s.7z", "s.tar.gz"] {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join(name);
        let a = tmp.path().join("a.txt");
        fs::write(&a, "x").unwrap();
        add(&archive, &[a], "").unwrap();
        let original = fs::read(&archive).unwrap();
        let err = add(&archive, std::slice::from_ref(&archive), "").unwrap_err();
        assert!(err.to_string().contains("itself"), "{err}");
        // A folder holding it counts too.
        assert!(add(&archive, &[tmp.path().to_path_buf()], "").is_err());
        assert_eq!(fs::read(&archive).unwrap(), original);
        assert_eq!(leftovers(tmp.path()), 0);
    }
}

#[test]
fn rar_and_unknown_formats_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.txt");
    fs::write(&a, "x").unwrap();
    let err = add(&tmp.path().join("x.rar"), std::slice::from_ref(&a), "").unwrap_err();
    assert!(err.to_string().contains("read-only"), "{err}");
    assert!(add(&tmp.path().join("x.tar.xz"), &[a], "").is_err());
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
}

/// Tarballs made with `tar -C dir .` name their entries `./a.txt`, and zips made on
/// Windows `dir\a.txt`: adding `a.txt` replaces that entry instead of leaving both (the
/// old one listed first, so it is the one the archive folder shows and reads).
#[cfg(feature = "zip")]
#[test]
fn adding_replaces_an_entry_spelled_another_way() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.txt");
    fs::write(&a, "new").unwrap();

    let tarball = tmp.path().join("t.tar");
    let mut builder = tar::Builder::new(fs::File::create(&tarball).unwrap());
    let mut header = tar::Header::new_gnu();
    header.set_size(3);
    header.set_mode(0o644);
    // Raw bytes: `append_data` would drop the `./`.
    header.as_old_mut().name[..7].copy_from_slice(b"./a.txt");
    header.set_cksum();
    builder.append(&header, &b"old"[..]).unwrap();
    builder.into_inner().unwrap();

    let zip_file = tmp.path().join("z.zip");
    let mut writer = zip::ZipWriter::new(fs::File::create(&zip_file).unwrap());
    writer
        .start_file("dir\\a.txt", zip::write::SimpleFileOptions::default())
        .unwrap();
    std::io::Write::write_all(&mut writer, b"old").unwrap();
    writer.finish().unwrap();

    for (archive, at, want) in [(&tarball, "", "a.txt"), (&zip_file, "dir", "dir/a.txt")] {
        add(archive, std::slice::from_ref(&a), at).unwrap();
        let normalised: Vec<String> = names(archive)
            .iter()
            .map(|n| keel_vfs::archive::safe_name(n).unwrap())
            .collect();
        assert_eq!(normalised, [want], "{}", archive.display());
        assert_eq!(read(archive, want), "new");
    }
}

#[cfg(feature = "zip")]
fn zip_with(path: &Path, entries: &[&str]) {
    let mut writer = zip::ZipWriter::new(fs::File::create(path).unwrap());
    for name in entries {
        if let Some(dir) = name.strip_suffix('/') {
            writer
                .add_directory(dir, zip::write::SimpleFileOptions::default())
                .unwrap();
        } else {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            std::io::Write::write_all(&mut writer, b"old").unwrap();
        }
    }
    writer.finish().unwrap();
}

/// Opening a FIFO blocks until a writer shows up: it is refused before anything opens it.
#[cfg(all(unix, feature = "zip"))]
#[test]
fn add_to_zip_refuses_a_fifo() {
    let tmp = tempfile::tempdir().unwrap();
    let archive = tmp.path().join("f.zip");
    zip_with(&archive, &["old.txt"]);
    let original = fs::read(&archive).unwrap();
    let folder = tmp.path().join("folder");
    fs::create_dir(&folder).unwrap();
    let fifo = folder.join("pipe");
    assert!(std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(add(&archive, &[folder], "").map_err(|e| e.to_string()));
    });
    let err = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("add_to_zip blocked on the FIFO")
        .unwrap_err();
    assert!(err.contains("not a regular file"), "{err}");
    assert_eq!(fs::read(tmp.path().join("f.zip")).unwrap(), original);
    assert_eq!(leftovers(tmp.path()), 0);
}

#[cfg(feature = "zip")]
#[test]
fn add_to_zip_refuses_a_folder_named_like_an_old_file() {
    let tmp = tempfile::tempdir().unwrap();
    let archive = tmp.path().join("z.zip");
    zip_with(&archive, &["x"]);
    let original = fs::read(&archive).unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("x")).unwrap();
    fs::write(src.join("x").join("a"), "new").unwrap();
    let err = add(&archive, &[src.join("x")], "").unwrap_err();
    assert!(
        err.to_string().contains("a file and a folder named x"),
        "{err}"
    );
    assert_eq!(fs::read(&archive).unwrap(), original);
    assert_eq!(leftovers(tmp.path()), 0);
}

#[cfg(feature = "zip")]
#[test]
fn add_to_zip_refuses_a_file_named_like_an_old_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let archive = tmp.path().join("z.zip");
    // `x` is only implied by `x/a`; an explicit `y/` entry clashes too.
    zip_with(&archive, &["x/a", "y/"]);
    let original = fs::read(&archive).unwrap();
    for name in ["x", "y"] {
        let src = tmp.path().join(name);
        fs::write(&src, "new").unwrap();
        let err = add(&archive, &[src], "").unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("a file and a folder named {name}")),
            "{err}"
        );
        assert_eq!(fs::read(&archive).unwrap(), original);
    }
    assert_eq!(leftovers(tmp.path()), 0);
}

#[cfg(feature = "zip")]
#[test]
fn a_cancelled_add_to_zip_leaves_only_the_zip() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("out");
    fs::create_dir(&dir).unwrap();
    let archive = dir.join("c.zip");
    zip_with(&archive, &["old.txt"]);
    let original = fs::read(&archive).unwrap();
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("a.txt"), "a").unwrap();
    fs::write(src.join("b.txt"), "b").unwrap();
    let cancel = AtomicBool::new(false);
    let result = add_to_archive(
        &archive,
        &[src],
        "",
        &|p| {
            if p.done_items >= 1 {
                cancel.store(true, Ordering::Relaxed);
            }
        },
        &cancel,
    );
    assert!(result.is_err());
    let left: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["c.zip"]);
    assert_eq!(fs::read(&archive).unwrap(), original);
}
