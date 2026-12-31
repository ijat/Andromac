# Andromac

Mounts an Android phone's storage in Finder over MTP: browse, copy both ways, and edit files in place.
Needs macOS 27 and [macFUSE](https://macfuse.github.io) 5.5 or later; no kernel extension, no sudo.

## Build

    cp .cargo/config.toml.example .cargo/config.toml   # then set your luneui-rs path in it
    scripts/bundle.sh                                  # makes target/Andromac.app

## Use

Unlock the phone, plug it in and choose "File transfer" in its USB notification. It mounts and opens
in Finder by itself. If macOS asks whether Andromac may use the volume, click Allow.

Finder reports a copy as done before it has reached the phone. Keep the phone plugged in until the
window says "Everything is on the phone". Files not sent yet wait in
`~/Library/Application Support/Andromac` and go out at the next mount.

## Develop

    scripts/gate.sh                                # format, lint, all tests (no phone needed)
    cargo run --example virtual -- <folder>        # mounts a simulated phone; Ctrl-D unmounts
    cargo run --example dump -- target/dump        # renders the window to PNGs, offscreen
