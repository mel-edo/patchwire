use std::collections::HashMap;

use pipewire::{core::Core, link::Link, properties::properties};
use tracing::debug;

use crate::graph::{Graph, PortDirection, PortInfo};

/// A single source -> destination port pair that should be linked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedLink {
    pub src_port: u32,
    pub dst_port: u32,
    pub src_name: String,
    pub dst_name: String,
    pub channel: String,
}

/// The result of matching the monitor ports of the default sink to the playback
/// ports of a target sink.
#[derive(Debug, Clone)]
pub struct LinkPlan {
    pub src_node: u32,
    pub dst_node: u32,
    pub pairs: Vec<PlannedLink>,
}

/// Links created in PipeWire. Dropping this destroys the links in PipeWire.
pub struct CreatedLinks {
    pub src_node: u32,
    pub dst_node: u32,
    pub ports: Vec<(u32, u32)>,
    pub links: Vec<Link>,
}

/// Work out which ports should be linked without touching PipeWire.
///
/// Matches channels exposed by both sinks (e.g. FL -> FL, FR -> FR) so stereo,
/// mono and surround devices all work. Falls back sensibly for mono endpoints.
pub fn plan_links(
    graph: &Graph,
    default_sink_name: &str,
    target_sink_name: &str,
) -> anyhow::Result<LinkPlan> {
    let default_node = graph
        .node_by_name(default_sink_name)
        .ok_or_else(|| anyhow::anyhow!("default sink not found in graph: {default_sink_name}"))?;

    let target_node = graph
        .node_by_name(target_sink_name)
        .ok_or_else(|| anyhow::anyhow!("target sink not found in graph: {target_sink_name}"))?;

    if default_node.id == target_node.id {
        anyhow::bail!("refusing to link a sink to itself: {default_sink_name}");
    }

    let mut src_ports: Vec<&PortInfo> = graph
        .ports_for_node(default_node.id, Some(&PortDirection::Output))
        .into_iter()
        .filter(|p| p.name.starts_with("monitor_") || p.name == "monitor")
        .collect();
    if src_ports.is_empty() {
        // Some virtual sinks don't use the usual monitor_ prefix; fall back to all
        // output-capable ports on the sink.
        src_ports = graph.ports_for_node(default_node.id, Some(&PortDirection::Output));
    }

    let mut dst_ports: Vec<&PortInfo> = graph
        .ports_for_node(target_node.id, Some(&PortDirection::Input))
        .into_iter()
        .filter(|p| p.name.starts_with("playback_") || p.name == "playback")
        .collect();
    if dst_ports.is_empty() {
        dst_ports = graph.ports_for_node(target_node.id, Some(&PortDirection::Input));
    }

    if src_ports.is_empty() {
        anyhow::bail!("no monitor ports found on default sink '{default_sink_name}'");
    }
    if dst_ports.is_empty() {
        anyhow::bail!("no playback ports found on target sink '{target_sink_name}'");
    }

    let src_by_channel = channel_map(&src_ports);
    let dst_by_channel = channel_map(&dst_ports);

    let mut common: Vec<String> = src_by_channel
        .keys()
        .filter(|channel| dst_by_channel.contains_key(*channel))
        .cloned()
        .collect();
    common.sort_by(|a, b| channel_rank(a).cmp(&channel_rank(b)).then(a.cmp(b)));

    let mut pairs = Vec::new();
    for channel in common {
        let src = src_by_channel[&channel];
        let dst = dst_by_channel[&channel];
        pairs.push(PlannedLink {
            src_port: src.id,
            dst_port: dst.id,
            src_name: src.name.clone(),
            dst_name: dst.name.clone(),
            channel,
        });
    }

    if pairs.is_empty() {
        // Mono target: link the left channel (or the first available port).
        if dst_ports.len() == 1 {
            let dst = dst_ports[0];
            let src = src_ports
                .iter()
                .find(|p| port_channel(p) == "FL")
                .or_else(|| src_ports.first())
                .expect("src_ports is non-empty");
            pairs.push(PlannedLink {
                src_port: src.id,
                dst_port: dst.id,
                src_name: src.name.clone(),
                dst_name: dst.name.clone(),
                channel: port_channel(dst),
            });
        } else if src_ports.len() == 1 {
            // Mono source: feed every target channel.
            let src = src_ports[0];
            for dst in &dst_ports {
                pairs.push(PlannedLink {
                    src_port: src.id,
                    dst_port: dst.id,
                    src_name: src.name.clone(),
                    dst_name: dst.name.clone(),
                    channel: port_channel(dst),
                });
            }
        } else {
            let src_names: Vec<&str> = src_ports.iter().map(|p| p.name.as_str()).collect();
            let dst_names: Vec<&str> = dst_ports.iter().map(|p| p.name.as_str()).collect();
            anyhow::bail!(
                "no matching audio channels between '{default_sink_name}' ({}) and '{target_sink_name}' ({})",
                src_names.join(", "),
                dst_names.join(", ")
            );
        }
    }

    Ok(LinkPlan {
        src_node: default_node.id,
        dst_node: target_node.id,
        pairs,
    })
}

