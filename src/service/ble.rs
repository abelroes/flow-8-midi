use btleplug::api::{
    Central, Characteristic, Manager as _, Peripheral as _, ScanFilter, WriteType,
};
use btleplug::platform::{Adapter, Manager, Peripheral};
use std::sync::mpsc;
use std::time::Duration;
use uuid::Uuid;

use super::ble_protocol as proto;
use crate::{log, log_debug, log_error, log_warn};

const SERVICE_UUID: &str = "14839ad4-8d7e-415c-9a42-167340cf2339";
const CHARACTERISTIC_UUID: &str = "0034594a-a8e7-4b1a-a6b1-cd5243059a57";
const FLOW8_NAME_KEYWORD: &str = "FLOW";
const SCAN_TIMEOUT: Duration = Duration::from_secs(12);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// 16-byte client ID sent in the handshake (0x39). The mixer remembers it as a paired
/// app when it is in "App" pairing mode.
const CLIENT_ID: [u8; 16] = [
    0xFD, 0x06, 0x2B, 0x06, 0x39, 0xF1, 0x7F, 0xE7, 0xB7, 0x27, 0x8B, 0x8F, 0x35, 0x5A, 0x49,
    0x5C,
];

/// Raw notification packets from the FLOW 8, in arrival order.
pub type PacketSender = mpsc::Sender<Vec<u8>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BleStatus {
    Unavailable,
    Scanning,
    Connecting,
    Authenticating,
    Connected,
    Disconnected,
    Error,
}

impl std::fmt::Display for BleStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BleStatus::Unavailable => write!(f, "BT Unavailable"),
            BleStatus::Scanning => write!(f, "BT Scanning..."),
            BleStatus::Connecting => write!(f, "BT Connecting..."),
            BleStatus::Authenticating => write!(f, "BT Authenticating..."),
            BleStatus::Connected => write!(f, "BT Connected"),
            BleStatus::Disconnected => write!(f, "BT Disconnected"),
            BleStatus::Error => write!(f, "BT Error"),
        }
    }
}

enum Transport {
    Btleplug {
        peripheral: Peripheral,
        characteristic: Characteristic,
    },
    #[cfg(windows)]
    Win32(super::ble_win32::Win32Link),
}

pub struct BleConnection {
    transport: Transport,
}

impl BleConnection {
    pub fn write(&self, data: &[u8]) -> Result<(), String> {
        match &self.transport {
            Transport::Btleplug {
                peripheral,
                characteristic,
            } => {
                let rt = tokio::runtime::Runtime::new()
                    .map_err(|e| format!("Tokio runtime error: {}", e))?;
                rt.block_on(peripheral.write(characteristic, data, WriteType::WithResponse))
                    .map_err(|e| e.to_string())
            }
            #[cfg(windows)]
            Transport::Win32(link) => link.write(data),
        }
    }

    /// Whether notifications are known to reach us (live updates, meters, BLE state).
    /// btleplug on Windows drops them; on other platforms it is decided at runtime.
    pub fn is_live_transport(&self) -> bool {
        match &self.transport {
            Transport::Btleplug { .. } => false,
            #[cfg(windows)]
            Transport::Win32(_) => true,
        }
    }

    pub fn transport_name(&self) -> &'static str {
        match &self.transport {
            Transport::Btleplug { .. } => "btleplug",
            #[cfg(windows)]
            Transport::Win32(_) => "Win32 GATT",
        }
    }
}

fn service_uuid() -> Uuid {
    Uuid::parse_str(SERVICE_UUID).unwrap()
}

fn characteristic_uuid() -> Uuid {
    Uuid::parse_str(CHARACTERISTIC_UUID).unwrap()
}

pub fn is_ble_available() -> bool {
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(_) => return false,
    };

    rt.block_on(async {
        let manager = match Manager::new().await {
            Ok(m) => m,
            Err(_) => return false,
        };
        let adapters = match manager.adapters().await {
            Ok(a) => a,
            Err(_) => return false,
        };
        !adapters.is_empty()
    })
}

async fn get_adapter() -> Result<Adapter, String> {
    let manager = Manager::new()
        .await
        .map_err(|e| format!("BLE manager error: {}", e))?;

    let adapters = manager
        .adapters()
        .await
        .map_err(|e| format!("BLE adapter list error: {}", e))?;

    adapters
        .into_iter()
        .next()
        .ok_or_else(|| "No BLE adapter found".to_string())
}

