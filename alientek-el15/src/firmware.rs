//! Firmware update over USB (feature `flash`).
//!
//! The EL15 is updated in DFU mode (Settings > Others > DFU, or hold the settings button
//! while connecting USB) through 64-byte HID reports. The steps and replies follow a USB
//! capture of ALIENTEK's own upgrade tool; see "USB HID DFU Protocol" in
//! [docs/BT_PROTOCOL.md](https://github.com/rssdev10/el15/blob/main/docs/BT_PROTOCOL.md).
//!
//! ```no_run
//! use alientek_el15::firmware::{Firmware, Flasher, HidTransport};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let firmware = Firmware::parse(&std::fs::read("atk_el15.atk")?)?;
//! let mut flasher = Flasher::new(HidTransport::open()?);
//! let device = flasher.identify()?;
//! firmware.image_for(&device)?; // refuses firmware for other hardware
//! let outcome = flasher.flash(&firmware, || false, |event| println!("{event:?}"))?;
//! println!("{outcome:?}");
//! # Ok(())
//! # }
//! ```
//!
//! Once erasing has begun, the device has no working firmware until an update finishes.
//! It can still enter DFU mode with the settings button, so a failed update can be repeated.

use std::fmt;
use std::io;
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::protocol::checksum;

/// USB vendor ID of the EL15.
pub const USB_VID: u16 = 0x2E3C;
/// USB product ID of the EL15.
pub const USB_PID: u16 = 0x5745;
/// Size of a HID report.
pub const REPORT_LEN: usize = 64;

const HEADER_LEN: usize = 13;
/// Firmware bytes per data packet; the header names it too.
const CHUNK_LEN: usize = 56;
/// Kinds of the two segments every image consists of.
const SEGMENT_KINDS: [u8; 2] = [0xA0, 0xA1];
/// Flash address and room of each segment. The second one ends below the device's settings.
const SEGMENT_AREAS: [(u32, usize); 2] = [(0x0800_1000, 0x1_F000), (0x0802_0000, 0xD_F800)];
const RAM: std::ops::RangeInclusive<u32> = 0x2000_0000..=0x2004_0000;

const CMD_IDENTIFY: u8 = 0x10;
const CMD_HEADER: u8 = 0x11;
const CMD_ERASE: u8 = 0x12;
const CMD_DATA: u8 = 0x13;
const CMD_COMMIT: u8 = 0x14;
const CMD_START: u8 = 0x15;
/// Status of the final reply when the device accepted the firmware.
const STATUS_VERIFIED: u8 = 0x90;

const REPLY_TIMEOUT: Duration = Duration::from_secs(3);
/// Erasing took 1.9 s and 5.0 s in the capture.
const ERASE_TIMEOUT: Duration = Duration::from_secs(15);
const COMMIT_TIMEOUT: Duration = Duration::from_secs(10);
const IDENTIFY_ATTEMPTS: usize = 4;

// ---------------------------------------------------------------------------
// Firmware file
// ---------------------------------------------------------------------------

/// Why a firmware file is refused.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum FirmwareError {
    #[error("the file is empty")]
    Empty,
    /// The file ends inside a header or a segment.
    #[error("the file is cut off: segment {segment} needs {expected} bytes, {found} are left")]
    Truncated { segment: usize, expected: usize, found: usize },
    /// Not the layout of an EL15 firmware file.
    #[error("not an EL15 firmware file: {0}")]
    Format(&'static str),
    /// A segment does not fit its place in the device's flash.
    #[error("segment {segment} has {size} bytes, the device has room for {max}")]
    TooLarge { segment: usize, size: usize, max: usize },
    /// The start of the program is damaged.
    #[error("image {image} is damaged: {reason}")]
    Damaged { image: usize, reason: &'static str },
    /// The firmware is for other hardware.
    #[error("the firmware is for {firmware}, the device is {device}")]
    WrongDevice { firmware: HardwareId, device: HardwareId },
}

/// Device type and hardware version, in firmware files and as reported by the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HardwareId([u8; 4]);

impl HardwareId {
    /// Device type (`07 03`), hardware version ×10 (`14` = 2.0) and one unidentified byte.
    pub fn bytes(self) -> [u8; 4] {
        self.0
    }
}

impl fmt::Display for HardwareId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, hw, x] = self.0;
        write!(f, "type {a:02X}{b:02X} HW {}.{} ({x:02X})", hw / 10, hw % 10)
    }
}

