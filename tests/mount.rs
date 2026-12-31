//! Mounts a simulated phone for real (macFUSE needed) and uses it through the file system.
//! One test, because mounts are slow and share `/Volumes`.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use andromac::engine::Engine;
use andromac::fs::mount;
use mtp_rs::MtpDevice;
use mtp_rs::virtual_device::{VirtualDeviceConfig, VirtualStorageConfig};

fn phone(dir: &Path, staging: &Path) -> Arc<Engine> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let config = VirtualDeviceConfig {
        serial: format!("andromac-{}", std::process::id()),
        storages: vec![VirtualStorageConfig {
            description: "Internal storage".into(),
            capacity: 64 << 30,
            backing_dir: dir.into(),
            read_only: false,
        }],
        ..Default::default()
    };
    let device = rt
        .block_on(MtpDevice::builder().open_virtual(config))
        .unwrap();
    Engine::new(rt, device, staging.into()).unwrap()
}

fn sent(e: &Engine) {
    let start = Instant::now();
    while !e.transfers().is_empty() {
        assert!(
            start.elapsed() < Duration::from_secs(40),
            "not sent: {:?}",
            e.transfers()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 + i / 4096) as u8).collect()
}

#[test]
fn a_phone_in_finder() {
    let (backing, staging) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let real = backing.path();
    let big = pattern(20_000_003);
    fs::create_dir(real.join("DCIM")).unwrap();
    fs::write(real.join("DCIM/big.bin"), &big).unwrap();
    fs::write(real.join("note.txt"), "old text").unwrap();

    let engine = phone(real, staging.path());
    let mut m = mount(engine.clone(), "Andromac Self Test").unwrap();
    let vol = m.path.join("Internal storage");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Reading, whole and in the middle.
        assert_eq!(fs::read(vol.join("DCIM/big.bin")).unwrap(), big);
        let mut f = fs::File::open(vol.join("DCIM/big.bin")).unwrap();
        f.seek(SeekFrom::Start(12_345_678)).unwrap();
        let mut part = [0; 1000];
        f.read_exact(&mut part).unwrap();
        assert_eq!(part[..], big[12_345_678..12_346_678]);
        drop(f);

        // A new file, an empty one, and a new folder with a file in it.
        fs::write(vol.join("new.bin"), &big).unwrap();
        fs::write(vol.join("empty.txt"), "").unwrap();
        fs::create_dir(vol.join("Trip")).unwrap();
        fs::write(vol.join("Trip/a.txt"), "a").unwrap();
        sent(&engine);
        assert_eq!(fs::read(real.join("new.bin")).unwrap(), big);
        assert_eq!(fs::read(real.join("empty.txt")).unwrap(), b"");
        assert_eq!(fs::read(real.join("Trip/a.txt")).unwrap(), b"a");
        assert_eq!(fs::read(vol.join("new.bin")).unwrap(), big);

        // Saving in place: append, then overwrite.
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(vol.join("note.txt"))
            .unwrap();
        f.write_all(b" and more").unwrap();
        drop(f);
        sent(&engine);
        assert_eq!(
            fs::read(real.join("note.txt")).unwrap(),
            b"old text and more"
        );
        fs::write(vol.join("note.txt"), "short").unwrap();
        sent(&engine);
        assert_eq!(fs::read(real.join("note.txt")).unwrap(), b"short");

        // Saving the way most apps do: a new file renamed over the old one.
        fs::write(vol.join("note.tmp"), "atomic").unwrap();
        fs::rename(vol.join("note.tmp"), vol.join("note.txt")).unwrap();
        sent(&engine);
        assert_eq!(fs::read(real.join("note.txt")).unwrap(), b"atomic");
        assert!(!real.join("note.tmp").exists());
        // And with the new file already sent.
        fs::write(vol.join("note.tmp"), "atomic 2").unwrap();
        sent(&engine);
        fs::rename(vol.join("note.tmp"), vol.join("note.txt")).unwrap();
        sent(&engine);
        assert_eq!(fs::read(real.join("note.txt")).unwrap(), b"atomic 2");
        assert!(!real.join("note.tmp").exists());

        // Rename, move, delete.
        fs::rename(vol.join("new.bin"), vol.join("Trip/moved.bin")).unwrap();
        assert_eq!(fs::read(real.join("Trip/moved.bin")).unwrap(), big);
        assert!(!real.join("new.bin").exists());
        assert!(fs::remove_dir(vol.join("Trip")).is_err(), "not empty");
        assert!(real.join("Trip/moved.bin").exists());
        fs::remove_dir_all(vol.join("Trip")).unwrap();
        assert!(!real.join("Trip").exists());
        fs::remove_file(vol.join("empty.txt")).unwrap();
        assert!(!real.join("empty.txt").exists());

        // Finder's own files stay on the Mac.
        fs::write(vol.join(".DS_Store"), "x").unwrap();
        fs::write(vol.join("._note.txt"), "x").unwrap();
        std::thread::sleep(Duration::from_secs(3));
        let mut left: Vec<_> = fs::read_dir(real)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["DCIM", "note.txt"]);
    }));
    m.force();
    engine.close();
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
    assert!(!m.path.exists(), "still mounted");
}

