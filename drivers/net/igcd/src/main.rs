//! Driver for Intel I225/I226 (2.5 Gb/s) and the gigabit parts that share their register layout
//! (82576, I210, I211, I350).
//!
//! Register names and the reset order follow Intel's BSD-3-Clause `igc` driver in FreeBSD
//! (`sys/dev/igc`); the code is written for this tree. One receive and one transmit queue.

use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;

use common::MemoryType;
use driver_network::NetworkScheme;
use event::{user_data, EventQueue};
use pcid_interface::irq_helpers::pci_allocate_interrupt_vector;
use pcid_interface::PciFunctionHandle;

pub mod device;

fn main() {
    pcid_interface::pci_daemon(daemon);
}

fn daemon(daemon: daemon::Daemon, mut pcid_handle: PciFunctionHandle) -> ! {
    let pci_config = pcid_handle.config();

    let mut name = pci_config.func.name();
    name.push_str("_igc");

    common::setup_logging(
        "net",
        "pci",
        &name,
        common::output_level(),
        common::file_level(),
    );

    log::info!("IGC {}", pci_config.func.display());

    let device_id = pci_config.func.full_device_id.device_id;
    let base = unsafe { pcid_handle.map_bar(0, MemoryType::Uncacheable) }
        .ptr
        .as_ptr();

    let mut vector = pci_allocate_interrupt_vector(&mut pcid_handle, "igcd");
    // Only an MSI-X vector can be masked in its table, so this both unmasks it and says which
    // kind of interrupt we were given.
    let msix = vector.set_masked_if_fast(false);

    let device = match unsafe { device::Igc::new(base, device_id, msix) } {
        Ok(device) => device,
        Err(err) => {
            // Without this the boot would wait for a network card that will never be ready.
            log::error!("igcd: {} did not start: {err}", pci_config.func.display());
            daemon.ready();
            std::process::exit(1);
        }
    };

    let mut scheme = NetworkScheme::new(move || device, daemon, format!("network.{name}"));

    user_data! {
        enum Source {
            Irq,
            Scheme,
        }
    }

    let event_queue = EventQueue::<Source>::new().expect("igcd: failed to create event queue");
    event_queue
        .subscribe(
            vector.irq_handle().as_raw_fd() as usize,
            Source::Irq,
            event::EventFlags::READ,
        )
        .expect("igcd: failed to subscribe to IRQ fd");
    event_queue
        .subscribe(
            scheme.event_handle().raw(),
            Source::Scheme,
            event::EventFlags::READ,
        )
        .expect("igcd: failed to subscribe to scheme fd");

    libredox::call::setrens(0, 0).expect("igcd: failed to enter null namespace");

    scheme.tick().expect("igcd: failed to handle scheme op");

    for event in event_queue.map(|e| e.expect("igcd: failed to get event")) {
        match event.user_data {
            Source::Irq => {
                let mut irq = [0; 8];
                // The size of an IRQ counter depends on the platform, so the count is not checked.
                let _ = vector
                    .irq_handle()
                    .read(&mut irq)
                    .expect("igcd: failed to read IRQ");
                // A legacy line may be shared: acknowledge only an interrupt that was ours.
                if scheme.adapter_mut().irq() {
                    let _ = vector
                        .irq_handle()
                        .write(&irq)
                        .expect("igcd: failed to acknowledge IRQ");
                    scheme.tick().expect("igcd: failed to handle IRQ");
                }
            }
            Source::Scheme => scheme.tick().expect("igcd: failed to handle scheme op"),
        }
    }
    unreachable!()
}
