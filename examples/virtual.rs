//! Mounts a simulated phone backed by a folder until stdin closes:
//! `cargo run --example virtual -- <folder>`. For trying things without a device.

use andromac::engine::Engine;
use andromac::fs::mount;
use mtp_rs::MtpDevice;
use mtp_rs::virtual_device::{VirtualDeviceConfig, VirtualStorageConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::args().nth(1).ok_or("usage: virtual <folder>")?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let device = rt.block_on(MtpDevice::builder().open_virtual(VirtualDeviceConfig {
        storages: vec![VirtualStorageConfig {
            description: "Internal storage".into(),
            capacity: 64 << 30,
            backing_dir: dir.into(),
            read_only: false,
        }],
        ..Default::default()
    }))?;
    let staging = std::env::temp_dir().join(format!("andromac-virtual-{}", std::process::id()));
    let engine = Engine::new(rt, device, staging)?;
    let mut m = mount(engine.clone(), "Andromac Virtual")?;
    println!("{}", m.path.display());
    std::io::read_to_string(std::io::stdin())?;
    let t = std::time::Instant::now();
    println!("unmount: {:?} after {:?}", m.unmount(), t.elapsed());
    engine.close();
    Ok(())
}
