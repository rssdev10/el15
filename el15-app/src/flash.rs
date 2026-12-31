//! Firmware update from the command line, and what the GUI shares with it.
//!
//! The protocol and all checks are in `alientek_el15::firmware`.

use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use alientek_el15::firmware::{
    DeviceIdentity, Firmware, FlashEvent, FlashOutcome, Flasher, HidTransport,
    Transport, REPORT_LEN, USB_PID, USB_VID,
};
use anyhow::{bail, Context, Result};

/// One user of the USB device at a time: the GUI's status check must not take replies
/// meant for a running update.
static USB: Mutex<()> = Mutex::new(());

fn lock_usb() -> MutexGuard<'static, ()> {
    USB.lock().unwrap_or_else(|e| e.into_inner())
}

/// What is connected to USB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsbState {
    NotConnected,
    /// Found, but not answering as in DFU mode, or not accessible.
    NotInDfuMode(String),
    Ready(DeviceIdentity),
}

/// Look for the device and ask it what it is. Changes nothing on it.
pub fn usb_state() -> UsbState {
    let _usb = lock_usb();
    match HidTransport::open() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => UsbState::NotConnected,
        Err(e) => UsbState::NotInDfuMode(e.to_string()),
        Ok(t) => match Flasher::new(t).identify() {
            Ok(id) => UsbState::Ready(id),
            Err(e) => UsbState::NotInDfuMode(e.to_string()),
        },
    }
}

/// Read and check a firmware file.
pub fn load(path: &Path) -> Result<Firmware> {
    let file = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(Firmware::parse(&file)?)
}

/// Update the device. See `Flasher::flash`.
pub fn flash(
    firmware: &Firmware,
    verbose: bool,
    cancel: impl FnMut() -> bool,
    on_event: impl FnMut(FlashEvent),
) -> Result<FlashOutcome> {
    let _usb = lock_usb();
    let transport = Logged { inner: HidTransport::open()?, verbose };
    Ok(Flasher::new(transport).flash(firmware, cancel, on_event)?)
}

/// `2025-11-06, HW 2.0`-style summary for both front ends.
pub fn describe(firmware: &Firmware) -> String {
    let (y, m, d) = firmware.build_date();
    format!("{}, {y}-{m:02}-{d:02}", firmware.hardware())
}

/// Which image the device gets, e.g. `2/2, 379012 bytes`.
pub fn describe_image(firmware: &Firmware, device: &DeviceIdentity) -> Result<String> {
    let image = firmware.image_for(device)?;
    Ok(format!("{}/{}, {} bytes", image.number(), firmware.images().len(), image.size()))
}

/// Prints the packets, except for most of the thousands of data packets.
struct Logged<T> {
    inner: T,
    verbose: bool,
}

impl<T> Logged<T> {
    fn print(&self, arrow: &str, r: &[u8; REPORT_LEN]) {
        let is_data = r[1] == 0x13;
        if self.verbose && (!is_data || r[2] == 0) {
            let end = (usize::from(r[3]) + 5).min(REPORT_LEN);
            eprintln!("\r[flash] {arrow} {}{}", hex_str(&r[..end]), if is_data { " (every 256th)" } else { "" });
        }
    }
}

impl<T: Transport> Transport for Logged<T> {
    fn write(&mut self, report: &[u8; REPORT_LEN]) -> io::Result<()> {
        self.print("→", report);
        self.inner.write(report)
    }

    fn read(&mut self, timeout: Duration) -> io::Result<Option<[u8; REPORT_LEN]>> {
        let r = self.inner.read(timeout)?;
        if let Some(r) = &r {
            self.print("←", r);
        }
        Ok(r)
    }
}

// ---------------------------------------------------------------------------
// Command line
// ---------------------------------------------------------------------------

/// `--flash-check`: check the file and, if one is connected, the device. Writes nothing.
pub fn check(path: &Path) -> Result<()> {
    let firmware = load(path)?;
    println!("Firmware: {}", describe(&firmware));
    println!("Images:   {}", firmware.images().len());
    match usb_state() {
        UsbState::Ready(id) => {
            print_device(&id);
            println!("Will write image {}", describe_image(&firmware, &id)?);
        }
        UsbState::NotInDfuMode(e) => println!("Device:   connected, but {e}"),
        UsbState::NotConnected => println!("Device:   not connected, only the file was checked"),
    }
    println!("The file is OK. Nothing was written.");
    Ok(())
}

fn print_device(id: &DeviceIdentity) {
    println!("Device:   {}, serial {}", id.hardware, id.serial.as_deref().unwrap_or("unknown"));
}

