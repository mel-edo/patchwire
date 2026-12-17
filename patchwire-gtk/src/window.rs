use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use adw::prelude::*;
use gtk4::prelude::*;
use gtk4::{Align, Box as GBox, Orientation, PolicyType, ScrolledWindow, glib};
use libadwaita as adw;
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::dbus_client::{PatchwireDaemonProxy, SinkInfo};

pub struct PatchwireWindow {
    pub window: adw::ApplicationWindow,
}

enum UiMsg {
    Sinks(Vec<SinkInfo>),
    RowVolume { name: String, volume: f64 },
    DefaultVolume { name: String, volume: f64 },
    Error(String),
    NoSinks,
}

struct VolumeUpdate {
    name: String,
    volume: f32,
}

struct SinkRow {
    expander: adw::ExpanderRow,
    switch: gtk4::Switch,
    switch_handler: glib::SignalHandlerId,
    scale: gtk4::Scale,
    scale_handler: glib::SignalHandlerId,
}

struct UiState {
    sink_group: adw::PreferencesGroup,
    default_expander: adw::ExpanderRow,
    default_scale: gtk4::Scale,
    default_scale_handler: glib::SignalHandlerId,
    all_btn: gtk4::Button,
    toast_overlay: adw::ToastOverlay,
    rows: HashMap<String, SinkRow>,
    sinks: Vec<SinkInfo>,
    current_default: Rc<RefCell<Option<String>>>,
}

