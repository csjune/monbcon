use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use super::BackendError;
use super::ddc;
use super::drm::{ConnectorMatch, Connectors};
use super::edid;
use crate::MonitorId;
use crate::controller::AdjustableMonitor;
use crate::scale::{percent_to_raw, raw_to_percent};

const BACKLIGHT_CLASS_PATH: &str = "/sys/class/backlight";
const SUBSYSTEM: &str = "backlight";

pub(super) struct BacklightDiscovery {
    pub(super) monitors: Vec<BacklightMonitor>,
    pub(super) warnings: Vec<String>,
}

pub(super) struct BacklightMonitor {
    id: MonitorId,
    name: String,
    brightness: i32,
    device_name: String,
    path: PathBuf,
    min: u32,
    max: u32,
    prefer_sysfs: bool,
}

impl BacklightMonitor {
    fn new(
        id: MonitorId,
        name: String,
        device_name: String,
        path: PathBuf,
        values: &BacklightValues,
        min: u32,
    ) -> Self {
        Self {
            id,
            name,
            brightness: raw_to_percent(values.current.max(min), min, values.max),
            device_name,
            path,
            min,
            max: values.max,
            prefer_sysfs: false,
        }
    }

    fn write_sysfs(&self, raw: u32) -> io::Result<()> {
        fs::write(self.path.join("brightness"), raw.to_string())
    }
}

impl AdjustableMonitor for BacklightMonitor {
    type Error = BackendError;

    fn id(&self) -> &MonitorId {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn brightness(&self) -> i32 {
        self.brightness
    }

    fn set_brightness(&mut self, percent: i32) -> Result<(), BackendError> {
        let percent = percent.clamp(0, 100);
        let raw = percent_to_raw(percent, self.min, self.max);

        // logind lets the active session change the backlight without root.
        // Fall back to sysfs for setups where the user owns the device, and
        // keep using it first once logind has failed there.
        let sysfs_error = if self.prefer_sysfs {
            match self.write_sysfs(raw) {
                Ok(()) => {
                    self.brightness = percent;
                    return Ok(());
                }
                Err(error) => Some(error),
            }
        } else {
            None
        };

        match set_with_logind(&self.device_name, raw) {
            Ok(()) => self.prefer_sysfs = false,
            Err(logind_error) => {
                let sysfs_error = match sysfs_error {
                    Some(error) => error,
                    None => match self.write_sysfs(raw) {
                        Ok(()) => {
                            self.prefer_sysfs = true;
                            self.brightness = percent;
                            return Ok(());
                        }
                        Err(error) => error,
                    },
                };
                return Err(BackendError::Device {
                    context: "failed to set backlight brightness",
                    details: format!(
                        "{}: logind: {logind_error}; sysfs: {sysfs_error}",
                        self.device_name
                    ),
                });
            }
        }

        self.brightness = percent;
        Ok(())
    }
}

/// The system bus connection shared by every backlight, kept open across
/// calls rather than reconnecting for each brightness change.
static SYSTEM_BUS: Mutex<Option<zbus::Connection>> = Mutex::new(None);

fn set_with_logind(device_name: &str, raw: u32) -> zbus::Result<()> {
    zbus::block_on(async {
        let cached = SYSTEM_BUS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let connection = match cached {
            Some(connection) => connection,
            None => {
                let connection = zbus::Connection::system().await?;
                let mut system_bus = SYSTEM_BUS.lock().unwrap_or_else(PoisonError::into_inner);
                system_bus.get_or_insert(connection).clone()
            }
        };
        let result = connection
            .call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1/session/auto",
                Some("org.freedesktop.login1.Session"),
                "SetBrightness",
                &(SUBSYSTEM, device_name, raw),
            )
            .await;
        // logind rejecting the call leaves the connection usable; anything else
        // may mean it broke, so the next call reconnects.
        if result
            .as_ref()
            .is_err_and(|error| !matches!(error, zbus::Error::MethodError(..)))
        {
            SYSTEM_BUS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
        }
        result.map(|_| ())
    })
}

