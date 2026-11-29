use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Component, Path, PathBuf};

use super::drm::Connectors;

const I2C_DEVICES_PATH: &str = "/sys/bus/i2c/devices";
const I2C_SLAVE: libc::c_ulong = 0x0703;
const I2C_SLAVE_FORCE: libc::c_ulong = 0x0706;
const I2C_RDWR: libc::c_ulong = 0x0707;
const I2C_M_RD: u16 = 0x0001;
const PCI_DISPLAY_CLASS_PREFIX: u32 = 0x03;

/// Adapter names that never carry a display's DDC channel. Probing them can
/// touch unrelated hardware such as memory SPD EEPROMs.
const IGNORED_ADAPTER_PREFIXES: [&str; 7] = [
    "SMBus",
    "Synopsys DesignWare",
    "soc:i2cdsi",
    "smu",
    "mac-io",
    "u4",
    "AMDGPU SMU",
];

pub(super) struct I2cBus {
    pub(super) number: u32,
}

impl I2cBus {
    pub(super) fn name(&self) -> String {
        format!("i2c-{}", self.number)
    }
}

pub(super) fn display_buses(connectors: &Connectors) -> io::Result<Vec<I2cBus>> {
    let mut buses = Vec::new();
    for entry in fs::read_dir(I2C_DEVICES_PATH)?.flatten() {
        let file_name = entry.file_name();
        let Some(number) = file_name
            .to_str()
            .and_then(|name| name.strip_prefix("i2c-"))
            .and_then(|number| number.parse::<u32>().ok())
        else {
            continue;
        };
        let path = entry.path();
        let adapter_name = fs::read_to_string(path.join("name")).unwrap_or_default();
        if is_ignored_adapter(adapter_name.trim()) {
            continue;
        }
        if let Ok(device_path) = fs::canonicalize(&path)
            && !is_display_bus_path(&device_path, connectors)
        {
            continue;
        }
        buses.push(I2cBus { number });
    }
    buses.sort_by_key(|bus| bus.number);
    Ok(buses)
}

pub(super) fn bus_device_path(bus: u32) -> PathBuf {
    Path::new(I2C_DEVICES_PATH).join(format!("i2c-{bus}"))
}

fn is_display_bus_path(device_path: &Path, connectors: &Connectors) -> bool {
    for ancestor in device_path.ancestors() {
        if let Ok(class) = fs::read_to_string(ancestor.join("class")) {
            return is_pci_display_class(&class);
        }
    }
    path_has_drm_component(device_path)
        || connectors.has_bus_path(device_path)
        || connectors.is_empty()
}

fn is_pci_display_class(text: &str) -> bool {
    let trimmed = text.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    u32::from_str_radix(hex, 16).is_ok_and(|value| (value >> 16) == PCI_DISPLAY_CLASS_PREFIX)
}

fn path_has_drm_component(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::Normal(part) if part == "drm"))
}

fn is_ignored_adapter(name: &str) -> bool {
    IGNORED_ADAPTER_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

#[repr(C)]
struct I2cMsg {
    addr: u16,
    flags: u16,
    len: u16,
    buf: *mut u8,
}

#[repr(C)]
struct I2cRdwrIoctlData {
    msgs: *mut I2cMsg,
    nmsgs: u32,
}

/// Reads `buffer.len()` bytes starting at register `offset` using a combined
/// `I2C_RDWR` repeated-START transfer, falling back to `write` + `read` when
/// the adapter does not support `I2C_RDWR`.
pub(super) fn read_register(
    bus: u32,
    address: u16,
    offset: u8,
    buffer: &mut [u8],
) -> io::Result<()> {
    let len = u16::try_from(buffer.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "I2C read buffer too large"))?;
    let file = open_bus(bus)?;
    let mut offset_byte = [offset];
    let mut msgs = [
        I2cMsg {
            addr: address,
            flags: 0,
            len: 1,
            buf: offset_byte.as_mut_ptr(),
        },
        I2cMsg {
            addr: address,
            flags: I2C_M_RD,
            len,
            buf: buffer.as_mut_ptr(),
        },
    ];
    let mut data = I2cRdwrIoctlData {
        msgs: msgs.as_mut_ptr(),
        nmsgs: msgs.len() as u32,
    };
    let result = unsafe { libc::ioctl(file.as_raw_fd(), I2C_RDWR as _, &mut data) };
    if result >= 0 {
        if result as usize == msgs.len() {
            return Ok(());
        }
        return Err(io::Error::other(format!(
            "I2C_RDWR transferred {result} of {} messages",
            msgs.len()
        )));
    }
    let error = io::Error::last_os_error();
    if !matches!(
        error.raw_os_error(),
        Some(libc::EOPNOTSUPP | libc::ENOTTY | libc::EINVAL)
    ) {
        return Err(error);
    }

    let mut device = I2cDevice::open_shared(bus, address)?;
    device.write(&[offset])?;
    device.read(buffer)
}

