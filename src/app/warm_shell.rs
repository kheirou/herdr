#[cfg(windows)]
use std::path::PathBuf;
#[cfg(windows)]
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
#[cfg(windows)]
use std::time::{Duration, Instant};

#[cfg(windows)]
use tokio::sync::{mpsc, Notify};
#[cfg(windows)]
use tracing::{debug, warn};

#[cfg(windows)]
use crate::events::AppEvent;
use crate::layout::PaneId;
#[cfg(windows)]
use crate::render_signal::RenderSignal;
#[cfg(windows)]
use crate::terminal::TerminalRuntime;

#[cfg(windows)]
const WARM_SPAWN_RETRY_BACKOFF: Duration = Duration::from_secs(5);

#[cfg(windows)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WarmShellSpec {
    pub(crate) default_shell: String,
    pub(crate) shell_mode: crate::config::ShellModeConfig,
    pub(crate) scrollback_limit_bytes: usize,
}

#[cfg(windows)]
pub(crate) struct WarmShellRequest {
    pub(crate) spec: WarmShellSpec,
    pub(crate) rows: u16,
    pub(crate) cols: u16,
    pub(crate) host_terminal_theme: crate::terminal_theme::TerminalTheme,
    pub(crate) host_terminal_appearance: Option<crate::terminal_theme::HostAppearance>,
    pub(crate) events: mpsc::Sender<AppEvent>,
    pub(crate) render_notify: Arc<Notify>,
    pub(crate) render_dirty: Arc<RenderSignal>,
}

#[cfg(windows)]
struct WarmShellEntry {
    spec: WarmShellSpec,
    pane_id: PaneId,
    rows: u16,
    cols: u16,
    host_terminal_theme: crate::terminal_theme::TerminalTheme,
    host_terminal_appearance: Option<crate::terminal_theme::HostAppearance>,
    runtime: TerminalRuntime,
    activator: crate::platform::WarmShellActivator,
}

#[cfg(windows)]
enum WarmShellSlot {
    Empty,
    Spawning {
        generation: u64,
        pane_id: PaneId,
        spec: WarmShellSpec,
    },
    Ready(Box<WarmShellEntry>),
}

#[cfg(windows)]
struct WarmShellPoolInner {
    enabled: bool,
    generation: u64,
    backoff_until: Option<Instant>,
    slot: WarmShellSlot,
}

#[cfg(windows)]
pub(crate) struct WarmShellPool {
    inner: Arc<Mutex<WarmShellPoolInner>>,
    /// Fast-path flag: true when a warm shell is either spawning or ready, or the pool is disabled.
    /// Avoids locking on idle server loop ticks.
    occupied_or_disabled: Arc<AtomicBool>,
}