/// One of the two parts of an image.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Segment {
    header: [u8; HEADER_LEN],
    data: Vec<u8>,
}

/// A complete program for the device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    /// Position in the file, from 1.
    number: usize,
    segments: Vec<Segment>,
}

impl Image {
    /// Position in the file, from 1.
    pub fn number(&self) -> usize {
        self.number
    }

    /// Firmware bytes to be written.
    pub fn size(&self) -> usize {
        self.segments.iter().map(|s| s.data.len()).sum()
    }
}

/// A checked firmware file (`.atk`).
///
/// The file holds one or more complete images, each made of two segments. There is no
/// checksum in it, so [`parse`](Self::parse) finds cut-off, foreign and badly damaged
/// files, but not a single changed byte in the middle of the program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Firmware {
    hardware: HardwareId,
    date: [u8; 3],
    images: Vec<Image>,
}

impl Firmware {
    /// Check a firmware file and take it apart.
    pub fn parse(file: &[u8]) -> Result<Self, FirmwareError> {
        if file.is_empty() {
            return Err(FirmwareError::Empty);
        }
        let mut segments: Vec<Segment> = Vec::new();
        let mut rest = file;
        while !rest.is_empty() {
            let n = segments.len();
            let cut = |expected, found| FirmwareError::Truncated { segment: n + 1, expected, found };
            let (header, tail) = rest
                .split_first_chunk::<HEADER_LEN>()
                .ok_or_else(|| cut(HEADER_LEN, rest.len()))?;
            if header[4] != SEGMENT_KINDS[n % 2] {
                return Err(FirmwareError::Format("unexpected segment type"));
            }
            if usize::from(header[5]) != CHUNK_LEN {
                return Err(FirmwareError::Format("unexpected packet size"));
            }
            if let Some(first) = segments.first() {
                if header[..4] != first.header[..4] || header[10..] != first.header[10..] {
                    return Err(FirmwareError::Format("the segments do not belong together"));
                }
            }
            let size = u32::from_le_bytes([header[6], header[7], header[8], header[9]]) as usize;
            let max = SEGMENT_AREAS[n % 2].1;
            if size == 0 {
                return Err(FirmwareError::Format("empty segment"));
            }
            if size > max {
                return Err(FirmwareError::TooLarge { segment: n + 1, size, max });
            }
            if tail.len() < size {
                return Err(cut(size, tail.len()));
            }
            let (data, next) = tail.split_at(size);
            segments.push(Segment { header: *header, data: data.to_vec() });
            rest = next;
        }
        if segments.len() % 2 != 0 {
            return Err(FirmwareError::Truncated {
                segment: segments.len() + 1,
                expected: HEADER_LEN,
                found: 0,
            });
        }

        let h = segments[0].header;
        let mut images = Vec::new();
        for pair in segments.chunks(2) {
            let image = Image { number: images.len() + 1, segments: pair.to_vec() };
            check_start(&image.segments[0].data)
                .map_err(|reason| FirmwareError::Damaged { image: image.number, reason })?;
            images.push(image);
        }
        Ok(Self {
            hardware: HardwareId([h[0], h[1], h[2], h[3]]),
            date: [h[10], h[11], h[12]],
            images,
        })
    }

    /// The hardware this firmware is made for.
    pub fn hardware(&self) -> HardwareId {
        self.hardware
    }

    /// Build date as year, month, day.
    pub fn build_date(&self) -> (u16, u8, u8) {
        let [y, m, d] = self.date;
        (2000 + u16::from(y), m, d)
    }

    /// The images in the file.
    pub fn images(&self) -> &[Image] {
        &self.images
    }

    /// The image to write to `device`.
    ///
    /// Firmware 1.7 holds two images with the same hardware ID, and nothing known tells
    /// which devices the first one is for. This picks the last, as ALIENTEK's tool did
    /// in the only captured update (HW 2.0, produced in February 2025).
    pub fn image_for(&self, device: &DeviceIdentity) -> Result<&Image, FirmwareError> {
        if device.hardware != self.hardware {
            return Err(FirmwareError::WrongDevice {
                firmware: self.hardware,
                device: device.hardware,
            });
        }
        // `parse` never returns a firmware without images.
        self.images.last().ok_or(FirmwareError::Empty)
    }
}