async fn scan_for_flow8(adapter: &Adapter) -> Result<Peripheral, String> {
    log!("[BLE] Scanning for FLOW 8 ({}s timeout)...", SCAN_TIMEOUT.as_secs());

    adapter
        .start_scan(ScanFilter::default())
        .await
        .map_err(|e| format!("Scan start error: {}", e))?;

    tokio::time::sleep(SCAN_TIMEOUT).await;

    adapter.stop_scan().await.ok();

    let peripherals = adapter
        .peripherals()
        .await
        .map_err(|e| format!("Peripheral list error: {}", e))?;

    log_debug!("[BLE] Found {} device(s) during scan", peripherals.len());

    let mut name_match: Option<Peripheral> = None;
    let target_svc = service_uuid();

    for p in peripherals {
        if let Ok(Some(props)) = p.properties().await {
            let label = props
                .local_name
                .as_deref()
                .unwrap_or("(unnamed)");
            let addr = format!("{:?}", props.address);

            log_debug!("[BLE]   device: \"{}\" addr={}", label, addr);

            if name_match.is_none() {
                if let Some(ref name) = props.local_name {
                    if name.to_uppercase().contains(FLOW8_NAME_KEYWORD) {
                        log!("[BLE] Matched by name: \"{}\"", name);
                        name_match = Some(p.clone());
                        continue;
                    }
                }

                if props.services.contains(&target_svc) {
                    log!("[BLE] Matched by Service UUID: \"{}\" addr={}", label, addr);
                    name_match = Some(p.clone());
                }
            }
        }
    }

    name_match.ok_or_else(|| "FLOW 8 LE not found during scan".to_string())
}

/// Scan for the FLOW 8 and return its Bluetooth address as raw bytes (MSB first).
/// Used by the `ble_pair` dev tool.
#[allow(dead_code)]
pub fn find_flow8_address() -> Result<[u8; 6], String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| format!("Tokio runtime error: {}", e))?;
    rt.block_on(async {
        let adapter = get_adapter().await?;
        let p = scan_for_flow8(&adapter).await?;
        let props = p
            .properties()
            .await
            .map_err(|e| format!("Properties error: {}", e))?
            .ok_or("No properties")?;
        Ok(props.address.into_inner())
    })
}

async fn connect_peripheral(peripheral: &Peripheral) -> Result<(), String> {
    log!("[BLE] Connecting ({}s timeout)...", CONNECT_TIMEOUT.as_secs());

    tokio::time::timeout(CONNECT_TIMEOUT, peripheral.connect())
        .await
        .map_err(|_| "Connection timed out".to_string())?
        .map_err(|e| format!("Connection failed: {}", e))?;

    log!("[BLE] Connected. Discovering services...");
    peripheral
        .discover_services()
        .await
        .map_err(|e| format!("Service discovery failed: {}", e))?;

    Ok(())
}

const MAX_CONNECT_RETRIES: u32 = 2;

/// Write with response; if Windows cancels it (e.g. HRESULT 0x800704C7) and the
/// characteristic supports it, retry as write-without-response.
async fn write_with_fallback(
    peripheral: &Peripheral,
    characteristic: &Characteristic,
    data: &[u8],
) -> Result<(), String> {
    use btleplug::api::CharPropFlags;

    match peripheral
        .write(characteristic, data, WriteType::WithResponse)
        .await
    {
        Ok(()) => Ok(()),
        Err(e) => {
            if !characteristic
                .properties
                .contains(CharPropFlags::WRITE_WITHOUT_RESPONSE)
            {
                return Err(e.to_string());
            }
            log_warn!(
                "[BLE] Write with response failed ({}), retrying without response",
                e
            );
            peripheral
                .write(characteristic, data, WriteType::WithoutResponse)
                .await
                .map_err(|e2| format!("{} / without response: {}", e, e2))
        }
    }
}

