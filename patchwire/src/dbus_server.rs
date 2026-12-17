use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tracing::{info, warn};
use zbus::{connection, interface, object_server::SignalEmitter, zvariant::Type};

use crate::{
    graph::Graph,
    messages::{PwCommand, PwEvent, SinkLinkStatus},
    state::State,
};

/// The data every D-Bus method handler needs access to.
/// Sits behind Arc<Mutex<>> so it can be shared between the interface methods
/// (called by zbus on incoming D-Bus calls) and the event loop (which handles
/// PipeWire events).
pub struct PatchwireInterface {
    pub state: Arc<Mutex<State>>,
    pub graph: Arc<Mutex<Graph>>,
    pub cmd_tx: pipewire::channel::Sender<PwCommand>,
    pub default_sink: Arc<Mutex<Option<String>>>,
    pub statuses: Arc<Mutex<HashMap<String, SinkLinkStatus>>>,
}

/// SinkInfo is the struct returned by ListSinks over D-Bus
/// zbus will serialize this automatically via serde
#[derive(Debug, Serialize, Deserialize, Type)]
pub struct SinkInfo {
    pub name: String,
    pub description: String,
    pub is_default: bool,
    /// Whether PipeWire links currently exist for this sink
    pub is_linked: bool,
    /// Whether routing to this sink is desired (persisted)
    pub is_enabled: bool,
    /// Why the sink could not be linked, if linking failed or is pending
    pub link_error: String,
}

impl PatchwireInterface {
    fn sink_node_id(&self, name: &str) -> zbus::fdo::Result<u32> {
        let graph = self.graph.lock().unwrap();
        graph
            .node_by_name(name)
            .filter(|n| n.media_class == "Audio/Sink")
            .map(|n| n.id)
            .ok_or_else(|| zbus::fdo::Error::Failed(format!("sink not found in graph: {name}")))
    }
}

