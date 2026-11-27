use std::io;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Login,
    Character,
    Map,
}

impl Role {
    pub fn label(self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::Character => "character",
            Self::Map => "map",
        }
    }

    pub fn carries_settings(self) -> bool {
        self != Self::Login
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortMap {
    pub role: Role,
    pub target: u16,
    pub proxy: u16,
    pub alternate: u16,
}

const DEFAULTS: [PortMap; 3] = [
    PortMap {
        role: Role::Login,
        target: 6900,
        proxy: 34010,
        alternate: 43010,
    },
    PortMap {
        role: Role::Character,
        target: 6121,
        proxy: 34011,
        alternate: 43011,
    },
    PortMap {
        role: Role::Map,
        target: 5121,
        proxy: 34012,
        alternate: 43012,
    },
];

pub fn parse(config: &str) -> io::Result<[PortMap; 3]> {
    let mut ports = DEFAULTS;
    for port in &mut ports {
        port.target = read_port(config, &format!("{}_port", port.role.label()), port.target)?;
    }
    let mut reserved = std::collections::HashSet::from([
        crate::command::endpoint().port(),
        crate::native_move::DEFAULT_PORT,
    ]);
    // WinDivert filters by port; capturing the relay's own peer would feed it
    // back into a game listener. Read only the port here, without DNS or I/O.
    if let Some(port) = super::kore_address(config)
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse::<u16>().ok())
    {
        reserved.insert(port);
    }
    for port in ports {
        for number in [port.target, port.proxy, port.alternate] {
            if !reserved.insert(number) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "routing ports must be distinct and must not overlap IPC or the OpenKore peer",
                ));
            }
        }
    }
    Ok(ports)
}

fn read_port(config: &str, key: &str, default: u16) -> io::Result<u16> {
    let count = config
        .lines()
        .filter_map(|line| line.split('#').next()?.split_once('='))
        .filter(|(name, _)| name.trim() == key)
        .count();
    if count > 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("duplicate {key}"),
        ));
    }
    super::setting(config, key).map_or(Ok(default), |value| {
        value.parse().ok().filter(|&port| port != 0).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{key} must be a port from 1 to 65535"),
            )
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_and_custom_targets_preserve_local_routes_and_roles() {
        let original = parse("native_movement = true\n").unwrap();
        assert_eq!(original.map(|port| port.target), [6900, 6121, 5121]);
        let custom =
            parse("login_port = 7100\ncharacter_port = 7200\nmap_port = 7300 # map\n").unwrap();
        assert_eq!(custom.map(|port| port.target), [7100, 7200, 7300]);
        assert_eq!(custom.map(|port| port.proxy), [34010, 34011, 34012]);
        assert_eq!(custom.map(|port| port.alternate), [43010, 43011, 43012]);
        assert_eq!(
            custom.map(|port| port.role),
            [Role::Login, Role::Character, Role::Map]
        );
    }

    #[test]
    fn ambiguous_or_conflicting_routes_are_rejected() {
        for config in [
            "map_port = 2350",
            "kore = bridge.example:7300\nmap_port = 7300",
            "kore = [::1]:7300\nmap_port = 7300",
            "map_port = 6900",
            "map_port = 34010",
            "map_port = 43012",
            "map_port = 34013",
            "map_port = 34020",
            "map_port = 0",
            "map_port = 65536",
            "map_port = invalid",
            "map_port = 7300\nmap_port = 7400",
        ] {
            assert!(parse(config).is_err(), "invalid route accepted");
        }
    }
}
