<h1 align="center">Andromac</h1>

<p align="center">Your Android phone's storage, in Finder.</p>

<p align="center">
  <a href="#-what-it-does"><b>What it does</b></a> ·
  <a href="#-install"><b>Install</b></a> ·
  <a href="#-using-it"><b>Using it</b></a> ·
  <a href="#-how-your-files-stay-safe"><b>File safety</b></a> ·
  <a href="#-limits"><b>Limits</b></a> ·
  <a href="#-developing"><b>Developing</b></a>
</p>

<p align="center">
  <img alt="Rust" src="https://img.shields.io/badge/100%25-Rust-f0743e?style=flat-square&logo=rust&logoColor=white">
  <img alt="macOS 27+" src="https://img.shields.io/badge/macOS-27%2B-7c9cff?style=flat-square&logo=apple&logoColor=white">
  <img alt="Version" src="https://img.shields.io/badge/version-0.1.0-3c4255?style=flat-square">
  <img alt="License" src="https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-3c4255?style=flat-square">
  <img alt="Status" src="https://img.shields.io/badge/status-early-c9a227?style=flat-square">
</p>

**Andromac** mounts an Android phone as a normal volume on your Mac, over the USB cable. Plug it in and
it opens in Finder: browse, copy both ways, rename, delete, and open a file in any app and save it back.
**No app on the phone, no kernel extension, no sudo.**

<p align="center">
  <img alt="Files on their way to the phone" src="docs/images/sending.png" width="46%">
  &nbsp;
  <img alt="A mounted phone" src="docs/images/mounted.png" width="46%">
</p>

## ✨ What it does

- 📂 **A real volume.** Finder, Terminal and every other app see the phone's files as files.
- ✏️ **Full editing.** MTP cannot safely change a file in place, so Andromac stages the save on the Mac and
  swaps the finished file in.
- ⚡ **Fast.** About 170 MB/s reading a 300 MB file from a Galaxy phone over USB 3.
- 🔌 **Picks up where it stopped.** Unplugged too early? Files that were waiting go out when the phone is back.
- 🧹 **Keeps the phone clean.** `.DS_Store`, `._` files and the like stay on the Mac.
- 🦀 **All Rust.** [LuneUI](https://github.com/lune-rs/luneui) for the window,
  [mtp-rs](https://github.com/vdavid/mtp-rs) for the phone, [fuser](https://github.com/cberner/fuser) for the volume.

**Status:** early. It works on the one phone it has been tried on, a Samsung Galaxy. Pulling the cable in the
middle of a copy, and files over 4 GB, are **not yet verified** on a real phone.

## 📦 Install

There is no download yet; build it from source. You need:

- macOS 27 or later (built and tested on Apple silicon)
- [macFUSE](https://macfuse.github.io) 5.5 or later, with its file system extension turned on in
  System Settings > General > Login Items & Extensions
- Rust, from [rustup](https://rustup.rs)

```bash
git clone https://github.com/ijat/Andromac.git
git clone https://github.com/lune-rs/luneui.git luneui-rs     # the UI toolkit, and the fonts
cd Andromac
cp .cargo/config.toml.example .cargo/config.toml
sed -i '' "s#<LUNEUI_RS>#$(cd ../luneui-rs && pwd)#g" .cargo/config.toml
scripts/bundle.sh                                             # makes target/Andromac.app
```

Then drag `target/Andromac.app` to Applications.

## 📱 Using it

1. Open Andromac, plug the phone in and unlock it.
2. On the phone, tap the USB notification and choose **File transfer**.
3. The phone opens in Finder. If macOS asks whether Andromac may use the volume, click **Allow**.

> [!IMPORTANT]
> Finder says a copy is done before it has reached the phone. Keep the cable in until the window says
> **Everything is on the phone**.

**"Another app is using the phone"?** Only one program can talk to it. Close Photos, Image Capture, Smart
Switch or Android File Transfer and plug the phone in again. Andromac never stops another program itself.

## 🛟 How your files stay safe

A save never overwrites the phone's copy directly:

1. The new content is written to a private folder on the Mac.
2. It is sent to the phone under a temporary name, and its size is checked.
3. Only then is the old file deleted and the new one renamed into place.
4. The Mac's copy goes last.

So a complete version exists at every moment. If an upload fails, the window offers **Retry** and **Save a
copy**. Files that wait for the phone are in `~/Library/Application Support/Andromac`; one that was still being
written when the cable came out is saved to Downloads.

## 🚧 Limits

- One phone at a time.
- Files copied to the phone get the time of the upload as their date.
- A change made on the phone can take a while to show up in Finder.
- There is no Trash: Finder offers to delete at once.

## 🛠 Developing

```bash
scripts/gate.sh                            # format, lint and all tests; no phone needed
cargo run --example virtual -- <folder>    # mounts a folder as a simulated phone; Ctrl-D unmounts
cargo run --example dump -- target/dump    # renders the window to PNGs, offscreen
```

The tests mount a simulated phone for real, so macFUSE has to be installed.

| file | what |
|---|---|
| `src/engine.rs` | the phone's file tree, staging, uploads and recovery |
| `src/fs.rs` | the FUSE side, and mounting |
| `src/worker.rs` | finds the phone, mounts it, follows it |
| `src/ui.rs`, `src/main.rs` | the window |

## 📄 License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option. The fonts
built into the app have their own licences: see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