/// Discovers internal panels and monitors exposed by the out-of-tree
/// ddcci-backlight driver. `ddc_monitor_ids` holds the monitors the DDC
/// backend already controls, so they are not listed twice, and `edids` the
/// EDIDs it already read by bus.
pub(super) fn discover(
    connectors: &Connectors,
    ddc_monitor_ids: &HashSet<MonitorId>,
    edids: &HashMap<u32, Vec<u8>>,
) -> Result<BacklightDiscovery, BackendError> {
    let entries = match fs::read_dir(BACKLIGHT_CLASS_PATH) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(BacklightDiscovery {
                monitors: Vec::new(),
                warnings: Vec::new(),
            });
        }
        Err(error) => {
            return Err(BackendError::io(
                format!("failed to read {BACKLIGHT_CLASS_PATH}"),
                error,
            ));
        }
    };

    let mut panels = Vec::new();
    let mut monitors = Vec::new();
    let mut warnings = Vec::new();
    for entry in entries.flatten() {
        let Some(device_name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let path = entry.path();
        // ddcci-backlight can leave a dangling class link behind after its
        // I2C client is deleted; such a device no longer exists.
        let Ok(device_path) = fs::canonicalize(&path) else {
            continue;
        };
        let result = match i2c_bus_of(&device_path) {
            Some(bus) => external_monitor(
                &path,
                &device_name,
                bus,
                connectors,
                ddc_monitor_ids,
                edids.get(&bus),
            )
            .map(|monitor| monitors.extend(monitor)),
            None => read_values(&path).map(|values| {
                panels.push(Panel {
                    device_name: device_name.clone(),
                    path,
                    device_path,
                    values,
                });
            }),
        };
        if let Err(error) = result {
            warnings.push(format!(
                "failed to inspect backlight {device_name}: {error}"
            ));
        }
    }

    monitors.extend(internal_monitors(panels, connectors));
    Ok(BacklightDiscovery { monitors, warnings })
}

struct Panel {
    device_name: String,
    path: PathBuf,
    device_path: PathBuf,
    values: BacklightValues,
}

fn internal_monitors(mut panels: Vec<Panel>, connectors: &Connectors) -> Vec<BacklightMonitor> {
    // Laptops often expose the same panel through several interfaces; like
    // systemd, keep only the most preferred kind.
    let Some(best_priority) = panels.iter().map(|panel| panel.values.priority).min() else {
        return Vec::new();
    };
    panels.retain(|panel| panel.values.priority == best_priority);
    panels.sort_by(|left, right| left.device_name.cmp(&right.device_name));

    let active_panels: Vec<(Panel, Option<String>)> = panels
        .into_iter()
        .filter_map(|panel| {
            let connector_name = match connectors.match_device(&panel.device_path) {
                ConnectorMatch::Active(connector) => Some(connector.name.clone()),
                ConnectorMatch::Inactive => return None,
                ConnectorMatch::Unknown => None,
            };
            Some((panel, connector_name))
        })
        .collect();

    let panel_count = active_panels.len();
    active_panels
        .into_iter()
        .map(|(panel, connector_name)| {
            let name = match (panel_count, connector_name) {
                (1, _) => "Built-in Display".to_string(),
                (_, Some(connector_name)) => format!("Built-in Display ({connector_name})"),
                (_, None) => format!("Built-in Display ({})", panel.device_name),
            };
            // A raw value of 0 switches some panels off entirely.
            let min = u32::from(panel.values.max > 1);
            BacklightMonitor::new(
                MonitorId::new(format!("backlight:{}", panel.device_name)),
                name,
                panel.device_name,
                panel.path,
                &panel.values,
                min,
            )
        })
        .collect()
}

fn external_monitor(
    path: &Path,
    device_name: &str,
    bus: u32,
    connectors: &Connectors,
    ddc_monitor_ids: &HashSet<MonitorId>,
    known_edid: Option<&Vec<u8>>,
) -> Result<Option<BacklightMonitor>, BackendError> {
    let edid_bytes = match known_edid {
        Some(bytes) => Cow::Borrowed(bytes.as_slice()),
        None => match connectors.match_bus(bus) {
            ConnectorMatch::Active(connector) if !connector.edid().is_empty() => {
                Cow::Borrowed(connector.edid())
            }
            ConnectorMatch::Inactive => return Ok(None),
            _ => Cow::Owned(ddc::read_edid(bus).map_err(|error| {
                BackendError::io(format!("failed to read EDID on i2c-{bus}"), error)
            })?),
        },
    };
    let edid = edid::parse(&edid_bytes).ok_or_else(|| BackendError::Device {
        context: "invalid EDID",
        details: format!("i2c-{bus}"),
    })?;
    let Some(placement) = ddc::place(&edid_bytes, bus, connectors) else {
        return Ok(None);
    };
    let id = placement.monitor_id(&edid, bus);
    if ddc_monitor_ids.contains(&id) {
        return Ok(None);
    }

    let values = read_values(path)?;
    Ok(Some(BacklightMonitor::new(
        id,
        edid.display_name(),
        device_name.to_string(),
        path.to_path_buf(),
        &values,
        0,
    )))
}

