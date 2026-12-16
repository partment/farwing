//! Session ownership and module boundaries.

pub mod controller;
pub(crate) mod device_session;
pub(crate) mod host_client;
pub(crate) mod presence;
pub(crate) mod resident;

pub(crate) mod negotiation;

/// Capture, codecs and presentation have dedicated threads. Keep the network
/// pipeline local to one worker for standalone viewing. Shared runtimes also
/// service other windows and background transfers.
pub fn viewer_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    runtime_with_limit(1)
}

pub(crate) fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    runtime_with_limit(2)
}

fn runtime_with_limit(workers: usize) -> std::io::Result<tokio::runtime::Runtime> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    if cfg!(any(windows, target_os = "linux"))
        && std::env::var_os("TOKIO_WORKER_THREADS").is_none()
        && std::thread::available_parallelism().is_ok_and(|n| n.get() > workers)
    {
        builder.worker_threads(workers);
    }
    builder.enable_all().build()
}
