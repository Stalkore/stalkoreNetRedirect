use super::ports::PortMap;
use std::ffi::{c_void, CString};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{
    CloseHandle, FreeLibrary, HANDLE, HMODULE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

const NETWORK_LAYER: i32 = 0;
const PACKET_CAPACITY: usize = 0xFFFF + 40;
const OUTBOUND_FLAG: u8 = 1 << 1;

type OpenFn = unsafe extern "C" fn(*const u8, i32, i16, u64) -> HANDLE;
type RecvFn = unsafe extern "C" fn(HANDLE, *mut c_void, u32, *mut u32, *mut Address) -> BOOL;
type SendFn = unsafe extern "C" fn(HANDLE, *const c_void, u32, *mut u32, *const Address) -> BOOL;
type ChecksumsFn = unsafe extern "C" fn(*mut c_void, u32, *mut Address, u64) -> BOOL;

#[repr(C, align(8))]
struct Address([u8; 80]);

impl Address {
    fn outbound(&self) -> bool {
        self.0[10] & OUTBOUND_FLAG != 0
    }

    fn set_outbound(&mut self, outbound: bool) {
        if outbound {
            self.0[10] |= OUTBOUND_FLAG;
        } else {
            self.0[10] &= !OUTBOUND_FLAG;
        }
    }
}

pub struct Divert {
    api: Api,
    handle: HANDLE,
}

impl Divert {
    pub fn open(directory: &Path, ports: &[PortMap]) -> io::Result<Self> {
        let api = Api::load(&directory.join("WinDivert.dll"))?;
        let filter = filter(ports)?;
        let handle = unsafe { (api.open)(filter.as_ptr().cast(), NETWORK_LAYER, 123, 0) };
        if handle == INVALID_HANDLE_VALUE {
            return Err(context("WinDivertOpen", io::Error::last_os_error()));
        }
        Ok(Self { api, handle })
    }

    pub fn run(&self, ports: &[PortMap]) -> io::Result<()> {
        let mut packet = vec![0u8; PACKET_CAPACITY];
        loop {
            let mut address = Address([0; 80]);
            let mut length = 0u32;
            let received = unsafe {
                (self.api.recv)(
                    self.handle,
                    packet.as_mut_ptr().cast(),
                    packet.len() as u32,
                    &mut length,
                    &mut address,
                )
            };
            if received == 0 {
                return Err(context("WinDivertRecv", io::Error::last_os_error()));
            }

            let received_length = length;
            let length = usize::try_from(received_length).map_err(|_| {
                context(
                    "WinDivertRecv",
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "packet length does not fit usize",
                    ),
                )
            })?;
            if length > packet.len() {
                return Err(context(
                    "WinDivertRecv",
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "packet length exceeds the receive buffer",
                    ),
                ));
            }
            let bytes = &mut packet[..length];
            rewrite(bytes, &mut address, ports);
            unsafe {
                (self.api.checksums)(bytes.as_mut_ptr().cast(), received_length, &mut address, 0);
            }

            let sent = unsafe {
                (self.api.send)(
                    self.handle,
                    bytes.as_ptr().cast(),
                    received_length,
                    std::ptr::null_mut(),
                    &address,
                )
            };
            if sent == 0 {
                return Err(context("WinDivertSend", io::Error::last_os_error()));
            }
        }
    }
}

impl Drop for Divert {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

struct Api {
    module: HMODULE,
    open: OpenFn,
    recv: RecvFn,
    send: SendFn,
    checksums: ChecksumsFn,
}

struct ModuleGuard(HMODULE);

impl Drop for ModuleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                FreeLibrary(self.0);
            }
        }
    }
}