impl PatchwireWindow {
    pub fn new(app: &adw::Application, proxy: PatchwireDaemonProxy<'static>, rt: Handle) -> Self {
        let proxy = Arc::new(proxy);

        // root window
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Patchwire")
            .default_width(420)
            .default_height(560)
            .build();

        // toast overlay wraps the toolbar view so errors are visible in the GUI
        let toast_overlay = adw::ToastOverlay::new();
        window.set_content(Some(&toast_overlay));

        // toolbar view
        let toolbar_view = adw::ToolbarView::new();
        toast_overlay.set_child(Some(&toolbar_view));

        // header bar
        let header = adw::HeaderBar::new();
        header.set_decoration_layout(Some(":close"));
        header.add_css_class("flat");
        toolbar_view.add_top_bar(&header);

        // scrolled + clamp
        let scroll = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .build();
        toolbar_view.set_content(Some(&scroll));

        let clamp = adw::Clamp::builder().maximum_size(600).build();
        scroll.set_child(Some(&clamp));

        let outer_box = GBox::builder()
            .orientation(Orientation::Vertical)
            .spacing(12)
            .margin_top(24)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();
        clamp.set_child(Some(&outer_box));

        // sinks group
        let sink_group = adw::PreferencesGroup::new();
        sink_group.set_title("Audio Sinks");
        sink_group.set_description(Some("Toggle routing to secondary outputs"));
        outer_box.append(&sink_group);

        // default sink expander
        let default_expander = adw::ExpanderRow::new();
        default_expander.set_title("Default sink");
        default_expander.set_subtitle("Loading...");
        let icon = gtk4::Image::from_icon_name("audio-volume-high-symbolic");
        default_expander.add_prefix(&icon);
        let default_change_btn = gtk4::Button::with_label("Change");
        default_change_btn.set_valign(Align::Center);
        default_change_btn.add_css_class("flat");
        default_expander.add_suffix(&default_change_btn);

        // default volume slider inside expander
        let default_vol_row = adw::ActionRow::new();
        default_vol_row.set_title("Volume");
        let default_scale = gtk4::Scale::with_range(Orientation::Horizontal, 0.0, 1.0, 0.01);
        default_scale.set_hexpand(true);
        default_scale.set_valign(Align::Center);
        default_scale.set_width_request(200);
        default_scale.set_draw_value(true);
        default_scale.set_format_value_func(|_, v| format!("{:.0}%", v * 100.0));
        default_vol_row.add_suffix(&default_scale);
        default_expander.add_row(&default_vol_row);
        sink_group.add(&default_expander);

        // quick actions group
        let action_group = adw::PreferencesGroup::new();
        action_group.set_title("Quick Actions");
        outer_box.append(&action_group);

        let action_row = adw::ActionRow::new();
        action_row.set_title("Route audio");
        action_row.set_subtitle("Enable or disable all secondary outputs at once");

        let toggle_all_btn = gtk4::Button::with_label("Enable All");
        toggle_all_btn.set_valign(Align::Center);
        toggle_all_btn.add_css_class("suggested-action");
        toggle_all_btn.set_sensitive(false);

        action_row.add_suffix(&toggle_all_btn);
        action_group.add(&action_row);

        // channels used to communicate from async tokio tasks back to the GTK thread
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<UiMsg>();
        let (vol_tx, mut vol_rx) = mpsc::unbounded_channel::<VolumeUpdate>();

        // volume updates are debounced and coalesced in a single async worker
        {
            let proxy_vol = Arc::clone(&proxy);
            let ui_tx_vol = ui_tx.clone();
            rt.spawn(async move {
                loop {
                    let Some(first) = vol_rx.recv().await else {
                        break;
                    };
                    let mut pending: HashMap<String, f32> = HashMap::new();
                    pending.insert(first.name, first.volume);
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    while let Ok(update) = vol_rx.try_recv() {
                        pending.insert(update.name, update.volume);
                    }
                    for (name, volume) in pending {
                        if let Err(e) = proxy_vol.set_sink_volume(&name, volume).await {
                            let _ = ui_tx_vol.send(UiMsg::Error(format!(
                                "Failed to set volume for {name}: {e}"
                            )));
                        }
                    }
                }
            });
        }

        let current_default: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));

        // wire the default sink volume slider once; the target sink name is looked up
        // dynamically so it follows default sink changes
        let default_scale_handler = {
            let vol_tx_default = vol_tx.clone();
            let current_default_for_scale = Rc::clone(&current_default);
            default_scale.connect_value_changed(move |s| {
                if let Some(name) = current_default_for_scale.borrow().clone() {
                    let _ = vol_tx_default.send(VolumeUpdate {
                        name,
                        volume: s.value() as f32,
                    });
                }
            })
        };

        let ui_state = Rc::new(RefCell::new(UiState {
            sink_group: sink_group.clone(),
            default_expander: default_expander.clone(),
            default_scale: default_scale.clone(),
            default_scale_handler,
            all_btn: toggle_all_btn.clone(),
            toast_overlay: toast_overlay.clone(),
            rows: HashMap::new(),
            sinks: Vec::new(),
            current_default,
        }));

        // helper to create rows needs these clones
        let proxy_for_rows = Arc::clone(&proxy);
        let rt_for_rows = rt.clone();
        let vol_tx_for_rows = vol_tx.clone();
        let ui_tx_for_rows = ui_tx.clone();

        // default sink popover
        {
            let proxy = Arc::clone(&proxy);
            let rt2 = rt.clone();
            let ui_tx_pop = ui_tx.clone();
            let ui_pop = Rc::clone(&ui_state);

            let popover = gtk4::Popover::new();
            popover.set_parent(&default_change_btn);

            let pop_box = GBox::builder()
                .orientation(Orientation::Vertical)
                .spacing(4)
                .margin_top(8)
                .margin_bottom(8)
                .margin_start(8)
                .margin_end(8)
                .build();
            popover.set_child(Some(&pop_box));

            default_change_btn.connect_clicked(move |_| {
                while let Some(child) = pop_box.first_child() {
                    pop_box.remove(&child);
                }

                let sinks = ui_pop.borrow().sinks.clone();
                if sinks.is_empty() {
                    let label = gtk4::Label::new(Some("No sinks available"));
                    pop_box.append(&label);
                }
                for sink in sinks {
                    let btn = gtk4::Button::with_label(&sink.description);
                    btn.add_css_class("flat");
                    if sink.is_default {
                        btn.add_css_class("accent");
                    }

                    let proxy2 = Arc::clone(&proxy);
                    let rt3 = rt2.clone();
                    let popover2 = popover.clone();
                    let name = sink.name.clone();
                    let desc = sink.description.clone();
                    let ui_tx_btn = ui_tx_pop.clone();

                    btn.connect_clicked(move |_| {
                        popover2.popdown();
                        let proxy3 = Arc::clone(&proxy2);
                        let name2 = name.clone();
                        let desc2 = desc.clone();
                        let ui_tx2 = ui_tx_btn.clone();
                        rt3.spawn(async move {
                            if let Err(e) = proxy3.set_default_sink(&name2).await {
                                let _ = ui_tx2.send(UiMsg::Error(format!(
                                    "Failed to set default to {desc2}: {e}"
                                )));
                            }
                            if let Ok(sinks) = proxy3.list_sinks().await {
                                let _ = ui_tx2.send(UiMsg::Sinks(sinks));
                            }
                        });
                    });
                    pop_box.append(&btn);
                }
                popover.popup();
            });
        }

        // quick action button
        {
            let proxy = Arc::clone(&proxy);
            let rt2 = rt.clone();
            let ui_tx_all = ui_tx.clone();
            let ui_all = Rc::clone(&ui_state);

            toggle_all_btn.connect_clicked(move |_| {
                let (targets, enable) = {
                    let state = ui_all.borrow();
                    let targets: Vec<SinkInfo> = state
                        .sinks
                        .iter()
                        .filter(|s| !s.is_default)
                        .cloned()
                        .collect();
                    let all_enabled = !targets.is_empty() && targets.iter().all(|s| s.is_enabled);
                    (targets, !all_enabled)
                };
                if targets.is_empty() {
                    return;
                }

                {
                    let mut state = ui_all.borrow_mut();
                    for target in &targets {
                        if let Some(sink) = state.sinks.iter_mut().find(|s| s.name == target.name) {
                            sink.is_enabled = enable;
                        }
                    }
                    for target in &targets {
                        if let Some(row) = state.rows.get(&target.name) {
                            row.switch.block_signal(&row.switch_handler);
                            row.switch.set_active(enable);
                            row.switch.unblock_signal(&row.switch_handler);
                        }
                    }
                    update_all_button(&mut state);
                }

                for target in targets {
                    let proxy2 = Arc::clone(&proxy);
                    let ui_tx2 = ui_tx_all.clone();
                    rt2.spawn(async move {
                        if let Err(e) = proxy2.set_sink_enabled(&target.name, enable).await {
                            let _ = ui_tx2.send(UiMsg::Error(format!(
                                "Failed to update {}: {e}",
                                target.description
                            )));
                            if let Ok(sinks) = proxy2.list_sinks().await {
                                let _ = ui_tx2.send(UiMsg::Sinks(sinks));
                            }
                        }
                    });
                }
            });
        }

        spawn_initial_fetch(Arc::clone(&proxy), ui_tx.clone(), rt.clone());

        // Low-frequency fallback poll so the UI recovers if signals are missed
        // (for example after the daemon restarts and signal streams end).
        {
            let proxy_poll = Arc::clone(&proxy);
            let ui_tx_poll = ui_tx.clone();
            rt.spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    if let Ok(sinks) = proxy_poll.list_sinks().await {
                        let _ = ui_tx_poll.send(UiMsg::Sinks(sinks));
                    }
                }
            });
        }

        // four signal listeners, each triggering a refresh
        spawn_signal_loop(
            rt.clone(),
            Arc::clone(&proxy),
            ui_tx.clone(),
            SignalKind::Sinks,
        );
        spawn_signal_loop(
            rt.clone(),
            Arc::clone(&proxy),
            ui_tx.clone(),
            SignalKind::Default,
        );
        spawn_signal_loop(
            rt.clone(),
            Arc::clone(&proxy),
            ui_tx.clone(),
            SignalKind::LinkState,
        );
        spawn_signal_loop(
            rt.clone(),
            Arc::clone(&proxy),
            ui_tx.clone(),
            SignalKind::SinkEnabled,
        );

        // drive UI updates on the GTK main loop
        {
            let ui_recv = Rc::clone(&ui_state);
            let proxy_recv = Arc::clone(&proxy_for_rows);
            let rt_recv = rt_for_rows.clone();
            let vol_tx_recv = vol_tx_for_rows.clone();
            let ui_tx_recv = ui_tx_for_rows.clone();

            glib::spawn_future_local(async move {
                while let Some(msg) = ui_rx.recv().await {
                    match msg {
                        UiMsg::Sinks(sinks) => apply_sinks(
                            &ui_recv,
                            sinks,
                            &proxy_recv,
                            &rt_recv,
                            &vol_tx_recv,
                            &ui_tx_recv,
                        ),
                        UiMsg::RowVolume { name, volume } => {
                            let state = ui_recv.borrow();
                            if let Some(row) = state.rows.get(&name) {
                                row.scale.block_signal(&row.scale_handler);
                                row.scale.set_value(volume.clamp(0.0, 1.0));
                                row.scale.unblock_signal(&row.scale_handler);
                            }
                        }
                        UiMsg::DefaultVolume { name, volume } => {
                            let state = ui_recv.borrow();
                            if state.current_default.borrow().as_deref() == Some(name.as_str()) {
                                state
                                    .default_scale
                                    .block_signal(&state.default_scale_handler);
                                state.default_scale.set_value(volume.clamp(0.0, 1.0));
                                state
                                    .default_scale
                                    .unblock_signal(&state.default_scale_handler);
                            }
                        }
                        UiMsg::Error(message) => {
                            show_toast(&ui_recv, &message);
                        }
                        UiMsg::NoSinks => {
                            let state = ui_recv.borrow();
                            state
                                .default_expander
                                .set_subtitle("No audio sinks detected");
                        }
                    }
                }
            });
        }

        Self { window }
    }

    pub fn present(&self) {
        self.window.present();
    }
}

