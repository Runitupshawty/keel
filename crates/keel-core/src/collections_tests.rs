use super::*;
use crate::index::tests::{id_of, walk, write};
use crate::library::tests::folder;
use crate::library::Source;
use std::sync::Arc;

fn fixture() -> (tempfile::TempDir, tempfile::TempDir, Library, Arc<Source>) {
    let files = tempfile::tempdir().unwrap();
    for name in ["a.txt", "b.txt", "c.txt", "sub/d.txt"] {
        write(&files.path().join(name), name);
    }
    let data = tempfile::tempdir().unwrap();
    let lib = Library::open(data.path(), "t").unwrap();
    let src = lib
        .source(&lib.add_source(folder("F", files.path())).unwrap())
        .unwrap();
    walk(&src, &lib.router()).unwrap();
    (files, data, lib, src)
}

fn r(src: &Source, rel: &str) -> RecordRef {
    RecordRef {
        source: src.id.clone(),
        id: id_of(src, rel).unwrap(),
    }
}

fn names(lib: &Library, id: CollectionId) -> Vec<String> {
    (lib.collection_items(id).unwrap().into_iter())
        .map(|h| h.name)
        .collect()
}

#[test]
fn collections_are_created_renamed_and_deleted() {
    let (_files, _data, lib, _src) = fixture();
    let trip = lib.create_collection("Trip").unwrap();
    let album = lib.create_collection("album").unwrap();
    assert!(lib.create_collection("trip").is_err(), "names are unique");
    assert!(lib.create_collection(" x").is_err());
    assert!(lib.rename_collection(album, "TRIP").is_err());
    lib.rename_collection(album, "Album").unwrap();
    let all = lib.collections().unwrap();
    assert_eq!(
        all.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        ["Album", "Trip"]
    );
    lib.delete_collection(trip).unwrap();
    assert!(lib.delete_collection(trip).is_err());
    assert!(lib.rename_collection(trip, "x").is_err());
    assert_eq!(lib.collections().unwrap().len(), 1);
}

#[test]
fn items_keep_the_order_they_are_given() {
    let (_files, _data, lib, src) = fixture();
    let id = lib.create_collection("Picks").unwrap();
    let (a, b, c, d) = (
        r(&src, "a.txt"),
        r(&src, "b.txt"),
        r(&src, "c.txt"),
        r(&src, "sub/d.txt"),
    );
    // Added in this order, not by name; a repeat stays where it was.
    assert_eq!(
        lib.add_to_collection(id, &[c.clone(), a.clone()]).unwrap(),
        2
    );
    assert_eq!(
        lib.add_to_collection(id, &[d.clone(), c.clone()]).unwrap(),
        1
    );
    assert_eq!(names(&lib, id), ["c.txt", "a.txt", "d.txt"]);
    assert_eq!(lib.collections().unwrap()[0].items, 3);

    // Dragging `d` before `c`, then `c` and `a` (in collection order) to the end.
    lib.move_in_collection(id, std::slice::from_ref(&d), Some(&c))
        .unwrap();
    assert_eq!(names(&lib, id), ["d.txt", "c.txt", "a.txt"]);
    lib.move_in_collection(id, &[a.clone(), c.clone()], None)
        .unwrap();
    assert_eq!(names(&lib, id), ["d.txt", "c.txt", "a.txt"]);
    lib.move_in_collection(id, std::slice::from_ref(&a), Some(&d))
        .unwrap();
    assert_eq!(names(&lib, id), ["a.txt", "d.txt", "c.txt"]);
    // Onto itself, or before something not in the collection: no harm.
    lib.move_in_collection(id, std::slice::from_ref(&a), Some(&a))
        .unwrap();
    assert_eq!(names(&lib, id), ["d.txt", "c.txt", "a.txt"]);
    lib.move_in_collection(id, std::slice::from_ref(&d), Some(&b))
        .unwrap();
    assert_eq!(names(&lib, id), ["c.txt", "a.txt", "d.txt"]);

    assert_eq!(lib.remove_from_collection(id, &[a, b]).unwrap(), 1);
    assert_eq!(names(&lib, id), ["c.txt", "d.txt"]);
    assert!(lib.add_to_collection(999, &[c]).is_err());
}

#[test]
fn gone_records_leave_the_collection_and_the_rest_survive_reopening() {
    let (files, data, lib, src) = fixture();
    let id = lib.create_collection("Picks").unwrap();
    lib.add_to_collection(id, &[r(&src, "b.txt"), r(&src, "a.txt"), r(&src, "c.txt")])
        .unwrap();
    std::fs::remove_file(files.path().join("a.txt")).unwrap();
    walk(&src, &lib.router()).unwrap();
    assert_eq!(names(&lib, id), ["b.txt", "c.txt"]);
    assert_eq!(
        lib.collections().unwrap()[0].items,
        2,
        "forgotten when read"
    );

    drop((src, lib));
    let lib = Library::open(data.path(), "t").unwrap();
    assert_eq!(names(&lib, id), ["b.txt", "c.txt"]);
    // A removed source takes its items with it.
    let source = lib.sources()[0].id.clone();
    lib.remove_source(&source, false).unwrap();
    assert!(names(&lib, id).is_empty());
    // Deleting a collection never touches the files.
    lib.delete_collection(id).unwrap();
    assert!(files.path().join("b.txt").exists());
}

#[test]
fn collection_item_writes_do_not_lose_concurrent_adds() {
    let (_files, _data, lib, src) = fixture();
    let trip = lib.create_collection("Trip").unwrap();
    // Two writers (as the UI and a sync apply), each adding its own records one by one.
    std::thread::scope(|s| {
        for half in [0, 50] {
            let (lib, src) = (&lib, &src);
            s.spawn(move || {
                for i in half..half + 50 {
                    let rec = RecordRef {
                        source: src.id.clone(),
                        id: 1000 + i,
                    };
                    lib.add_items(trip, &[rec]).unwrap();
                }
            });
        }
    });
    assert_eq!(lib.item_refs(trip).unwrap().len(), 100);
}