/// Check the vector table at the start of the program.
///
/// The segments are scrambled with a repeating four-byte XOR. Vectors 7 to 10 of a Cortex-M
/// are reserved and zero, so they show the scrambling value, whatever it is.
fn check_start(data: &[u8]) -> Result<(), &'static str> {
    let word = |i: usize| -> Option<u32> {
        data.get(i * 4..i * 4 + 4)?.try_into().ok().map(u32::from_le_bytes)
    };
    let table: Option<Vec<u32>> = (0..11).map(word).collect();
    let table = table.ok_or("the first segment is too short")?;
    let key = table[7];
    if table[8..11].iter().any(|&w| w != key) {
        return Err("the program does not start with a vector table");
    }
    let (stack, reset) = (table[0] ^ key, table[1] ^ key);
    if !RAM.contains(&stack) || stack % 4 != 0 {
        return Err("the stack address is not in RAM");
    }
    let base = SEGMENT_AREAS[0].0;
    if reset % 2 != 1 || !(base..base + data.len() as u32).contains(&reset) {
        return Err("the start address is outside the program");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Transport
// ---------------------------------------------------------------------------

/// Exchanges HID reports with the device.
pub trait Transport {
    fn write(&mut self, report: &[u8; REPORT_LEN]) -> io::Result<()>;
    /// The next report, or `None` if none arrived in `timeout`.
    fn read(&mut self, timeout: Duration) -> io::Result<Option<[u8; REPORT_LEN]>>;
}

/// The EL15 on USB.
pub struct HidTransport(hidapi::HidDevice);

impl HidTransport {
    /// Open the first EL15 found on USB. This alone does not tell that it is in DFU mode;
    /// [`Flasher::identify`] does.
    pub fn open() -> io::Result<Self> {
        let api = hidapi::HidApi::new().map_err(io::Error::other)?;
        if !api.device_list().any(|d| d.vendor_id() == USB_VID && d.product_id() == USB_PID) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no EL15 found on USB"));
        }
        api.open(USB_VID, USB_PID).map(Self).map_err(io::Error::other)
    }
}

impl Transport for HidTransport {
    fn write(&mut self, report: &[u8; REPORT_LEN]) -> io::Result<()> {
        // hidapi expects the report ID first; 0 means the device uses none.
        let mut buf = [0; REPORT_LEN + 1];
        buf[1..].copy_from_slice(report);
        self.0.write(&buf).map(drop).map_err(io::Error::other)
    }

    fn read(&mut self, timeout: Duration) -> io::Result<Option<[u8; REPORT_LEN]>> {
        let mut buf = [0; REPORT_LEN];
        let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
        let n = self.0.read_timeout(&mut buf, ms).map_err(io::Error::other)?;
        Ok((n > 0).then_some(buf))
    }
}

// ---------------------------------------------------------------------------
// Flashing
// ---------------------------------------------------------------------------

/// What the device says about itself in DFU mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceIdentity {
    pub hardware: HardwareId,
    /// Serial number, if the reply contains one.
    pub serial: Option<String>,
}

impl DeviceIdentity {
    /// `07 03 14 01 | 22 b1 (unidentified) | 12 ASCII characters | production date`.
    fn parse(payload: &[u8]) -> Option<Self> {
        let hardware = HardwareId(*payload.first_chunk()?);
        let serial = payload
            .get(6..18)
            .filter(|s| s.iter().all(u8::is_ascii_graphic))
            .map(|s| String::from_utf8_lossy(s).into_owned());
        Some(Self { hardware, serial })
    }
}

/// Progress of [`Flasher::flash`]. Segments count from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashEvent {
    /// From here on the device has no working firmware until the update is complete.
    Erasing { segment: usize },
    /// `done` of `total` bytes of the image are written.
    Writing { segment: usize, done: usize, total: usize },
    Committing { segment: usize },
    /// The device is asked to check and start the new firmware.
    Verifying,
}

/// How a completed update ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashOutcome {
    /// The device confirmed the firmware.
    Verified,
    /// Everything was written, but the device answered with another status, or not at all.
    /// Check that it starts and shows the new version.
    Unverified(Option<u8>),
}

