// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bluetooth batteries from UPower and BlueZ over the system D-Bus (castwright#611).
//!
//! UPower's devices carry the level and whether it's charging; BlueZ's `org.bluez.Battery1`
//! carries only the level, but covers devices UPower skips. Both are read and UPower wins for
//! a device both know. A PipeWire node is matched to its device by the Bluetooth address in its
//! name ([`crate::mic_watch::bluetooth_address`]).
//!
//! The parsing here works on plain [`Prop`] maps, so it's tested with fixtures and no bus.

use std::collections::HashMap;

use crate::mic_watch::{Reading, Readings, bluetooth_address, normal_address};

/// A D-Bus property value, the kinds these read.
#[derive(Debug, Clone, PartialEq)]
pub enum Prop {
    Str(String),
    U8(u8),
    U32(u32),
    F64(f64),
    Bool(bool),
}

/// A D-Bus interface's properties, by name.
pub type Props = HashMap<String, Prop>;

/// BlueZ's managed objects: object path → interface → properties.
pub type Objects = HashMap<String, HashMap<String, Props>>;

/// Batteries by Bluetooth address from BlueZ's objects: every device with `org.bluez.Battery1`.
pub fn from_bluez(objects: &Objects) -> HashMap<String, Reading> {
    objects
        .iter()
        .filter_map(|(path, ifaces)| {
            let Some(Prop::U8(percent)) = ifaces.get("org.bluez.Battery1")?.get("Percentage")
            else {
                return None;
            };
            let address = match ifaces
                .get("org.bluez.Device1")
                .and_then(|d| d.get("Address"))
            {
                Some(Prop::Str(a)) => normal_address(a),
                _ => None,
            }
            .or_else(|| path_address(path))?;
            Some((
                address,
                Reading {
                    percent: (*percent).min(100),
                    charging: None,
                    source: "bluez",
                },
            ))
        })
        .collect()
}

/// `/org/bluez/hci0/dev_70_BF_92_01_02_0A` → `70:BF:92:01:02:0A`.
fn path_address(path: &str) -> Option<String> {
    let dev = path.rsplit('/').find_map(|p| p.strip_prefix("dev_"))?;
    normal_address(dev)
}

/// Batteries by Bluetooth address from UPower's devices (each one's
/// `org.freedesktop.UPower.Device` properties). Devices that aren't Bluetooth, or aren't
/// present, are left out.
pub fn from_upower(devices: &[Props]) -> HashMap<String, Reading> {
    devices
        .iter()
        .filter_map(|d| {
            if d.get("IsPresent") == Some(&Prop::Bool(false)) {
                return None;
            }
            let address = match d.get("Serial") {
                Some(Prop::Str(s)) => normal_address(s),
                _ => None,
            }
            .or_else(|| match d.get("NativePath") {
                Some(Prop::Str(p)) => path_address(p),
                _ => None,
            })?;
            let Some(Prop::F64(p)) = d.get("Percentage") else {
                return None;
            };
            // UPower's State: 1 charging, 2 discharging, 3 empty, 4 fully charged,
            // 5 pending charge, 6 pending discharge; 0 unknown.
            let charging = match d.get("State") {
                Some(Prop::U32(1 | 4 | 5)) => Some(true),
                Some(Prop::U32(2 | 3 | 6)) => Some(false),
                _ => None,
            };
            Some((
                address,
                Reading {
                    percent: p.round().clamp(0.0, 100.0) as u8,
                    charging,
                    source: "upower",
                },
            ))
        })
        .collect()
}

/// Each node's reading, from batteries by address: UPower's where it has the device, else
/// BlueZ's.
pub fn for_nodes(
    nodes: &[String],
    upower: &HashMap<String, Reading>,
    bluez: &HashMap<String, Reading>,
) -> Readings {
    nodes
        .iter()
        .filter_map(|n| {
            let a = bluetooth_address(n)?;
            let r = upower.get(&a).or_else(|| bluez.get(&a))?;
            Some((n.clone(), r.clone()))
        })
        .collect()
}

#[cfg(target_os = "linux")]
pub use bus::UpowerBluez;

#[cfg(target_os = "linux")]
mod bus {
    use std::collections::HashMap;
    use std::future::Future;
    use std::pin::Pin;
    use std::time::Duration;

