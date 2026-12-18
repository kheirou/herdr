use std::io::Write;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc, Arc,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use interprocess::os::windows::named_pipe::{
    pipe_mode::Bytes, DuplexPipeStream, PipeListenerOptions,
};
use interprocess::ConnectWaitMode;

static NEXT_WARM_PIPE_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) struct WarmShellActivation {
    pub(crate) cwd: PathBuf,
    pub(crate) workspace_id: String,
    pub(crate) tab_id: String,
    pub(crate) pane_id: String,
}

pub(crate) struct WarmShellActivator {
    pipe_name: String,
    tx: Option<mpsc::Sender<Vec<u8>>>,
    connected: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
}

impl WarmShellActivator {
    pub(crate) fn create(pane_raw_id: u32) -> std::io::Result<Self> {
        let seq = NEXT_WARM_PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0);
        let pipe_name = format!(
            "herdr-warm-{}-{pane_raw_id}-{seq}-{nonce:x}",
            std::process::id()
        );
        let pipe_path = format!(r"\\.\pipe\{pipe_name}");
        let security_descriptor = super::local_server_security_descriptor()?;
        let listener = PipeListenerOptions::new()
            .path(pipe_path.as_str())
            .input_buffer_size_hint(4096)
            .output_buffer_size_hint(4096)
            .security_descriptor(Some(security_descriptor))
            .create_duplex::<Bytes>()?;

        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let connected = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));

        let thread_connected = Arc::clone(&connected);
        let thread_cancelled = Arc::clone(&cancelled);
        crate::thread_spawn::spawn_named("herdr-warm-pipe", move || {
            let Ok(mut stream) = listener.accept() else {
                return;
            };
            thread_connected.store(true, Ordering::Release);
            if thread_cancelled.load(Ordering::Acquire) {
                return;
            }
            if let Ok(payload) = rx.recv() {
                if !thread_cancelled.load(Ordering::Acquire) {
                    let _ = stream.write_all(&payload);
                    let _ = stream.flush();
                }
            }
        })?;

        Ok(Self {
            pipe_name,
            tx: Some(tx),
            connected,
            cancelled,
        })
    }

    pub(crate) fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    pub(crate) fn activate(mut self, activation: WarmShellActivation) {
        let payload = encode_warm_activation_payload(&activation);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(payload);
        }
    }

    fn cancel_inner(&mut self) {
        if self.cancelled.swap(true, Ordering::AcqRel) {
            return;
        }
        // Drop the sender so a connected shell unblocks with EOF and exits.
        self.tx.take();
        if !self.connected.load(Ordering::Acquire) {
            // Wake the blocked accept() thread so it exits without leaking.
            let pipe_path = format!(r"\\.\pipe\{}", self.pipe_name);
            let _ = DuplexPipeStream::<Bytes>::connect_by_path_with_wait_mode(
                pipe_path.as_str(),
                ConnectWaitMode::Timeout(Duration::from_millis(50)),
            );
        }
    }
}

impl Drop for WarmShellActivator {
    fn drop(&mut self) {
        if self.tx.is_some() {
            self.cancel_inner();
        }
    }
}

pub(crate) fn encode_warm_activation_payload(activation: &WarmShellActivation) -> Vec<u8> {
    let mut out = String::new();
    out.push_str(&BASE64.encode(activation.cwd.to_string_lossy().as_bytes()));
    for (key, value) in [
        (
            crate::integration::HERDR_WORKSPACE_ID_ENV_VAR,
            activation.workspace_id.as_str(),
        ),
        (
            crate::integration::HERDR_TAB_ID_ENV_VAR,
            activation.tab_id.as_str(),
        ),
        (
            crate::integration::HERDR_PANE_ID_ENV_VAR,
            activation.pane_id.as_str(),
        ),
    ] {
        out.push('\n');
        out.push_str(&BASE64.encode(key.as_bytes()));
        out.push(':');
        out.push_str(&BASE64.encode(value.as_bytes()));
    }
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    #[test]
    fn encode_warm_activation_payload_round_trips_special_paths_and_env() {
        let activation = WarmShellActivation {
            cwd: PathBuf::from(r"C:\Users\o'neil\dev=repo\with spaces"),
            workspace_id: "w1".into(),
            tab_id: "w1:t2".into(),
            pane_id: "w1:p3".into(),
        };
        let raw = String::from_utf8(encode_warm_activation_payload(&activation)).unwrap();
        let lines: Vec<&str> = raw.split('\n').collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(
            String::from_utf8(BASE64.decode(lines[0]).unwrap()).unwrap(),
            r"C:\Users\o'neil\dev=repo\with spaces"
        );
        let pairs: Vec<(String, String)> = lines[1..]
            .iter()
            .map(|line| {
                let (k, v) = line.split_once(':').unwrap();
                (
                    String::from_utf8(BASE64.decode(k).unwrap()).unwrap(),
                    String::from_utf8(BASE64.decode(v).unwrap()).unwrap(),
                )
            })
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("HERDR_WORKSPACE_ID".into(), "w1".into()),
                ("HERDR_TAB_ID".into(), "w1:t2".into()),
                ("HERDR_PANE_ID".into(), "w1:p3".into()),
            ]
        );
    }

    #[test]
    fn warm_shell_activator_delivers_payload_to_connected_client() {
        let activator = WarmShellActivator::create(42).unwrap();
        let pipe_path = format!(r"\\.\pipe\{}", activator.pipe_name());
        let mut client = DuplexPipeStream::<Bytes>::connect_by_path_with_wait_mode(
            pipe_path.as_str(),
            ConnectWaitMode::Timeout(Duration::from_secs(2)),
        )
        .unwrap();
        activator.activate(WarmShellActivation {
            cwd: PathBuf::from(r"C:\Dev\GitHub"),
            workspace_id: "w1".into(),
            tab_id: "w1:t2".into(),
            pane_id: "w1:p9".into(),
        });
        let mut received = Vec::new();
        client.read_to_end(&mut received).unwrap();
        assert!(!received.is_empty());
    }

    #[test]
    fn warm_shell_activator_drop_unblocks_and_closes_without_payload() {
        let activator = WarmShellActivator::create(43).unwrap();
        let pipe_path = format!(r"\\.\pipe\{}", activator.pipe_name());
        let mut client = DuplexPipeStream::<Bytes>::connect_by_path_with_wait_mode(
            pipe_path.as_str(),
            ConnectWaitMode::Timeout(Duration::from_secs(2)),
        )
        .unwrap();
        drop(activator);
        let mut received = Vec::new();
        client.read_to_end(&mut received).unwrap();
        assert!(received.is_empty());
    }
}