/// A failed update.
#[derive(Debug, Error)]
#[error("{kind}{}", if *.erased { ". The device has no working firmware now: keep it in DFU mode \
    (or hold the settings button while connecting USB) and repeat the update" } else { "" })]
pub struct FlashError {
    pub kind: FlashErrorKind,
    /// Erasing had begun, so the device has no working firmware.
    pub erased: bool,
}

/// What went wrong in a [`FlashError`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum FlashErrorKind {
    #[error("USB error: {0}")]
    Usb(#[from] io::Error),
    #[error("{0}")]
    Firmware(#[from] FirmwareError),
    /// The device is not in DFU mode, or not an EL15.
    #[error("the device does not answer as in DFU mode (Settings > Others > DFU)")]
    NotInDfuMode,
    #[error("no answer to {0}")]
    NoReply(&'static str),
    #[error("the device rejected {step} (status {status:#04x})")]
    Rejected { step: &'static str, status: u8 },
    #[error("cancelled")]
    Cancelled,
}

impl<E: Into<FlashErrorKind>> From<E> for FlashError {
    fn from(e: E) -> Self {
        Self { kind: e.into(), erased: false }
    }
}

/// Updates a device in DFU mode.
pub struct Flasher<T> {
    transport: T,
}

impl<T: Transport> Flasher<T> {
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    /// Ask the device what it is. Changes nothing on it.
    pub fn identify(&mut self) -> Result<DeviceIdentity, FlashError> {
        for _ in 0..IDENTIFY_ATTEMPTS {
            self.send(CMD_IDENTIFY, 0, &[])?;
            if let Some(reply) = self.reply(CMD_IDENTIFY, 0, Duration::from_secs(1))? {
                return DeviceIdentity::parse(&reply).ok_or(FlashErrorKind::NotInDfuMode.into());
            }
        }
        Err(FlashErrorKind::NotInDfuMode.into())
    }

    /// Write the image of `firmware` that fits the device, and start it.
    ///
    /// The device is identified first and nothing is erased if the firmware is for other
    /// hardware. `cancel` is asked before each packet; once a [`FlashEvent::Erasing`] was
    /// reported, cancelling leaves the device without firmware.
    pub fn flash(
        &mut self,
        firmware: &Firmware,
        mut cancel: impl FnMut() -> bool,
        mut on_event: impl FnMut(FlashEvent),
    ) -> Result<FlashOutcome, FlashError> {
        let device = self.identify()?;
        let image = firmware.image_for(&device)?;
        let mut erased = false;
        self.write_image(image, &mut erased, &mut cancel, &mut on_event)
            .map_err(|kind| FlashError { kind, erased })
    }

    fn write_image(
        &mut self,
        image: &Image,
        erased: &mut bool,
        cancel: &mut dyn FnMut() -> bool,
        on_event: &mut dyn FnMut(FlashEvent),
    ) -> Result<FlashOutcome, FlashErrorKind> {
        let total = image.size();
        let mut done = 0;
        for (i, s) in image.segments.iter().enumerate() {
            let segment = i + 1;
            if cancel() {
                return Err(FlashErrorKind::Cancelled);
            }
            self.step("the firmware header", CMD_HEADER, 0, &s.header, REPLY_TIMEOUT)?;
            on_event(FlashEvent::Erasing { segment });
            *erased = true;
            self.step("erasing", CMD_ERASE, 0, &[], ERASE_TIMEOUT)?;
            for (n, chunk) in s.data.chunks(CHUNK_LEN).enumerate() {
                if cancel() {
                    return Err(FlashErrorKind::Cancelled);
                }
                on_event(FlashEvent::Writing { segment, done, total });
                self.step("firmware data", CMD_DATA, n as u8, chunk, REPLY_TIMEOUT)?;
                done += chunk.len();
            }
            on_event(FlashEvent::Committing { segment });
            self.step("the finished segment", CMD_COMMIT, 0, &[], COMMIT_TIMEOUT)?;
        }

        on_event(FlashEvent::Verifying);
        self.send(CMD_START, 0, &[SEGMENT_KINDS[0]])?;
        // The device restarts, so losing the connection here is not a failed update.
        let status = self
            .reply(CMD_START, 0, COMMIT_TIMEOUT)
            .ok()
            .flatten()
            .and_then(|r| r.first().copied());
        Ok(match status {
            Some(STATUS_VERIFIED) => FlashOutcome::Verified,
            other => FlashOutcome::Unverified(other),
        })
    }

    /// Send a command and require its reply with status 0.
    fn step(
        &mut self,
        step: &'static str,
        cmd: u8,
        sub: u8,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<(), FlashErrorKind> {
        self.send(cmd, sub, payload)?;
        match self.reply(cmd, sub, timeout)?.as_deref() {
            Some([0]) => Ok(()),
            Some(r) => Err(FlashErrorKind::Rejected { step, status: r.first().copied().unwrap_or(0xFF) }),
            None => Err(FlashErrorKind::NoReply(step)),
        }
    }

    /// `AF <cmd> <sub> <len> <payload> <checksum>`, padded with zeros.
    fn send(&mut self, cmd: u8, sub: u8, payload: &[u8]) -> io::Result<()> {
        let mut report = [0; REPORT_LEN];
        let end = 4 + payload.len();
        report[..4].copy_from_slice(&[0xAF, cmd, sub, payload.len() as u8]);
        report[4..end].copy_from_slice(payload);
        report[end] = checksum(&report[..end]);
        self.transport.write(&report)
    }

    /// The payload of the reply to `cmd`/`sub`. Late, damaged and foreign replies are skipped.
    fn reply(&mut self, cmd: u8, sub: u8, timeout: Duration) -> io::Result<Option<Vec<u8>>> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Some(r) = self.transport.read(left)? else { return Ok(None) };
            let end = 4 + usize::from(r[3]);
            if r[..3] == [0xDF, cmd, sub] && end < REPORT_LEN && checksum(&r[..end]) == r[end] {
                return Ok(Some(r[4..end].to_vec()));
            }
            if left.is_zero() {
                return Ok(None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// The captured identify reply, with the serial number replaced.
    const IDENTITY: [u8; 21] = *b"\x07\x03\x14\x01\x22\xb1123456ABC789\x19\x02\x14";
    const KEY: [u8; 4] = [0x11, 0x22, 0x33, 0x44];

    fn segment(kind: u8, plain: &[u8]) -> Vec<u8> {
        let mut v = vec![0x07, 0x03, 0x14, 0x01, kind, 56];
        v.extend((plain.len() as u32).to_le_bytes());
        v.extend([25, 11, 6]);
        v.extend(plain.iter().enumerate().map(|(i, b)| b ^ KEY[i % 4]));
        v
    }

    fn program(fill: u8, stack: u32, reset: u32) -> Vec<u8> {
        let mut p = vec![fill; 1000];
        p[..44].fill(0);
        p[..4].copy_from_slice(&stack.to_le_bytes());
        p[4..8].copy_from_slice(&reset.to_le_bytes());
        p
    }

    fn image(fill: u8) -> Vec<u8> {
        let mut f = segment(0xA0, &program(fill, 0x2002_EB60, 0x0800_1239));
        f.extend(segment(0xA1, &vec![fill; 20_000]));
        f
    }

    fn file() -> Vec<u8> {
        [image(1), image(2)].concat()
    }

    /// Acts like the bootloader in the capture.
    #[derive(Default)]
    struct SimDevice {
        identity: Vec<u8>,
        replies: VecDeque<[u8; REPORT_LEN]>,
        /// Commands received, data packets left out.
        steps: Vec<u8>,
        /// Header and data of each segment.
        written: Vec<(Vec<u8>, Vec<u8>)>,
        /// Reply to this command with this status; `None` stays silent.
        fault: Option<(u8, Option<u8>)>,
        /// Send a damaged and a late reply before every real one.
        noise: bool,
    }

    impl SimDevice {
        fn new() -> Self {
            Self { identity: IDENTITY.to_vec(), ..Default::default() }
        }

        fn push(&mut self, cmd: u8, sub: u8, payload: &[u8]) {
            let mut r = [0; REPORT_LEN];
            let end = 4 + payload.len();
            r[..4].copy_from_slice(&[0xDF, cmd, sub, payload.len() as u8]);
            r[4..end].copy_from_slice(payload);
            r[end] = checksum(&r[..end]);
            self.replies.push_back(r);
        }
    }

    impl Transport for &mut SimDevice {
        fn write(&mut self, r: &[u8; REPORT_LEN]) -> io::Result<()> {
            let (cmd, sub, end) = (r[1], r[2], 4 + r[3] as usize);
            assert_eq!(r[0], 0xAF);
            assert_eq!(checksum(&r[..end]), r[end]);
            let payload = r[4..end].to_vec();
            match cmd {
                CMD_HEADER => self.written.push((payload, vec![])),
                CMD_DATA => {
                    let data = &mut self.written.last_mut().unwrap().1;
                    assert_eq!(sub, (data.len() / CHUNK_LEN) as u8);
                    data.extend(payload);
                }
                _ => {}
            }
            if cmd != CMD_DATA {
                self.steps.push(cmd);
            }
            if self.noise {
                self.push(cmd, sub, &[0]);
                self.replies.back_mut().unwrap()[5] ^= 1;
                self.push(cmd, sub.wrapping_sub(1), &[1]);
            }
            match self.fault {
                Some((c, None)) if c == cmd => {}
                Some((c, Some(status))) if c == cmd => self.push(cmd, sub, &[status]),
                _ if cmd == CMD_IDENTIFY => {
                    let id = self.identity.clone();
                    self.push(cmd, sub, &id);
                }
                _ if cmd == CMD_START => self.push(cmd, sub, &[STATUS_VERIFIED]),
                _ => self.push(cmd, sub, &[0]),
            }
            Ok(())
        }

        fn read(&mut self, _: Duration) -> io::Result<Option<[u8; REPORT_LEN]>> {
            Ok(self.replies.pop_front())
        }
    }

    fn flash(dev: &mut SimDevice) -> Result<FlashOutcome, FlashError> {
        let firmware = Firmware::parse(&file()).unwrap();
        Flasher::new(dev).flash(&firmware, || false, |_| {})
    }

    #[test]
    fn the_file_is_a_sequence_of_images() {
        let f = Firmware::parse(&file()).unwrap();
        assert_eq!(f.images().len(), 2);
        assert_eq!(f.images()[1].size(), 21_000);
        assert_eq!(f.build_date(), (2025, 11, 6));
        assert_eq!(f.hardware().to_string(), "type 0703 HW 2.0 (01)");
    }

    #[test]
    fn a_cut_off_file_is_refused_wherever_it_ends() {
        let file = file();
        let one_image = file.len() / 2;
        for len in (0..file.len()).step_by(7).chain([file.len() - 1, 1013, one_image + 1013]) {
            // A file with only its first image is complete by itself.
            assert_ne!(len, one_image);
            assert!(Firmware::parse(&file[..len]).is_err(), "{len} bytes");
        }
    }

    #[test]
    fn damaged_and_foreign_files_are_refused() {
        let change = |at: usize, value: u8| {
            let mut f = file();
            f[at] = value;
            Firmware::parse(&f).unwrap_err()
        };
        assert!(matches!(change(4, 0xA1), FirmwareError::Format(_)));
        assert!(matches!(change(5, 55), FirmwareError::Format(_)));
        assert!(matches!(change(1013, 0x08), FirmwareError::Format(_)), "other hardware in segment 2");
        // Size of the first segment.
        assert!(matches!(change(6, 0), FirmwareError::Format(_)));
        assert!(matches!(change(8, 0x10), FirmwareError::TooLarge { segment: 1, .. }));
        // Vector table: a reserved vector, then the stack address.
        assert!(matches!(change(13 + 32, 0), FirmwareError::Damaged { image: 1, .. }));
        assert!(matches!(change(13 + 3, 0), FirmwareError::Damaged { image: 1, .. }));
        assert_eq!(Firmware::parse(&[]), Err(FirmwareError::Empty));
        assert!(Firmware::parse(&[0; 5000]).is_err());

        for (stack, reset) in [(0x2002_EB60, 0x0800_1238), (0x2002_EB60, 0x0900_1239), (0x1000_0000, 0x0800_1239)] {
            let mut f = segment(0xA0, &program(1, stack, reset));
            f.extend(segment(0xA1, &[1; 100]));
            assert!(matches!(Firmware::parse(&f), Err(FirmwareError::Damaged { .. })));
        }
    }

    #[test]
    fn the_last_image_is_written_like_the_official_tool_does() {
        let mut dev = SimDevice::new();
        let mut events = Vec::new();
        let firmware = Firmware::parse(&file()).unwrap();
        let outcome = Flasher::new(&mut dev).flash(&firmware, || false, |e| events.push(e)).unwrap();
        assert_eq!(outcome, FlashOutcome::Verified);
        assert_eq!(dev.steps, [0x10, 0x11, 0x12, 0x14, 0x11, 0x12, 0x14, 0x15]);
        let sent: Vec<u8> = dev.written.iter().flat_map(|(h, d)| [h.clone(), d.clone()].concat()).collect();
        assert_eq!(sent, image(2));
        assert_eq!(events.first(), Some(&FlashEvent::Erasing { segment: 1 }));
        assert_eq!(events.last(), Some(&FlashEvent::Verifying));
    }

    #[test]
    fn damaged_and_late_replies_are_not_taken_for_an_answer() {
        let mut dev = SimDevice { noise: true, ..SimDevice::new() };
        assert_eq!(flash(&mut dev).unwrap(), FlashOutcome::Verified);
    }

    #[test]
    fn nothing_is_erased_on_other_hardware_or_outside_dfu_mode() {
        let mut other = SimDevice::new();
        other.identity[2] = 0x1E; // HW 3.0
        let e = flash(&mut other).unwrap_err();
        assert!(matches!(e.kind, FlashErrorKind::Firmware(FirmwareError::WrongDevice { .. })));
        assert!(!e.erased);
        assert_eq!(other.steps, [0x10]);

        // The answer of a device that does not know the command, and silence.
        for fault in [Some(3), None] {
            let mut dev = SimDevice { fault: Some((CMD_IDENTIFY, fault)), ..SimDevice::new() };
            let e = flash(&mut dev).unwrap_err();
            assert!(matches!(e.kind, FlashErrorKind::NotInDfuMode));
            assert!(dev.steps.iter().all(|&c| c == CMD_IDENTIFY));
        }
    }

    #[test]
    fn every_failed_step_stops_the_update() {
        for (cmd, erased) in [(CMD_HEADER, false), (CMD_ERASE, true), (CMD_DATA, true), (CMD_COMMIT, true)] {
            let mut dev = SimDevice { fault: Some((cmd, Some(6))), ..SimDevice::new() };
            let e = flash(&mut dev).unwrap_err();
            assert!(matches!(e.kind, FlashErrorKind::Rejected { status: 6, .. }), "{cmd:#x}");
            assert_eq!(e.erased, erased, "{cmd:#x}");
            assert_eq!(e.to_string().contains("no working firmware"), erased);
            assert!(!dev.steps.contains(&CMD_START));

            let mut dev = SimDevice { fault: Some((cmd, None)), ..SimDevice::new() };
            assert!(matches!(flash(&mut dev).unwrap_err().kind, FlashErrorKind::NoReply(_)));
        }
    }

    #[test]
    fn an_unconfirmed_start_is_not_reported_as_success() {
        for status in [Some(0x00), None] {
            let mut dev = SimDevice { fault: Some((CMD_START, status)), ..SimDevice::new() };
            assert_eq!(flash(&mut dev).unwrap(), FlashOutcome::Unverified(status));
        }
    }

    #[test]
    fn cancelling_tells_whether_the_firmware_is_gone() {
        let firmware = Firmware::parse(&file()).unwrap();
        for (after, erased) in [(0, false), (1, true), (50, true)] {
            let mut dev = SimDevice::new();
            let mut asked = 0;
            let cancel = || { asked += 1; asked > after };
            let e = Flasher::new(&mut dev).flash(&firmware, cancel, |_| {}).unwrap_err();
            assert!(matches!(e.kind, FlashErrorKind::Cancelled));
            assert_eq!(e.erased, erased);
            assert_eq!(dev.steps.contains(&CMD_ERASE), erased);
        }
    }

    #[test]
    fn identity_of_the_captured_device() {
        let id = Flasher::new(&mut SimDevice::new()).identify().unwrap();
        assert_eq!(id.hardware.bytes(), [0x07, 0x03, 0x14, 0x01]);
        assert_eq!(id.serial.as_deref(), Some("123456ABC789"));
    }
}