impl Api {
    fn load(path: &Path) -> io::Result<Self> {
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let module = unsafe { LoadLibraryW(wide.as_ptr()) };
        if module.is_null() {
            return Err(context(
                &format!("LoadLibraryW({})", path.display()),
                io::Error::last_os_error(),
            ));
        }

        let guard = ModuleGuard(module);
        let open = unsafe { procedure(module, c"WinDivertOpen")? };
        let recv = unsafe { procedure(module, c"WinDivertRecv")? };
        let send = unsafe { procedure(module, c"WinDivertSend")? };
        let checksums = unsafe { procedure(module, c"WinDivertHelperCalcChecksums")? };
        let loaded = Self {
            module: guard.0,
            open,
            recv,
            send,
            checksums,
        };
        std::mem::forget(guard);
        Ok(loaded)
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        unsafe {
            FreeLibrary(self.module);
        }
    }
}

unsafe fn procedure<T: Copy>(module: HMODULE, name: &std::ffi::CStr) -> io::Result<T> {
    let found = GetProcAddress(module, name.as_ptr().cast())
        .ok_or_else(|| context(name.to_string_lossy().as_ref(), io::Error::last_os_error()))?;
    Ok(transmute_copy_fn(found))
}

unsafe fn transmute_copy_fn<T: Copy>(function: unsafe extern "system" fn() -> isize) -> T {
    assert_eq!(std::mem::size_of::<T>(), std::mem::size_of_val(&function));
    transmute_copy(&function)
}

unsafe fn transmute_copy<T: Copy, U: Copy>(value: &T) -> U {
    std::ptr::read(value as *const T as *const U)
}

fn filter(ports: &[PortMap]) -> io::Result<CString> {
    let expressions = ports
        .iter()
        .flat_map(|port| {
            [port.target, port.proxy, port.alternate]
                .into_iter()
                .flat_map(|value| {
                    [
                        format!("tcp.DstPort == {value}"),
                        format!("tcp.SrcPort == {value}"),
                    ]
                })
        })
        .collect::<Vec<_>>()
        .join(" or ");
    CString::new(format!("tcp and ({expressions})"))
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid WinDivert filter"))
}

fn rewrite(packet: &mut [u8], address: &mut Address, ports: &[PortMap]) {
    if packet.len() < 40 || packet[0] >> 4 != 4 {
        return;
    }
    let ip_len = usize::from(packet[0] & 0x0F) * 4;
    if ip_len < 20 || packet.len() < ip_len + 20 || packet[9] != 6 {
        return;
    }

    let source = u16::from_be_bytes([packet[ip_len], packet[ip_len + 1]]);
    let destination = u16::from_be_bytes([packet[ip_len + 2], packet[ip_len + 3]]);
    let outbound = address.outbound();

    if outbound {
        if let Some(port) = ports.iter().find(|port| destination == port.target) {
            put_port(packet, ip_len + 2, port.proxy);
            swap_addresses(packet);
            address.set_outbound(false);
        } else if let Some(port) = ports.iter().find(|port| source == port.proxy) {
            put_port(packet, ip_len, port.target);
            swap_addresses(packet);
            address.set_outbound(false);
        } else if let Some(port) = ports.iter().find(|port| destination == port.alternate) {
            put_port(packet, ip_len + 2, port.target);
        }
    } else if let Some(port) = ports.iter().find(|port| source == port.target) {
        put_port(packet, ip_len, port.alternate);
    }
}

fn put_port(packet: &mut [u8], offset: usize, port: u16) {
    packet[offset..offset + 2].copy_from_slice(&port.to_be_bytes());
}

fn swap_addresses(packet: &mut [u8]) {
    let source: [u8; 4] = packet[12..16].try_into().unwrap();
    let destination: [u8; 4] = packet[16..20].try_into().unwrap();
    packet[12..16].copy_from_slice(&destination);
    packet[16..20].copy_from_slice(&source);
}

