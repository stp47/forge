use super::*;
use std::os::unix::fs::symlink;

#[test]
fn only_regular_files_and_directories_are_available() {
    let project = tempfile::tempdir().unwrap();
    let root = File::open(project.path()).unwrap();
    std::fs::create_dir(project.path().join("folder")).unwrap();
    File::create(project.path().join("folder/file")).unwrap();
    symlink("folder", project.path().join("alias")).unwrap();
    symlink("folder/file", project.path().join("link")).unwrap();
    assert!(regular(&root, "folder/file").is_ok());
    assert!(regular(&root, "folder").is_err());
    assert!(directory(&root, "alias").is_err());
    assert!(regular(&root, "alias/file").is_err());
    assert!(regular(&root, "link").is_err());
    for path in ["..", "/a", "./a", "a//b", "a/../b", "x\\y", "a\0b"] {
        assert!(!valid_path(path));
    }
}

#[test]
fn pages_are_ordered_complete_and_disjoint() {
    let dir = tempfile::tempdir().unwrap();
    let root = File::open(dir.path()).unwrap();
    for n in (0..PAGE + 5).rev() {
        File::create(dir.path().join(format!("f{n:03}"))).unwrap();
    }
    let mut query = Listing {
        path: String::new(),
        hidden: false,
        after: None,
    };
    let first = page(
        &directory(&root, "").unwrap(),
        &query,
        true,
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(first.entries.len(), PAGE);
    assert!(first.next.is_some());
    query.after = first.next;
    let last = page(
        &directory(&root, "").unwrap(),
        &query,
        true,
        &CancellationToken::new(),
    )
    .unwrap();
    assert!(last.next.is_none());
    assert_eq!(last.entries.len(), 5);
    for (i, e) in first.entries.iter().chain(&last.entries).enumerate() {
        assert_eq!(e.name, format!("f{i:03}"));
    }
}

#[tokio::test]
async fn disconnect_releases_the_worker_slot() {
    static LIMIT: Semaphore = Semaphore::const_new(1);
    let body = stream(LIMIT.try_acquire().unwrap(), |mut sink| {
        let buffer = vec![0; CHUNK];
        loop {
            sink.write_all(&buffer)?;
        }
    });
    assert!(LIMIT.try_acquire().is_err());
    drop(body);
    let _slot = tokio::time::timeout(Duration::from_secs(2), LIMIT.acquire())
        .await
        .unwrap()
        .unwrap();
}

fn collector() -> (Sink, mpsc::Receiver<Bytes>) {
    let (tx, rx) = mpsc::channel(16);
    (
        Sink {
            tx,
            discard: Cell::new(false),
        },
        rx,
    )
}

#[test]
fn archive_uses_the_open_directory_after_a_rename() {
    use std::fs::{create_dir_all, rename, write};
    let project = tempfile::tempdir().unwrap();
    let base = project.path();
    create_dir_all(base.join("docs/nested")).unwrap();
    write(base.join("docs/nested/report.md"), b"original").unwrap();
    write(base.join("docs/nested/.gitignore"), "private\n").unwrap();
    write(base.join("docs/nested/private"), b"not published").unwrap();
    let (dir, rules) = archive::source(File::open(base).unwrap(), "docs").unwrap();
    assert!(rules.is_some());
    rename(base.join("docs"), base.join("previous")).unwrap();
    create_dir_all(base.join("docs/nested")).unwrap();
    write(base.join("docs/nested/report.md"), b"replacement").unwrap();
    let (sink, mut rx) = collector();
    archive::write(&dir, "docs", rules, &sink).unwrap();
    let mut bytes = Vec::new();
    while let Ok(data) = rx.try_recv() {
        bytes.extend_from_slice(&data);
    }
    let mut zip = zip::ZipArchive::new(io::Cursor::new(bytes)).unwrap();
    assert!(zip.by_name("nested/private").is_err());
    let mut report = String::new();
    zip.by_name("nested/report.md")
        .unwrap()
        .read_to_string(&mut report)
        .unwrap();
    assert_eq!(report, "original");
}

#[test]
fn incomplete_archive_never_sends_a_success_footer() {
    let project = tempfile::tempdir().unwrap();
    let root = File::open(project.path()).unwrap();
    File::create(project.path().join("unsupported:name")).unwrap();
    let (sink, mut rx) = collector();
    assert!(archive::write(&root, "", None, &sink).is_err());
    assert!(rx.try_recv().is_err());
}

#[test]
fn invalid_rule_files_disable_source_without_hiding_directory_contents() {
    let project = tempfile::tempdir().unwrap();
    let base = project.path();
    let load = || archive::source(File::open(base).unwrap(), "").unwrap().1;
    let ignore = base.join(".gitignore");
    symlink("ignored", &ignore).unwrap();
    assert!(load().is_none());
    std::fs::remove_file(&ignore).unwrap();
    std::fs::write(&ignore, [0xff]).unwrap();
    assert!(load().is_none());
    File::create(&ignore).unwrap().set_len(262145).unwrap();
    assert!(load().is_none());
}

#[test]
fn direct_download_rejects_growth_and_truncation_before_the_last_chunk() {
    let project = tempfile::tempdir().unwrap();
    let root = File::open(project.path()).unwrap();
    for new_len in [3, 20] {
        let handle = File::create(project.path().join("file")).unwrap();
        handle.set_len(10).unwrap();
        let (file, meta) = regular(&root, "file").unwrap();
        handle.set_len(new_len).unwrap();
        let (sink, mut rx) = collector();
        assert!(send_file(file, &meta, &sink).is_err());
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn cursor_boundaries_keep_folder_file_order_on_mixed_pages() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let mut expected = Vec::new();
    for i in 0..PAGE + 1 {
        let name = format!("Ω{i:03}");
        std::fs::create_dir(root.join(&name)).unwrap();
        expected.push(name);
    }
    for i in 0..PAGE - 1 {
        let name = format!("0{i:03} + #");
        File::create(root.join(&name)).unwrap();
        expected.push(name);
    }
    let mut query = Listing {
        path: String::new(),
        hidden: false,
        after: None,
    };
    for (i, want) in expected.chunks(PAGE).enumerate() {
        let listing = page(
            &File::open(root).unwrap(),
            &query,
            true,
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(
            listing
                .entries
                .into_iter()
                .map(|e| e.name)
                .collect::<Vec<_>>(),
            want
        );
        assert_eq!(listing.next.is_none(), i == 1);
        query.after = listing.next;
    }
    for key in ["", "1", "x", "0.", "1../note", "Ω", "1\u{202e}pdf"] {
        assert!(cursor(key).is_none());
    }
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(page(&File::open(root).unwrap(), &query, true, &cancel).is_err());
}

#[test]
fn unsupported_entries_do_not_block_regular_files() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixListener;
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path();
    let root = File::open(base).unwrap();
    let _socket = UnixListener::bind(base.join("socket")).unwrap();
    File::create(base.join(std::ffi::OsStr::from_bytes(b"bad\xff"))).unwrap();
    File::create(base.join("report\u{202e}exe")).unwrap();
    File::create(base.join("empty")).unwrap();
    assert!(regular(&root, "socket").is_err());
    let query = Listing {
        path: String::new(),
        hidden: true,
        after: None,
    };
    let result = page(&root, &query, true, &CancellationToken::new()).unwrap();
    assert!(result.partial);
    assert_eq!(result.entries.len(), 1);
    assert_eq!(result.entries[0].size, Some(0));
}

#[tokio::test]
async fn stream_reports_a_late_io_failure() {
    use futures_util::StreamExt;
    static PERMITS: Semaphore = Semaphore::const_new(1);
    let mut data = stream(PERMITS.try_acquire().unwrap(), |sink| {
        sink.send(Bytes::from_static(b"preview"))?;
        Err(io::ErrorKind::UnexpectedEof.into())
    })
    .into_data_stream();
    assert_eq!(data.next().await.unwrap().unwrap(), "preview");
    assert!(data.next().await.unwrap().is_err());
    assert!(data.next().await.is_none());
}

#[tokio::test]
async fn a_buffered_download_holds_its_slot_until_the_body_is_dropped() {
    static LIMIT: Semaphore = Semaphore::const_new(1);
    let (done, ready) = tokio::sync::oneshot::channel();
    let body = stream(LIMIT.try_acquire().unwrap(), move |sink| {
        sink.send(Bytes::from_static(b"buffered"))?;
        done.send(()).unwrap();
        Ok(())
    });
    ready.await.unwrap();
    assert!(LIMIT.try_acquire().is_err());
    drop(body);
    let _slot = tokio::time::timeout(Duration::from_secs(2), LIMIT.acquire())
        .await
        .unwrap()
        .unwrap();
}
