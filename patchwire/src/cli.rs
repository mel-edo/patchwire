use clap::{Parser, Subcommand};

/// Patchwire - Pipewire audio output router
#[derive(Parser, Debug)]
#[command(name = "patchwire", version, about, long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Start the routing daemon (run via systemd or manually)
    Daemon,
    /// List all detected audio sinks and their link state
    List,
    /// Toggle linking for a specific sink
    Toggle {
        /// Sink name (as shown by 'patchwire list')
        sink: String,
    },
    /// Volume control
    Volume {
        sink: String,
        /// Volume level from 0 to 100 (percent)
        volume: f32,
    },
    /// Change the default output sink
    Default {
        /// Sink name (as shown by 'patchwire list')
        sink: String,
    },
}
