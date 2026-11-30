//! Linux: udisks2 over the D-Bus system bus, as the user (its properties are
//! readable without rights). Never `SmartUpdate` nor self-tests: udisks reads
//! SMART on its own every few minutes.

use std::collections::HashMap;
use std::time::Duration;

use nuvira_proto::v1::DiskHealth;
use zbus::fdo::ObjectManagerProxy;
use zbus::zvariant::{OwnedValue, Value};
use zbus::{Connection, Proxy};

use super::linux_map::{self, Drive, Smart};

const UDISKS: &str = "org.freedesktop.UDisks2";
const DRIVE: &str = "org.freedesktop.UDisks2.Drive";
const ATA: &str = "org.freedesktop.UDisks2.Drive.Ata";
const NVME: &str = "org.freedesktop.UDisks2.NVMe.Controller";
const BLOCK: &str = "org.freedesktop.UDisks2.Block";
const PARTITION: &str = "org.freedesktop.UDisks2.Partition";

type Props = HashMap<String, OwnedValue>;

pub(super) fn read() -> Result<Vec<DiskHealth>, String> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
    rt.block_on(async {
        match tokio::time::timeout(Duration::from_secs(20), read_async()).await {
            Ok(r) => r,
            Err(_) => Err("udisks2 did not answer in time".into()),
        }
    })
}

async fn read_async() -> Result<Vec<DiskHealth>, String> {
    let conn = Connection::system().await.map_err(|e| format!("D-Bus system bus: {e}"))?;
    let om = ObjectManagerProxy::builder(&conn)
        .destination(UDISKS)
        .and_then(|b| b.path("/org/freedesktop/UDisks2"))
        .map_err(|e| e.to_string())?
        .build()
        .await
        .map_err(|e| e.to_string())?;
    let objects = om.get_managed_objects().await.map_err(|e| format!("udisks2 not available: {e}"))?;

    // Drive path → its whole-disk block device.
    let mut devices: HashMap<String, String> = HashMap::new();
    for ifaces in objects.values() {
        let Some(block) = ifaces.iter().find(|(k, _)| k.as_str() == BLOCK).map(|(_, v)| v) else {
            continue;
        };
        if ifaces.keys().any(|k| k.as_str() == PARTITION) {
            continue;
        }
        let drive = path(block.get("Drive"));
        if drive.is_empty() || drive == "/" {
            continue;
        }
        let dev = bytes_str(block.get("PreferredDevice")).or_else(|| bytes_str(block.get("Device")));
        if let Some(dev) = dev {
            devices.entry(drive).or_insert(dev);
        }
    }

    let mut out = Vec::new();
    for (obj, ifaces) in &objects {
        let get = |name: &str| ifaces.iter().find(|(k, _)| k.as_str() == name).map(|(_, v)| v);
        let Some(drive) = get(DRIVE) else { continue };
        let size = num(drive.get("Size")).unwrap_or(0.0) as u64;
        let optical = boolean(drive.get("Optical"))
            || strings(drive.get("MediaCompatibility")).iter().any(|m| m.starts_with("optical"));
        // Empty card readers and optical drives are not disks.
        if size == 0 || optical {
            continue;
        }
        let smart = if let Some(a) = get(ATA) {
            ata(a)
        } else if let Some(n) = get(NVME) {
            nvme(&conn, obj.as_str(), n).await
        } else {
            Smart::None
        };
        let d = Drive {
            device: devices.get(obj.as_str()).cloned().unwrap_or_default(),
            model: string(drive.get("Model")),
            size,
            connection_bus: string(drive.get("ConnectionBus")),
            rotation: num(drive.get("RotationRate")).map_or(-2, |r| r as i32),
            smart,
        };
        out.push(linux_map::map(&d));
    }
    Ok(out)
}

