//! The serial link to the ESP32 (`esp_serial/connection/*.py`).
//!
//! On a machine the ESP32 hangs off `/dev/ttymxc0` and four GPIO lines of
//! the board reset it and select its bootloader. A dev board on USB resets
//! through DTR/RTS like esptool does. The emulator and the test harnesses
//! hand the backend a pty instead.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use serialport::SerialPort;

pub const BAUDRATE: u32 = 115_200;

/// How long one read waits for bytes before the line reader checks its own
/// deadline (pyserial's `timeout`).
const READ_TIMEOUT: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkKind {
    /// The machine's UART and the board's GPIO lines (`FikaSerialConnection`).
    Fika,
    /// An ESP32 dev board (`USBSerialConnection`).
    Usb,
    /// A serial device the harness or fika-sil provides, no reset lines.
    Device(PathBuf),
    /// The emulator's pty.
    Emulator(PathBuf),
}

/// The board's lines (Fika V3+ pin configuration): (chip, line, alias).
const FIKA_PINS: [(u32, u32, &str); 4] = [
    (4, 9, "en"),
    (0, 7, "esp_en"),
    (0, 8, "io0"),
    (3, 26, "buffer_pin"),
];

#[cfg(target_os = "linux")]
struct FikaPins {
    requests: Vec<(u32, gpiocdev::Request)>,
}

#[cfg(target_os = "linux")]
impl FikaPins {
    /// `_requestPins`: every line an output at 0, like a gpiod v1 request
    /// without default values.
    fn request() -> Result<FikaPins, String> {
        let mut requests = Vec::new();
        for chip in [0u32, 3, 4] {
            let lines: Vec<u32> = FIKA_PINS
                .iter()
                .filter(|(c, _, _)| *c == chip)
                .map(|(_, l, _)| *l)
                .collect();
            let request = gpiocdev::Request::builder()
                .on_chip(format!("/dev/gpiochip{chip}"))
                .with_consumer("fika_serial_connection")
                .with_lines(&lines)
                .as_output(gpiocdev::line::Value::Inactive)
                .request()
                .map_err(|e| format!("gpiochip{chip}: {e}"))?;
            requests.push((chip, request));
        }
        Ok(FikaPins { requests })
    }

    fn set(&self, alias: &str, high: bool) {
        tracing::debug!("Setting pin {alias} to {}", u8::from(high));
        let Some((chip, line, _)) = FIKA_PINS.iter().find(|(_, _, a)| *a == alias) else {
            return;
        };
        if let Some((_, request)) = self.requests.iter().find(|(c, _)| c == chip) {
            let value = if high {
                gpiocdev::line::Value::Active
            } else {
                gpiocdev::line::Value::Inactive
            };
            if let Err(error) = request.set_value(*line, value) {
                tracing::warn!("Could not set pin {alias}: {error}");
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
struct FikaPins;

#[cfg(not(target_os = "linux"))]
impl FikaPins {
    fn request() -> Result<FikaPins, String> {
        Err("GPIO lines are only available on Linux".into())
    }

    fn set(&self, _alias: &str, _high: bool) {}
}

enum LinkPort {
    Serial(serialport::TTYPort),
    #[cfg(target_os = "macos")]
    Pty(std::fs::File),
}

#[cfg(target_os = "macos")]
struct PtyReader {
    file: std::fs::File,
}

#[cfg(target_os = "macos")]
impl Read for PtyReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::os::fd::AsFd;
        let mut fds = [nix::poll::PollFd::new(
            self.file.as_fd(),
            nix::poll::PollFlags::POLLIN,
        )];
        let timeout =
            nix::poll::PollTimeout::try_from(READ_TIMEOUT).unwrap_or(nix::poll::PollTimeout::NONE);
        match nix::poll::poll(&mut fds, timeout) {
            Ok(0) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "pty read timed out",
            )),
            Ok(_) => self.file.read(buf),
            Err(nix::errno::Errno::EINTR) => Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "pty poll interrupted",
            )),
            Err(err) => Err(std::io::Error::from_raw_os_error(err as i32)),
        }
    }
}