/// `--flash`: show what will happen, ask, and update the device.
pub async fn run(path: &Path, yes: bool, verbose: bool) -> Result<()> {
    let firmware = load(path)?;
    println!("Firmware: {}", describe(&firmware));
    let id = match usb_state() {
        UsbState::Ready(id) => id,
        UsbState::NotInDfuMode(e) => bail!("EL15 found on USB, but {e}"),
        UsbState::NotConnected => bail!(
            "no EL15 found on USB. Connect it with a USB cable and enter DFU mode: \
             Settings > Others > DFU, or hold the settings button while connecting."
        ),
    };
    print_device(&id);
    println!("Will write image {}", describe_image(&firmware, &id)?);
    println!("Do not disconnect USB or power during the update.");
    if !yes && !confirm()? {
        println!("Nothing was written.");
        return Ok(());
    }

    // Ctrl-C stops at once before erasing. After that it leaves the device without
    // firmware, so it takes a second one.
    let presses = Arc::new(AtomicU32::new(0));
    let erasing = Arc::new(AtomicBool::new(false));
    {
        let (presses, erasing) = (presses.clone(), erasing.clone());
        tokio::spawn(async move {
            while tokio::signal::ctrl_c().await.is_ok() {
                if presses.fetch_add(1, Ordering::SeqCst) == 0 && erasing.load(Ordering::SeqCst) {
                    eprintln!(
                        "\nThe old firmware is already erased. Stopping now leaves the device \
                         without firmware. Press Ctrl-C again to stop anyway."
                    );
                }
            }
        });
    }
    let outcome = tokio::task::spawn_blocking(move || {
        let mut percent = usize::MAX;
        flash(
            &firmware,
            verbose,
            || presses.load(Ordering::SeqCst) > u32::from(erasing.load(Ordering::SeqCst)),
            |event| match event {
                FlashEvent::Erasing { segment } => {
                    erasing.store(true, Ordering::SeqCst);
                    eprintln!("\rPart {segment} of 2: erasing...   ");
                }
                FlashEvent::Writing { segment, done, total } => {
                    let now = done * 100 / total;
                    if now != percent {
                        percent = now;
                        eprint!("\rPart {segment} of 2: writing {now}%   ");
                    }
                }
                FlashEvent::Committing { .. } => {}
                FlashEvent::Verifying => eprintln!("\rWriting 100%. Verifying...   "),
            },
        )
    })
    .await??;
    match outcome {
        FlashOutcome::Verified => println!("Update complete, confirmed by the device."),
        FlashOutcome::Unverified(status) => println!(
            "Everything was written, but the device did not confirm it ({}). \
             Check that it starts and shows the new version.",
            status.map_or("no answer".into(), |s| format!("status {s:#04x}"))
        ),
    }
    Ok(())
}

fn confirm() -> Result<bool> {
    print!("Update the device? [y/N] ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    Ok(matches!(line.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// `--dfu-probe`: interactive HID shell for exploring the protocol.
///
/// Sends exactly what is typed, without any check. `af 12` erases the firmware.
pub fn probe_device() -> Result<()> {
    let device = hidapi::HidApi::new()?
        .open(USB_VID, USB_PID)
        .context("EL15 not found on USB. Connect it with a USB cable.")?;

    println!("EL15 HID probe. Known commands (the checksum is not added for you):");
    println!("  af 10 00 00 41                  identify, harmless");
    println!("  af 11 00 0d <13 bytes> <csum>   firmware header");
    println!("  af 12 00 00 3f                  ERASES the firmware");
    println!("  af 13 <n> 38 <56 bytes> <csum>  firmware data");
    println!("  af 14 00 00 3d                  finish the segment");
    println!("  af 15 00 01 a0 9b               verify and start");
    let mut buf = [0u8; REPORT_LEN];
    while device.read_timeout(&mut buf, 5).unwrap_or(0) > 0 {}

    // --- Interactive mode --------------------------------------------------
    println!("=== Interactive mode ===");
    println!("Type hex bytes space-separated (e.g.  af 10 00 00 41)");
    println!("Prefix with 'r' to just read (e.g.  r)");
    println!("Type 'quit' or Ctrl-C to exit.\n");

    loop {
        print!("> ");
        io::stdout().flush().ok();

        let stdin = io::stdin();
        let line = stdin
            .lock()
            .lines()
            .next()
            .and_then(|l| l.ok())
            .unwrap_or_default();
        let line = line.trim();

        if line.is_empty() {
            for _ in 0..5 {
                match device.read_timeout(&mut buf, 100) {
                    Ok(n) if n > 0 => println!("← {} bytes: {}", n, hex_str(&buf[..n])),
                    _ => break,
                }
            }
            continue;
        }

        if line == "quit" || line == "q" || line == "exit" {
            break;
        }

        if line == "r" || line == "read" {
            for _ in 0..8 {
                match device.read_timeout(&mut buf, 500) {
                    Ok(n) if n > 0 => println!("← {} bytes: {}", n, hex_str(&buf[..n])),
                    _ => break,
                }
            }
            continue;
        }

        let bytes: Vec<u8> = line
            .split_whitespace()
            .filter_map(|s| u8::from_str_radix(s.trim_start_matches("0x"), 16).ok())
            .collect();

        if bytes.is_empty() {
            println!("No valid hex bytes (format: AA BB CC …), 'r' to read, 'quit' to exit");
            continue;
        }

        // hidapi expects the report ID first; 0 means none.
        let mut pkt = [0u8; REPORT_LEN + 1];
        let n = bytes.len().min(REPORT_LEN);
        pkt[1..=n].copy_from_slice(&bytes[..n]);

        println!("→ {}", hex_str(&pkt[1..=n]));

        if let Err(e) = device.write(&pkt) {
            println!("Write error: {}", e);
            continue;
        }

        for i in 0..8 {
            match device.read_timeout(&mut buf, 300) {
                Ok(n) if n > 0 => {
                    println!("← [{}] {} bytes: {}", i + 1, n, hex_str(&buf[..n]));
                }
                _ => break,
            }
        }
    }

    Ok(())
}

fn hex_str(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")
}