/// Create the PipeWire links described by a plan.
/// Returns the created links; dropping them destroys the links in PipeWire.
pub fn create_links(core: &Core, plan: &LinkPlan) -> anyhow::Result<CreatedLinks> {
    let mut created_links = Vec::new();
    let mut ports = Vec::new();

    for pair in &plan.pairs {
        debug!(
            src = %pair.src_name,
            dst = %pair.dst_name,
            channel = %pair.channel,
            src_id = pair.src_port,
            dst_id = pair.dst_port,
            "creating link"
        );

        let props = properties! {
            "link.output.port" => pair.src_port.to_string(),
            "link.input.port" => pair.dst_port.to_string(),
            "link.output.node" => plan.src_node.to_string(),
            "link.input.node" => plan.dst_node.to_string(),
        };

        let link = core
            .create_object::<Link>("link-factory", &props)
            .map_err(|e| anyhow::anyhow!("failed to create link: {e}"))?;

        ports.push((pair.src_port, pair.dst_port));
        created_links.push(link);
    }

    Ok(CreatedLinks {
        src_node: plan.src_node,
        dst_node: plan.dst_node,
        ports,
        links: created_links,
    })
}

fn channel_map<'a>(ports: &[&'a PortInfo]) -> HashMap<String, &'a PortInfo> {
    let mut map = HashMap::new();
    let mut sorted: Vec<&PortInfo> = ports.to_vec();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    for port in sorted {
        map.entry(port_channel(port)).or_insert(port);
    }
    map
}

fn port_channel(port: &PortInfo) -> String {
    if let Some(channel) = &port.channel
        && !channel.is_empty()
    {
        return channel.to_uppercase();
    }
    let suffix = port
        .name
        .rsplit('_')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(&port.name);
    suffix.to_uppercase()
}

fn channel_rank(channel: &str) -> usize {
    match channel {
        "FL" => 0,
        "FR" => 1,
        "FC" => 2,
        "LFE" => 3,
        "RL" => 4,
        "RR" => 5,
        "SL" => 6,
        "SR" => 7,
        "MONO" => 8,
        _ => 100,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::NodeInfo;

    fn add_node(graph: &mut Graph, id: u32, name: &str) {
        graph.add_node(NodeInfo {
            id,
            name: name.to_string(),
            description: name.to_string(),
            media_class: "Audio/Sink".to_string(),
        });
    }

    fn add_ports(
        graph: &mut Graph,
        node_id: u32,
        start_id: u32,
        prefix: &str,
        channels: &[&str],
        direction: PortDirection,
    ) {
        for (i, channel) in channels.iter().enumerate() {
            graph.add_port(PortInfo {
                id: start_id + i as u32,
                node_id,
                name: format!("{prefix}_{channel}"),
                channel: Some(channel.to_string()),
                direction: direction.clone(),
            });
        }
    }

    #[test]
    fn stereo_links_match_by_channel() {
        let mut graph = Graph::new();
        add_node(&mut graph, 1, "default");
        add_node(&mut graph, 2, "target");
        add_ports(
            &mut graph,
            1,
            10,
            "monitor",
            &["FL", "FR"],
            PortDirection::Output,
        );
        // Intentionally use non-FL/FR order to verify sorting by channel.
        add_ports(
            &mut graph,
            2,
            20,
            "playback",
            &["FR", "FL"],
            PortDirection::Input,
        );

        let plan = plan_links(&graph, "default", "target").unwrap();
        assert_eq!(plan.src_node, 1);
        assert_eq!(plan.dst_node, 2);
        let ids: Vec<(u32, u32)> = plan
            .pairs
            .iter()
            .map(|p| (p.src_port, p.dst_port))
            .collect();
        assert_eq!(ids, vec![(10, 21), (11, 20)]);
    }

    #[test]
    fn mono_target_falls_back_to_left_channel() {
        let mut graph = Graph::new();
        add_node(&mut graph, 1, "default");
        add_node(&mut graph, 2, "mono");
        add_ports(
            &mut graph,
            1,
            10,
            "monitor",
            &["FL", "FR"],
            PortDirection::Output,
        );
        add_ports(
            &mut graph,
            2,
            20,
            "playback",
            &["MONO"],
            PortDirection::Input,
        );

        let plan = plan_links(&graph, "default", "mono").unwrap();
        assert_eq!(plan.pairs.len(), 1);
        assert_eq!((plan.pairs[0].src_port, plan.pairs[0].dst_port), (10, 20));
    }

    #[test]
    fn mono_source_feeds_all_target_channels() {
        let mut graph = Graph::new();
        add_node(&mut graph, 1, "default");
        add_node(&mut graph, 2, "stereo");
        add_ports(
            &mut graph,
            1,
            10,
            "monitor",
            &["MONO"],
            PortDirection::Output,
        );
        add_ports(
            &mut graph,
            2,
            20,
            "playback",
            &["FL", "FR"],
            PortDirection::Input,
        );

        let plan = plan_links(&graph, "default", "stereo").unwrap();
        assert_eq!(plan.pairs.len(), 2);
        assert_eq!(plan.pairs[0].src_port, 10);
        assert_eq!(plan.pairs[1].src_port, 10);
    }

    #[test]
    fn missing_nodes_and_ports_produce_errors() {
        let mut graph = Graph::new();
        add_node(&mut graph, 1, "default");
        add_node(&mut graph, 2, "target");
        assert!(plan_links(&graph, "missing", "target").is_err());
        assert!(plan_links(&graph, "default", "missing").is_err());
        assert!(plan_links(&graph, "default", "default").is_err());
        assert!(plan_links(&graph, "default", "target").is_err());

        add_ports(
            &mut graph,
            1,
            10,
            "monitor",
            &["FL", "FR"],
            PortDirection::Output,
        );
        assert!(plan_links(&graph, "default", "target").is_err());

        add_ports(
            &mut graph,
            2,
            20,
            "playback",
            &["FL", "FR"],
            PortDirection::Input,
        );
        assert!(plan_links(&graph, "default", "target").is_ok());
    }
}
