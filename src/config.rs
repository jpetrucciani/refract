use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt::{self, Display, Formatter};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use clap::Parser;
use serde::Deserialize;

use crate::error::{AppError, Result};

const DEFAULT_BUFFER_SIZE: usize = 65_535;
const DEFAULT_TTL: u8 = 4;
const DEFAULT_STATS_INTERVAL_SECS: u64 = 60;

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct GroupBinding {
    pub addr: Ipv4Addr,
    pub port: u16,
}

impl GroupBinding {
    pub fn is_raw_mode(&self) -> bool {
        self.port == 0
    }
}

impl Display for GroupBinding {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}:{}", self.addr, self.port)
    }
}

impl FromStr for GroupBinding {
    type Err = AppError;

    fn from_str(value: &str) -> Result<Self> {
        let (addr, port) = value.split_once(':').ok_or_else(|| {
            AppError::new(format!(
                "group entry must look like <addr>:<port>, got {value}"
            ))
        })?;

        let addr = addr
            .parse::<Ipv4Addr>()
            .map_err(|error| AppError::new(format!("invalid multicast address {addr}: {error}")))?;
        let port = port
            .parse::<u16>()
            .map_err(|error| AppError::new(format!("invalid port in group {value}: {error}")))?;

        Ok(Self { addr, port })
    }
}

#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    pub in_iface: String,
    pub in_ip: Option<Ipv4Addr>,
    pub out_iface: String,
    pub out_ip: Option<Ipv4Addr>,
    pub groups: Vec<GroupBinding>,
    pub buffer_size: usize,
    pub ttl: u8,
    pub stats_interval: Option<Duration>,
    pub metrics_addr: Option<SocketAddr>,
}

impl RuntimeConfig {
    pub fn load() -> Result<Self> {
        let cli = CliArgs::parse();
        let file = match &cli.config {
            Some(path) => Some(FileConfig::load(path)?),
            None => None,
        };
        let env = EnvOverrides::from_process()?;

        Self::from_sources(cli, env, file)
    }

    fn from_sources(cli: CliArgs, env: EnvOverrides, file: Option<FileConfig>) -> Result<Self> {
        let mut merged = MergedConfig::default();

        if let Some(file) = file {
            merged.apply(file.into_layer()?);
        }
        merged.apply(env.into_layer());
        merged.apply(cli.into_layer());

        merged.finish()
    }

    pub fn group_list(&self) -> String {
        self.groups
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }
}

#[derive(Clone, Debug, Parser)]
#[command(author, version, about = "Multicast relay for Kubernetes bridges", long_about = None)]
struct CliArgs {
    #[arg(long)]
    config: Option<PathBuf>,

    #[arg(long = "in")]
    in_iface: Option<String>,

    #[arg(long = "in-ip", value_parser = parse_ipv4)]
    in_ip: Option<Ipv4Addr>,

    #[arg(long = "out")]
    out_iface: Option<String>,

    #[arg(long = "out-ip", value_parser = parse_ipv4)]
    out_ip: Option<Ipv4Addr>,

    #[arg(long = "group", value_parser = parse_group)]
    groups: Vec<GroupBinding>,

    #[arg(long = "buffer-size")]
    buffer_size: Option<usize>,

    #[arg(long)]
    ttl: Option<u16>,

    #[arg(long = "stats-interval")]
    stats_interval: Option<u64>,

    #[arg(long = "metrics-addr", value_parser = parse_metrics_addr)]
    metrics_addr: Option<SocketAddr>,
}

