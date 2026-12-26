//! Live IPv4 adapter enumeration on Windows via `GetAdaptersAddresses`.
//!
//! All `unsafe` FFI calls are isolated here with explicit `// SAFETY:` invariants.

use std::net::Ipv4Addr;

use duthub_core::net::{
    HostNetworkInterface, classify_ipv4_interface, is_proxy_fake_tun_adapter, is_usable_host_ipv4,
    normalize_and_sort_interfaces,
};
use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
use windows::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
    IF_TYPE_PPP, IF_TYPE_PROP_VIRTUAL, IF_TYPE_SOFTWARE_LOOPBACK, IF_TYPE_TUNNEL,
    IP_ADAPTER_ADDRESSES_LH,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
use windows::core::PWSTR;

const INITIAL_BUF_BYTES: usize = 16 * 1024;
const MAX_RETRY_ATTEMPTS: usize = 3;

fn read_pwstr(ptr: PWSTR) -> String {
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: `GetAdaptersAddresses` guarantees non-null `FriendlyName` and
    // `Description` fields point to NUL-terminated UTF-16 strings inside the
    // caller-owned `buf`, which stays live for the duration of this read.
    unsafe { ptr.to_string().unwrap_or_default() }
}

/// Enumerate active, usable IPv4 addresses across all UP host adapters.
pub(crate) fn enumerate_ipv4_interfaces() -> Vec<HostNetworkInterface> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    // Allocate as `Vec<u64>` so the buffer satisfies 8-byte alignment for `IP_ADAPTER_ADDRESSES_LH`.
    let mut buf: Vec<u64> = vec![0; INITIAL_BUF_BYTES.div_ceil(size_of::<u64>())];
    let mut buf_len = u32::try_from(buf.len() * size_of::<u64>()).unwrap_or(u32::MAX);

    let mut status = ERROR_BUFFER_OVERFLOW.0;
    for _ in 0..MAX_RETRY_ATTEMPTS {
        let adapter_ptr = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: `buf` is uniquely borrowed, 8-byte aligned, writable for
        // `buf_len` bytes, and `buf_len` holds its exact byte length.
        status = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_INET.0),
                flags,
                None,
                Some(adapter_ptr),
                &raw mut buf_len,
            )
        };
        if status == ERROR_SUCCESS.0 {
            break;
        }
        if status != ERROR_BUFFER_OVERFLOW.0 {
            return Vec::new();
        }
        let needed_words = usize::try_from(buf_len)
            .unwrap_or(INITIAL_BUF_BYTES)
            .div_ceil(size_of::<u64>());
        buf.resize(needed_words.max(1), 0);
        buf_len = u32::try_from(buf.len() * size_of::<u64>()).unwrap_or(u32::MAX);
    }
    if status != ERROR_SUCCESS.0 {
        return Vec::new();
    }

    let mut found = Vec::new();
    let mut cur = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    while !cur.is_null() {
        // SAFETY: `GetAdaptersAddresses` succeeded and populated a linked list
        // of properly aligned `IP_ADAPTER_ADDRESSES_LH` entries within `buf`,
        // which is not mutated or dropped during traversal.
        let adapter = unsafe { &*cur };
        if adapter.OperStatus == IfOperStatusUp && adapter.IfType != IF_TYPE_SOFTWARE_LOOPBACK {
            let name = read_pwstr(adapter.FriendlyName);
            let description = read_pwstr(adapter.Description);
            if !is_proxy_fake_tun_adapter(&name, &description) {
                let is_tunnel = matches!(
                    adapter.IfType,
                    IF_TYPE_TUNNEL | IF_TYPE_PROP_VIRTUAL | IF_TYPE_PPP
                );
                let mut unicast_ptr = adapter.FirstUnicastAddress;
                while !unicast_ptr.is_null() {
                    // SAFETY: Each `FirstUnicastAddress` node belongs to the OS-populated
                    // buffer `buf` and remains valid for read-only traversal.
                    let unicast = unsafe { &*unicast_ptr };
                    let sockaddr_ptr = unicast.Address.lpSockaddr;
                    let sockaddr_len =
                        usize::try_from(unicast.Address.iSockaddrLength).unwrap_or(0);
                    if !sockaddr_ptr.is_null() && sockaddr_len >= size_of::<SOCKADDR_IN>() {
                        // SAFETY: `sockaddr_ptr` is non-null and its OS-reported byte length
                        // covers a complete `SOCKADDR_IN`; reading unaligned avoids any
                        // strict-alignment hazard if the OS packs socket addresses tightly.
                        let family = unsafe { std::ptr::read_unaligned(sockaddr_ptr).sa_family };
                        if family == AF_INET {
                            // SAFETY: Verified `sa_family == AF_INET` and length covers `SOCKADDR_IN`.
                            let sin = unsafe {
                                std::ptr::read_unaligned(sockaddr_ptr.cast::<SOCKADDR_IN>())
                            };
                            // SAFETY: Accessing the 4-byte `S_un_b` representation of `IN_ADDR`
                            // is valid for every bit pattern and preserves network byte order.
                            let b = unsafe { sin.sin_addr.S_un.S_un_b };
                            let ip = Ipv4Addr::new(b.s_b1, b.s_b2, b.s_b3, b.s_b4);
                            if is_usable_host_ipv4(ip) {
                                let (kind, provider) =
                                    classify_ipv4_interface(&name, &description, ip, is_tunnel);
                                found.push(HostNetworkInterface {
                                    ip: ip.to_string(),
                                    name: name.clone(),
                                    description: description.clone(),
                                    kind,
                                    provider: provider.map(str::to_owned),
                                });
                            }
                        }
                    }
                    unicast_ptr = unicast.Next;
                }
            }
        }
        cur = adapter.Next;
    }

    normalize_and_sort_interfaces(found)
}
