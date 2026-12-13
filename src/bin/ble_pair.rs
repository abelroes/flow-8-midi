//! Pair (bond) the FLOW 8 LE control link with Windows, bypassing the Settings dialog
//! (which hides BLE devices). Windows live updates use the Win32 GATT API, which only
//! sees paired devices.
//!
//! Usage: cargo run --bin ble_pair --features dev-tools [-- --unpair] [-- --pin 1234]
//! Put the FLOW 8 in App pairing mode first.

#[path = "../logger.rs"]
pub mod logger;
pub mod model {
    #[path = "../../model/scale.rs"]
    pub mod scale;
}
pub mod service {
    #[path = "../../service/ble.rs"]
    pub mod ble;
    #[path = "../../service/ble_protocol.rs"]
    pub mod ble_protocol;
    #[cfg(windows)]
    #[path = "../../service/ble_win32.rs"]
    pub mod ble_win32;
}
use service::ble;

#[cfg(windows)]
fn main() {
    use windows::Devices::Bluetooth::BluetoothLEDevice;
    use windows::Devices::Enumeration::{
        DeviceInformationCustomPairing, DevicePairingKinds, DevicePairingProtectionLevel,
        DevicePairingRequestedEventArgs,
    };
    use windows::Foundation::TypedEventHandler;

    logger::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let unpair = args.iter().any(|a| a == "--unpair");
    let pin = args
        .iter()
        .position(|a| a == "--pin")
        .and_then(|i| args.get(i + 1).cloned())
        .unwrap_or_else(|| "0000".to_string());

    println!("=== FLOW 8 BLE Pairing ===");
    let addr = ble::find_flow8_address().expect("FLOW 8 LE not found");
    let addr_u64 = addr.iter().fold(0u64, |a, b| (a << 8) | *b as u64);
    println!(
        "Found FLOW 8 LE at {}",
        addr.iter().map(|b| format!("{:02X}", b)).collect::<Vec<_>>().join(":")
    );

    let device = BluetoothLEDevice::FromBluetoothAddressAsync(addr_u64)
        .expect("FromBluetoothAddressAsync")
        .get()
        .expect("Could not open device");
    let pairing = device
        .DeviceInformation()
        .expect("DeviceInformation")
        .Pairing()
        .expect("Pairing");

    println!(
        "IsPaired={} CanPair={} ProtectionLevel={:?}",
        pairing.IsPaired().unwrap_or(false),
        pairing.CanPair().unwrap_or(false),
        pairing.ProtectionLevel().map(|p| p.0)
    );

    if unpair {
        let res = pairing.UnpairAsync().expect("UnpairAsync").get().expect("Unpair");
        println!("Unpair status: {:?}", res.Status().map(|s| s.0));
        return;
    }

    let custom = pairing.Custom().expect("Custom pairing");
    let handler = TypedEventHandler::<DeviceInformationCustomPairing, DevicePairingRequestedEventArgs>::new(
        move |_, args| {
            if let Some(a) = args.as_ref() {
                let kind = a.PairingKind()?;
                println!(
                    "Pairing requested: kind={} pin={:?}",
                    kind.0,
                    a.Pin().map(|p| p.to_string()).unwrap_or_default()
                );
                if kind == DevicePairingKinds::ProvidePin {
                    println!("Providing PIN {}", pin);
                    a.AcceptWithPin(&windows::core::HSTRING::from(pin.as_str()))?;
                } else {
                    a.Accept()?;
                }
            }
            Ok(())
        },
    );
    custom.PairingRequested(&handler).expect("PairingRequested");

    let kinds = DevicePairingKinds::ConfirmOnly
        | DevicePairingKinds::DisplayPin
        | DevicePairingKinds::ProvidePin
        | DevicePairingKinds::ConfirmPinMatch;

    for level in [
        DevicePairingProtectionLevel::Encryption,
        DevicePairingProtectionLevel::Default,
        DevicePairingProtectionLevel::None,
    ] {
        println!("Pairing with protection level {}...", level.0);
        let res = custom
            .PairWithProtectionLevelAsync(kinds, level)
            .expect("PairWithProtectionLevelAsync")
            .get()
            .expect("Pair");
        let status = res.Status().map(|s| s.0).unwrap_or(-1);
        // DevicePairingResultStatus: 0 = Paired, 3 = AlreadyPaired, 19 = Failed
        println!("Result status: {} (0=Paired, 3=AlreadyPaired)", status);
        if status == 0 || status == 3 {
            println!("Done. Run ble_sniff again.");
            return;
        }
    }
    println!("Pairing failed at all protection levels.");
}

#[cfg(not(windows))]
fn main() {
    eprintln!("ble_pair is Windows-only.");
}
