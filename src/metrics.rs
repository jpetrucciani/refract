use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::config::GroupBinding;
use crate::error::{AppError, Result};
use crate::{logging, signal};

#[derive(Clone, Debug)]
pub struct MetricsHandle {
    packets: Arc<AtomicU64>,
    bytes: Arc<AtomicU64>,
    errors: Arc<AtomicU64>,
}

impl MetricsHandle {
    pub fn record_packet(&self, payload_len: usize) {
        self.packets.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(payload_len as u64, Ordering::Relaxed);
    }

    pub fn record_error(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Debug)]
pub struct MetricsRuntime {
    server: Option<MetricsServer>,
    handles: Vec<Option<MetricsHandle>>,
    listening_addr: Option<SocketAddr>,
}

impl MetricsRuntime {
    pub fn metric_handles(&self) -> &[Option<MetricsHandle>] {
        &self.handles
    }

    pub fn listening_addr(&self) -> Option<SocketAddr> {
        self.listening_addr
    }

    pub fn spawn(&mut self) -> Result<Option<thread::JoinHandle<Result<()>>>> {
        match self.server.take() {
            Some(server) => Ok(Some(server.spawn())),
            None => Ok(None),
        }
    }
}

pub fn prepare(groups: &[GroupBinding], address: Option<SocketAddr>) -> Result<MetricsRuntime> {
    match address {
        Some(address) => {
            let registry = MetricsRegistry::new(groups);
            let server = MetricsServer::bind(address, registry.clone())?;
            let listening_addr = server.listening_addr();
            let handles = registry
                .entries
                .iter()
                .map(|entry| {
                    Some(MetricsHandle {
                        packets: Arc::clone(&entry.packets),
                        bytes: Arc::clone(&entry.bytes),
                        errors: Arc::clone(&entry.errors),
                    })
                })
                .collect();

            Ok(MetricsRuntime {
                server: Some(server),
                handles,
                listening_addr: Some(listening_addr),
            })
        }
        None => Ok(MetricsRuntime {
            server: None,
            handles: vec![None; groups.len()],
            listening_addr: None,
        }),
    }
}

#[derive(Debug)]
struct MetricsRegistry {
    entries: Vec<MetricsEntry>,
}

impl MetricsRegistry {
    fn new(groups: &[GroupBinding]) -> Arc<Self> {
        Arc::new(Self {
            entries: groups
                .iter()
                .map(|group| MetricsEntry {
                    group: group.addr.to_string(),
                    port: group.port,
                    packets: Arc::new(AtomicU64::new(0)),
                    bytes: Arc::new(AtomicU64::new(0)),
                    errors: Arc::new(AtomicU64::new(0)),
                })
                .collect(),
        })
    }

    fn render(&self) -> String {
        let mut output = String::new();
        output.push_str("# HELP refract_packets_relayed_total Total packets relayed by worker.\n");
        output.push_str("# TYPE refract_packets_relayed_total counter\n");
        output.push_str("# HELP refract_bytes_relayed_total Total bytes relayed by worker.\n");
        output.push_str("# TYPE refract_bytes_relayed_total counter\n");
        output.push_str("# HELP refract_errors_total Total relay errors seen by worker.\n");
        output.push_str("# TYPE refract_errors_total counter\n");
        output.push_str("# HELP refract_up Whether refract is running.\n");
        output.push_str("# TYPE refract_up gauge\n");

        for entry in &self.entries {
            let labels = format!("group=\"{}\",port=\"{}\"", entry.group, entry.port);
            output.push_str(&format!(
                "refract_packets_relayed_total{{{labels}}} {}\n",
                entry.packets.load(Ordering::Relaxed)
            ));
            output.push_str(&format!(
                "refract_bytes_relayed_total{{{labels}}} {}\n",
                entry.bytes.load(Ordering::Relaxed)
            ));
            output.push_str(&format!(
                "refract_errors_total{{{labels}}} {}\n",
                entry.errors.load(Ordering::Relaxed)
            ));
        }

        output.push_str("refract_up 1\n");
        output
    }
}

#[derive(Debug)]
struct MetricsEntry {
    group: String,
    port: u16,
    packets: Arc<AtomicU64>,
    bytes: Arc<AtomicU64>,
    errors: Arc<AtomicU64>,
}

#[derive(Debug)]
struct MetricsServer {
    listener: TcpListener,
    registry: Arc<MetricsRegistry>,
}

impl MetricsServer {
    fn bind(address: SocketAddr, registry: Arc<MetricsRegistry>) -> Result<Self> {
        let listener = TcpListener::bind(address)
            .map_err(|error| AppError::io("failed to bind metrics listener", error))?;
        listener
            .set_nonblocking(true)
            .map_err(|error| AppError::io("failed to configure metrics listener", error))?;

        logging::info("metrics listener enabled", &[("addr", address.to_string())]);

        Ok(Self { listener, registry })
    }