fn show_toast(ui: &Rc<RefCell<UiState>>, message: &str) {
    let overlay = ui.borrow().toast_overlay.clone();
    let toast = adw::Toast::new(message);
    toast.set_timeout(4);
    overlay.add_toast(toast);
}

fn update_all_button(state: &mut UiState) {
    let all_enabled = {
        let targets: Vec<&SinkInfo> = state.sinks.iter().filter(|s| !s.is_default).collect();
        !targets.is_empty() && targets.iter().all(|s| s.is_enabled)
    };
    let has_targets = state.sinks.iter().any(|s| !s.is_default);

    state.all_btn.set_sensitive(has_targets);
    if all_enabled {
        state.all_btn.set_label("Disable All");
        state.all_btn.remove_css_class("suggested-action");
        state.all_btn.add_css_class("destructive-action");
    } else {
        state.all_btn.set_label("Enable All");
        state.all_btn.remove_css_class("destructive-action");
        state.all_btn.add_css_class("suggested-action");
    }
}

fn status_subtitle(sink: &SinkInfo) -> String {
    if sink.is_linked {
        format!("{} · Linked", sink.name)
    } else if !sink.link_error.is_empty() {
        format!("{} · {}", sink.name, sink.link_error)
    } else if sink.is_enabled {
        format!("{} · Waiting to link", sink.name)
    } else {
        sink.name.clone()
    }
}