#[cfg(windows)]
impl WarmShellPool {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            inner: Arc::new(Mutex::new(WarmShellPoolInner {
                enabled,
                generation: 0,
                backoff_until: None,
                slot: WarmShellSlot::Empty,
            })),
            occupied_or_disabled: Arc::new(AtomicBool::new(!enabled)),
        }
    }

    pub(crate) fn ensure_warming(&self, request: WarmShellRequest) {
        if self.occupied_or_disabled.load(Ordering::Acquire) {
            return;
        }
        let shell_config =
            crate::pane::PaneShellConfig::new(&request.spec.default_shell, request.spec.shell_mode);
        if !crate::pane::uses_windows_powershell_pane_shell(shell_config) {
            return;
        }
        let Ok(tokio_handle) = tokio::runtime::Handle::try_current() else {
            return;
        };

        let (generation, pane_id, stale_entry) = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !inner.enabled {
                self.occupied_or_disabled.store(true, Ordering::Release);
                return;
            }
            if inner
                .backoff_until
                .is_some_and(|deadline| Instant::now() < deadline)
            {
                return;
            }
            let stale_entry = match &inner.slot {
                WarmShellSlot::Spawning { spec, .. } if *spec == request.spec => {
                    self.occupied_or_disabled.store(true, Ordering::Release);
                    return;
                }
                WarmShellSlot::Ready(entry) if entry.spec == request.spec => {
                    self.occupied_or_disabled.store(true, Ordering::Release);
                    return;
                }
                WarmShellSlot::Ready(_) => {
                    let prev = std::mem::replace(&mut inner.slot, WarmShellSlot::Empty);
                    match prev {
                        WarmShellSlot::Ready(entry) => Some(entry),
                        _ => None,
                    }
                }
                WarmShellSlot::Spawning { .. } | WarmShellSlot::Empty => None,
            };
            inner.generation = inner.generation.wrapping_add(1);
            let generation = inner.generation;
            let pane_id = PaneId::alloc();
            inner.slot = WarmShellSlot::Spawning {
                generation,
                pane_id,
                spec: request.spec.clone(),
            };
            self.occupied_or_disabled.store(true, Ordering::Release);
            (generation, pane_id, stale_entry)
        };

        if let Some(entry) = stale_entry {
            shutdown_entry_async(entry);
        }

        let inner_ref = Arc::clone(&self.inner);
        let occupied = Arc::clone(&self.occupied_or_disabled);
        let spawn_handle = tokio_handle.clone();
        tokio_handle.spawn_blocking(move || {
            let _rt_guard = spawn_handle.enter();
            let standby_cwd = neutral_standby_cwd();
            let activator = match crate::platform::WarmShellActivator::create(pane_id.raw()) {
                Ok(activator) => activator,
                Err(err) => {
                    warn!(pane = pane_id.raw(), err = %err, "failed to create warm shell pipe");
                    mark_spawn_failed(&inner_ref, &occupied, generation);
                    return;
                }
            };
            let shell_config = crate::pane::PaneShellConfig::new(
                &request.spec.default_shell,
                request.spec.shell_mode,
            );
            let runtime = match TerminalRuntime::spawn_warm_powershell(
                pane_id,
                request.rows,
                request.cols,
                standby_cwd,
                request.spec.scrollback_limit_bytes,
                request.host_terminal_theme,
                request.host_terminal_appearance,
                shell_config,
                activator.pipe_name(),
                request.events,
                request.render_notify,
                request.render_dirty,
            ) {
                Ok(runtime) => runtime,
                Err(err) => {
                    warn!(pane = pane_id.raw(), err = %err, "failed to spawn warm standby shell");
                    drop(activator);
                    mark_spawn_failed(&inner_ref, &occupied, generation);
                    return;
                }
            };

            let entry = Box::new(WarmShellEntry {
                spec: request.spec,
                pane_id,
                rows: request.rows,
                cols: request.cols,
                host_terminal_theme: request.host_terminal_theme,
                host_terminal_appearance: request.host_terminal_appearance,
                runtime,
                activator,
            });

            let discarded = {
                let mut inner = inner_ref
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if inner.enabled
                    && inner.generation == generation
                    && matches!(
                        inner.slot,
                        WarmShellSlot::Spawning {
                            generation: current_gen,
                            ..
                        } if current_gen == generation
                    )
                {
                    inner.slot = WarmShellSlot::Ready(entry);
                    inner.backoff_until = None;
                    debug!(pane = pane_id.raw(), "warm standby shell ready");
                    None
                } else {
                    Some(entry)
                }
            };

            if let Some(entry) = discarded {
                drop(entry.activator);
                entry.runtime.shutdown();
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn claim(
        &self,
        spec: &WarmShellSpec,
        rows: u16,
        cols: u16,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        host_terminal_appearance: Option<crate::terminal_theme::HostAppearance>,
        activation: crate::platform::WarmShellActivation,
    ) -> Option<(PaneId, TerminalRuntime)> {
        let entry = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !inner.enabled {
                return None;
            }
            let WarmShellSlot::Ready(_) = &inner.slot else {
                return None;
            };
            let prev = std::mem::replace(&mut inner.slot, WarmShellSlot::Empty);
            self.occupied_or_disabled.store(false, Ordering::Release);
            match prev {
                WarmShellSlot::Ready(entry) => entry,
                _ => return None,
            }
        };

        if entry.spec != *spec || !entry.runtime.is_alive() {
            debug!(
                pane = entry.pane_id.raw(),
                spec_match = entry.spec == *spec,
                alive = entry.runtime.is_alive(),
                "discarding unusable warm standby shell"
            );
            shutdown_entry_async(entry);
            return None;
        }

        let normalized_cwd = crate::platform::normalize_cwd_for_launch(&activation.cwd);
        if (entry.rows, entry.cols) != (rows, cols) {
            entry.runtime.resize(rows, cols, 0, 0);
        }
        if entry.host_terminal_theme != host_terminal_theme {
            entry.runtime.apply_host_terminal_theme(host_terminal_theme);
        }
        if entry.host_terminal_appearance != host_terminal_appearance {
            entry
                .runtime
                .apply_host_terminal_appearance(host_terminal_appearance);
        }
        entry.runtime.seed_reported_cwd(normalized_cwd.clone());
        entry
            .activator
            .activate(crate::platform::WarmShellActivation {
                cwd: normalized_cwd,
                workspace_id: activation.workspace_id,
                tab_id: activation.tab_id,
                pane_id: activation.pane_id,
            });
        debug!(pane = entry.pane_id.raw(), "claimed warm standby shell");
        Some((entry.pane_id, entry.runtime))
    }

    pub(crate) fn handle_pane_died(&self, pane_id: PaneId) -> bool {
        let dead_entry = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &inner.slot {
                WarmShellSlot::Ready(entry) if entry.pane_id == pane_id => {
                    let prev = std::mem::replace(&mut inner.slot, WarmShellSlot::Empty);
                    inner.backoff_until = Some(Instant::now() + WARM_SPAWN_RETRY_BACKOFF);
                    self.occupied_or_disabled
                        .store(!inner.enabled, Ordering::Release);
                    match prev {
                        WarmShellSlot::Ready(entry) => Some(entry),
                        _ => None,
                    }
                }
                WarmShellSlot::Spawning {
                    pane_id: spawning_id,
                    ..
                } if *spawning_id == pane_id => {
                    inner.generation = inner.generation.wrapping_add(1);
                    inner.slot = WarmShellSlot::Empty;
                    inner.backoff_until = Some(Instant::now() + WARM_SPAWN_RETRY_BACKOFF);
                    self.occupied_or_disabled
                        .store(!inner.enabled, Ordering::Release);
                    return true;
                }
                _ => return false,
            }
        };
        if let Some(entry) = dead_entry {
            shutdown_entry_async(entry);
            return true;
        }
        false
    }

    pub(crate) fn invalidate(&self) {
        let stale = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.generation = inner.generation.wrapping_add(1);
            inner.backoff_until = None;
            let prev = std::mem::replace(&mut inner.slot, WarmShellSlot::Empty);
            self.occupied_or_disabled
                .store(!inner.enabled, Ordering::Release);
            match prev {
                WarmShellSlot::Ready(entry) => Some(entry),
                _ => None,
            }
        };
        if let Some(entry) = stale {
            shutdown_entry_async(entry);
        }
    }

    pub(crate) fn shutdown(&self) {
        let stale = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.enabled = false;
            inner.generation = inner.generation.wrapping_add(1);
            inner.backoff_until = None;
            self.occupied_or_disabled.store(true, Ordering::Release);
            let prev = std::mem::replace(&mut inner.slot, WarmShellSlot::Empty);
            match prev {
                WarmShellSlot::Ready(entry) => Some(entry),
                _ => None,
            }
        };
        if let Some(entry) = stale {
            drop(entry.activator);
            entry.runtime.shutdown();
        }
    }
}