pub struct EspLink {
    pub kind: LinkKind,
    pub device: String,
    port: LinkPort,
    pins: Option<FikaPins>,
    /// The emulator behind an emulated link, which a reset sends to idle.
    pub emulator: Option<std::sync::Arc<super::emulator::EmulatorControl>>,
}

impl EspLink {
    /// `SerialConnection.__init__`: open the port, or fail like the Python's
    /// "Couldn't connect to ESP32".
    pub fn open(kind: LinkKind) -> Result<EspLink, String> {
        let (device, pins) = match &kind {
            LinkKind::Fika => {
                tracing::info!("Connecting to Fika ESP32");
                ("/dev/ttymxc0".to_string(), Some(FikaPins::request()?))
            }
            LinkKind::Usb => (find_usb_device().ok_or("No serial Device found!")?, None),
            LinkKind::Device(path) | LinkKind::Emulator(path) => (path.display().to_string(), None),
        };
        tracing::info!("Testing connect to {device}");
        let port = Self::open_port(&kind, &device)?;
        tracing::info!("Successfully connected to {device}");
        tracing::info!("An ESP32 is connected");
        Ok(EspLink {
            kind,
            device,
            port,
            pins,
            emulator: None,
        })
    }

    fn open_port(kind: &LinkKind, device: &str) -> Result<LinkPort, String> {
        #[cfg(target_os = "macos")]
        if matches!(kind, LinkKind::Emulator(_) | LinkKind::Device(_)) {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(device)
                .map_err(|e| {
                    tracing::info!("PTY Exception raised while trying to connect: {e}");
                    "Couldn't connect to ESP32".to_string()
                })?;
            // Put PTY slave in raw mode so lines aren't echoed back to the emulator.
            if let Ok(mut termios) = nix::sys::termios::tcgetattr(&file) {
                nix::sys::termios::cfmakeraw(&mut termios);
                let _ = nix::sys::termios::tcsetattr(
                    &file,
                    nix::sys::termios::SetArg::TCSANOW,
                    &termios,
                );
            }
            return Ok(LinkPort::Pty(file));
        }
        let _ = kind;
        let port = serialport::new(device, BAUDRATE)
            .timeout(READ_TIMEOUT)
            .open_native()
            .map_err(|e| {
                tracing::info!("Serial Exception raised while trying to connect: {e}");
                "Couldn't connect to ESP32".to_string()
            })?;
        Ok(LinkPort::Serial(port))
    }

    /// A second handle on the same port for the reader thread.
    pub fn reader(&self) -> Result<Box<dyn Read + Send>, String> {
        match &self.port {
            LinkPort::Serial(port) => port
                .try_clone()
                .map(|p| Box::new(p) as Box<dyn Read + Send>)
                .map_err(|e| e.to_string()),
            #[cfg(target_os = "macos")]
            LinkPort::Pty(file) => file
                .try_clone()
                .map(|cloned| Box::new(PtyReader { file: cloned }) as Box<dyn Read + Send>)
                .map_err(|e| e.to_string()),
        }
    }

