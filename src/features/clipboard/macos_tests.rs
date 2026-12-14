//! Exercise both clipboard directions against an isolated AppKit pasteboard.
//! Only the transport is looped back. No account, screen, or general clipboard.
use super::*;
use std::fs;
use tokio::time::{sleep, timeout};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = temporary_root()
            .unwrap()
            .join(format!("UU-copy-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn descriptor(name: &str, size: u64) -> ClipboardFileDescriptor {
    ClipboardFileDescriptor {
        file_name: name.into(),
        file_size: size,
        ..Default::default()
    }
}

#[tokio::test]
async fn corrupt_or_unsafe_copies_never_publish_a_partial_file() {
    for list in [
        vec![descriptor("../escape", 1)],
        vec![descriptor("file", MAX_BYTES + 1)],
        vec![descriptor("one", 1), descriptor("ONE", 1)],
        vec![ClipboardFileDescriptor {
            file_attributes: 0x400,
            ..descriptor("link", 1)
        }],
        vec![descriptor("empty", 0); MAX_ITEMS + 1],
    ] {
        assert!(
            Batch::receive(
                list,
                || true,
                |_, _, _| panic!("invalid manifest fetched data")
            )
            .await
            .is_err()
        );
    }
    let list = vec![descriptor("ok", 0), descriptor("cut", 100)];
    assert!(
        Batch::receive(list.clone(), || true, |_, _, _| Ok(vec![]))
            .await
            .is_err()
    );
    assert!(
        Batch::receive(list.clone(), || true, |_, _, n| Ok(vec![0; n + 1]))
            .await
            .is_err()
    );
    assert!(
        Batch::receive(list, || false, |_, _, _| panic!("cancelled copy read data"))
            .await
            .is_err()
    );
}

#[test]
fn links_do_not_grant_access_to_their_targets() {
    let fixture = Fixture::new();
    let path = fixture.0.join("plain");
    let link = fixture.0.join("link");
    fs::write(&path, b"test").unwrap();
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(collect_files(&[link]).is_err());
    assert!(collect_files(std::slice::from_ref(&fixture.0)).is_err());
}

#[test]
fn changed_source_is_never_mixed_into_an_in_flight_copy() {
    let fixture = Fixture::new();
    let path = fixture.0.join("document");
    let updated = fixture.0.join("replacement");
    fs::write(&path, b"before").unwrap();
    let batch = collect_files(std::slice::from_ref(&path)).unwrap();
    let read = ClipboardFileContentsRequest {
        flags: 2,
        requested_len: 6,
        ..Default::default()
    };
    assert_eq!(batch.read(&read).unwrap(), b"before");
    fs::write(&updated, b"secret").unwrap();
    fs::rename(&updated, &path).unwrap();
    assert!(batch.read(&read).is_err());
    let batch = collect_files(std::slice::from_ref(&path)).unwrap();
    fs::write(&path, b"modified").unwrap();
    assert!(batch.read(&read).is_err());
}

async fn wait_until(check: impl Fn() -> bool) {
    timeout(Duration::from_secs(4), async {
        while !check() {
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("clipboard condition never became true")
}

// A blocked connection must not suppress or duplicate the healthy one's offer.
async fn backpressure(offers: &mut mpsc::Receiver<FileOffer>, path: &Path) {
    let slow = Clipboard::new();
    let (tx, mut queue) = mpsc::channel(1);
    *lock(&slow.0.sender) = Some(tx);
    slow.0
        .enqueue(Outbound::Cleanup(Envelope::default()))
        .unwrap();
    slow.set_enabled(true).unwrap();
    slow.policy(true, true);
    wait_until(|| slow.snapshot().error.is_some()).await;
    publish_urls(&[path.to_owned()], generation()).unwrap();
    let current = next_offer(offers).await;
    assert_eq!(current.manifest().unwrap()[0].file_size, 6);
    assert!(matches!(
        queue.recv().await.unwrap().item,
        Outbound::Cleanup(_)
    ));
    let retry = timeout(Duration::from_secs(2), queue.recv())
        .await
        .unwrap()
        .unwrap();
    let Outbound::Message(epoch, packet) = retry.item else {
        panic!("missing retry")
    };
    assert_eq!(epoch, slow.epoch());
    let Some(ClipboardRequestKind::FormatList(list)) = packet.request.unwrap().clip.unwrap().which
    else {
        panic!("not a format list")
    };
    assert_eq!(list.openuuyc_age_ms, None, "retried the obsolete greeting");
    sleep(POLL * 3).await;
    assert!(queue.try_recv().is_err());
    assert!(
        offers.try_recv().is_err(),
        "healthy channel received two copies"
    );
    assert!(slow.snapshot().error.is_none());
    slow.suspend();
}

async fn next_offer(offers: &mut mpsc::Receiver<FileOffer>) -> FileOffer {
    timeout(Duration::from_secs(4), offers.recv())
        .await
        .expect("missing file offer")
        .unwrap()
}

fn delayed_copy(path: &Path) -> u64 {
    let before = generation();
    let status = std::process::Command::new("xcrun")
        .args([
            "swift",
            "-e",
            r#"
            import AppKit
            let env = ProcessInfo.processInfo.environment
            let pb = NSPasteboard(name: .init(env["UU_TEST_BOARD"]!))
            let stamp = pb.clearContents()
            Thread.sleep(forTimeInterval:0.35)
            let file = URL(fileURLWithPath: env["UU_TEST_FILE"]!)
            guard pb.writeObjects([file as NSURL]), pb.changeCount == stamp else { exit(1) }
        "#,
        ])
        .env(
            "UU_TEST_BOARD",
            unsafe { CStr::from_ptr(board()) }.to_str().unwrap(),
        )
        .env("UU_TEST_FILE", path)
        .status()
        .unwrap();
    assert!(status.success());
    assert_ne!(generation(), before);
    generation()
}

async fn wait_for_file(mac: &Clipboard, name: &str, since: Instant) -> Vec<PathBuf> {
    wait_until(|| matches!(mac.snapshot().file_copy,Some(FileCopy::Ready(at)) if at >= since))
        .await;
    let paths = file_urls().unwrap();
    assert!(
        own_copy(&paths) && paths.iter().any(|p| p.ends_with(name)),
        "wrong files published"
    );
    paths
}

// Simulate the Windows controller's alternate probe, with no list request
// between the FILEGROUPDESCRIPTORW and the fixed-task content reads.
async fn host_answers_windows_probe(path: &Path) {
    let host = Clipboard::new();
    host.host_role();
    host.platform(1);
    let client = Clipboard::new();
    client.platform(4);
    // Only the Mac side observes the named pasteboard. The other side speaks RPC.
    client.0.active.store(true, Ordering::Release);
    let (to_client, to_host) = (client.clone(), host.clone());
    let (sent, mut lists) = mpsc::channel(4);
    let sender = tokio::spawn(host.sender(move |_, packet| {
        let to_client = to_client.clone();
        let sent = sent.clone();
        async move {
            if let Some(ClipboardRequestKind::FormatList(list)) =
                Envelope::decode(packet.as_slice())?
                    .request
                    .and_then(|r| r.clip?.which)
            {
                sent.send(list).await?;
            } else {
                to_client.receive(&packet)?;
            }
            Ok(())
        }
    }));
    let receiver = tokio::spawn(client.sender(move |_, packet| {
        let to_host = to_host.clone();
        async move { to_host.receive(&packet).map(|_| ()) }
    }));
    host.set_enabled(true).unwrap();
    host.policy(true, true);
    sleep(POLL * 2).await;
    assert!(
        lists.try_recv().is_err(),
        "host must wait for the controller"
    );
    client
        .0
        .emit(
            client.epoch(),
            request(
                11,
                ClipboardRequestKind::OpenuuycFormatListAsk(ClipboardFormatListAsk {}),
            ),
        )
        .unwrap();
    let list = timeout(Duration::from_secs(3), lists.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(list.openuuyc_age_ms.unwrap() >= 80);
    let format = list
        .formats
        .iter()
        .find(|f| f.name == "public.file-url")
        .unwrap();
    let blob = client.0.data(client.epoch(), format).unwrap();
    assert_eq!(blob.len(), 596);
    assert_eq!(&blob[..4], &1u32.to_le_bytes());
    assert_eq!(
        &blob[60..68],
        &filetime(&fs::metadata(path).unwrap()).to_le_bytes()
    );
    assert_eq!(&blob[72..76], &6u32.to_le_bytes());
    let name: Vec<_> = blob[76..]
        .chunks_exact(2)
        .map(|p| u16::from_le_bytes([p[0], p[1]]))
        .take_while(|c| *c != 0)
        .collect();
    assert_eq!(String::from_utf16(&name).unwrap(), "甲 file.txt");
    assert_eq!(
        client.0.read_file(client.epoch(), 0, 0, 2, 4, 2).unwrap(),
        b"cond"
    );
    assert_eq!(
        client.0.read_file(client.epoch(), 0, 0, 0, 6, 2).unwrap(),
        b"second"
    );

    // On reconnect an older remote clipboard must not displace a newer local one.
    let mut older = list;
    older.openuuyc_age_ms = Some(60_000);
    client
        .0
        .emit(
            client.epoch(),
            request(12, ClipboardRequestKind::FormatList(older)),
        )
        .unwrap();
    timeout(Duration::from_secs(3), lists.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(file_urls().unwrap(), [path]);
    host.suspend();
    client.suspend();
    sender.abort();
    receiver.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn finder_copies_round_trip_without_echo_or_stale_files() {
    let fixture = Fixture::new();
    let a = fixture.0.join("甲 file.txt");
    let b = fixture.0.join("乙資料夾");
    let c = fixture.0.join("檔案 C.bin");
    fs::write(&a, b"first").unwrap();
    fs::create_dir_all(b.join("empty")).unwrap();
    fs::write(b.join("zero"), []).unwrap();
    let contents: Vec<u8> = (0..FILE_BLOCK * 2 + 73).map(|i| (i % 251) as u8).collect();
    fs::write(&c, &contents).unwrap();
    let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_791_980_189);
    fs::File::open(&c).unwrap().set_modified(modified).unwrap();
    let initial = publish_urls(std::slice::from_ref(&a), generation()).unwrap();
    assert_eq!(file_urls().unwrap(), [a.clone()]);
    let mac = Clipboard::new();
    let (peer, mut offers) = Clipboard::isolated_files(Arc::new(|| true));
    mac.platform(1);
    peer.platform(4);
    let (to_mac, to_peer) = (mac.clone(), peer.clone());
    let sender = tokio::spawn(mac.sender(move |_, packet| {
        let to_peer = to_peer.clone();
        async move { to_peer.receive(&packet).map(|_| ()) }
    }));
    let pause = Arc::new(AtomicBool::new(false));
    let held = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let (hold_read, signal, release) = (pause.clone(), held.clone(), resume.clone());
    let receiver = tokio::spawn(peer.sender(move |_, packet| {
        let to_mac = to_mac.clone();
        let (hold_read, signal, release) = (hold_read.clone(), signal.clone(), release.clone());
        async move {
            if hold_read.load(Ordering::Acquire)
                && matches!(
                    Envelope::decode(packet.as_slice())?
                        .response
                        .and_then(|r| r.clip?.which),
                    Some(ClipboardResponseKind::FileContentsResponse(_))
                )
            {
                signal.notify_one();
                release.notified().await;
            }
            to_mac.receive(&packet).map(|_| ())
        }
    }));
    peer.set_enabled(true).unwrap();
    peer.policy(true, true);
    mac.set_enabled(true).unwrap();
    mac.set_files(false);
    mac.policy(true, true);
    assert!(!mac.snapshot().files);
    assert!(
        timeout(Duration::from_millis(220), offers.recv())
            .await
            .is_err()
    );
    mac.set_files(true);
    mac.policy(true, false);
    assert!(mac.snapshot().files && !mac.snapshot().files_allowed);
    assert!(
        timeout(Duration::from_millis(220), offers.recv())
            .await
            .is_err()
    );
    mac.policy(true, true);
    let first = next_offer(&mut offers).await;
    assert_eq!(first.manifest().unwrap()[0].file_size, 5);
    assert_eq!(first.read(0, 0, 5).unwrap(), b"first");
    fs::write(&a, b"second").unwrap();
    // The pasteboard generation changes at clearContents, not at writeObjects.
    let second = delayed_copy(&a);
    assert_ne!(initial, second);
    let repeat = next_offer(&mut offers).await;
    assert!(
        repeat.read(0, 0, 6).is_err(),
        "files require a fresh manifest"
    );
    assert_eq!(repeat.manifest().unwrap()[0].file_size, 6);
    assert_eq!(repeat.read(0, 0, 6).unwrap(), b"second");
    mac.suspend();
    mac.policy(true, true);
    assert_eq!(
        next_offer(&mut offers).await.manifest().unwrap()[0].file_size,
        6
    );

    backpressure(&mut offers, &a).await;
    // A local copy wins even if a remote block is already on its way.
    pause.store(true, Ordering::Release);
    peer.publish_files(vec![c.clone()]).await.unwrap();
    timeout(Duration::from_secs(3), held.notified())
        .await
        .unwrap();
    assert!(matches!(
        mac.snapshot().file_copy,
        Some(FileCopy::Receiving { .. })
    ));
    let latest = publish_urls(std::slice::from_ref(&b), generation()).unwrap();
    next_offer(&mut offers).await;
    assert!(mac.snapshot().file_copy.is_none());
    pause.store(false, Ordering::Release);
    resume.notify_one();
    sleep(POLL * 3).await;
    assert_eq!(generation(), latest);
    assert_eq!(file_urls().unwrap(), [b.clone()]);

    // Dropping control while waiting for the same task must invalidate it.
    pause.store(true, Ordering::Release);
    peer.publish_files(vec![c.clone()]).await.unwrap();
    timeout(Duration::from_secs(3), held.notified())
        .await
        .unwrap();
    mac.suspend();
    pause.store(false, Ordering::Release);
    resume.notify_one();
    sleep(POLL * 3).await;
    assert_eq!(generation(), latest);
    assert!(mac.snapshot().file_copy.is_none());
    mac.policy(true, true);
    next_offer(&mut offers).await;
    let since = Instant::now();
    peer.publish_files(vec![b.clone(), c.clone()])
        .await
        .unwrap();
    let copied = wait_for_file(&mac, "檔案 C.bin", since).await;
    assert_eq!(copied.len(), 2);
    assert!(copied[0].join("empty").is_dir());
    assert_eq!(fs::metadata(copied[0].join("zero")).unwrap().len(), 0);
    assert_eq!(
        fs::metadata(&copied[1]).unwrap().modified().unwrap(),
        modified
    );
    // Use AppKit in a second process. This exercises native URL decoding,
    // sandbox extensions and actual file copies independently of our reader.
    let status = std::process::Command::new("xcrun")
        .args(["swift","-e",r#"
            import AppKit
            let env = ProcessInfo.processInfo.environment
            let pb = NSPasteboard(name: .init(env["UU_TEST_BOARD"]!))
            let root = URL(fileURLWithPath: env["UU_TEST_TARGET"]!)
            for i in 1...2 {
                guard let urls = pb.readObjects(forClasses:[NSURL.self],
                            options:[.urlReadingFileURLsOnly:true]) as? [URL],
                      urls.count == 2 else { exit(2) }
                let target = root.appendingPathComponent("paste\(i)")
                try FileManager.default.createDirectory(at:target,withIntermediateDirectories:false)
                for url in urls {
                    try FileManager.default.copyItem(at:url,to:target.appendingPathComponent(url.lastPathComponent))
                }
            }
        "#])
        .env("UU_TEST_BOARD",unsafe { CStr::from_ptr(board()) }.to_str().unwrap())
        .env("UU_TEST_TARGET",&fixture.0)
        .status().unwrap();
    assert!(status.success());
    for paste in ["paste1", "paste2"] {
        let destination = fixture.0.join(paste);
        assert_eq!(fs::read(destination.join("檔案 C.bin")).unwrap(), contents);
        assert!(destination.join("乙資料夾/empty").is_dir());
        assert_eq!(
            fs::metadata(destination.join("乙資料夾/zero"))
                .unwrap()
                .len(),
            0
        );
    }
    wait_until(|| matches!(mac.snapshot().file_copy, Some(FileCopy::Ready(_)))).await;
    assert!(
        timeout(Duration::from_millis(230), offers.recv())
            .await
            .is_err(),
        "remote copy echoed"
    );

    let since = Instant::now();
    peer.publish_files(vec![a.clone()]).await.unwrap();
    let current = wait_for_file(&mac, "甲 file.txt", since).await;
    assert_eq!(fs::read(&current[0]).unwrap(), b"second");
    assert!(
        publish_urls(&copied, second).is_err(),
        "stale result replaced a newer copy"
    );
    publish_urls(std::slice::from_ref(&a), generation()).unwrap();
    assert_eq!(
        next_offer(&mut offers).await.manifest().unwrap()[0].file_size,
        6
    );
    mac.suspend();
    peer.suspend();
    sender.abort();
    receiver.abort();
    wait_until(|| !copied[0].exists() && !current[0].exists()).await;
    host_answers_windows_probe(&a).await;
    unsafe { fw_release_test_pasteboard(board()) };
}
