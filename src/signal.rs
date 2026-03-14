use std::sync::atomic::{AtomicBool, Ordering};

use crate::error::{AppError, Result};

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

pub fn install_handlers() -> Result<()> {
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);

    install(libc::SIGINT)?;
    install(libc::SIGTERM)?;

    Ok(())
}

pub fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::SeqCst)
}

pub fn request_shutdown() {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
}

extern "C" fn handle_signal(_: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
}

fn install(signal: libc::c_int) -> Result<()> {
    let previous =
        unsafe { libc::signal(signal, handle_signal as *const () as libc::sighandler_t) };
    if previous == libc::SIG_ERR {
        return Err(AppError::io(
            format!("failed to install signal handler for {signal}"),
            std::io::Error::last_os_error(),
        ));
    }

    Ok(())
}