fn create_sink_row(
    ui: &Rc<RefCell<UiState>>,
    sink: &SinkInfo,
    proxy: &Arc<PatchwireDaemonProxy<'static>>,
    rt: &Handle,
    vol_tx: &mpsc::UnboundedSender<VolumeUpdate>,
    ui_tx: &mpsc::UnboundedSender<UiMsg>,
) -> SinkRow {
    // expander row (the sink header)
    let expander = adw::ExpanderRow::new();
    expander.set_title(&sink.description);
    expander.set_subtitle(&status_subtitle(sink));

    // toggle switch on the right
    let toggle = gtk4::Switch::new();
    toggle.set_valign(Align::Center);
    expander.add_suffix(&toggle);

    // wire toggle
    let switch_handler = {
        let name = sink.name.clone();
        let proxy2 = Arc::clone(proxy);
        let rt2 = rt.clone();
        let ui_tx2 = ui_tx.clone();
        let ui_weak: Weak<RefCell<UiState>> = Rc::downgrade(ui);

        toggle.connect_active_notify(move |t| {
            let enabled = t.is_active();
            let name = name.clone();
            let proxy3 = Arc::clone(&proxy2);
            let ui_tx3 = ui_tx2.clone();

            if let Some(ui_rc) = ui_weak.upgrade() {
                let mut state = ui_rc.borrow_mut();
                if let Some(s) = state.sinks.iter_mut().find(|s| s.name == name) {
                    s.is_enabled = enabled;
                }
                update_all_button(&mut state);
            }

            rt2.spawn(async move {
                if let Err(e) = proxy3.set_sink_enabled(&name, enabled).await {
                    let _ = ui_tx3.send(UiMsg::Error(format!("Failed to update {name}: {e}")));
                    if let Ok(sinks) = proxy3.list_sinks().await {
                        let _ = ui_tx3.send(UiMsg::Sinks(sinks));
                    }
                }
            });
        })
    };

    toggle.block_signal(&switch_handler);
    toggle.set_active(sink.is_enabled);
    toggle.unblock_signal(&switch_handler);

    // volume row inside the expander
    let vol_row = adw::ActionRow::new();
    vol_row.set_title("Volume");

    let scale = gtk4::Scale::with_range(Orientation::Horizontal, 0.0, 1.0, 0.01);
    scale.set_hexpand(true);
    scale.set_valign(Align::Center);
    scale.set_width_request(200);
    scale.set_draw_value(true);
    scale.set_format_value_func(|_, v| format!("{:.0}%", v * 100.0));
    scale.set_value(1.0);

    let scale_handler = {
        let name = sink.name.clone();
        let vol_tx = vol_tx.clone();
        scale.connect_value_changed(move |s| {
            let _ = vol_tx.send(VolumeUpdate {
                name: name.clone(),
                volume: s.value() as f32,
            });
        })
    };

    // fetch current volume asynchronously (never block the GTK thread)
    {
        let proxy_vol = Arc::clone(proxy);
        let ui_tx_vol = ui_tx.clone();
        let name = sink.name.clone();
        rt.spawn(async move {
            if let Ok(volume) = proxy_vol.get_sink_volume(&name).await {
                let _ = ui_tx_vol.send(UiMsg::RowVolume { name, volume });
            }
        });
    }

    vol_row.add_suffix(&scale);
    expander.add_row(&vol_row);

    SinkRow {
        expander,
        switch: toggle,
        switch_handler,
        scale,
        scale_handler,
    }
}