#[cfg(windows)]
impl Drop for WarmShellPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(windows)]
fn mark_spawn_failed(
    inner_ref: &Arc<Mutex<WarmShellPoolInner>>,
    occupied: &Arc<AtomicBool>,
    generation: u64,
) {
    let mut inner = inner_ref
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if inner.generation == generation && matches!(inner.slot, WarmShellSlot::Spawning { .. }) {
        inner.slot = WarmShellSlot::Empty;
        inner.backoff_until = Some(Instant::now() + WARM_SPAWN_RETRY_BACKOFF);
        occupied.store(!inner.enabled, Ordering::Release);
    }
}

#[cfg(windows)]
fn shutdown_entry_async(entry: Box<WarmShellEntry>) {
    drop(entry.activator);
    let runtime = entry.runtime;
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(move || runtime.shutdown());
    } else {
        runtime.shutdown();
    }
}

#[cfg(windows)]
fn neutral_standby_cwd() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from(r"C:\"))
}

#[cfg(not(windows))]
pub(crate) struct WarmShellPool;

#[cfg(not(windows))]
impl WarmShellPool {
    pub(crate) fn new(_enabled: bool) -> Self {
        Self
    }

    pub(crate) fn handle_pane_died(&self, _pane_id: PaneId) -> bool {
        false
    }

    pub(crate) fn invalidate(&self) {}

    pub(crate) fn shutdown(&self) {}
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use bytes::Bytes;

    fn test_powershell_spec() -> WarmShellSpec {
        WarmShellSpec {
            default_shell: "powershell.exe".into(),
            shell_mode: crate::config::ShellModeConfig::NonLogin,
            scrollback_limit_bytes: 1024 * 1024,
        }
    }