    pub fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        match &mut self.port {
            LinkPort::Serial(port) => {
                port.write_all(bytes)?;
                port.flush()
            }
            #[cfg(target_os = "macos")]
            LinkPort::Pty(file) => {
                file.write_all(bytes)?;
                file.flush()
            }
        }
    }

    pub fn reset_input_buffer(&mut self) {
        match &mut self.port {
            LinkPort::Serial(port) => {
                let _ = port.clear(serialport::ClearBuffer::Input);
            }
            #[cfg(target_os = "macos")]
            LinkPort::Pty(_) => {}
        }
    }

    /// The board-specific reset, optionally into the ROM bootloader.
    pub fn reset(&mut self, bootloader: bool) {
        tracing::info!("Resetting ESP32, bootloder = {bootloader}");
        match (&self.kind, &self.pins) {
            (LinkKind::Fika, Some(pins)) => {
                pins.set("io0", false);
                // Hold the chip in reset.
                pins.set("esp_en", true);
                std::thread::sleep(Duration::from_millis(100));
                pins.set("io0", bootloader);
                pins.set("esp_en", false);
                if bootloader {
                    std::thread::sleep(Duration::from_millis(100));
                    pins.set("io0", false);
                }
            }
            (LinkKind::Usb, _) => match &mut self.port {
                LinkPort::Serial(port) => {
                    // esptool's ClassicReset for the bootloader, HardReset otherwise.
                    if bootloader {
                        let _ = port.write_data_terminal_ready(false);
                        let _ = port.write_request_to_send(true);
                        std::thread::sleep(Duration::from_millis(100));
                        let _ = port.write_data_terminal_ready(true);
                        let _ = port.write_request_to_send(false);
                        std::thread::sleep(Duration::from_millis(50));
                        let _ = port.write_data_terminal_ready(false);
                    } else {
                        let _ = port.write_request_to_send(true);
                        std::thread::sleep(Duration::from_millis(100));
                        let _ = port.write_request_to_send(false);
                    }
                }
                #[cfg(target_os = "macos")]
                LinkPort::Pty(_) => {}
            },
            (LinkKind::Emulator(_), _) => {
                if let Some(control) = &self.emulator {
                    control.reset();
                }
            }
            _ => {}
        }
    }

    pub fn set_baud_rate(&mut self, baud: u32) {
        match &mut self.port {
            LinkPort::Serial(port) => {
                let _ = port.set_baud_rate(baud);
            }
            #[cfg(target_os = "macos")]
            LinkPort::Pty(_) => {}
        }
    }

    /// A handle on the port for the flasher, which takes it by value; the
    /// reader is paused while it runs.
    pub fn flash_port(&self) -> Result<serialport::TTYPort, String> {
        match &self.port {
            LinkPort::Serial(port) => port.try_clone_native().map_err(|e| e.to_string()),
            #[cfg(target_os = "macos")]
            LinkPort::Pty(_) => Err("ESP flashing is not supported on a macOS PTY".into()),
        }
    }
}

/// `USBSerialConnection.connect()`: the first `ttyUSB*` or `ttyS*` device.
fn find_usb_device() -> Option<String> {
    let mut devices: Vec<String> = std::fs::read_dir("/dev")
        .ok()?
        .filter_map(Result::ok)
        .map(|e| format!("/dev/{}", e.file_name().to_string_lossy()))
        .filter(|p| p.contains("ttyUSB") || p.contains("ttyS"))
        .collect();
    devices.sort();
    devices.into_iter().next()
}

/// `Machine.ReadLine`: lines out of a byte stream, with a deadline.
pub struct LineReader {
    port: Box<dyn Read + Send>,
    buf: Vec<u8>,
}

impl LineReader {
    pub fn new(port: Box<dyn Read + Send>) -> LineReader {
        LineReader {
            port,
            buf: Vec::new(),
        }
    }

    /// One line including its `\n`, or `None` when none completed before
    /// `timeout`.
    pub fn read_line(&mut self, timeout: Duration) -> Option<Vec<u8>> {
        let started = std::time::Instant::now();
        loop {
            if let Some(i) = self.buf.iter().position(|b| *b == b'\n') {
                let rest = self.buf.split_off(i + 1);
                return Some(std::mem::replace(&mut self.buf, rest));
            }
            let mut chunk = [0u8; 2048];
            match self.port.read(&mut chunk) {
                Ok(0) => {}
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    tracing::debug!("serial read failed: {e}");
                    std::thread::sleep(READ_TIMEOUT);
                }
            }
            if started.elapsed() >= timeout {
                return None;
            }
        }
    }
}
