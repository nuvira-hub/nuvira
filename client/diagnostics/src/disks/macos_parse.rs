//! `diskutil list -plist physical` and `diskutil info -plist diskN` output →
//! [`DiskHealth`] (pure, tested on every system with sample property lists).

use nuvira_proto::v1::DiskHealth;
use plist::Value;

use super::{FAILING, OK, UNKNOWN};

/// The whole physical disks ("disk0", ...).
pub(crate) fn whole_disks(list: &[u8]) -> Result<Vec<String>, String> {
    let v = Value::from_reader(std::io::Cursor::new(list)).map_err(|e| e.to_string())?;
    let disks = v
        .as_dictionary()
        .and_then(|d| d.get("WholeDisks"))
        .and_then(Value::as_array)
        .ok_or("no WholeDisks")?;
    Ok(disks.iter().filter_map(Value::as_string).map(String::from).collect())
}

pub(crate) fn disk(name: &str, info: &[u8]) -> Result<DiskHealth, String> {
    let v = Value::from_reader(std::io::Cursor::new(info)).map_err(|e| e.to_string())?;
    let d = v.as_dictionary().ok_or("not a dictionary")?;
    let text = |k: &str| d.get(k).and_then(Value::as_string).unwrap_or("").to_string();
    let int = |k: &str| d.get(k).and_then(Value::as_unsigned_integer);
    let model = {
        let m = text("MediaName");
        if m.is_empty() { text("IORegistryEntryName") } else { m }
    };
    let protocol = text("BusProtocol");
    let bus = match protocol.as_str() {
        "PCI-Express" | "PCI" | "Apple Fabric" | "NVMe" => "nvme",
        "SATA" => "sata",
        "USB" => "usb",
        "Disk Image" | "Virtual Interface" => "virtual",
        "Secure Digital" => "sd",
        "Thunderbolt" => "thunderbolt",
        _ if super::is_virtual(&model, "") => "virtual",
        _ => "",
    };
    let media = match d.get("SolidState").and_then(Value::as_boolean) {
        Some(true) => "ssd",
        Some(false) => "hdd",
        None => "",
    };
    let state = match text("SMARTStatus").as_str() {
        _ if bus == "usb" || bus == "virtual" => UNKNOWN,
        "Verified" => OK,
        "Failing" => FAILING,
        _ => UNKNOWN,
    };
    Ok(DiskHealth {
        name: format!("/dev/{name}"),
        model: model.trim().to_string(),
        bus: bus.into(),
        media: media.into(),
        state: state.into(),
        size: int("TotalSize").or_else(|| int("Size")).unwrap_or(0),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>AllDisks</key><array><string>disk0</string><string>disk0s1</string><string>disk4</string></array>
  <key>WholeDisks</key><array><string>disk0</string><string>disk4</string></array>
</dict></plist>"#;

    const INTERNAL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>BusProtocol</key><string>Apple Fabric</string>
  <key>DeviceIdentifier</key><string>disk0</string>
  <key>Internal</key><true/>
  <key>MediaName</key><string>APPLE SSD AP0256Q</string>
  <key>SMARTStatus</key><string>Verified</string>
  <key>SolidState</key><true/>
  <key>TotalSize</key><integer>251000193024</integer>
</dict></plist>"#;

    const USB: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>BusProtocol</key><string>USB</string>
  <key>MediaName</key><string>Extreme 55AE</string>
  <key>SMARTStatus</key><string>Not Supported</string>
  <key>SolidState</key><false/>
  <key>Size</key><integer>1000204886016</integer>
</dict></plist>"#;

    const FAILING_SATA: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>BusProtocol</key><string>SATA</string>
  <key>MediaName</key><string>ST1000DM003</string>
  <key>SMARTStatus</key><string>Failing</string>
  <key>SolidState</key><false/>
  <key>TotalSize</key><integer>1000204886016</integer>
</dict></plist>"#;

    #[test]
    fn list() {
        assert_eq!(whole_disks(LIST.as_bytes()).unwrap(), vec!["disk0", "disk4"]);
        assert!(whole_disks(b"garbage").is_err());
    }

    #[test]
    fn infos() {
        let d = disk("disk0", INTERNAL.as_bytes()).unwrap();
        assert_eq!(d.name, "/dev/disk0");
        assert_eq!(
            (d.model.as_str(), d.bus.as_str(), d.media.as_str(), d.state.as_str()),
            ("APPLE SSD AP0256Q", "nvme", "ssd", OK)
        );
        assert_eq!(d.size, 251_000_193_024);

        let u = disk("disk4", USB.as_bytes()).unwrap();
        assert_eq!(
            (u.bus.as_str(), u.media.as_str(), u.state.as_str(), u.size),
            ("usb", "hdd", UNKNOWN, 1_000_204_886_016)
        );

        let f = disk("disk1", FAILING_SATA.as_bytes()).unwrap();
        assert_eq!((f.bus.as_str(), f.state.as_str()), ("sata", FAILING));
    }
}