fn apply_sinks(
    ui: &Rc<RefCell<UiState>>,
    sinks: Vec<SinkInfo>,
    proxy: &Arc<PatchwireDaemonProxy<'static>>,
    rt: &Handle,
    vol_tx: &mpsc::UnboundedSender<VolumeUpdate>,
    ui_tx: &mpsc::UnboundedSender<UiMsg>,
) {
    let mut state = ui.borrow_mut();
    state.sinks = sinks.clone();

    // Update default sink header and fetch its volume when the default changes.
    let new_default = sinks.iter().find(|s| s.is_default).cloned();
    let previous_default = state.current_default.borrow().clone();
    match new_default {
        Some(default) => {
            state.default_expander.set_subtitle(&default.description);
            *state.current_default.borrow_mut() = Some(default.name.clone());
            if previous_default.as_deref() != Some(default.name.as_str()) {
                let proxy_vol = Arc::clone(proxy);
                let ui_tx_vol = ui_tx.clone();
                let name = default.name.clone();
                rt.spawn(async move {
                    if let Ok(volume) = proxy_vol.get_sink_volume(&name).await {
                        let _ = ui_tx_vol.send(UiMsg::DefaultVolume { name, volume });
                    }
                });
            }
        }
        None => {
            *state.current_default.borrow_mut() = None;
            if previous_default.is_some() {
                state.default_expander.set_subtitle("No default sink");
            }
        }
    }

    // remove rows for sinks that disappeared or became the default
    let active_names: std::collections::HashSet<String> = sinks
        .iter()
        .filter(|s| !s.is_default)
        .map(|s| s.name.clone())
        .collect();
    let stale_rows: Vec<String> = state
        .rows
        .keys()
        .filter(|name| !active_names.contains(*name))
        .cloned()
        .collect();
    for name in stale_rows {
        if let Some(row) = state.rows.remove(&name) {
            let SinkRow {
                expander,
                switch,
                switch_handler,
                scale,
                scale_handler,
            } = row;
            switch.disconnect(switch_handler);
            scale.disconnect(scale_handler);
            state.sink_group.remove(&expander);
        }
    }

    // update existing rows in place, create new ones only when needed
    for sink in sinks.iter().filter(|s| !s.is_default) {
        if let Some(row) = state.rows.get(&sink.name) {
            row.expander.set_title(&sink.description);
            row.expander.set_subtitle(&status_subtitle(sink));
            row.expander
                .set_tooltip_text(if sink.link_error.is_empty() {
                    None
                } else {
                    Some(&sink.link_error)
                });
            if row.switch.is_active() != sink.is_enabled {
                row.switch.block_signal(&row.switch_handler);
                row.switch.set_active(sink.is_enabled);
                row.switch.unblock_signal(&row.switch_handler);
            }
        } else {
            let row = create_sink_row(ui, sink, proxy, rt, vol_tx, ui_tx);
            state.sink_group.add(&row.expander);
            state.rows.insert(sink.name.clone(), row);
        }
    }

    update_all_button(&mut state);
}

