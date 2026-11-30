//! udisks2 drive properties → [`DiskHealth`] (pure, tested on every system).
//! Property meanings: <https://storaged.org/doc/udisks2-api/latest/>
//! (org.freedesktop.UDisks2.Drive, Drive.Ata, NVMe.Controller).

use nuvira_proto::v1::DiskHealth;

use super::{FAILING, OK, UNKNOWN, WARNING};

#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) enum Smart {
    /// Neither Drive.Ata nor NVMe.Controller: no health data.
    #[default]
    None,
    Ata {
        supported: bool,
        enabled: bool,
        /// Unix seconds of udisks' last SMART read (0: never read).
        updated: u64,
        failing: bool,
        temperature_k: f64,
        power_on_seconds: u64,
        /// -1: not known.
        bad_sectors: i64,
        /// -1: not known.
        attributes_failing: i32,
    },
    Nvme {
        updated: u64,
        critical_warning: Vec<String>,
        temperature_k: u16,
        power_on_hours: u64,
        /// From SmartGetAttributes, when readable.
        percent_used: Option<u8>,
        media_errors: Option<u64>,
    },
}

#[derive(Debug, Default, Clone)]
pub(crate) struct Drive {
    pub device: String,
    pub model: String,
    pub size: u64,
    /// Drive.ConnectionBus: "usb", "sdio", "ieee1394" or "" (internal).
    pub connection_bus: String,
    /// Drive.RotationRate: 0 not rotating, -1 rotating at an unknown rate, > 0 rpm,
    /// -2 here when udisks did not say.
    pub rotation: i32,
    pub smart: Smart,
}

fn kelvin_to_c(k: f64) -> i32 {
    if k > 200.0 && k < 500.0 { (k - 273.15).round() as i32 } else { 0 }
}

