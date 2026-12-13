//! Windows transport for the FLOW 8 BLE link via the legacy Win32 GATT API.
//!
//! The FLOW 8 characteristic notifies without a CCCD descriptor. WinRT (and therefore
//! btleplug) refuses to deliver such notifications, while `BluetoothGATTRegisterEvent`
//! delivers them. This API only sees devices paired with Windows.

use std::ffi::c_void;
use std::sync::mpsc::Sender;

use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::Bluetooth::{
    BluetoothGATTGetCharacteristics, BluetoothGATTRegisterEvent,
    BluetoothGATTSetCharacteristicValue, BluetoothGATTUnregisterEvent,
    CharacteristicValueChangedEvent, BLUETOOTH_GATT_FLAG_NONE, BLUETOOTH_GATT_VALUE_CHANGED_EVENT,
    BLUETOOTH_GATT_VALUE_CHANGED_EVENT_REGISTRATION, BTH_LE_GATT_CHARACTERISTIC,
    BTH_LE_GATT_CHARACTERISTIC_VALUE, BTH_LE_GATT_EVENT_TYPE,
};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

const SERVICE: GUID = GUID::from_u128(0x14839ad4_8d7e_415c_9a42_167340cf2339);
const CHARACTERISTIC: GUID = GUID::from_u128(0x0034594a_a8e7_4b1a_a6b1_cd5243059a57);

type PacketSender = Sender<Vec<u8>>;

pub struct Win32Link {
    handle: HANDLE,
    characteristic: BTH_LE_GATT_CHARACTERISTIC,
    event_handle: isize,
    context: *mut PacketSender,
}

// The service handle and registration are plain kernel handles, usable from any
// thread; the context box is only freed in Drop after the callback is unregistered.
unsafe impl Send for Win32Link {}
unsafe impl Sync for Win32Link {}

unsafe extern "system" fn on_value_changed(
    _event_type: BTH_LE_GATT_EVENT_TYPE,
    event: *const c_void,
    context: *const c_void,
) {
    if event.is_null() || context.is_null() {
        return;
    }
    let ev = &*(event as *const BLUETOOTH_GATT_VALUE_CHANGED_EVENT);
    let value = ev.CharacteristicValue;
    if value.is_null() {
        return;
    }
    let size = (*value).DataSize as usize;
    let data = std::slice::from_raw_parts((*value).Data.as_ptr(), size).to_vec();
    let tx = &*(context as *const PacketSender);
    let _ = tx.send(data);
}

/// Device interface path of the FLOW 8 GATT service (present only when paired).
fn service_path() -> Result<Vec<u16>, String> {
    unsafe {
        let set = SetupDiGetClassDevsW(
            Some(&SERVICE),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
        .map_err(|e| format!("SetupDiGetClassDevs: {}", e))?;

        let result = (|| {
            let mut iface = SP_DEVICE_INTERFACE_DATA {
                cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            SetupDiEnumDeviceInterfaces(set, None, &SERVICE, 0, &mut iface)
                .map_err(|_| "FLOW 8 is not paired with Windows".to_string())?;

            let mut required = 0u32;
            let _ =
                SetupDiGetDeviceInterfaceDetailW(set, &iface, None, 0, Some(&mut required), None);
            if (required as usize) < std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() {
                return Err("Device interface detail size query failed".to_string());
            }
            // u32-aligned buffer for SP_DEVICE_INTERFACE_DETAIL_DATA_W.
            let mut buf = vec![0u32; (required as usize).div_ceil(4)];
            let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            SetupDiGetDeviceInterfaceDetailW(set, &iface, Some(detail), required, None, None)
                .map_err(|e| format!("SetupDiGetDeviceInterfaceDetail: {}", e))?;

            let p = (*detail).DevicePath.as_ptr();
            let max = (required as usize) / 2;
            let mut len = 0;
            while len < max && *p.add(len) != 0 {
                len += 1;
            }
            let mut path = std::slice::from_raw_parts(p, len).to_vec();
            path.push(0);
            Ok(path)
        })();

        let _ = SetupDiDestroyDeviceInfoList(set);
        result
    }
}

impl Win32Link {
    /// Open the paired FLOW 8 and forward every notification to `tx`.
    pub fn open(tx: PacketSender) -> Result<Self, String> {
        let path = service_path()?;

        let handle = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
            .map_err(|e| format!("Opening GATT service failed: {}", e))?
        };

        let characteristic = match find_characteristic(handle) {
            Ok(c) => c,
            Err(e) => {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return Err(e);
            }
        };

        let context = Box::into_raw(Box::new(tx));
        let registration = BLUETOOTH_GATT_VALUE_CHANGED_EVENT_REGISTRATION {
            NumCharacteristics: 1,
            Characteristics: [characteristic],
        };
        let mut event_handle: isize = 0;
        let registered = unsafe {
            BluetoothGATTRegisterEvent(
                handle,
                CharacteristicValueChangedEvent,
                &registration as *const _ as *const c_void,
                Some(on_value_changed),
                Some(context as *const c_void),
                &mut event_handle,
                BLUETOOTH_GATT_FLAG_NONE,
            )
        };
        if let Err(e) = registered {
            unsafe {
                drop(Box::from_raw(context));
                let _ = CloseHandle(handle);
            }
            return Err(format!("Registering for notifications failed: {}", e));
        }

        Ok(Self {
            handle,
            characteristic,
            event_handle,
            context,
        })
    }

    pub fn write(&self, data: &[u8]) -> Result<(), String> {
        // BTH_LE_GATT_CHARACTERISTIC_VALUE = { ULONG DataSize; UCHAR Data[] }
        let mut buf = vec![0u32; (4 + data.len()).div_ceil(4)];
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, buf.len() * 4)
        };
        bytes[..4].copy_from_slice(&(data.len() as u32).to_le_bytes());
        bytes[4..4 + data.len()].copy_from_slice(data);
        unsafe {
            BluetoothGATTSetCharacteristicValue(
                self.handle,
                &self.characteristic,
                buf.as_ptr() as *const BTH_LE_GATT_CHARACTERISTIC_VALUE,
                None,
                BLUETOOTH_GATT_FLAG_NONE,
            )
        }
        .map_err(|e| format!("GATT write failed: {}", e))
    }
}

fn find_characteristic(handle: HANDLE) -> Result<BTH_LE_GATT_CHARACTERISTIC, String> {
    unsafe {
        let mut count = 0u16;
        let _ =
            BluetoothGATTGetCharacteristics(handle, None, None, &mut count, BLUETOOTH_GATT_FLAG_NONE);
        let mut chars = vec![BTH_LE_GATT_CHARACTERISTIC::default(); count as usize];
        BluetoothGATTGetCharacteristics(
            handle,
            None,
            Some(&mut chars),
            &mut count,
            BLUETOOTH_GATT_FLAG_NONE,
        )
        .map_err(|e| format!("Reading GATT characteristics failed: {}", e))?;

        chars
            .into_iter()
            .find(|c| {
                !c.CharacteristicUuid.IsShortUuid
                    && c.CharacteristicUuid.Value.LongUuid == CHARACTERISTIC
            })
            .ok_or_else(|| "FLOW 8 characteristic not found".to_string())
    }
}

impl Drop for Win32Link {
    fn drop(&mut self) {
        unsafe {
            if self.event_handle != 0 {
                let _ = BluetoothGATTUnregisterEvent(self.event_handle, BLUETOOTH_GATT_FLAG_NONE);
            }
            let _ = CloseHandle(self.handle);
            drop(Box::from_raw(self.context));
        }
    }
}