fn context(operation: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{operation}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PORTS: [PortMap; 1] = [PortMap {
        role: crate::redirect::ports::Role::Map,
        target: 5121,
        proxy: 34012,
        alternate: 43012,
    }];

    fn packet(source: u16, destination: u16) -> Vec<u8> {
        let mut packet = vec![0; 40];
        packet[0] = 0x45;
        packet[9] = 6;
        packet[12..16].copy_from_slice(&[172, 21, 1, 2]);
        packet[16..20].copy_from_slice(&[103, 234, 239, 1]);
        put_port(&mut packet, 20, source);
        put_port(&mut packet, 22, destination);
        packet
    }

    #[test]
    fn client_and_proxy_legs_are_reflected_with_original_server_identity() {
        for (source, destination, rewritten_source, rewritten_destination) in [
            (50000u16, 5121u16, 50000u16, 34012u16),
            (34012, 50000, 5121, 50000),
        ] {
            let mut bytes = packet(source, destination);
            let original = bytes.clone();
            let mut address = Address([0; 80]);
            address.set_outbound(true);
            rewrite(&mut bytes, &mut address, &PORTS);
            assert!(!address.outbound());
            assert_eq!(&bytes[12..16], &original[16..20]);
            assert_eq!(&bytes[16..20], &original[12..16]);
            assert_eq!(&bytes[20..22], &rewritten_source.to_be_bytes());
            assert_eq!(&bytes[22..24], &rewritten_destination.to_be_bytes());
        }
    }

    #[test]
    fn real_server_leg_uses_alternate_port_without_changing_addresses() {
        for outbound in [true, false] {
            let mut bytes = if outbound {
                packet(50001, 43012)
            } else {
                packet(5121, 50001)
            };
            let original = bytes.clone();
            let mut address = Address([0; 80]);
            address.set_outbound(outbound);
            rewrite(&mut bytes, &mut address, &PORTS);
            assert_eq!(address.outbound(), outbound);
            assert_eq!(&bytes[12..20], &original[12..20]);
            let offset = if outbound { 22 } else { 20 };
            let expected: u16 = if outbound { 5121 } else { 43012 };
            assert_eq!(&bytes[offset..offset + 2], &expected.to_be_bytes());
        }
    }

    #[test]
    fn configured_targets_drive_all_packet_legs_and_the_capture_filter() {
        let ports = crate::redirect::ports::parse(
            "login_port = 7100\ncharacter_port = 7200\nmap_port = 7300\n",
        )
        .unwrap();
        let expression = filter(&ports).unwrap();
        let expression = expression.to_str().unwrap();
        assert!(!expression.contains("5121"));
        for port in ports {
            assert!(expression.contains(&format!("tcp.DstPort == {}", port.target)));
            assert!(expression.contains(&format!("tcp.SrcPort == {}", port.target)));
            for (outbound, source, destination, expected_source, expected_destination, reflected) in [
                (true, 50000, port.target, 50000, port.proxy, true),
                (true, port.proxy, 50000, port.target, 50000, true),
                (true, 50001, port.alternate, 50001, port.target, false),
                (false, port.target, 50001, port.alternate, 50001, false),
            ] {
                let mut bytes = packet(source, destination);
                let original = bytes.clone();
                let mut address = Address([0; 80]);
                address.set_outbound(outbound);
                rewrite(&mut bytes, &mut address, &ports);
                assert_eq!(&bytes[20..22], &expected_source.to_be_bytes());
                assert_eq!(&bytes[22..24], &expected_destination.to_be_bytes());
                assert_eq!(address.outbound(), outbound && !reflected);
                if reflected {
                    assert_eq!(&bytes[12..16], &original[16..20]);
                    assert_eq!(&bytes[16..20], &original[12..16]);
                } else {
                    assert_eq!(&bytes[12..20], &original[12..20]);
                }
            }
        }
        let mut unrelated = packet(50000, 5121);
        let original = unrelated.clone();
        let mut address = Address([0; 80]);
        address.set_outbound(true);
        rewrite(&mut unrelated, &mut address, &ports);
        assert_eq!(unrelated, original);
        assert!(address.outbound());
    }
}