    use zbus::{OwnedObjectPath, OwnedVariant, Variant};

    use super::{Objects, Prop, Props, for_nodes, from_bluez, from_upower};
    use crate::mic_watch::{BatteryProvider, Readings, bluetooth_address};

    /// How long one read may take, both services together.
    const TIMEOUT: Duration = Duration::from_secs(5);

    /// UPower and BlueZ on the system bus.
    pub struct UpowerBluez;

    impl BatteryProvider for UpowerBluez {
        fn read<'a>(
            &'a self,
            nodes: &'a [String],
        ) -> Pin<Box<dyn Future<Output = Readings> + Send + 'a>> {
            Box::pin(async move {
                // Nothing Bluetooth: don't touch the bus at all.
                if !nodes.iter().any(|n| bluetooth_address(n).is_some()) {
                    return Readings::new();
                }
                match tokio::time::timeout(TIMEOUT, read(nodes)).await {
                    Ok(Ok(r)) => r,
                    Ok(Err(e)) => {
                        tracing::debug!("mic batteries: no system bus: {e}");
                        Readings::new()
                    }
                    Err(_) => {
                        tracing::debug!("mic batteries: UPower/BlueZ took too long");
                        Readings::new()
                    }
                }
            })
        }
    }

    async fn read(nodes: &[String]) -> zbus::Result<Readings> {
        let conn = zbus::Connection::system().await?;
        // Either service can be missing: that one just reports nothing.
        let bluez = match bluez(&conn).await {
            Ok(o) => from_bluez(&o),
            Err(e) => {
                tracing::debug!("mic batteries: BlueZ: {e}");
                HashMap::new()
            }
        };
        let upower = match upower(&conn).await {
            Ok(d) => from_upower(&d),
            Err(e) => {
                tracing::debug!("mic batteries: UPower: {e}");
                HashMap::new()
            }
        };
        Ok(for_nodes(nodes, &upower, &bluez))
    }

    async fn bluez(conn: &zbus::Connection) -> zbus::Result<Objects> {
        let reply = conn
            .call_method(
                Some("org.bluez"),
                "/",
                Some("org.freedesktop.DBus.ObjectManager"),
                "GetManagedObjects",
                &(),
            )
            .await?;
        let raw: HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedVariant>>> =
            reply.body().deserialize()?;
        Ok(raw
            .into_iter()
            .map(|(path, ifaces)| {
                let ifaces = ifaces
                    .into_iter()
                    .map(|(name, props)| (name, props_of(props)))
                    .collect();
                (path.as_str().to_string(), ifaces)
            })
            .collect())
    }

    async fn upower(conn: &zbus::Connection) -> zbus::Result<Vec<Props>> {
        let reply = conn
            .call_method(
                Some("org.freedesktop.UPower"),
                "/org/freedesktop/UPower",
                Some("org.freedesktop.UPower"),
                "EnumerateDevices",
                &(),
            )
            .await?;
        let paths: Vec<OwnedObjectPath> = reply.body().deserialize()?;
        let mut out = Vec::new();
        for p in paths {
            let reply = conn
                .call_method(
                    Some("org.freedesktop.UPower"),
                    p.as_str(),
                    Some("org.freedesktop.DBus.Properties"),
                    "GetAll",
                    &("org.freedesktop.UPower.Device",),
                )
                .await;
            let Ok(reply) = reply else { continue };
            let Ok(props) = reply.body().deserialize::<HashMap<String, OwnedVariant>>() else {
                continue;
            };
            out.push(props_of(props));
        }
        Ok(out)
    }

    fn props_of(props: HashMap<String, OwnedVariant>) -> Props {
        props
            .into_iter()
            .filter_map(|(k, v)| {
                let p = match &*v {
                    Variant::Str(s) => Prop::Str(s.to_string()),
                    Variant::U8(n) => Prop::U8(*n),
                    Variant::U32(n) => Prop::U32(*n),
                    Variant::F64(n) => Prop::F64(*n),
                    Variant::Bool(b) => Prop::Bool(*b),
                    _ => return None,
                };
                Some((k, p))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props(p: &[(&str, Prop)]) -> Props {
        p.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
    }

    /// What `GetManagedObjects` on a bench with a Bluetooth mic, a phone and no-battery
    /// speaker looks like, trimmed to the parts read.
    fn bluez_fixture() -> Objects {
        let mut o = Objects::new();
        o.insert(
            "/org/bluez/hci0".into(),
            HashMap::from([(
                "org.bluez.Adapter1".into(),
                props(&[("Address", Prop::Str("00:1A:7D:DA:71:13".into()))]),
            )]),
        );
        o.insert(
            "/org/bluez/hci0/dev_70_BF_92_01_02_0A".into(),
            HashMap::from([
                (
                    "org.bluez.Device1".into(),
                    props(&[
                        ("Address", Prop::Str("70:BF:92:01:02:0A".into())),
                        ("Name", Prop::Str("Lav Mic".into())),
                    ]),
                ),
                (
                    "org.bluez.Battery1".into(),
                    props(&[("Percentage", Prop::U8(42))]),
                ),
            ]),
        );
        // No Device1 in the reply (a partial one): the path still names it.
        o.insert(
            "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01".into(),
            HashMap::from([(
                "org.bluez.Battery1".into(),
                props(&[("Percentage", Prop::U8(9))]),
            )]),
        );
        o.insert(
            "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_02".into(),
            HashMap::from([(
                "org.bluez.Device1".into(),
                props(&[("Address", Prop::Str("AA:BB:CC:DD:EE:02".into()))]),
            )]),
        );
        o
    }

    fn upower_fixture() -> Vec<Props> {
        vec![
            // The laptop's own battery: not Bluetooth.
            props(&[
                ("NativePath", Prop::Str("BAT0".into())),
                ("Percentage", Prop::F64(88.0)),
                ("State", Prop::U32(2)),
                ("IsPresent", Prop::Bool(true)),
            ]),
            props(&[
                (
                    "NativePath",
                    Prop::Str("/org/bluez/hci0/dev_70_BF_92_01_02_0A".into()),
                ),
                ("Serial", Prop::Str("70:bf:92:01:02:0a".into())),
                ("Percentage", Prop::F64(41.6)),
                ("State", Prop::U32(1)),
            ]),
            // Older UPower: no serial, only the native path.
            props(&[
                (
                    "NativePath",
                    Prop::Str("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_03".into()),
                ),
                ("Percentage", Prop::F64(14.0)),
                ("State", Prop::U32(0)),
            ]),
            props(&[
                ("Serial", Prop::Str("AA:BB:CC:DD:EE:04".into())),
                ("Percentage", Prop::F64(50.0)),
                ("IsPresent", Prop::Bool(false)),
            ]),
        ]
    }

    #[test]
    fn bluez_batteries_by_address() {
        let b = from_bluez(&bluez_fixture());
        assert_eq!(b.len(), 2, "{b:?}");
        assert_eq!(
            b["70:BF:92:01:02:0A"],
            Reading {
                percent: 42,
                charging: None,
                source: "bluez"
            }
        );
        assert_eq!(b["AA:BB:CC:DD:EE:01"].percent, 9);
    }

    #[test]
    fn upower_batteries_by_address_with_charging() {
        let u = from_upower(&upower_fixture());
        assert_eq!(u.len(), 2, "{u:?}");
        assert_eq!(
            u["70:BF:92:01:02:0A"],
            Reading {
                percent: 42,
                charging: Some(true),
                source: "upower"
            }
        );
        assert_eq!(
            u["AA:BB:CC:DD:EE:03"],
            Reading {
                percent: 14,
                charging: None,
                source: "upower"
            }
        );
    }

    #[test]
    fn nodes_get_upowers_reading_else_bluezs() {
        let (u, b) = (from_upower(&upower_fixture()), from_bluez(&bluez_fixture()));
        let nodes = [
            "bluez_input.70_BF_92_01_02_0A.0".to_string(),
            "bluez_input.AA_BB_CC_DD_EE_01.0".to_string(),
            "bluez_input.AA_BB_CC_DD_EE_02.0".to_string(),
            "alsa_input.usb-Shure_MV7".to_string(),
        ];
        let r = for_nodes(&nodes, &u, &b);
        assert_eq!(r.len(), 2, "{r:?}");
        assert_eq!(r[&nodes[0]].source, "upower");
        assert_eq!(r[&nodes[0]].charging, Some(true));
        assert_eq!(r[&nodes[1]].source, "bluez");
        assert_eq!(r[&nodes[1]].percent, 9);
    }
}
