//! Private, per-request handoff from the sibling CLI. No PATH search, shell,
//! daemon config access, or credential in GUI state.
use std::{
    io::{ErrorKind, Read},
    os::fd::AsRawFd,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use llmux_islands_core::SecretString;
use serde::Deserialize;
use zeroize::Zeroizing;

const MAX_RESPONSE: usize = 8192;

pub(crate) fn load(port: u16) -> Option<SecretString> {
    load_from(
        &crate::desktop::sibling_cli().ok()?,
        port,
        Duration::from_secs(4),
    )
}

fn load_from(cli: &Path, port: u16, timeout: Duration) -> Option<SecretString> {
    let mut child = Command::new(cli)
        .args(["islands-connection", "--port", &port.to_string()])
        .env_remove("LLMUX_API_KEY")
        .env_remove("LLMUX_URL")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let result = read_handoff(&mut child, port, Instant::now() + timeout);
    if result.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn read_handoff(child: &mut Child, port: u16, deadline: Instant) -> Option<SecretString> {
    let mut stdout = child.stdout.take()?;
    // SAFETY: the owned, freshly created pipe remains open throughout fcntl.
    // Nonblocking reads keep the deadline effective even for partial output.
    if unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
        return None;
    }
    let mut data = Zeroizing::new(vec![0; MAX_RESPONSE + 1]);
    let mut used = 0;
    while Instant::now() < deadline {
        match stdout.read(&mut data[used..]) {
            Ok(0) => {
                if let Some(status) = child.try_wait().ok()? {
                    return if status.success() {
                        parse_handoff(&data[..used], port)
                    } else {
                        None
                    };
                }
            }
            Ok(n) => {
                used += n;
                if used > MAX_RESPONSE {
                    return None;
                }
                continue;
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(_) => return None,
        }
        thread::sleep(Duration::from_millis(5));
    }
    None
}

fn parse_handoff(data: &[u8], port: u16) -> Option<SecretString> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Handoff<'a> {
        endpoint: &'a str,
        api_key: &'a str,
    }
    let value: Handoff<'_> = serde_json::from_slice(data).ok()?;
    (value.endpoint == format!("http://127.0.0.1:{port}")
        && (1..=4096).contains(&value.api_key.len())
        && value.api_key.bytes().all(|byte| byte.is_ascii_graphic()))
    .then(|| SecretString::new(value.api_key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, fs, os::unix::fs::PermissionsExt};

    #[test]
    fn only_the_exact_local_endpoint_and_a_bounded_key_are_accepted() {
        let valid = br#"{"endpoint":"http://127.0.0.1:3456","api_key":"test-only"}"#;
        assert_eq!(
            parse_handoff(valid, 3456).unwrap().expose_secret(),
            "test-only"
        );
        assert!(parse_handoff(valid, 3457).is_none());
        for input in [
            r#"{"endpoint":"http://other.example:3456","api_key":"test-only"}"#,
            r#"{"endpoint":"http://127.0.0.1:3456","api_key":""}"#,
            r#"{"endpoint":"http://127.0.0.1:3456","api_key":"bad\r\nheader"}"#,
            r#"{"endpoint":"http://127.0.0.1:3456","api_key":"test","accounts":[]}"#,
        ] {
            assert!(parse_handoff(input.as_bytes(), 3456).is_none());
        }
        let oversized = serde_json::json!({
            "endpoint": "http://127.0.0.1:3456",
            "api_key": "a".repeat(4097),
        });
        assert!(parse_handoff(oversized.to_string().as_bytes(), 3456).is_none());
    }

    #[test]
    fn private_pipe_checks_argv_exit_size_and_timeout() {
        let dir = env::temp_dir().join(format!("llmux-handoff-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let cli = dir.join("llmux");
        let run = |end: &str, timeout| {
            fs::write(&cli, format!(
                "#!/bin/sh\n[ \"$*\" = 'islands-connection --port 3456' ] || exit 1\n\
                 printf '%s' '{{\"endpoint\":\"http://127.0.0.1:3456\",\"api_key\":\"test-only\"}}'\n{end}\n"
            )).unwrap();
            fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
            load_from(&cli, 3456, timeout)
        };
        let limit = Duration::from_secs(2);
        assert_eq!(run("exit 0", limit).unwrap().expose_secret(), "test-only");
        assert!(run("exit 1", limit).is_none());
        assert!(run("printf '%9000s' ' '", limit).is_none());
        let start = Instant::now();
        assert!(run("exec sleep 10", Duration::from_millis(100)).is_none());
        assert!(start.elapsed() < limit);
        fs::remove_file(cli).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