fn ata(a: &Props) -> Smart {
    Smart::Ata {
        supported: boolean(a.get("SmartSupported")),
        enabled: boolean(a.get("SmartEnabled")),
        updated: num(a.get("SmartUpdated")).unwrap_or(0.0) as u64,
        failing: boolean(a.get("SmartFailing")),
        temperature_k: num(a.get("SmartTemperature")).unwrap_or(0.0),
        power_on_seconds: num(a.get("SmartPowerOnSeconds")).unwrap_or(0.0) as u64,
        bad_sectors: num(a.get("SmartNumBadSectors")).map_or(-1, |n| n as i64),
        attributes_failing: num(a.get("SmartNumAttributesFailing")).map_or(-1, |n| n as i32),
    }
}

async fn nvme(conn: &Connection, obj: &str, n: &Props) -> Smart {
    let updated = num(n.get("SmartUpdated")).unwrap_or(0.0) as u64;
    let (mut percent_used, mut media_errors) = (None, None);
    if updated > 0 {
        // The last SMART log udisks read (no new read of the drive).
        match nvme_attributes(conn, obj).await {
            Ok(attrs) => {
                percent_used = num(attrs.get("percent_used")).map(|p| p.clamp(0.0, 255.0) as u8);
                media_errors = num(attrs.get("media_errors")).map(|m| m as u64);
            }
            Err(e) => tracing::debug!("diagnostics: NVMe SMART attributes not readable: {e}"),
        }
    }
    Smart::Nvme {
        updated,
        critical_warning: strings(n.get("SmartCriticalWarning")),
        temperature_k: num(n.get("SmartTemperature")).unwrap_or(0.0) as u16,
        power_on_hours: num(n.get("SmartPowerOnHours")).unwrap_or(0.0) as u64,
        percent_used,
        media_errors,
    }
}

async fn nvme_attributes(conn: &Connection, obj: &str) -> Result<Props, String> {
    let proxy = Proxy::new(conn, UDISKS, obj, NVME).await.map_err(|e| e.to_string())?;
    let args = (HashMap::<&str, Value<'_>>::new(),);
    let call = proxy.call::<_, _, Props>("SmartGetAttributes", &args);
    match tokio::time::timeout(Duration::from_secs(5), call).await {
        Ok(r) => r.map_err(|e| e.to_string()),
        Err(_) => Err("no answer".into()),
    }
}

fn num(v: Option<&OwnedValue>) -> Option<f64> {
    Some(match &**v? {
        Value::U8(n) => f64::from(*n),
        Value::I16(n) => f64::from(*n),
        Value::U16(n) => f64::from(*n),
        Value::I32(n) => f64::from(*n),
        Value::U32(n) => f64::from(*n),
        Value::I64(n) => *n as f64,
        Value::U64(n) => *n as f64,
        Value::F64(n) => *n,
        _ => return None,
    })
}

fn boolean(v: Option<&OwnedValue>) -> bool {
    matches!(v.map(|v| &**v), Some(Value::Bool(true)))
}

fn string(v: Option<&OwnedValue>) -> String {
    match v.map(|v| &**v) {
        Some(Value::Str(s)) => s.to_string(),
        _ => String::new(),
    }
}

fn path(v: Option<&OwnedValue>) -> String {
    match v.map(|v| &**v) {
        Some(Value::ObjectPath(p)) => p.to_string(),
        _ => String::new(),
    }
}

fn strings(v: Option<&OwnedValue>) -> Vec<String> {
    match v.map(|v| &**v) {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|e| match e {
                Value::Str(s) => Some(s.to_string()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// A NUL-terminated byte string property ("ay"), such as Block.Device.
fn bytes_str(v: Option<&OwnedValue>) -> Option<String> {
    let Some(Value::Array(a)) = v.map(|v| &**v) else { return None };
    let bytes: Vec<u8> = a
        .iter()
        .filter_map(|e| match e {
            Value::U8(b) => Some(*b),
            _ => None,
        })
        .take_while(|b| *b != 0)
        .collect();
    (!bytes.is_empty()).then(|| String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    /// The real disks of this computer: never fails for lack of data.
    #[test]
    fn real_disks() {
        for d in crate::disks() {
            assert!(["ok", "warning", "failing", "unknown"].contains(&d.state.as_str()), "{:?}", d.state);
            assert!(d.name.is_empty() || d.name.starts_with("/dev/"), "{}", d.name);
            assert!(d.temperature_c >= 0 && d.temperature_c < 200);
        }
    }
}