async fn connect_and_auth(
    peripheral: &Peripheral,
    status_tx: &mpsc::Sender<BleStatus>,
) -> Result<Characteristic, String> {
    let mut last_err = String::new();
    let handshake = proto::handshake(&CLIENT_ID);

    for attempt in 0..=MAX_CONNECT_RETRIES {
        if attempt > 0 {
            log_warn!("[BLE] Retry {}/{}...", attempt, MAX_CONNECT_RETRIES);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        let _ = status_tx.send(BleStatus::Connecting);

        match connect_peripheral(peripheral).await {
            Ok(_) => {}
            Err(e) => {
                log_warn!("[BLE] Connect attempt failed: {}", e);
                peripheral.disconnect().await.ok();
                last_err = e;
                continue;
            }
        }

        let target_uuid = characteristic_uuid();
        let characteristic = match peripheral
            .characteristics()
            .into_iter()
            .find(|c| c.uuid == target_uuid)
        {
            Some(c) => c,
            None => {
                last_err = "FLOW 8 BLE characteristic not found".to_string();
                log_warn!("[BLE] {}", last_err);
                peripheral.disconnect().await.ok();
                continue;
            }
        };

        log!("[BLE] Characteristic found (props: {:?}).", characteristic.properties);
        let _ = status_tx.send(BleStatus::Authenticating);

        // Give the link a moment to settle (encryption / MTU exchange) before first write.
        tokio::time::sleep(Duration::from_millis(500)).await;

        // The FLOW 8 characteristic has no CCCD: the subscribe call registers the
        // value-changed handler but its CCCD write fails. Platforms that deliver
        // CCCD-less notifications still pass them on.
        match peripheral.subscribe(&characteristic).await {
            Ok(_) => log!("[BLE] Subscribed to notifications"),
            Err(e) => log!("[BLE] CCCD write refused ({}); listening anyway", e),
        }

        log!("[BLE] Sending handshake...");
        if let Err(e) = write_with_fallback(peripheral, &characteristic, &handshake).await {
            log_warn!("[BLE] Handshake write failed: {}", e);
            peripheral.disconnect().await.ok();
            last_err = format!("Handshake write failed: {}", e);
            continue;
        }

        tokio::time::sleep(Duration::from_millis(300)).await;
        return Ok(characteristic);
    }

    Err(last_err)
}

/// Forward btleplug notifications into the packet channel until the stream ends.
fn spawn_btleplug_forwarder(peripheral: Peripheral, packet_tx: PacketSender) {
    std::thread::spawn(move || {
        use tokio_stream::StreamExt;
        let Ok(rt) = tokio::runtime::Runtime::new() else {
            return;
        };
        rt.block_on(async {
            let mut stream = match peripheral.notifications().await {
                Ok(s) => s,
                Err(e) => {
                    log_warn!("[BLE] Notification stream error: {}", e);
                    return;
                }
            };
            while let Some(n) = stream.next().await {
                if packet_tx.send(n.value).is_err() {
                    break;
                }
            }
            log_debug!("[BLE] Notification stream ended");
        });
    });
}

async fn connect_btleplug(
    status_tx: &mpsc::Sender<BleStatus>,
    packet_tx: PacketSender,
) -> Result<BleConnection, String> {
    let _ = status_tx.send(BleStatus::Scanning);
    let adapter = get_adapter().await?;
    let peripheral = scan_for_flow8(&adapter).await?;
    let characteristic = connect_and_auth(&peripheral, status_tx).await?;
    spawn_btleplug_forwarder(peripheral.clone(), packet_tx);
    Ok(BleConnection {
        transport: Transport::Btleplug {
            peripheral,
            characteristic,
        },
    })
}

/// Open the FLOW 8 through the Win32 GATT API and complete the handshake.
/// Fails fast when the device is not paired with Windows or does not answer.
#[cfg(windows)]
fn connect_win32(
    status_tx: &mpsc::Sender<BleStatus>,
    packet_tx: PacketSender,
) -> Result<BleConnection, String> {
    use super::ble_win32::Win32Link;

    let _ = status_tx.send(BleStatus::Connecting);
    let (inner_tx, inner_rx) = mpsc::channel::<Vec<u8>>();
    let link = Win32Link::open(inner_tx)?;

    let _ = status_tx.send(BleStatus::Authenticating);
    link.write(&proto::handshake(&CLIENT_ID))?;

    // Wait for the handshake reply; keep everything received so far.
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    let mut early = Vec::new();
    let mut answered = false;
    while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
        match inner_rx.recv_timeout(left) {
            Ok(p) => {
                let kind = p.first().copied();
                early.push(p);
                if kind == Some(proto::T_HANDSHAKE_REPLY) {
                    answered = true;
                    break;
                }
            }
            Err(_) => break,
        }
    }
    if !answered {
        return Err("No handshake reply (is the FLOW 8 on and in App pairing mode?)".into());
    }

    std::thread::spawn(move || {
        for p in early.into_iter().chain(inner_rx.iter()) {
            if packet_tx.send(p).is_err() {
                break;
            }
        }
    });

    Ok(BleConnection {
        transport: Transport::Win32(link),
    })
}

