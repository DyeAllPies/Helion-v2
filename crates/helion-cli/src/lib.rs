//! The two command-line clients of the coordinator, as library functions so
//! tests drive them without spawning a process or touching the process
//! environment: [`run::run`] (`helion-run`) and [`issue::run`]
//! (`helion-issue-op-cert`). Arguments, messages and exit codes follow the Go
//! programs in `cmd/`.

use std::error::Error as StdError;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::Path;

pub mod flags;
pub mod issue;
mod no_proxy;
pub mod p12_file;
pub mod run;
pub mod tls;

/// The process-global side effects a program depends on.
pub struct Deps<'a> {
    /// An environment variable; unset reads as `""`.
    pub env: &'a dyn Fn(&str) -> String,
    pub read_file: &'a dyn Fn(&Path) -> io::Result<Vec<u8>>,
    pub write_file: &'a dyn Fn(&Path, &[u8]) -> io::Result<()>,
    pub new_client: &'a dyn Fn(&tls::ClientSpec) -> Result<reqwest::Client, String>,
    pub stdout: &'a mut dyn Write,
    pub stderr: &'a mut dyn Write,
}

/// Runs one program against the real process and returns its exit code.
pub fn run_process<F>(program: F) -> i32
where
    F: for<'d> FnOnce(
        &'d [OsString],
        &'d mut Deps<'_>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = i32> + 'd>>,
{
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let env = |key: &str| {
        std::env::var_os(key)
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let read_file = |path: &Path| std::fs::read(path);
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let mut deps = Deps {
        env: &env,
        read_file: &read_file,
        write_file: &p12_file::write_p12,
        new_client: &tls::new_client,
        stdout: &mut stdout,
        // Not locked: the TLS layer writes its warnings to stderr itself.
        stderr: &mut stderr,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    match runtime {
        Ok(runtime) => runtime.block_on(program(&args, &mut deps)),
        Err(err) => {
            eprintln!("start runtime: {err}");
            1
        }
    }
}

/// An error with its `source()` chain, so the TLS cause of a failed request
/// is visible.
pub(crate) fn error_chain(err: &dyn StdError) -> String {
    let mut out = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        out.push_str(": ");
        out.push_str(&cause.to_string());
        source = cause.source();
    }
    out
}

/// The first JSON value of `body` as a `T`, ignoring what follows it, as Go's
/// `json.Decoder` does. Anything but an object or `null` is an error, and
/// `null` is a `T` with every field empty.
pub(crate) fn decode_first<T>(body: &[u8]) -> Result<T, String>
where
    T: serde::de::DeserializeOwned + Default,
{
    use serde::Deserialize as _;
    let mut de = serde_json::Deserializer::from_slice(body);
    match serde_json::Value::deserialize(&mut de).map_err(|e| e.to_string())? {
        serde_json::Value::Null => Ok(T::default()),
        value @ serde_json::Value::Object(_) => {
            serde_json::from_value(value).map_err(|e| e.to_string())
        }
        _ => Err("the response is not a JSON object".to_string()),
    }
}
