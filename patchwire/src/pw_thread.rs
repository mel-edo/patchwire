use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap},
    rc::Rc,
    sync::{Arc, Mutex},
};

use pipewire::{
    context::ContextRc,
    core::CoreRc,
    main_loop::MainLoopRc,
    metadata::{Metadata, MetadataListener},
    registry::GlobalObject,
    types::ObjectType,
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::{
    graph::{Graph, NodeInfo, PortDirection, PortInfo},
    link_manager,
    messages::{PwCommand, PwEvent, SinkLinkStatus},
    state::State,
};

struct ActiveLinkSet {
    source: String,
    target: String,
    src_node: u32,
    dst_node: u32,
    ports: Vec<(u32, u32)>,
    _links: Vec<pipewire::link::Link>,
}

impl ActiveLinkSet {
    fn is_valid(&self, graph: &Graph, default_name: &str, target_name: &str) -> bool {
        if self.source != default_name || self.target != target_name {
            return false;
        }
        if !graph.nodes.contains_key(&self.src_node) || !graph.nodes.contains_key(&self.dst_node) {
            return false;
        }
        if self.ports.is_empty() {
            return false;
        }
        self.ports.iter().all(|(src, dst)| {
            let Some(src_port) = graph.ports.get(src) else {
                return false;
            };
            let Some(dst_port) = graph.ports.get(dst) else {
                return false;
            };
            src_port.node_id == self.src_node && dst_port.node_id == self.dst_node
        })
    }
}

#[derive(Clone)]
struct Reconciler {
    core: CoreRc,
    graph: Arc<Mutex<Graph>>,
    default_sink: Arc<Mutex<Option<String>>>,
    state: Arc<Mutex<State>>,
    statuses: Arc<Mutex<HashMap<String, SinkLinkStatus>>>,
    active_links: Rc<RefCell<HashMap<String, ActiveLinkSet>>>,
    event_tx: mpsc::UnboundedSender<PwEvent>,
}

impl Reconciler {
    fn set_status(&self, name: &str, status: SinkLinkStatus) {
        let changed = {
            let mut statuses = self.statuses.lock().unwrap();
            let previous = statuses.get(name).cloned().unwrap_or_default();
            if previous == status {
                false
            } else {
                if status.linked || status.error.is_some() {
                    statuses.insert(name.to_string(), status.clone());
                } else {
                    statuses.remove(name);
                }
                true
            }
        };

        if changed {
            debug!(%name, linked = status.linked, error = ?status.error, "sink link status changed");
            self.event_tx
                .send(PwEvent::LinkStatusChanged {
                    name: name.to_string(),
                    status,
                })
                .ok();
        }
    }

    fn set_default_sink(&self, name: String) {
        let changed = {
            let mut default = self.default_sink.lock().unwrap();
            if default.as_deref() == Some(name.as_str()) {
                false
            } else {
                *default = Some(name.clone());
                true
            }
        };

        if changed {
            info!(%name, "default sink changed");
            self.event_tx.send(PwEvent::DefaultChanged { name }).ok();
        }
        self.reconcile();
    }

    fn clear_default_sink(&self) {
        let had_default = {
            let mut default = self.default_sink.lock().unwrap();
            let had = default.is_some();
            *default = None;
            had
        };

        if had_default {
            info!("default sink cleared");
            self.event_tx
                .send(PwEvent::DefaultChanged {
                    name: String::new(),
                })
                .ok();
        }
        self.reconcile();
    }

    /// Recompute the set of links that should exist and apply it.
    /// Idempotent: safe to call on every graph/default/state change.
    fn reconcile(&self) {
        let graph = self.graph.lock().unwrap().clone();
        let enabled: BTreeSet<String> = {
            let state = self.state.lock().unwrap();
            state
                .sink_enabled
                .iter()
                .filter(|(_, enabled)| **enabled)
                .map(|(name, _)| name.clone())
                .collect()
        };
        let default_name = self.default_sink.lock().unwrap().clone();
        let mut active = self.active_links.borrow_mut();

        // Drop link sets that are no longer desired or no longer match the graph.
        let active_keys: Vec<String> = active.keys().cloned().collect();
        for key in active_keys {
            let keep = enabled.contains(&key)
                && default_name
                    .as_deref()
                    .map(|default| {
                        active
                            .get(&key)
                            .map(|set| set.is_valid(&graph, default, &key))
                            .unwrap_or(false)
                    })
                    .unwrap_or(false);
            if !keep {
                active.remove(&key);
                debug!(target = %key, "dropped stale links");
            }
        }

        // Drop status entries for sinks that are no longer enabled.
        let stale_statuses: Vec<String> = {
            let statuses = self.statuses.lock().unwrap();
            statuses
                .keys()
                .filter(|name| !enabled.contains(*name))
                .cloned()
                .collect()
        };
        for name in stale_statuses {
            self.set_status(&name, SinkLinkStatus::default());
        }

        for target in &enabled {
            if Some(target.as_str()) == default_name.as_deref() {
                // A sink cannot be linked to itself; the D-Bus side clears the
                // persisted enabled flag when a target is promoted to default.
                if let Some(set) = active.remove(target) {
                    drop(set);
                }
                self.set_status(target, SinkLinkStatus::default());
                continue;
            }

            let Some(default_name) = default_name.as_deref() else {
                self.set_status(
                    target,
                    SinkLinkStatus {
                        linked: false,
                        error: Some("waiting for a default sink".to_string()),
                    },
                );
                continue;
            };

            if active.contains_key(target) {
                self.set_status(
                    target,
                    SinkLinkStatus {
                        linked: true,
                        error: None,
                    },
                );
                continue;
            }

            match link_manager::plan_links(&graph, default_name, target) {
                Ok(plan) => match link_manager::create_links(&self.core, &plan) {
                    Ok(created) => {
                        info!(
                            source = %default_name,
                            target = %target,
                            links = created.ports.len(),
                            "linked sink"
                        );
                        active.insert(
                            target.clone(),
                            ActiveLinkSet {
                                source: default_name.to_string(),
                                target: target.clone(),
                                src_node: created.src_node,
                                dst_node: created.dst_node,
                                ports: created.ports,
                                _links: created.links,
                            },
                        );
                        self.set_status(
                            target,
                            SinkLinkStatus {
                                linked: true,
                                error: None,
                            },
                        );
                    }
                    Err(e) => {
                        warn!(
                            source = %default_name,
                            target = %target,
                            "failed to create links: {e:#}"
                        );
                        self.set_status(
                            target,
                            SinkLinkStatus {
                                linked: false,
                                error: Some(e.to_string()),
                            },
                        );
                    }
                },
                Err(e) => {
                    warn!(
                        source = %default_name,
                        target = %target,
                        "cannot link sink yet: {e:#}"
                    );
                    self.set_status(
                        target,
                        SinkLinkStatus {
                            linked: false,
                            error: Some(e.to_string()),
                        },
                    );
                }
            }
        }
    }
}

enum ObjectKind {
    Node { name: String, is_sink: bool },
    Port,
    Metadata,
}

struct MetadataSlot {
    id: u32,
    _metadata: Metadata,
    _listener: MetadataListener,
}

pub fn run(
    cmd_rx: pipewire::channel::Receiver<PwCommand>,
    event_tx: mpsc::UnboundedSender<PwEvent>,
    graph: Arc<Mutex<Graph>>,
    default_sink: Arc<Mutex<Option<String>>>,
    state: Arc<Mutex<State>>,
    statuses: Arc<Mutex<HashMap<String, SinkLinkStatus>>>,
) -> anyhow::Result<()> {
    // The mainloop owns the PW event loop. Everything pipewire lives here.
    let mainloop = MainLoopRc::new(None)?;
    let context = ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let registry_for_meta = core.get_registry_rc()?;

    let active_links: Rc<RefCell<HashMap<String, ActiveLinkSet>>> =
        Rc::new(RefCell::new(HashMap::new()));

    let reconciler = Reconciler {
        core: core.clone(),
        graph: Arc::clone(&graph),
        default_sink: Arc::clone(&default_sink),
        state: Arc::clone(&state),
        statuses: Arc::clone(&statuses),
        active_links: Rc::clone(&active_links),
        event_tx: event_tx.clone(),
    };

    let object_kinds: Rc<RefCell<HashMap<u32, ObjectKind>>> = Rc::new(RefCell::new(HashMap::new()));
    let metadata_slot: Rc<RefCell<Option<MetadataSlot>>> = Rc::new(RefCell::new(None));

    let reconciler_for_global = reconciler.clone();
    let reconciler_for_remove = reconciler.clone();
    let object_kinds_for_global = Rc::clone(&object_kinds);
    let metadata_slot_for_global = Rc::clone(&metadata_slot);
    let metadata_slot_for_remove = Rc::clone(&metadata_slot);

    // listener must stay alive - dropping it unregisters the callbacks
    let _listener = registry
        .add_listener_local()
        .global(
            move |global: &GlobalObject<&pipewire::spa::utils::dict::DictRef>| {
                let props = match global.props {
                    Some(p) => p,
                    None => return,
                };

                match global.type_ {
                    ObjectType::Node => {
                        let name = props.get("node.name").unwrap_or("").to_string();
                        let description = props.get("node.description").unwrap_or("").to_string();
                        let media_class = props.get("media.class").unwrap_or("").to_string();

                        debug!(id = global.id, %name, %media_class, "node added");

                        let node = NodeInfo {
                            id: global.id,
                            name: name.clone(),
                            description: description.clone(),
                            media_class: media_class.clone(),
                        };
                        reconciler_for_global.graph.lock().unwrap().add_node(node);

                        // Only audio sinks are relevant to the UI and routing.
                        let is_sink = media_class == "Audio/Sink";
                        object_kinds_for_global.borrow_mut().insert(
                            global.id,
                            ObjectKind::Node {
                                name: name.clone(),
                                is_sink,
                            },
                        );

                        if is_sink {
                            reconciler_for_global
                                .event_tx
                                .send(PwEvent::SinkAdded { name, description })
                                .ok();
                            // Reconcile in case the sink's ports/nodes arrive out of order.
                            reconciler_for_global.reconcile();
                        }
                    }

                    ObjectType::Port => {
                        let port_name = props.get("port.name").unwrap_or("").to_string();
                        let node_id: u32 = props
                            .get("node.id")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                        let direction = match props.get("port.direction") {
                            Some("in") => PortDirection::Input,
                            Some("out") => PortDirection::Output,
                            _ => PortDirection::Unknown,
                        };
                        let channel = props
                            .get("audio.channel")
                            .filter(|c| !c.is_empty())
                            .map(|c| c.to_uppercase());

                        debug!(id = global.id, %port_name, node_id, "port added");

                        reconciler_for_global
                            .graph
                            .lock()
                            .unwrap()
                            .add_port(PortInfo {
                                id: global.id,
                                node_id,
                                name: port_name,
                                channel,
                                direction,
                            });
                        object_kinds_for_global
                            .borrow_mut()
                            .insert(global.id, ObjectKind::Port);

                        reconciler_for_global.reconcile();
                    }

                    ObjectType::Metadata => {
                        // Pipewire exposes the default sink via a Metadata object named "default".
                        let obj_name = props.get("metadata.name").unwrap_or("");
                        if obj_name != "default" {
                            return;
                        }

                        info!(id = global.id, "found default metadata object");

                        // Replace any previous listener (WirePlumber may restart).
                        metadata_slot_for_global.borrow_mut().take();

                        let metadata: Metadata = match registry_for_meta.bind(global) {
                            Ok(metadata) => metadata,
                            Err(e) => {
                                warn!("failed to bind metadata object: {e}");
                                return;
                            }
                        };

                        let reconciler_for_meta = reconciler_for_global.clone();
                        let listener = metadata
                            .add_listener_local()
                            .property(move |_subject, key, _type_, value| {
                                match key {
                                    Some("default.audio.sink") => {
                                        match value.and_then(parse_default_sink_name) {
                                            Some(name) => {
                                                reconciler_for_meta.set_default_sink(name)
                                            }
                                            None => reconciler_for_meta.clear_default_sink(),
                                        }
                                    }
                                    None if value.is_none() => {
                                        reconciler_for_meta.clear_default_sink()
                                    }
                                    _ => {}
                                }
                                // return 0 to keep listener alive
                                0
                            })
                            .register();

                        *metadata_slot_for_global.borrow_mut() = Some(MetadataSlot {
                            id: global.id,
                            _metadata: metadata,
                            _listener: listener,
                        });
                        object_kinds_for_global
                            .borrow_mut()
                            .insert(global.id, ObjectKind::Metadata);
                    }

                    _ => {
                        debug!(id = global.id, type_ = ?global.type_, "other object added");
                    }
                }
            },
        )
        .global_remove(move |id| {
            debug!(id, "object removed");
            let kind = object_kinds.borrow_mut().remove(&id);
            match kind {
                Some(ObjectKind::Node { name, is_sink }) => {
                    reconciler_for_remove.graph.lock().unwrap().remove_node(id);
                    if is_sink {
                        reconciler_for_remove
                            .event_tx
                            .send(PwEvent::SinkRemoved { name })
                            .ok();
                    }
                    reconciler_for_remove.reconcile();
                }
                Some(ObjectKind::Port) => {
                    reconciler_for_remove.graph.lock().unwrap().remove_port(id);
                    reconciler_for_remove.reconcile();
                }
                Some(ObjectKind::Metadata) => {
                    let was_current = {
                        let mut slot = metadata_slot_for_remove.borrow_mut();
                        if slot.as_ref().map(|s| s.id) == Some(id) {
                            slot.take();
                            true
                        } else {
                            false
                        }
                    };
                    if was_current {
                        reconciler_for_remove.clear_default_sink();
                    }
                }
                _ => {}
            }
        })
        .register();

    // wakes up pipewire loop whenever tokio sends a command
    let reconciler_for_cmd = reconciler.clone();
    let mainloop_for_cmd = mainloop.clone();
    let _receiver = cmd_rx.attach(mainloop.loop_(), move |cmd| match cmd {
        PwCommand::Reconcile => reconciler_for_cmd.reconcile(),
        PwCommand::Quit => mainloop_for_cmd.quit(),
    });

    info!("Pipewire registry listener ready - running main loop");

    // This blocks the thread, driving all PW callbacks until mainloop.quit() is called.
    mainloop.run();

    // Explicitly drop active links before returning.
    active_links.borrow_mut().clear();
    Ok(())
}

/// The default sink metadata value looks like: {"name":"alsa_output.pci-..."}
fn parse_default_sink_name(value: &str) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(value).ok()?;
    parsed
        .get("name")
        .and_then(|name| name.as_str())
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
}

#[cfg(test)]
mod tests {
    use super::parse_default_sink_name;

    #[test]
    fn parses_default_sink_metadata() {
        assert_eq!(
            parse_default_sink_name(r#"{"name":"alsa_output.pci-0000_00_1f.3.analog-stereo"}"#),
            Some("alsa_output.pci-0000_00_1f.3.analog-stereo".to_string())
        );
        assert_eq!(parse_default_sink_name(r#"{"name":""}"#), None);
        assert_eq!(parse_default_sink_name("not json"), None);
        assert_eq!(parse_default_sink_name(r#"{"other":1}"#), None);
    }
}