enum SignalKind {
    Sinks,
    Default,
    LinkState,
    SinkEnabled,
}

fn spawn_signal_loop(
    rt: Handle,
    proxy: Arc<PatchwireDaemonProxy<'static>>,
    ui_tx: mpsc::UnboundedSender<UiMsg>,
    kind: SignalKind,
) {
    rt.spawn(async move {
        use futures_util::StreamExt;
        match kind {
            SignalKind::Sinks => {
                if let Ok(mut stream) = proxy.receive_sinks_changed().await {
                    while stream.next().await.is_some() {
                        refresh_now(&proxy, &ui_tx).await;
                    }
                }
            }
            SignalKind::Default => {
                if let Ok(mut stream) = proxy.receive_default_changed().await {
                    while stream.next().await.is_some() {
                        refresh_now(&proxy, &ui_tx).await;
                    }
                }
            }
            SignalKind::LinkState => {
                if let Ok(mut stream) = proxy.receive_link_state_changed().await {
                    while stream.next().await.is_some() {
                        refresh_now(&proxy, &ui_tx).await;
                    }
                }
            }
            SignalKind::SinkEnabled => {
                if let Ok(mut stream) = proxy.receive_sink_enabled_changed().await {
                    while stream.next().await.is_some() {
                        refresh_now(&proxy, &ui_tx).await;
                    }
                }
            }
        }
    });
}

async fn refresh_now(
    proxy: &Arc<PatchwireDaemonProxy<'static>>,
    ui_tx: &mpsc::UnboundedSender<UiMsg>,
) {
    if let Ok(sinks) = proxy.list_sinks().await {
        let _ = ui_tx.send(UiMsg::Sinks(sinks));
    }
}

fn spawn_initial_fetch(
    proxy: Arc<PatchwireDaemonProxy<'static>>,
    ui_tx: mpsc::UnboundedSender<UiMsg>,
    rt: Handle,
) {
    rt.spawn(async move {
        for _ in 0..10 {
            match proxy.list_sinks().await {
                Ok(sinks) if !sinks.is_empty() => {
                    let _ = ui_tx.send(UiMsg::Sinks(sinks));
                    return;
                }
                Ok(_) => {}
                Err(e) => {
                    let _ = ui_tx.send(UiMsg::Error(format!("Failed to query daemon: {e}")));
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let _ = ui_tx.send(UiMsg::NoSinks);
    });
}