/// Connect, authenticate and start the session. Notifications are forwarded to
/// `packet_tx`. After this returns the full mixer state (0x38), snapshot names and
/// meter updates have been requested.
pub fn connect_flow8_ble(
    status_tx: mpsc::Sender<BleStatus>,
    packet_tx: PacketSender,
) -> Result<BleConnection, String> {
    #[cfg(windows)]
    let win32 = match connect_win32(&status_tx, packet_tx.clone()) {
        Ok(c) => Some(c),
        Err(e) => {
            log_warn!("[BLE] Win32 GATT link unavailable: {}", e);
            log!("[BLE] Falling back to WinRT (no live updates on Windows)");
            None
        }
    };
    #[cfg(not(windows))]
    let win32: Option<BleConnection> = None;

    let conn = match win32 {
        Some(c) => c,
        None => {
            let rt = tokio::runtime::Runtime::new()
                .map_err(|e| format!("Tokio runtime error: {}", e))?;
            match rt.block_on(connect_btleplug(&status_tx, packet_tx)) {
                Ok(c) => c,
                Err(e) => {
                    let _ = status_tx.send(BleStatus::Error);
                    return Err(e);
                }
            }
        }
    };
    log!("[BLE] Handshake done via {}", conn.transport_name());

    for (label, packet) in [
        ("mixer state", proto::get_mixer_state()),
        ("snapshot names", proto::get_snapshot_list()),
        ("meters", proto::meter_request(proto::ID_MAIN)),
    ] {
        if let Err(e) = conn.write(&packet) {
            log_warn!("[BLE] Requesting {} failed: {}", label, e);
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let _ = status_tx.send(BleStatus::Connected);
    Ok(conn)
}

pub fn send_dump_trigger(conn: &BleConnection) -> Result<(), String> {
    log!("[BLE] Sending dump trigger (0x4B)...");
    conn.write(&proto::midi_dump_trigger())
        .map_err(|e| format!("Dump trigger write failed: {}", e))?;
    log!("[BLE] Dump trigger sent. SysEx should arrive via USB MIDI.");
    Ok(())
}

/// Ask for the full mixer state; it arrives as a 0x38 notification.
pub fn request_mixer_state(conn: &BleConnection) -> Result<(), String> {
    conn.write(&proto::get_mixer_state())
}

/// Rename an input channel on the mixer.
pub fn write_channel_label(
    conn: &BleConnection,
    id: u8,
    icon: u16,
    name: &str,
) -> Result<(), String> {
    conn.write(&proto::channel_label(id, icon, name))
}

pub fn request_meters(conn: &BleConnection) -> Result<(), String> {
    conn.write(&proto::meter_request(proto::ID_MAIN))
}

pub fn disconnect(conn: &BleConnection) {
    match &conn.transport {
        Transport::Btleplug { peripheral, .. } => {
            let rt = match tokio::runtime::Runtime::new() {
                Ok(rt) => rt,
                Err(e) => {
                    log_error!("[BLE] Could not create runtime for disconnect: {}", e);
                    return;
                }
            };
            match rt.block_on(peripheral.disconnect()) {
                Ok(_) => log!("[BLE] Disconnected"),
                Err(e) => log_warn!("[BLE] Disconnect error: {}", e),
            }
        }
        // The Win32 link closes when the connection is dropped.
        #[cfg(windows)]
        Transport::Win32(_) => log!("[BLE] Disconnected"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_matches_known_packet() {
        assert_eq!(
            proto::handshake(&CLIENT_ID),
            vec![
                0x39, 0x01, 0xFD, 0x06, 0x2B, 0x06, 0x39, 0xF1, 0x7F, 0xE7, 0xB7, 0x27, 0x8B,
                0x8F, 0x35, 0x5A, 0x49, 0x5C, 0x2A,
            ]
        );
    }
}