/// Everything below talks to the engine directly.
#[test]
fn an_interrupted_save_is_finished_at_the_next_mount() {
    let (backing, staging) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let real = backing.path();
    fs::write(real.join("doc.txt"), "version 1").unwrap();

    let e = phone(real, staging.path());
    let root = e.lookup(1, "Internal storage").unwrap().ino;
    let doc = e.lookup(root, "doc.txt").unwrap().ino;
    e.open(doc, true).unwrap();
    e.truncate(doc, 0).unwrap();
    e.write(doc, 0, b"version 2").unwrap();
    // The cable goes while the file is still open: nothing on the phone has changed.
    e.disconnect();
    e.clone().close();
    assert_eq!(fs::read(real.join("doc.txt")).unwrap(), b"version 1");
    let stage = fs::read_dir(staging.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(fs::read(stage.path().join("data")).unwrap(), b"version 2");

    // Had the file been closed, the journal would say so.
    let meta = stage.path().join("meta.json");
    let text = fs::read_to_string(&meta).unwrap();
    assert!(text.contains("\"closed\":false"), "{text}");
    fs::write(&meta, text.replace("\"closed\":false", "\"closed\":true")).unwrap();
    // And the interrupted try left half a temporary object.
    let id = stage.file_name().into_string().unwrap();
    fs::write(real.join(format!(".andromac-{id}.tmp")), "vers").unwrap();
    drop(e);

    let e = phone(real, staging.path());
    sent(&e);
    assert_eq!(fs::read(real.join("doc.txt")).unwrap(), b"version 2");
    assert_eq!(fs::read_dir(real).unwrap().count(), 1);
    assert_eq!(fs::read_dir(staging.path()).unwrap().count(), 0);
    e.close();
}

/// Android may give an object a new handle at any time.
#[test]
fn a_save_over_a_file_the_phone_renumbered_replaces_it() {
    let (backing, staging) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let real = backing.path();
    let e = phone(real, staging.path());
    let root = e.lookup(1, "Internal storage").unwrap().ino;
    let write = |name: &str, text: &str| {
        let n = e.create(root, name).unwrap().ino;
        e.write(n, 0, text.as_bytes()).unwrap();
        e.release(n, true);
    };
    write("note.txt", "one");
    sent(&e);
    for text in ["two", "three"] {
        // Replaced from outside, so the handle we hold is no longer known.
        fs::remove_file(real.join("note.txt")).unwrap();
        fs::write(real.join("note.txt"), "from the phone").unwrap();
        std::thread::sleep(Duration::from_millis(1200));
        write("note.tmp", text);
        e.rename(root, "note.tmp", root, "note.txt", false).unwrap();
        sent(&e);
        assert_eq!(fs::read_to_string(real.join("note.txt")).unwrap(), text);
        assert_eq!(fs::read_dir(real).unwrap().count(), 1);
    }
    e.close();
}