/// Returns the I2C bus a backlight device hangs off. Only external monitors
/// driven by ddcci-backlight live under an I2C adapter; panel backlights
/// belong to a GPU connector or the ACPI platform.
fn i2c_bus_of(device_path: &Path) -> Option<u32> {
    device_path.components().find_map(|component| {
        component
            .as_os_str()
            .to_str()?
            .strip_prefix("i2c-")?
            .parse()
            .ok()
    })
}

struct BacklightValues {
    priority: u8,
    current: u32,
    max: u32,
}

fn read_values(path: &Path) -> Result<BacklightValues, BackendError> {
    let max = read_u32(&path.join("max_brightness"))?;
    if max == 0 {
        return Err(BackendError::Device {
            context: "invalid backlight range",
            details: "max_brightness is 0".into(),
        });
    }
    let current = read_u32(&path.join("actual_brightness"))
        .or_else(|_| read_u32(&path.join("brightness")))?;
    let kind = fs::read_to_string(path.join("type")).unwrap_or_default();

    Ok(BacklightValues {
        priority: type_priority(kind.trim()),
        current,
        max,
    })
}

fn type_priority(kind: &str) -> u8 {
    match kind {
        "firmware" => 0,
        "platform" => 1,
        "raw" => 2,
        _ => 3,
    }
}

fn read_u32(path: &Path) -> Result<u32, BackendError> {
    let value = fs::read_to_string(path)
        .map_err(|error| BackendError::io(format!("failed to read {}", path.display()), error))?;
    value.trim().parse().map_err(|error| BackendError::Device {
        context: "invalid backlight value",
        details: format!("{}: {error}", path.display()),
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::super::drm::{Connectors, test_connector};
    use super::{BacklightValues, Panel, i2c_bus_of, internal_monitors, type_priority};
    use crate::controller::AdjustableMonitor;

    #[test]
    fn firmware_interfaces_are_preferred() {
        assert!(type_priority("firmware") < type_priority("platform"));
        assert!(type_priority("platform") < type_priority("raw"));
        assert!(type_priority("raw") < type_priority(""));
    }

    #[test]
    fn only_backlights_under_an_i2c_adapter_are_external() {
        assert_eq!(
            i2c_bus_of(Path::new(
                "/sys/devices/pci0000:00/0000:00:02.0/i2c-14/14-0037/ddcci14/backlight/ddcci14"
            )),
            Some(14)
        );
        assert_eq!(
            i2c_bus_of(Path::new(
                "/sys/devices/pci0000:00/0000:00:02.0/drm/card1/card1-eDP-1/intel_backlight"
            )),
            None
        );
        assert_eq!(
            i2c_bus_of(Path::new("/sys/devices/platform/i2c-designware.0/foo")),
            None
        );
    }

    #[test]
    fn single_active_panel_keeps_default_name_when_inactive_panel_is_filtered_out() {
        let connectors = Connectors::from_connectors(vec![
            test_connector(
                "eDP-1",
                true,
                PathBuf::from("/sys/devices/drm/card1/card1-eDP-1"),
            ),
            test_connector(
                "eDP-2",
                false,
                PathBuf::from("/sys/devices/drm/card1/card1-eDP-2"),
            ),
        ]);
        let panels = vec![
            Panel {
                device_name: "intel_backlight".into(),
                path: PathBuf::from("/sys/class/backlight/intel_backlight"),
                device_path: PathBuf::from("/sys/devices/drm/card1/card1-eDP-1/intel_backlight"),
                values: BacklightValues {
                    priority: 2,
                    current: 50,
                    max: 100,
                },
            },
            Panel {
                device_name: "amdgpu_bl0".into(),
                path: PathBuf::from("/sys/class/backlight/amdgpu_bl0"),
                device_path: PathBuf::from("/sys/devices/drm/card1/card1-eDP-2/amdgpu_bl0"),
                values: BacklightValues {
                    priority: 2,
                    current: 50,
                    max: 100,
                },
            },
        ];

        let monitors = internal_monitors(panels, &connectors);
        assert_eq!(monitors.len(), 1);
        assert_eq!(monitors[0].name(), "Built-in Display");
    }
}