pub(crate) fn map(d: &Drive) -> DiskHealth {
    let virt = super::is_virtual(&d.model, &d.device);
    let bus = match (&d.smart, d.connection_bus.as_str()) {
        (_, "usb") => "usb",
        _ if virt => "virtual",
        (Smart::Nvme { .. }, _) => "nvme",
        (Smart::Ata { .. }, _) => "sata",
        (_, "sdio") => "sd",
        _ => "",
    };
    let media = match (&d.smart, d.rotation) {
        (Smart::Nvme { .. }, _) => "ssd",
        (_, 0) => "ssd",
        (_, -1) => "hdd",
        (_, r) if r > 0 => "hdd",
        _ => "",
    };
    let mut out = DiskHealth {
        name: d.device.clone(),
        model: d.model.trim().to_string(),
        bus: bus.into(),
        media: media.into(),
        state: UNKNOWN.into(),
        size: d.size,
        ..Default::default()
    };
    match &d.smart {
        Smart::None => {}
        Smart::Ata {
            supported,
            enabled,
            updated,
            failing,
            temperature_k,
            power_on_seconds,
            bad_sectors,
            attributes_failing,
        } => {
            if *supported && *enabled && *updated > 0 {
                out.temperature_c = kelvin_to_c(*temperature_k);
                out.power_on_hours = power_on_seconds / 3600;
                out.media_errors = (*bad_sectors).max(0) as u64;
                out.state = if *failing {
                    FAILING
                } else if *attributes_failing > 0 || *bad_sectors > 0 {
                    WARNING
                } else {
                    OK
                }
                .into();
            }
        }
        Smart::Nvme {
            updated,
            critical_warning,
            temperature_k,
            power_on_hours,
            percent_used,
            media_errors,
        } => {
            if *updated > 0 {
                out.temperature_c = kelvin_to_c(f64::from(*temperature_k));
                out.power_on_hours = *power_on_hours;
                out.wear_percent = percent_used.map_or(0, u32::from);
                out.media_errors = media_errors.unwrap_or(0);
                out.state = if critical_warning.is_empty() { OK } else { FAILING }.into();
            }
        }
    }
    // USB bridges and virtual disks: whatever they report is not the disk's own.
    if bus == "usb" || bus == "virtual" {
        out.state = UNKNOWN.into();
    }
    super::refine(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ata() -> Smart {
        Smart::Ata {
            supported: true,
            enabled: true,
            updated: 1_764_500_000,
            failing: false,
            temperature_k: 308.15,
            power_on_seconds: 3600 * 12_345,
            bad_sectors: 0,
            attributes_failing: 0,
        }
    }

    fn sata(smart: Smart) -> Drive {
        Drive {
            device: "/dev/sda".into(),
            model: "Samsung SSD 870 EVO 500GB".into(),
            size: 500_107_862_016,
            rotation: 0,
            smart,
            ..Default::default()
        }
    }

    #[test]
    fn sata_ok() {
        let d = map(&sata(ata()));
        assert_eq!((d.bus.as_str(), d.media.as_str(), d.state.as_str()), ("sata", "ssd", OK));
        assert_eq!((d.temperature_c, d.power_on_hours, d.media_errors), (35, 12_345, 0));
        assert_eq!(d.size, 500_107_862_016);
    }

    #[test]
    fn sata_failing_and_warnings() {
        let Smart::Ata { supported, enabled, updated, temperature_k, power_on_seconds, .. } = ata() else {
            unreachable!()
        };
        let with = |failing, bad_sectors, attributes_failing| {
            map(&sata(Smart::Ata {
                supported,
                enabled,
                updated,
                failing,
                temperature_k,
                power_on_seconds,
                bad_sectors,
                attributes_failing,
            }))
        };
        assert_eq!(with(true, 0, 0).state, FAILING);
        let bad = with(false, 8, 0);
        assert_eq!((bad.state.as_str(), bad.media_errors), (WARNING, 8));
        assert_eq!(with(false, 0, 2).state, WARNING);
        // Not known (-1): no alarm.
        assert_eq!(with(false, -1, -1).state, OK);
    }

    #[test]
    fn sata_never_read_or_disabled_is_unknown() {
        let Smart::Ata { temperature_k, power_on_seconds, .. } = ata() else { unreachable!() };
        let base = |supported, enabled, updated| Smart::Ata {
            supported,
            enabled,
            updated,
            failing: true,
            temperature_k,
            power_on_seconds,
            bad_sectors: 0,
            attributes_failing: 0,
        };
        assert_eq!(map(&sata(base(true, true, 0))).state, UNKNOWN);
        assert_eq!(map(&sata(base(false, false, 5))).state, UNKNOWN);
        assert_eq!(map(&sata(base(true, false, 5))).state, UNKNOWN);
    }

    #[test]
    fn nvme() {
        let drive = |warn: Vec<&str>, used: Option<u8>, errors: Option<u64>| Drive {
            device: "/dev/nvme0n1".into(),
            model: "WD Blue SN570 1TB".into(),
            size: 1_000_204_886_016,
            rotation: -2,
            smart: Smart::Nvme {
                updated: 1_764_500_000,
                critical_warning: warn.into_iter().map(String::from).collect(),
                temperature_k: 318,
                power_on_hours: 4321,
                percent_used: used,
                media_errors: errors,
            },
            ..Default::default()
        };
        let ok = map(&drive(vec![], Some(3), Some(0)));
        assert_eq!((ok.bus.as_str(), ok.media.as_str(), ok.state.as_str()), ("nvme", "ssd", OK));
        assert_eq!((ok.temperature_c, ok.power_on_hours, ok.wear_percent), (45, 4321, 3));
        assert_eq!(map(&drive(vec!["spare"], Some(3), Some(0))).state, FAILING);
        assert_eq!(map(&drive(vec![], Some(95), None)).state, WARNING);
        assert_eq!(map(&drive(vec![], None, Some(2))).state, WARNING);
        // Attributes not readable: state from the properties alone.
        let plain = map(&drive(vec![], None, None));
        assert_eq!((plain.state.as_str(), plain.wear_percent), (OK, 0));
    }

    #[test]
    fn usb_virtual_and_unknown() {
        let mut usb = sata(ata());
        usb.connection_bus = "usb".into();
        let d = map(&usb);
        assert_eq!((d.bus.as_str(), d.state.as_str()), ("usb", UNKNOWN));

        let qemu = Drive {
            device: "/dev/sda".into(),
            model: "QEMU HARDDISK".into(),
            rotation: 1,
            smart: ata(),
            ..Default::default()
        };
        let d = map(&qemu);
        assert_eq!((d.bus.as_str(), d.state.as_str(), d.media.as_str()), ("virtual", UNKNOWN, "hdd"));

        let virtio = Drive { device: "/dev/vda".into(), rotation: -2, ..Default::default() };
        let d = map(&virtio);
        assert_eq!((d.bus.as_str(), d.state.as_str(), d.media.as_str()), ("virtual", UNKNOWN, ""));

        let plain =
            Drive { device: "/dev/sdb".into(), model: "Disk".into(), rotation: 7200, ..Default::default() };
        let d = map(&plain);
        assert_eq!((d.bus.as_str(), d.state.as_str(), d.media.as_str()), ("", UNKNOWN, "hdd"));
    }
}
