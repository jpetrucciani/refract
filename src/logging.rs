use std::ffi::CStr;

pub fn info(message: &str, fields: &[(&str, String)]) {
    log("INFO", message, fields);
}

pub fn warn(message: &str, fields: &[(&str, String)]) {
    log("WARN", message, fields);
}

pub fn error(message: &str, fields: &[(&str, String)]) {
    log("ERROR", message, fields);
}

fn log(level: &str, message: &str, fields: &[(&str, String)]) {
    let mut line = format!(
        "ts={} level={} msg={}",
        format_timestamp_utc(),
        level,
        escape_value(message)
    );

    for (key, value) in fields {
        line.push(' ');
        line.push_str(key);
        line.push('=');
        line.push_str(&escape_value(value));
    }

    eprintln!("{line}");
}

fn escape_value(value: &str) -> String {
    if value.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b':' | b'/')
    }) {
        return value.to_string();
    }

    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");

    format!("\"{escaped}\"")
}

fn format_timestamp_utc() -> String {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let clock_result = unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut now) };
    if clock_result != 0 {
        return "1970-01-01T00:00:00Z".to_string();
    }

    let mut utc = unsafe { std::mem::zeroed::<libc::tm>() };
    let gmtime_result = unsafe { libc::gmtime_r(&now.tv_sec, &mut utc) };
    if gmtime_result.is_null() {
        return "1970-01-01T00:00:00Z".to_string();
    }

    let mut buffer = [0 as libc::c_char; 32];
    let written = unsafe {
        libc::strftime(
            buffer.as_mut_ptr(),
            buffer.len(),
            c"%Y-%m-%dT%H:%M:%SZ".as_ptr(),
            &utc,
        )
    };
    if written == 0 {
        return "1970-01-01T00:00:00Z".to_string();
    }

    unsafe { CStr::from_ptr(buffer.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}
