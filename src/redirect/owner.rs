//! Resolve the process owning an IPv4 TCP connection.

use std::io;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_CONNECTIONS,
};
use windows_sys::Win32::Networking::WinSock::AF_INET;

/// The process whose IPv4 connection runs from `local_port` to `remote_port`.
pub fn owner(local_port: u16, remote_port: u16) -> io::Result<Option<u32>> {
    // u32 elements keep the table aligned for its u32 fields.
    let mut buffer: Vec<u32> = Vec::new();
    let mut size = 0u32;
    loop {
        let table = if buffer.is_empty() {
            null_mut()
        } else {
            buffer.as_mut_ptr().cast()
        };
        let result = unsafe {
            GetExtendedTcpTable(
                table,
                &mut size,
                0,
                u32::from(AF_INET),
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        match result {
            NO_ERROR if !buffer.is_empty() => break,
            NO_ERROR => return Ok(None),
            // The table can grow between the size query and the copy.
            ERROR_INSUFFICIENT_BUFFER => buffer.resize((size as usize).div_ceil(4), 0),
            code => return Err(io::Error::from_raw_os_error(code as i32)),
        }
    }
    let table = unsafe { &*buffer.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>() };
    let rows =
        unsafe { std::slice::from_raw_parts(table.table.as_ptr(), table.dwNumEntries as usize) };
    Ok(rows
        .iter()
        .find(|row| port(row.dwLocalPort) == local_port && port(row.dwRemotePort) == remote_port)
        .map(|row| row.dwOwningPid))
}

/// The table keeps a port in the low 16 bits, in network byte order.
fn port(raw: u32) -> u16 {
    u16::from_be(raw as u16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn a_connection_is_traced_to_its_process() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let remote = listener.local_addr().unwrap().port();
        let stream = TcpStream::connect(("127.0.0.1", remote)).unwrap();
        let local = stream.local_addr().unwrap().port();
        assert_eq!(owner(local, remote).unwrap(), Some(std::process::id()));
        assert_eq!(owner(local, remote.wrapping_add(1)).unwrap(), None);
    }
}