async fn run_wpctl(args: &[&str]) -> zbus::fdo::Result<String> {
    let output = tokio::process::Command::new("wpctl")
        .args(args)
        .output()
        .await
        .map_err(|e| {
            zbus::fdo::Error::Failed(format!(
                "failed to execute wpctl (is WirePlumber installed?): {e}"
            ))
        })?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(zbus::fdo::Error::Failed(format!("wpctl failed: {err}")));
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[interface(name = "com.patchwire.Daemon")]
impl PatchwireInterface {
    /// Cheap liveness check used by the GUI to detect a running daemon
    fn ping(&self) -> bool {
        true
    }

    /// List all known audio sinks with their current state.
    fn list_sinks(&self) -> Vec<SinkInfo> {
        let nodes: Vec<_> = {
            let graph = self.graph.lock().unwrap();
            graph
                .nodes
                .values()
                .filter(|n| n.media_class == "Audio/Sink")
                .cloned()
                .collect()
        };
        let enabled_map = {
            let state = self.state.lock().unwrap();
            state.sink_enabled.clone()
        };
        let current_default = self.default_sink.lock().unwrap().clone();
        let statuses = self.statuses.lock().unwrap().clone();

        let mut sinks: Vec<SinkInfo> = nodes
            .into_iter()
            .map(|n| {
                let status = statuses.get(&n.name).cloned().unwrap_or_default();
                SinkInfo {
                    is_default: current_default.as_deref() == Some(n.name.as_str()),
                    is_linked: status.linked,
                    is_enabled: enabled_map.get(&n.name).copied().unwrap_or(false),
                    link_error: status.error.unwrap_or_default(),
                    name: n.name,
                    description: n.description,
                }
            })
            .collect();
        sinks.sort_by(|a, b| {
            b.is_default
                .cmp(&a.is_default)
                .then_with(|| {
                    a.description
                        .to_lowercase()
                        .cmp(&b.description.to_lowercase())
                })
                .then_with(|| a.name.cmp(&b.name))
        });
        sinks
    }

    /// Enable or disable linking for a single sink.
    /// Persists the desired state and asks the PipeWire side to reconcile;
    /// actual link success/failure is reported asynchronously via signals.
    async fn set_sink_enabled(
        &self,
        name: String,
        enabled: bool,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        self.sink_node_id(&name)?;
        let is_default = self.default_sink.lock().unwrap().as_deref() == Some(name.as_str());
        if enabled && is_default {
            return Err(zbus::fdo::Error::Failed(format!(
                "cannot enable the default sink '{name}'"
            )));
        }

        {
            let mut state = self.state.lock().unwrap();
            state
                .set_sink_enabled(&name, enabled)
                .map_err(|e| zbus::fdo::Error::Failed(format!("failed to save state: {e:#}")))?;
        }

        self.cmd_tx
            .send(PwCommand::Reconcile)
            .map_err(|_| zbus::fdo::Error::Failed("PipeWire thread is not running".to_string()))?;

        Self::sink_enabled_changed(&emitter, &name, enabled)
            .await
            .ok();
        info!(%name, enabled, "sink toggled via D-Bus");
        Ok(())
    }

    async fn set_sink_volume(&self, name: String, volume: f32) -> zbus::fdo::Result<()> {
        if !volume.is_finite() {
            return Err(zbus::fdo::Error::Failed(
                "volume must be a finite number".to_string(),
            ));
        }
        let clamped = volume.clamp(0.0, 1.0);
        let node_id = self.sink_node_id(&name)?;
        let id = node_id.to_string();
        let vol = clamped.to_string();
        run_wpctl(&["set-volume", &id, &vol]).await?;

        info!(%name, node_id, volume = clamped, "volume changed via D-Bus");
        Ok(())
    }

    /// Return the current default sink name
    fn get_default_sink(&self) -> String {
        self.default_sink
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_default()
    }

    async fn set_default_sink(&self, name: String) -> zbus::fdo::Result<()> {
        let node_id = self.sink_node_id(&name)?;
        let id = node_id.to_string();
        run_wpctl(&["set-default", &id]).await?;
        info!(%name, node_id, "default sink change requested via D-Bus");
        Ok(())
    }

    async fn get_sink_volume(&self, name: String) -> zbus::fdo::Result<f64> {
        let node_id = self.sink_node_id(&name)?;
        let id = node_id.to_string();
        let stdout = run_wpctl(&["get-volume", &id]).await?;

        stdout
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<f64>().ok())
            .ok_or_else(|| {
                zbus::fdo::Error::Failed(format!(
                    "could not parse wpctl volume output: {}",
                    stdout.trim()
                ))
            })
    }

    // Signals

    /// Fired when a sink is added or removed from the graph
    #[zbus(signal)]
    async fn sinks_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    /// Fired when the default sink changes
    #[zbus(signal)]
    async fn default_changed(emitter: &SignalEmitter<'_>, new_default: &str) -> zbus::Result<()>;

    /// Fired when the actual link state for a sink changes
    #[zbus(signal)]
    async fn link_state_changed(
        emitter: &SignalEmitter<'_>,
        name: &str,
        linked: bool,
        error: &str,
    ) -> zbus::Result<()>;

    /// Fired when the persisted enabled state for a sink changes
    #[zbus(signal)]
    async fn sink_enabled_changed(
        emitter: &SignalEmitter<'_>,
        name: &str,
        enabled: bool,
    ) -> zbus::Result<()>;
}

async fn clear_enabled_if_default(
    state: &Arc<Mutex<State>>,
    emitter: &SignalEmitter<'_>,
    name: &str,
) {
    if name.is_empty() {
        return;
    }
    let was_enabled = {
        let mut state = state.lock().unwrap();
        if state.is_sink_enabled(name) {
            if let Err(e) = state.set_sink_enabled(name, false) {
                warn!(%name, "failed to save state after default change: {e:#}");
            }
            true
        } else {
            false
        }
    };
    if was_enabled {
        info!(%name, "cleared enabled state for sink promoted to default");
        PatchwireInterface::sink_enabled_changed(emitter, name, false)
            .await
            .ok();
    }
}

/// Start the D-Bus server and drive the PwEvent loop
/// This is spawned as a tokio task from main.rs
pub async fn run(
    state: Arc<Mutex<State>>,
    graph: Arc<Mutex<Graph>>,
    default_sink: Arc<Mutex<Option<String>>>,
    cmd_tx: pipewire::channel::Sender<PwCommand>,
    mut event_rx: mpsc::UnboundedReceiver<PwEvent>,
    statuses: Arc<Mutex<HashMap<String, SinkLinkStatus>>>,
) -> anyhow::Result<()> {
    let iface = PatchwireInterface {
        state: Arc::clone(&state),
        graph,
        default_sink: Arc::clone(&default_sink),
        cmd_tx: cmd_tx.clone(),
        statuses,
    };

    let conn = connection::Builder::session()?
        .name("com.patchwire.Daemon")?
        .serve_at("/com/patchwire/Daemon", iface)?
        .build()
        .await?;

    info!("D-Bus interface registered at com.patchwire.Daemon");

    // Get a signal emitter we can use from outside the interface methods
    let emitter = conn
        .object_server()
        .interface::<_, PatchwireInterface>("/com/patchwire/Daemon")
        .await?
        .signal_emitter()
        .clone();

    // Fallback: if the metadata object never delivered an initial value (or
    // WirePlumber isn't running metadata yet), query wpctl once after startup.
    {
        let state = Arc::clone(&state);
        let default_sink = Arc::clone(&default_sink);
        let cmd_tx = cmd_tx.clone();
        let emitter = emitter.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(750)).await;
            if default_sink.lock().unwrap().is_some() {
                return;
            }
            let output = match tokio::process::Command::new("wpctl")
                .arg("get-default")
                .output()
                .await
            {
                Ok(output) if output.status.success() => output,
                _ => return,
            };
            let name = String::from_utf8_lossy(&output.stdout)
                .trim()
                .trim_matches('"')
                .to_string();
            if name.is_empty() || name.eq_ignore_ascii_case("unknown") {
                return;
            }
            {
                let mut default = default_sink.lock().unwrap();
                if default.is_some() {
                    return;
                }
                *default = Some(name.clone());
            }
            info!(%name, "default sink detected via wpctl fallback");
            clear_enabled_if_default(&state, &emitter, &name).await;
            let _ = cmd_tx.send(PwCommand::Reconcile);
            PatchwireInterface::default_changed(&emitter, &name)
                .await
                .ok();
        });
    }

    // Drive PwEvents - emit D-Bus signals
    while let Some(event) = event_rx.recv().await {
        match event {
            PwEvent::SinkAdded { name, description } => {
                info!(%name, %description, "sink added");
                PatchwireInterface::sinks_changed(&emitter).await.ok();
            }

            PwEvent::SinkRemoved { name } => {
                info!(%name, "sink removed");
                PatchwireInterface::sinks_changed(&emitter).await.ok();
            }

            PwEvent::DefaultChanged { name } => {
                info!(%name, "default sink changed");
                clear_enabled_if_default(&state, &emitter, &name).await;
                let _ = cmd_tx.send(PwCommand::Reconcile);
                PatchwireInterface::default_changed(&emitter, &name)
                    .await
                    .ok();
            }

            PwEvent::LinkStatusChanged { name, status } => {
                PatchwireInterface::link_state_changed(
                    &emitter,
                    &name,
                    status.linked,
                    status.error.as_deref().unwrap_or(""),
                )
                .await
                .ok();
            }
        }
    }
    Ok(())
}