    fn spawn(self) -> thread::JoinHandle<Result<()>> {
        thread::Builder::new()
            .name("metrics".to_string())
            .spawn(move || self.run())
            .expect("metrics thread should spawn")
    }

    fn listening_addr(&self) -> SocketAddr {
        self.listener
            .local_addr()
            .expect("bound metrics listener should have a local address")
    }

    fn run(self) -> Result<()> {
        while !signal::shutdown_requested() {
            match self.listener.accept() {
                Ok((mut stream, peer)) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .map_err(|error| {
                            AppError::io("failed to configure metrics stream", error)
                        })?;
                    stream
                        .set_write_timeout(Some(Duration::from_secs(1)))
                        .map_err(|error| {
                            AppError::io("failed to configure metrics stream", error)
                        })?;

                    if let Err(error) = handle_client(&self.registry, &mut stream) {
                        logging::warn(
                            "metrics request failed",
                            &[("peer", peer.to_string()), ("error", error.to_string())],
                        );
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(250));
                }
                Err(error) => {
                    signal::request_shutdown();
                    return Err(AppError::io("metrics listener accept failed", error));
                }
            }
        }

        Ok(())
    }
}

fn handle_client(registry: &MetricsRegistry, stream: &mut std::net::TcpStream) -> Result<()> {
    let mut request = [0_u8; 1024];
    let bytes_read = stream
        .read(&mut request)
        .map_err(|error| AppError::io("failed to read metrics request", error))?;
    let request = String::from_utf8_lossy(&request[..bytes_read]);

    if request.starts_with("GET /metrics ") {
        let body = registry.render();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream
            .write_all(response.as_bytes())
            .map_err(|error| AppError::io("failed to write metrics response", error))?;
        return Ok(());
    }

    stream
        .write_all(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found",
        )
        .map_err(|error| AppError::io("failed to write metrics response", error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
    use std::sync::Mutex;
    use std::thread;
    use std::time::Duration;

    use crate::config::GroupBinding;
    use crate::metrics::prepare;
    use crate::signal;

    static METRICS_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn metrics_stay_dormant_without_configured_listener() {
        let runtime = prepare(
            &[GroupBinding {
                addr: Ipv4Addr::new(239, 1, 1, 1),
                port: 5000,
            }],
            None,
        )
        .expect("metrics runtime should build");

        assert_eq!(runtime.listening_addr(), None);
        assert_eq!(runtime.metric_handles().len(), 1);
        assert!(runtime.metric_handles()[0].is_none());
    }

    #[test]
    fn metrics_endpoint_serves_live_counters() {
        let _guard = METRICS_TEST_LOCK.lock().expect("lock poisoned");
        signal::install_handlers().expect("signal handlers should install");

        let mut runtime = prepare(
            &[GroupBinding {
                addr: Ipv4Addr::new(239, 1, 1, 1),
                port: 5000,
            }],
            Some(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))),
        )
        .expect("metrics runtime should build");

        let listening_addr = runtime
            .listening_addr()
            .expect("listener should expose an address");
        let metrics = runtime.metric_handles()[0]
            .clone()
            .expect("metrics handle should exist");
        metrics.record_packet(4);
        metrics.record_packet(2);
        metrics.record_error();

        let server = runtime
            .spawn()
            .expect("server should spawn")
            .expect("listener should be enabled");

        let mut stream = wait_for_metrics_listener(listening_addr);
        stream
            .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .expect("request should write");

        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("response should read");

        assert!(response.contains("HTTP/1.1 200 OK"));
        assert!(
            response.contains("refract_packets_relayed_total{group=\"239.1.1.1\",port=\"5000\"} 2")
        );
        assert!(
            response.contains("refract_bytes_relayed_total{group=\"239.1.1.1\",port=\"5000\"} 6")
        );
        assert!(response.contains("refract_errors_total{group=\"239.1.1.1\",port=\"5000\"} 1"));
        assert!(response.contains("refract_up 1"));

        signal::request_shutdown();
        server
            .join()
            .expect("metrics thread should join")
            .expect("metrics thread should exit cleanly");
    }

    fn wait_for_metrics_listener(address: SocketAddr) -> TcpStream {
        for _ in 0..20 {
            if let Ok(stream) = TcpStream::connect(address) {
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .expect("read timeout should set");
                stream
                    .set_write_timeout(Some(Duration::from_secs(1)))
                    .expect("write timeout should set");
                return stream;
            }
            thread::sleep(Duration::from_millis(50));
        }

        panic!("metrics listener never became reachable");
    }
}
