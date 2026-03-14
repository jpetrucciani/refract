pub mod config;
pub mod error;
pub mod logging;
pub mod metrics;
pub mod net;
pub mod relay;
pub mod signal;

use std::thread;
use std::time::{Duration, Instant};

use crate::config::RuntimeConfig;
use crate::error::{AppError, Result};

const OUTBOUND_RETRY_DELAY: Duration = Duration::from_secs(2);
const OUTBOUND_RETRY_WINDOW: Duration = Duration::from_secs(120);

pub fn run() -> Result<()> {
    signal::install_handlers()?;

    let config = RuntimeConfig::load()?;

    logging::info(
        "starting refract",
        &[("version", env!("CARGO_PKG_VERSION").to_string())],
    );

    let inbound = net::resolve_interface(&config.in_iface, config.in_ip)
        .map_err(|error| AppError::new(format!("failed to resolve inbound interface: {error}")))?;
    let outbound = wait_for_outbound_interface(&config)?;
    net::validate_igmp_snooping_disabled(&outbound.name)?;

    if config.groups.iter().any(config::GroupBinding::is_raw_mode) {
        logging::warn(
            "raw socket mode requires CAP_NET_RAW",
            &[("interface", inbound.name.clone())],
        );
    }

    logging::info(
        "resolved relay configuration",
        &[
            ("in_iface", inbound.name.clone()),
            ("in_ip", inbound.ip.to_string()),
            ("out_iface", outbound.name.clone()),
            ("out_ip", outbound.ip.to_string()),
            ("groups", config.group_list()),
        ],
    );

    let mut metrics_runtime = metrics::prepare(&config.groups, config.metrics_addr)?;
    let workers = relay::prepare_workers(
        &config,
        &inbound,
        &outbound,
        metrics_runtime.metric_handles(),
    )?;

    let metrics_handle = metrics_runtime.spawn()?;
    let worker_handles = spawn_workers(workers)?;
    let join_result = join_workers(worker_handles);

    signal::request_shutdown();

    if let Some(handle) = metrics_handle {
        join_metrics_server(handle)?;
    }

    join_result
}

fn wait_for_outbound_interface(config: &RuntimeConfig) -> Result<net::ResolvedInterface> {
    let started_at = Instant::now();
    let mut attempt = 1_u32;

    loop {
        match net::resolve_interface(&config.out_iface, config.out_ip) {
            Ok(interface) => return Ok(interface),
            Err(error) if error.is_transient() && started_at.elapsed() < OUTBOUND_RETRY_WINDOW => {
                logging::warn(
                    "waiting for outbound interface readiness",
                    &[
                        ("interface", config.out_iface.clone()),
                        ("attempt", attempt.to_string()),
                        ("error", error.to_string()),
                    ],
                );
                attempt += 1;
                thread::sleep(OUTBOUND_RETRY_DELAY);
            }
            Err(error) => {
                return Err(AppError::new(format!(
                    "failed to resolve outbound interface: {error}"
                )))
            }
        }
    }
}

fn spawn_workers(workers: Vec<relay::WorkerRuntime>) -> Result<Vec<relay::WorkerHandle>> {
    let mut handles = Vec::with_capacity(workers.len());

    for worker in workers {
        let binding = worker.binding().clone();
        let thread_name = format!("relay-{}-{}", binding.addr, binding.port);

        match thread::Builder::new()
            .name(thread_name)
            .spawn(move || worker.run())
        {
            Ok(handle) => handles.push(relay::WorkerHandle { binding, handle }),
            Err(error) => {
                signal::request_shutdown();
                for started in handles {
                    let _ = started.handle.join();
                }
                return Err(AppError::io("failed to spawn worker thread", error));
            }
        }
    }

    Ok(handles)
}

fn join_workers(handles: Vec<relay::WorkerHandle>) -> Result<()> {
    let mut first_error: Option<AppError> = None;

    for worker in handles {
        match worker.handle.join() {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                if first_error.is_none() {
                    first_error = Some(AppError::new(format!(
                        "worker {}:{} exited: {error}",
                        worker.binding.addr, worker.binding.port
                    )));
                }
                signal::request_shutdown();
            }
            Err(_) => {
                if first_error.is_none() {
                    first_error = Some(AppError::new(format!(
                        "worker {}:{} panicked",
                        worker.binding.addr, worker.binding.port
                    )));
                }
                signal::request_shutdown();
            }
        }
    }

    if let Some(error) = first_error {
        return Err(error);
    }

    Ok(())
}

fn join_metrics_server(handle: thread::JoinHandle<Result<()>>) -> Result<()> {
    match handle.join() {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(AppError::new("metrics server thread panicked")),
    }
}
