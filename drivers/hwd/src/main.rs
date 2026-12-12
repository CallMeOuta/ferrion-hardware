// SPDX-License-Identifier: GPL-2.0-only AND MIT
use std::os::unix::process::CommandExt;
use std::process;

mod backend;
use self::backend::{AcpiBackend, Backend, DeviceTreeBackend, LegacyBackend};

fn daemon(daemon: daemon::Daemon) -> ! {
    let quarantine = common::take_dma_quarantine_cap();
    common::setup_logging(
        "misc",
        "hwd",
        "hwd",
        common::output_level(),
        common::file_level(),
    );

    // Prefer DTB if available (matches kernel preference)
    let mut backend: Box<dyn Backend> = match DeviceTreeBackend::new() {
        Ok(ok) => {
            log::info!("using devicetree backend");
            Box::new(ok)
        }
        Err(err) => {
            log::debug!("cannot use devicetree backend: {}", err);
            match AcpiBackend::new() {
                Ok(ok) => {
                    log::info!("using ACPI backend");
                    Box::new(ok)
                }
                Err(err) => {
                    log::debug!("cannot use ACPI backend: {}", err);

                    log::info!("using legacy backend");
                    Box::new(LegacyBackend)
                }
            }
        }
    };

    //TODO: launch pcid based on backend information?
    // Must launch after acpid but before probe calls /scheme/acpi/symbols
    const PCI_READY_TIMEOUT_MS: i32 = 60_000;
    let mut command = process::Command::new("pcid");
    command.env(common::DMA_QUARANTINE_CAP_FD, quarantine.raw().to_string());
    unsafe {
        command.pre_exec(move || {
            libredox::call::fcntl(quarantine.raw(), syscall::F_SETFD, 0)?;
            Ok(())
        });
    }
    if let Err(err) = daemon::Daemon::spawn_checked(command, PCI_READY_TIMEOUT_MS) {
        log::error!("hwd: PCI manager startup failed: {err}");
        process::exit(1);
    }

    daemon.ready();

    //TODO: HWD is meant to locate PCI/XHCI/etc devices in ACPI and DeviceTree definitions and start their drivers
    match backend.probe() {
        Ok(()) => {
            process::exit(0);
        }
        Err(err) => {
            log::error!("failed to probe with error {}", err);
            process::exit(1);
        }
    }
}

fn main() {
    daemon::Daemon::new(daemon);
}