impl CliArgs {
    fn into_layer(self) -> ConfigLayer {
        ConfigLayer {
            in_iface: self.in_iface,
            in_ip: self.in_ip,
            out_iface: self.out_iface,
            out_ip: self.out_ip,
            groups: (!self.groups.is_empty()).then_some(self.groups),
            buffer_size: self.buffer_size,
            ttl: self.ttl,
            stats_interval: self.stats_interval,
            metrics_addr: self.metrics_addr,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct EnvOverrides {
    in_iface: Option<String>,
    in_ip: Option<Ipv4Addr>,
    out_iface: Option<String>,
    out_ip: Option<Ipv4Addr>,
    groups: Option<Vec<GroupBinding>>,
    buffer_size: Option<usize>,
    ttl: Option<u16>,
    stats_interval: Option<u64>,
    metrics_addr: Option<SocketAddr>,
}

impl EnvOverrides {
    fn from_process() -> Result<Self> {
        Self::from_pairs(env::vars())
    }

    fn from_pairs<I>(pairs: I) -> Result<Self>
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let values = pairs.into_iter().collect::<BTreeMap<_, _>>();

        let groups = match values.get("REFRACT_GROUPS") {
            Some(raw) => Some(parse_group_list(raw)?),
            None => None,
        };

        Ok(Self {
            in_iface: values.get("REFRACT_IN").cloned(),
            in_ip: values
                .get("REFRACT_IN_IP")
                .map(|value| parse_ipv4(value))
                .transpose()?,
            out_iface: values.get("REFRACT_OUT").cloned(),
            out_ip: values
                .get("REFRACT_OUT_IP")
                .map(|value| parse_ipv4(value))
                .transpose()?,
            groups,
            buffer_size: values
                .get("REFRACT_BUFFER_SIZE")
                .map(|value| {
                    value.parse::<usize>().map_err(|error| {
                        AppError::new(format!("invalid REFRACT_BUFFER_SIZE {value}: {error}"))
                    })
                })
                .transpose()?,
            ttl: values
                .get("REFRACT_TTL")
                .map(|value| {
                    value.parse::<u16>().map_err(|error| {
                        AppError::new(format!("invalid REFRACT_TTL {value}: {error}"))
                    })
                })
                .transpose()?,
            stats_interval: values
                .get("REFRACT_STATS_INTERVAL")
                .map(|value| {
                    value.parse::<u64>().map_err(|error| {
                        AppError::new(format!("invalid REFRACT_STATS_INTERVAL {value}: {error}"))
                    })
                })
                .transpose()?,
            metrics_addr: values
                .get("REFRACT_METRICS_ADDR")
                .map(|value| parse_metrics_addr(value))
                .transpose()?,
        })
    }

    fn into_layer(self) -> ConfigLayer {
        ConfigLayer {
            in_iface: self.in_iface,
            in_ip: self.in_ip,
            out_iface: self.out_iface,
            out_ip: self.out_ip,
            groups: self.groups,
            buffer_size: self.buffer_size,
            ttl: self.ttl,
            stats_interval: self.stats_interval,
            metrics_addr: self.metrics_addr,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct FileConfig {
    #[serde(default)]
    relay: RelayFileConfig,

    #[serde(default, rename = "group")]
    groups: Vec<FileGroupBinding>,
}

impl FileConfig {
    fn load(path: &PathBuf) -> Result<Self> {
        let raw = std::fs::read_to_string(path).map_err(|error| {
            AppError::io(
                format!("failed to read config file {}", path.display()),
                error,
            )
        })?;
        toml::from_str(&raw)
            .map_err(|error| AppError::new(format!("failed to parse {}: {error}", path.display())))
    }

    fn into_layer(self) -> Result<ConfigLayer> {
        let metrics_addr = self
            .relay
            .metrics_addr
            .map(|value| parse_metrics_addr(&value))
            .transpose()?;

        Ok(ConfigLayer {
            in_iface: self.relay.in_iface,
            in_ip: self.relay.in_ip,
            out_iface: self.relay.out_iface,
            out_ip: self.relay.out_ip,
            groups: (!self.groups.is_empty()).then(|| {
                self.groups
                    .into_iter()
                    .map(FileGroupBinding::into_group_binding)
                    .collect::<Vec<_>>()
            }),
            buffer_size: self.relay.buffer_size,
            ttl: self.relay.ttl,
            stats_interval: self.relay.stats_interval,
            metrics_addr,
        })
    }
}

#[derive(Debug, Default, Deserialize)]
struct RelayFileConfig {
    #[serde(rename = "in")]
    in_iface: Option<String>,
    in_ip: Option<Ipv4Addr>,
    #[serde(rename = "out")]
    out_iface: Option<String>,
    out_ip: Option<Ipv4Addr>,
    buffer_size: Option<usize>,
    ttl: Option<u16>,
    stats_interval: Option<u64>,
    metrics_addr: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FileGroupBinding {
    addr: Ipv4Addr,
    port: u16,
}

impl FileGroupBinding {
    fn into_group_binding(self) -> GroupBinding {
        GroupBinding {
            addr: self.addr,
            port: self.port,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ConfigLayer {
    in_iface: Option<String>,
    in_ip: Option<Ipv4Addr>,
    out_iface: Option<String>,
    out_ip: Option<Ipv4Addr>,
    groups: Option<Vec<GroupBinding>>,
    buffer_size: Option<usize>,
    ttl: Option<u16>,
    stats_interval: Option<u64>,
    metrics_addr: Option<SocketAddr>,
}

#[derive(Clone, Debug, Default)]
struct MergedConfig {
    in_iface: Option<String>,
    in_ip: Option<Ipv4Addr>,
    out_iface: Option<String>,
    out_ip: Option<Ipv4Addr>,
    groups: Option<Vec<GroupBinding>>,
    buffer_size: Option<usize>,
    ttl: Option<u16>,
    stats_interval: Option<u64>,
    metrics_addr: Option<SocketAddr>,
}

impl MergedConfig {
    fn apply(&mut self, layer: ConfigLayer) {
        if let Some(value) = layer.in_iface {
            self.in_iface = Some(value);
        }
        if let Some(value) = layer.in_ip {
            self.in_ip = Some(value);
        }
        if let Some(value) = layer.out_iface {
            self.out_iface = Some(value);
        }
        if let Some(value) = layer.out_ip {
            self.out_ip = Some(value);
        }
        if let Some(value) = layer.groups {
            self.groups = Some(value);
        }
        if let Some(value) = layer.buffer_size {
            self.buffer_size = Some(value);
        }
        if let Some(value) = layer.ttl {
            self.ttl = Some(value);
        }
        if let Some(value) = layer.stats_interval {
            self.stats_interval = Some(value);
        }
        if let Some(value) = layer.metrics_addr {
            self.metrics_addr = Some(value);
        }
    }

    fn finish(self) -> Result<RuntimeConfig> {
        let in_iface = self
            .in_iface
            .ok_or_else(|| AppError::new("missing inbound interface, set --in or REFRACT_IN"))?;
        let out_iface = self
            .out_iface
            .ok_or_else(|| AppError::new("missing outbound interface, set --out or REFRACT_OUT"))?;
        let groups = self.groups.unwrap_or_default();
        let buffer_size = self.buffer_size.unwrap_or(DEFAULT_BUFFER_SIZE);
        let ttl = self.ttl.unwrap_or(DEFAULT_TTL as u16);
        let stats_interval = self.stats_interval.unwrap_or(DEFAULT_STATS_INTERVAL_SECS);

        if in_iface == out_iface {
            return Err(AppError::new(
                "inbound and outbound interfaces must be different",
            ));
        }

        if groups.is_empty() {
            return Err(AppError::new(
                "at least one multicast group must be configured",
            ));
        }

        if buffer_size == 0 {
            return Err(AppError::new("buffer_size must be greater than zero"));
        }

        if ttl > u8::MAX as u16 {
            return Err(AppError::new("ttl must be between 0 and 255"));
        }

        validate_groups(&groups)?;

        Ok(RuntimeConfig {
            in_iface,
            in_ip: self.in_ip,
            out_iface,
            out_ip: self.out_ip,
            groups,
            buffer_size,
            ttl: ttl as u8,
            stats_interval: (stats_interval != 0).then_some(Duration::from_secs(stats_interval)),
            metrics_addr: self.metrics_addr,
        })
    }
}

fn validate_groups(groups: &[GroupBinding]) -> Result<()> {
    let mut seen_pairs = BTreeSet::new();
    let mut by_addr: BTreeMap<Ipv4Addr, (bool, BTreeSet<u16>)> = BTreeMap::new();

    for group in groups {
        if !group.addr.is_multicast() {
            return Err(AppError::new(format!(
                "group {} is not in the IPv4 multicast range",
                group.addr
            )));
        }

        if !seen_pairs.insert(group.clone()) {
            return Err(AppError::new(format!("duplicate group entry {group}")));
        }

        let entry = by_addr
            .entry(group.addr)
            .or_insert_with(|| (false, BTreeSet::new()));

        if group.is_raw_mode() {
            if !entry.1.is_empty() {
                return Err(AppError::new(format!(
                    "group {}:0 overlaps configured ports for the same multicast address",
                    group.addr
                )));
            }
            entry.0 = true;
        } else {
            if entry.0 {
                return Err(AppError::new(format!(
                    "group {}:{} overlaps a raw-mode entry for the same multicast address",
                    group.addr, group.port
                )));
            }
            entry.1.insert(group.port);
        }
    }

    Ok(())
}

fn parse_group(value: &str) -> Result<GroupBinding> {
    GroupBinding::from_str(value)
}

fn parse_group_list(value: &str) -> Result<Vec<GroupBinding>> {
    value
        .split(',')
        .filter(|entry| !entry.is_empty())
        .map(parse_group)
        .collect()
}

fn parse_ipv4(value: &str) -> Result<Ipv4Addr> {
    value
        .parse::<Ipv4Addr>()
        .map_err(|error| AppError::new(format!("invalid IPv4 address {value}: {error}")))
}

pub fn parse_metrics_addr(value: &str) -> Result<SocketAddr> {
    if value.starts_with(':') {
        let port = value
            .trim_start_matches(':')
            .parse::<u16>()
            .map_err(|error| AppError::new(format!("invalid metrics address {value}: {error}")))?;
        return Ok(SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::UNSPECIFIED,
            port,
        )));
    }

    value
        .parse::<SocketAddr>()
        .map_err(|error| AppError::new(format!("invalid metrics address {value}: {error}")))
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

    use clap::Parser;

    use crate::config::{CliArgs, EnvOverrides, FileConfig, RuntimeConfig};

    #[test]
    fn config_precedence_replaces_groups_in_order() {
        let file = toml::from_str::<FileConfig>(
            r#"
            [relay]
            in = "bond0"
            out = "cni0"
            buffer_size = 4096
            ttl = 5
            stats_interval = 30
            metrics_addr = ":9000"

            [[group]]
            addr = "239.1.1.1"
            port = 5000
        "#,
        )
        .expect("file config should parse");

        let env = EnvOverrides::from_pairs([
            ("REFRACT_OUT".to_string(), "flannel.1".to_string()),
            (
                "REFRACT_GROUPS".to_string(),
                "239.1.1.2:6000,239.1.1.3:7000".to_string(),
            ),
            ("REFRACT_STATS_INTERVAL".to_string(), "45".to_string()),
        ])
        .expect("env config should parse");

        let cli = CliArgs::try_parse_from([
            "refract",
            "--in",
            "eth0",
            "--group",
            "239.1.1.4:8000",
            "--metrics-addr",
            ":9100",
        ])
        .expect("cli config should parse");

        let runtime = RuntimeConfig::from_sources(cli, env, Some(file)).expect("merged config");

        assert_eq!(runtime.in_iface, "eth0");
        assert_eq!(runtime.out_iface, "flannel.1");
        assert_eq!(
            runtime.groups,
            vec![crate::config::GroupBinding {
                addr: Ipv4Addr::new(239, 1, 1, 4),
                port: 8000,
            }]
        );
        assert_eq!(runtime.buffer_size, 4096);
        assert_eq!(runtime.ttl, 5);
        assert_eq!(
            runtime.stats_interval,
            Some(std::time::Duration::from_secs(45))
        );
        assert_eq!(
            runtime.metrics_addr,
            Some(SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::UNSPECIFIED,
                9100
            )))
        );
    }

    #[test]
    fn config_rejects_overlapping_raw_mode_group() {
        let cli = CliArgs::try_parse_from([
            "refract",
            "--in",
            "bond0",
            "--out",
            "cni0",
            "--group",
            "239.1.1.1:0",
            "--group",
            "239.1.1.1:5000",
        ])
        .expect("cli config should parse");

        let error = RuntimeConfig::from_sources(cli, EnvOverrides::default(), None)
            .expect_err("config should reject overlap");

        assert!(error.to_string().contains("overlaps"));
    }

    #[test]
    fn config_rejects_non_multicast_group() {
        let cli = CliArgs::try_parse_from([
            "refract",
            "--in",
            "bond0",
            "--out",
            "cni0",
            "--group",
            "10.1.1.1:5000",
        ])
        .expect("cli config should parse");

        let error = RuntimeConfig::from_sources(cli, EnvOverrides::default(), None)
            .expect_err("config should reject non-multicast group");

        assert!(error
            .to_string()
            .contains("not in the IPv4 multicast range"));
    }

    #[test]
    fn stats_interval_zero_disables_periodic_stats() {
        let cli = CliArgs::try_parse_from([
            "refract",
            "--in",
            "bond0",
            "--out",
            "cni0",
            "--group",
            "239.1.1.1:5000",
            "--stats-interval",
            "0",
        ])
        .expect("cli config should parse");

        let runtime =
            RuntimeConfig::from_sources(cli, EnvOverrides::default(), None).expect("valid config");

        assert_eq!(runtime.stats_interval, None);
    }

    #[test]
    fn explicit_interface_ip_overrides_are_merged() {
        let file = toml::from_str::<FileConfig>(
            r#"
            [relay]
            in = "bond0"
            out = "cni0"

            [[group]]
            addr = "239.1.1.1"
            port = 5000
        "#,
        )
        .expect("file config should parse");

        let env = EnvOverrides::from_pairs([
            ("REFRACT_IN_IP".to_string(), "10.0.0.10".to_string()),
            ("REFRACT_OUT_IP".to_string(), "10.42.0.1".to_string()),
        ])
        .expect("env config should parse");

        let runtime = RuntimeConfig::from_sources(
            CliArgs::try_parse_from(["refract"]).expect("cli should parse"),
            env,
            Some(file),
        )
        .expect("config should merge explicit IP overrides");

        assert_eq!(runtime.in_ip, Some(Ipv4Addr::new(10, 0, 0, 10)));
        assert_eq!(runtime.out_ip, Some(Ipv4Addr::new(10, 42, 0, 1)));
    }

    #[test]
    fn metrics_addr_accepts_hostless_port() {
        let parsed = crate::config::parse_metrics_addr(":9090").expect("metrics addr");
        assert_eq!(
            parsed,
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 9090))
        );
    }
}
