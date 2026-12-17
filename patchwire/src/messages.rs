/// Commands sent from the tokio side down to the PW thread
#[derive(Debug)]
pub enum PwCommand {
    /// Recompute the desired PipeWire links from persisted state and the current graph
    Reconcile,
    /// Shut down the Pipewire main loop cleanly
    Quit,
}

/// Runtime link status for a sink. This is the *actual* state reported by PipeWire,
/// as opposed to `State::sink_enabled` which is the persisted desired state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SinkLinkStatus {
    pub linked: bool,
    pub error: Option<String>,
}

/// Events sent from the Pipewire thread up to the tokio side
#[derive(Debug)]
pub enum PwEvent {
    /// A new audio sink appeared in the graph
    SinkAdded { name: String, description: String },
    /// An audio sink was removed from the graph
    SinkRemoved { name: String },
    /// The default sink changed (empty string means no default)
    DefaultChanged { name: String },
    /// The actual link status for a sink changed
    LinkStatusChanged {
        name: String,
        status: SinkLinkStatus,
    },
}
