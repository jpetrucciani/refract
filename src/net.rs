use std::collections::BTreeSet;
use std::ffi::CStr;
use std::net::Ipv4Addr;
use std::path::PathBuf;

use crate::error::{AppError, Result};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedInterface {
    pub name: String,
    pub index: u32,
    pub ip: Ipv4Addr,
}

#[derive(Debug)]
pub enum ResolveInterfaceError {
    MissingInterface {
        name: String,
    },
    MissingIpv4 {
        name: String,
    },
    MultipleIpv4 {
        name: String,
        addresses: Vec<Ipv4Addr>,
    },
    OverrideMissing {
        name: String,
        requested: Ipv4Addr,
        addresses: Vec<Ipv4Addr>,
    },
    IndexLookup {
        name: String,
    },
    System(AppError),
}

impl ResolveInterfaceError {
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::MissingInterface { .. } | Self::MissingIpv4 { .. } | Self::OverrideMissing { .. }
        )
    }
}

impl std::fmt::Display for ResolveInterfaceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingInterface { name } => write!(formatter, "interface {name} was not found"),
            Self::MissingIpv4 { name } => {
                write!(formatter, "interface {name} has no usable IPv4 address")
            }
            Self::MultipleIpv4 { name, addresses } => write!(
                formatter,
                "interface {name} has multiple IPv4 addresses ({}), specify an explicit override",
                format_addresses(addresses)
            ),
            Self::OverrideMissing {
                name,
                requested,
                addresses,
            } => write!(
                formatter,
                "requested IPv4 {requested} is not assigned to interface {name} (available: {})",
                format_addresses(addresses)
            ),
            Self::IndexLookup { name } => {
                write!(formatter, "failed to resolve interface index for {name}")
            }
            Self::System(error) => formatter.write_str(&error.to_string()),
        }
    }
}

impl std::error::Error for ResolveInterfaceError {}

pub fn resolve_interface(
    name: &str,
    requested_ip: Option<Ipv4Addr>,
) -> std::result::Result<ResolvedInterface, ResolveInterfaceError> {
    let snapshot = snapshot_interface(name)?;
    let ip = choose_ipv4_address(name, requested_ip, &snapshot.addresses)?;
    let index = interface_index(name)?;

    Ok(ResolvedInterface {
        name: name.to_string(),
        index,
        ip,
    })
}

pub fn validate_igmp_snooping_disabled(iface: &str) -> Result<()> {
    let path = PathBuf::from(format!("/sys/class/net/{iface}/bridge/multicast_snooping"));
    let raw = std::fs::read_to_string(&path).map_err(|error| {
        AppError::io(
            format!(
                "failed to read IGMP snooping state for interface {iface} at {}",
                path.display()
            ),
            error,
        )
    })?;

    if raw.trim() != "0" {
        return Err(AppError::new(format!(
            "IGMP snooping is still enabled on interface {iface}; disable it before starting refract"
        )));
    }

    Ok(())
}

#[derive(Debug)]
struct InterfaceSnapshot {
    addresses: Vec<Ipv4Addr>,
}

fn snapshot_interface(name: &str) -> std::result::Result<InterfaceSnapshot, ResolveInterfaceError> {
    let mut found = false;
    let mut addresses = BTreeSet::new();
    let mut addrs = std::ptr::null_mut::<libc::ifaddrs>();

    let result = unsafe { libc::getifaddrs(&mut addrs) };
    if result != 0 {
        return Err(ResolveInterfaceError::System(AppError::io(
            "getifaddrs failed",
            std::io::Error::last_os_error(),
        )));
    }

    let mut current = addrs;
    while !current.is_null() {
        let entry = unsafe { &*current };
        let current_name = unsafe { CStr::from_ptr(entry.ifa_name) }.to_string_lossy();

        if current_name == name {
            found = true;

            if !entry.ifa_addr.is_null()
                && unsafe { (*entry.ifa_addr).sa_family as i32 } == libc::AF_INET
            {
                let sockaddr = unsafe { *(entry.ifa_addr as *const libc::sockaddr_in) };
                addresses.insert(Ipv4Addr::from(sockaddr.sin_addr.s_addr.to_ne_bytes()));
            }
        }

        current = entry.ifa_next;
    }

    unsafe { libc::freeifaddrs(addrs) };

    if !found {
        return Err(ResolveInterfaceError::MissingInterface {
            name: name.to_string(),
        });
    }

    Ok(InterfaceSnapshot {
        addresses: addresses.into_iter().collect(),
    })
}

fn choose_ipv4_address(
    name: &str,
    requested_ip: Option<Ipv4Addr>,
    addresses: &[Ipv4Addr],
) -> std::result::Result<Ipv4Addr, ResolveInterfaceError> {
    if let Some(requested_ip) = requested_ip {
        if addresses.contains(&requested_ip) {
            return Ok(requested_ip);
        }

        return Err(ResolveInterfaceError::OverrideMissing {
            name: name.to_string(),
            requested: requested_ip,
            addresses: addresses.to_vec(),
        });
    }

    match addresses {
        [] => Err(ResolveInterfaceError::MissingIpv4 {
            name: name.to_string(),
        }),
        [only] => Ok(*only),
        many => Err(ResolveInterfaceError::MultipleIpv4 {
            name: name.to_string(),
            addresses: many.to_vec(),
        }),
    }
}

fn interface_index(name: &str) -> std::result::Result<u32, ResolveInterfaceError> {
    let bytes = std::ffi::CString::new(name).map_err(|_| {
        ResolveInterfaceError::System(AppError::new(format!("invalid interface name {name}")))
    })?;
    let index = unsafe { libc::if_nametoindex(bytes.as_ptr()) };
    if index == 0 {
        return Err(ResolveInterfaceError::IndexLookup {
            name: name.to_string(),
        });
    }

    Ok(index)
}

fn format_addresses(addresses: &[Ipv4Addr]) -> String {
    addresses
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use crate::net::{choose_ipv4_address, ResolveInterfaceError};

    #[test]
    fn single_ipv4_is_selected_automatically() {
        let resolved = choose_ipv4_address("eth0", None, &[Ipv4Addr::new(10, 0, 0, 4)])
            .expect("single IPv4 should resolve");

        assert_eq!(resolved, Ipv4Addr::new(10, 0, 0, 4));
    }

    #[test]
    fn multiple_ipv4_requires_override() {
        let error = choose_ipv4_address(
            "eth0",
            None,
            &[Ipv4Addr::new(10, 0, 0, 4), Ipv4Addr::new(10, 0, 0, 5)],
        )
        .expect_err("multiple addresses should fail");

        assert!(matches!(error, ResolveInterfaceError::MultipleIpv4 { .. }));
    }

    #[test]
    fn explicit_override_must_exist_on_interface() {
        let error = choose_ipv4_address(
            "eth0",
            Some(Ipv4Addr::new(10, 0, 0, 9)),
            &[Ipv4Addr::new(10, 0, 0, 4)],
        )
        .expect_err("missing override should fail");

        assert!(matches!(
            error,
            ResolveInterfaceError::OverrideMissing { .. }
        ));
    }
}