    fn test_request(spec: WarmShellSpec) -> (WarmShellRequest, mpsc::Receiver<AppEvent>) {
        let (events, rx) = mpsc::channel(64);
        (
            WarmShellRequest {
                spec,
                rows: 24,
                cols: 80,
                host_terminal_theme: crate::terminal_theme::TerminalTheme::default(),
                host_terminal_appearance: None,
                events,
                render_notify: Arc::new(Notify::new()),
                render_dirty: Arc::new(RenderSignal::new()),
            },
            rx,
        )
    }

    async fn wait_for_ready(pool: &WarmShellPool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let ready = matches!(
                pool.inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .slot,
                WarmShellSlot::Ready(_)
            );
            if ready {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("warm shell did not become ready within timeout");
    }

    #[tokio::test]
    async fn disabled_pool_does_not_spawn_or_claim() {
        let pool = WarmShellPool::new(false);
        let spec = test_powershell_spec();
        let (req, _rx) = test_request(spec.clone());
        pool.ensure_warming(req);
        assert!(pool
            .claim(
                &spec,
                24,
                80,
                crate::terminal_theme::TerminalTheme::default(),
                None,
                crate::platform::WarmShellActivation {
                    cwd: std::env::temp_dir(),
                    workspace_id: "w1".into(),
                    tab_id: "w1:t2".into(),
                    pane_id: "w1:p2".into(),
                },
            )
            .is_none());
    }

    #[tokio::test]
    async fn warm_shell_claim_applies_cwd_and_herdr_identity_env() {
        let pool = WarmShellPool::new(true);
        let spec = test_powershell_spec();
        let (req, _rx) = test_request(spec.clone());
        pool.ensure_warming(req);
        wait_for_ready(&pool).await;

        let target_dir = std::env::temp_dir().join(format!(
            "herdr-warm-claim-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&target_dir).unwrap();
        let expected_cwd = crate::platform::normalize_cwd_for_launch(&target_dir);

        let (_pane_id, runtime) = pool
            .claim(
                &spec,
                24,
                80,
                crate::terminal_theme::TerminalTheme::default(),
                None,
                crate::platform::WarmShellActivation {
                    cwd: target_dir.clone(),
                    workspace_id: "w7".into(),
                    tab_id: "w7:t3".into(),
                    pane_id: "w7:p9".into(),
                },
            )
            .expect("ready warm shell should be claimed");

        assert_eq!(runtime.cwd().as_deref(), Some(expected_cwd.as_path()));

        let marker = "HERDR_WARM_OK_w7_t3_p9";
        let probe = format!(
            "Write-Output ('{marker}|' + $env:HERDR_WORKSPACE_ID + '|' + $env:HERDR_TAB_ID + '|' + $env:HERDR_PANE_ID + '|' + (Get-Location).Path)\r"
        );
        runtime.try_send_bytes(Bytes::from(probe)).unwrap();

        let expected_needle = format!("{marker}|w7|w7:t3|w7:p9");
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut matched = false;
        while Instant::now() < deadline {
            let text = runtime.visible_text();
            if text.contains(&expected_needle)
                && text.to_ascii_lowercase().contains(
                    &expected_cwd
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .to_ascii_lowercase(),
                )
            {
                matched = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let final_text = runtime.visible_text();
        runtime.shutdown();
        pool.shutdown();
        let _ = std::fs::remove_dir_all(&target_dir);
        assert!(
            matched,
            "expected warm shell output containing {expected_needle:?} and dir {:?}, got:\n{final_text}",
            expected_cwd
        );
    }

    #[tokio::test]
    async fn invalidate_discards_ready_warm_shell() {
        let pool = WarmShellPool::new(true);
        let spec = test_powershell_spec();
        let (req, _rx) = test_request(spec.clone());
        pool.ensure_warming(req);
        wait_for_ready(&pool).await;

        pool.invalidate();
        assert!(pool
            .claim(
                &spec,
                24,
                80,
                crate::terminal_theme::TerminalTheme::default(),
                None,
                crate::platform::WarmShellActivation {
                    cwd: std::env::temp_dir(),
                    workspace_id: "w1".into(),
                    tab_id: "w1:t2".into(),
                    pane_id: "w1:p2".into(),
                },
            )
            .is_none());
        pool.shutdown();
    }
}