/// An i2c-dev handle bound to one target address.
pub(super) struct I2cDevice {
    file: File,
}

impl I2cDevice {
    /// Binds to `address`, failing with `EBUSY` when a kernel driver (such
    /// as ddcci) already owns it.
    pub(super) fn open(bus: u32, address: u16) -> io::Result<Self> {
        let file = open_bus(bus)?;
        set_target(&file, I2C_SLAVE, address)?;
        Ok(Self { file })
    }

    /// Binds to `address` even when a kernel driver owns it. Only use this
    /// for read-only access such as fetching an EDID from its EEPROM.
    fn open_shared(bus: u32, address: u16) -> io::Result<Self> {
        let file = open_bus(bus)?;
        if let Err(error) = set_target(&file, I2C_SLAVE, address) {
            if !is_busy(&error) {
                return Err(error);
            }
            set_target(&file, I2C_SLAVE_FORCE, address)?;
        }
        Ok(Self { file })
    }

    pub(super) fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.file.write_all(data)
    }

    pub(super) fn read(&mut self, buffer: &mut [u8]) -> io::Result<()> {
        self.file.read_exact(buffer)
    }
}

pub(super) fn is_busy(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::EBUSY)
}

fn open_bus(bus: u32) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(format!("/dev/i2c-{bus}"))
}

fn set_target(file: &File, request: libc::c_ulong, address: u16) -> io::Result<()> {
    let result =
        unsafe { libc::ioctl(file.as_raw_fd(), request as _, libc::c_ulong::from(address)) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{is_ignored_adapter, is_pci_display_class, path_has_drm_component};

    #[test]
    fn non_display_adapters_are_ignored() {
        assert!(is_ignored_adapter("SMBus I801 adapter at 0000:00:1f.4"));
        assert!(is_ignored_adapter("Synopsys DesignWare I2C adapter"));
        assert!(!is_ignored_adapter("DPMST"));
        assert!(!is_ignored_adapter("i915 gmbus tc1"));
        assert!(!is_ignored_adapter("NVIDIA i2c adapter 1 at 1:00.0"));
        assert!(!is_ignored_adapter("AMDGPU DM i2c hw bus 0"));
    }

    #[test]
    fn pci_class_filter_accepts_only_display_controllers() {
        assert!(is_pci_display_class("0x030000\n"));
        assert!(is_pci_display_class("0x030200"));
        assert!(!is_pci_display_class("0x0c0500"));
        assert!(!is_pci_display_class("0x0c8000"));
        assert!(!is_pci_display_class("invalid"));
    }

    #[test]
    fn drm_component_check_matches_exact_segment() {
        assert!(path_has_drm_component(Path::new(
            "/sys/devices/platform/soc/drm/card0/card0-HDMI-A-1/i2c-1"
        )));
        assert!(!path_has_drm_component(Path::new(
            "/sys/devices/platform/drm_aux/i2c-1"
        )));
    }
}
