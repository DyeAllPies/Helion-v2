// src/runtime_client.rs — UDS client to helion-runtime. Mirrors
// internal/runtime/rust_client.go's framing exactly (see
// proto/runtime.proto's header comment): one request/response pair per
// connection, [4-byte be msg_type][4-byte be len][payload].
//
// GPU device allocation (rust_client.go's CUDA_VISIBLE_DEVICES stamping)
// and artifact staging are handled by the Dispatch handler (server.rs)
// before a request reaches this client, not here.
//
// `Clone` is derived so a service job's background dispatch task
// (server.rs's `run_and_report_service`, #102) can hold its own client
// instance independent of the one used for synchronous/batch dispatch —
// cheap, since cloning just copies the socket path string.

use crate::runtime_proto::{CancelRequest, CancelResponse, RunRequest, RunResponse};
use anyhow::{bail, Result};
use prost::Message;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

const MSG_RUN_REQUEST: u32 = 1;
const MSG_RUN_RESPONSE: u32 = 2;
const MSG_CANCEL_REQUEST: u32 = 3;
const MSG_CANCEL_RESPONSE: u32 = 4;
const MAX_FRAME_BYTES: u32 = 64 * 1024 * 1024;

#[derive(Clone)]
pub struct RuntimeClient {
    socket_path: String,
}

impl RuntimeClient {
    pub fn new(socket_path: impl Into<String>) -> Self {
        Self {
            socket_path: socket_path.into(),
        }
    }

    pub async fn run(&self, req: RunRequest) -> Result<RunResponse> {
        let mut stream = UnixStream::connect(&self.socket_path).await?;
        write_frame(&mut stream, MSG_RUN_REQUEST, &req.encode_to_vec()).await?;
        let (msg_type, payload) = read_frame(&mut stream).await?;
        if msg_type != MSG_RUN_RESPONSE {
            bail!("runtime: unexpected msg_type {msg_type} (want {MSG_RUN_RESPONSE})");
        }
        Ok(RunResponse::decode(payload.as_slice())?)
    }

    pub async fn cancel(&self, job_id: &str) -> Result<CancelResponse> {
        let mut stream = UnixStream::connect(&self.socket_path).await?;
        let req = CancelRequest {
            job_id: job_id.to_string(),
        };
        write_frame(&mut stream, MSG_CANCEL_REQUEST, &req.encode_to_vec()).await?;
        let (msg_type, payload) = read_frame(&mut stream).await?;
        if msg_type != MSG_CANCEL_RESPONSE {
            bail!("runtime: unexpected msg_type {msg_type} (want {MSG_CANCEL_RESPONSE})");
        }
        Ok(CancelResponse::decode(payload.as_slice())?)
    }
}

async fn read_frame(stream: &mut UnixStream) -> Result<(u32, Vec<u8>)> {
    let mut hdr = [0u8; 8];
    stream.read_exact(&mut hdr).await?;
    let msg_type = u32::from_be_bytes(hdr[0..4].try_into().unwrap());
    let length = u32::from_be_bytes(hdr[4..8].try_into().unwrap());
    if length > MAX_FRAME_BYTES {
        bail!("frame too large: {length} bytes");
    }
    let mut payload = vec![0u8; length as usize];
    stream.read_exact(&mut payload).await?;
    Ok((msg_type, payload))
}

async fn write_frame(stream: &mut UnixStream, msg_type: u32, payload: &[u8]) -> Result<()> {
    let mut hdr = [0u8; 8];
    hdr[0..4].copy_from_slice(&msg_type.to_be_bytes());
    hdr[4..8].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    stream.write_all(&hdr).await?;
    stream.write_all(payload).await?;
    Ok(())
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::runtime_proto::ResourceLimits;
    use tokio::net::UnixListener;

    fn temp_socket(name: &str) -> String {
        std::env::temp_dir()
            .join(format!(
                "helion-node-test-{name}-{}.sock",
                std::process::id()
            ))
            .to_string_lossy()
            .into_owned()
    }

    #[tokio::test]
    async fn run_round_trips_through_fake_runtime() {
        let path = temp_socket("run");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (msg_type, payload) = read_frame(&mut stream).await.unwrap();
            assert_eq!(msg_type, MSG_RUN_REQUEST);
            let req = RunRequest::decode(payload.as_slice()).unwrap();
            assert_eq!(req.job_id, "job-1");
            let resp = RunResponse {
                job_id: req.job_id,
                exit_code: 0,
                ..Default::default()
            };
            write_frame(&mut stream, MSG_RUN_RESPONSE, &resp.encode_to_vec())
                .await
                .unwrap();
        });

        let client = RuntimeClient::new(&path);
        let resp = client
            .run(RunRequest {
                job_id: "job-1".into(),
                command: "/bin/echo".into(),
                limits: Some(ResourceLimits::default()),
                ..Default::default()
            })
            .await
            .unwrap();

        assert_eq!(resp.exit_code, 0);
        server.await.unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn cancel_round_trips_through_fake_runtime() {
        let path = temp_socket("cancel");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (msg_type, payload) = read_frame(&mut stream).await.unwrap();
            assert_eq!(msg_type, MSG_CANCEL_REQUEST);
            let req = CancelRequest::decode(payload.as_slice()).unwrap();
            assert_eq!(req.job_id, "job-1");
            let resp = CancelResponse {
                ok: true,
                error: String::new(),
            };
            write_frame(&mut stream, MSG_CANCEL_RESPONSE, &resp.encode_to_vec())
                .await
                .unwrap();
        });

        let client = RuntimeClient::new(&path);
        let resp = client.cancel("job-1").await.unwrap();
        assert!(resp.ok);
        server.await.unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn run_rejects_unexpected_msg_type() {
        let path = temp_socket("badtype");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (_msg_type, _payload) = read_frame(&mut stream).await.unwrap();
            write_frame(&mut stream, 99, &[]).await.unwrap();
        });

        let client = RuntimeClient::new(&path);
        let err = client
            .run(RunRequest {
                job_id: "x".into(),
                ..Default::default()
            })
            .await;
        assert!(err.is_err());
        server.await.unwrap();
        let _ = std::fs::remove_file(&path);
    }
}
