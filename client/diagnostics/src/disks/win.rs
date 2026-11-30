//! Windows: WMI namespace `root\Microsoft\Windows\Storage`, classes
//! `MSFT_PhysicalDisk` (health as Windows judges it) and
//! `MSFT_StorageReliabilityCounter` (temperature, wear, hours, errors: only
//! readable with administrator rights, which the LocalSystem service has).
//! <https://learn.microsoft.com/windows-hardware/drivers/storage/msft-physicaldisk>
//! <https://learn.microsoft.com/windows-hardware/drivers/storage/msft-storagereliabilitycounter>

use nuvira_proto::v1::DiskHealth;

use super::{FAILING, OK, UNKNOWN, WARNING};
use windows::Win32::System::Wmi::IWbemServices;

use crate::winwmi::{self as wmi, Row};

pub(super) fn read() -> Result<Vec<DiskHealth>, String> {
    let _com = crate::timed::Com::init();
    let svc = wmi::connect(r"ROOT\Microsoft\Windows\Storage")?;
    let disks = wmi::query(
        &svc,
        "SELECT __RELPATH, DeviceId, FriendlyName, Model, HealthStatus, MediaType, BusType, Size FROM MSFT_PhysicalDisk",
    )
    .map_err(|e| format!("MSFT_PhysicalDisk: {e}"))?;
    let mut denied = false;
    Ok(disks
        .iter()
        .map(|d| {
            // Only through the association (enumerating the class gives
            // nothing); access denied without administrator rights: health only.
            let counter = if denied { None } else { counter(&svc, d, &mut denied) };
            disk(d, counter.as_ref())
        })
        .collect())
}

const COUNTER_FIELDS: [&str; 5] =
    ["Temperature", "Wear", "ReadErrorsUncorrected", "WriteErrorsUncorrected", "PowerOnHours"];

fn counter(svc: &IWbemServices, d: &Row, denied: &mut bool) -> Option<Row> {
    let path = d.string("__RELPATH");
    if path.is_empty() {
        return None;
    }
    let wql = format!("ASSOCIATORS OF {{{path}}} WHERE ResultClass = MSFT_StorageReliabilityCounter");
    let names: Vec<String> = COUNTER_FIELDS.iter().map(|s| s.to_string()).collect();
    match wmi::query_with(svc, &wql, &names) {
        Ok(mut rows) => rows.pop(),
        Err(e) => {
            tracing::debug!("diagnostics: storage reliability counters not readable: {e}");
            *denied = true;
            None
        }
    }
}

fn disk(d: &Row, counter: Option<&Row>) -> DiskHealth {
    let id = d.string("DeviceId");
    let mut model = d.string("FriendlyName");
    if model.is_empty() {
        model = d.string("Model");
    }
    let bus = bus(d.u64("BusType").unwrap_or(0), &model);
    let media = match d.u64("MediaType") {
        Some(3) => "hdd",
        Some(4 | 5) => "ssd",
        _ if bus == "nvme" => "ssd",
        _ => "",
    };
    let mut out = DiskHealth {
        name: if id.is_empty() { String::new() } else { format!(r"\\.\PhysicalDrive{id}") },
        model: model.trim().to_string(),
        bus: bus.to_string(),
        media: media.to_string(),
        state: state(d.u64("HealthStatus"), bus).to_string(),
        size: d.u64("Size").unwrap_or(0),
        ..Default::default()
    };
    if let Some(c) = counter {
        out.temperature_c = c.u64("Temperature").filter(|t| *t > 0 && *t < 200).unwrap_or(0) as i32;
        out.wear_percent = c.u64("Wear").unwrap_or(0).min(255) as u32;
        out.power_on_hours = c.u64("PowerOnHours").unwrap_or(0);
        out.media_errors = c
            .u64("ReadErrorsUncorrected")
            .unwrap_or(0)
            .saturating_add(c.u64("WriteErrorsUncorrected").unwrap_or(0));
    }
    super::refine(&mut out);
    out
}

/// `MSFT_PhysicalDisk.BusType` (STORAGE_BUS_TYPE).
fn bus(code: u64, model: &str) -> &'static str {
    let b = match code {
        17 => "nvme",
        3 | 11 => "sata",
        7 => "usb",
        12 | 13 => "sd",
        1 => "scsi",
        10 => "sas",
        8 => "raid",
        9 => "iscsi",
        14 | 15 => "virtual",
        _ => "",
    };
    if b != "usb" && super::is_virtual(model, "") { "virtual" } else { b }
}

/// `HealthStatus`: 0 healthy, 1 warning, 2 unhealthy, 5 unknown. USB and
/// virtual disks report "healthy" without knowing: unknown.
fn state(health: Option<u64>, bus: &str) -> &'static str {
    if bus == "usb" || bus == "virtual" {
        return UNKNOWN;
    }
    match health {
        Some(0) => OK,
        Some(1) => WARNING,
        Some(2) => FAILING,
        _ => UNKNOWN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buses_and_states() {
        assert_eq!(bus(17, "Samsung SSD 980"), "nvme");
        assert_eq!(bus(11, "WDC WD10EZEX"), "sata");
        assert_eq!(bus(1, "Msft Virtual Disk"), "virtual");
        assert_eq!(bus(11, "QEMU HARDDISK"), "virtual");
        assert_eq!(bus(7, "Virtual USB stick"), "usb");
        assert_eq!(state(Some(0), "nvme"), OK);
        assert_eq!(state(Some(1), "sata"), WARNING);
        assert_eq!(state(Some(2), "sata"), FAILING);
        assert_eq!(state(Some(5), "sata"), UNKNOWN);
        assert_eq!(state(None, "sata"), UNKNOWN);
        assert_eq!(state(Some(0), "usb"), UNKNOWN);
        assert_eq!(state(Some(0), "virtual"), UNKNOWN);
    }

    /// The real disks of this computer: never fails for lack of data (as a
    /// user the counters are denied), only for nonsense.
    #[test]
    fn real_disks() {
        let disks = crate::disks();
        for d in &disks {
            assert!([OK, WARNING, FAILING, UNKNOWN].contains(&d.state.as_str()), "{:?}", d.state);
            assert!(d.name.starts_with(r"\\.\PhysicalDrive") || d.name.is_empty());
            assert!(d.temperature_c >= 0 && d.temperature_c < 200);
            assert!(d.wear_percent <= 255);
        }
    }
}
