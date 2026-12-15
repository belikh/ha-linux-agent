use crate::config::Config;
use crate::discovery::{
    availability_topic, command_topic, device_discovery, discovery_config_topic, event_topic,
    owned_topics, state_topic, update_topic, RetiredComponent,
};
use crate::model::{CommandDescriptor, Component, DeviceInfo, Origin, SensorDescriptor, SensorState};
use crate::sd_notify;
use crate::traits::{AgentEvent, CommandBackend, SensorBackend};
use rumqttc::{AsyncClient, ConnectReturnCode, ConnectionError, Event, MqttOptions, Packet, QoS, Transport};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior};
use tracing::{info, warn};

/// Per-backend poll and per-command execution bound. A backend that hangs
/// (a wedged daemon, a stalled D-Bus call) is skipped for this tick — it
/// can never freeze the shared state publish again.
const BACKEND_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on any single publish against the request channel so a stalled
/// eventloop cannot block the poll or shutdown paths indefinitely.
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(5);
/// Reconnect backoff bounds: exponential 1 s -> 60 s with ±20 % jitter so a
/// broker restart cannot synchronise hosts into a reconnect stampede.
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);

const AVAILABILITY_ONLINE: &str = "online";
const AVAILABILITY_OFFLINE: &str = "offline";

/// How long `{"migrate_discovery": true}` stays on legacy per-entity topics
/// before being cleared (gives a restarting HA instance time to re-subscribe).
const MIGRATION_HINT_HOLD: Duration = Duration::from_secs(30);
const MIGRATION_SCHEMA_VERSION: u32 = 1;
const MIGRATION_MARKER_FILE: &str = "discovery-migration";

/// Settle time between a command completing and the out-of-band state
/// re-publish it triggers. `systemctl start` returns when the job is
/// enqueued and sysfs writes land asynchronously, so reading back instantly
/// can report the pre-command value.
const COMMAND_SETTLE_DELAY: Duration = Duration::from_millis(200);

/// Thread-safe slot holding the active `AsyncClient`, allowing credential
/// hot-reload (`SIGHUP` / auth refusal) or `AgentEvent::ReconnectMqtt` to
/// swap in a freshly constructed client without restarting background tasks.
#[derive(Clone)]
struct ClientSlot {
    inner: Arc<RwLock<AsyncClient>>,
}

impl ClientSlot {
    fn new(client: AsyncClient) -> Self {
        Self {
            inner: Arc::new(RwLock::new(client)),
        }
    }

    fn get(&self) -> AsyncClient {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn swap(&self, new_client: AsyncClient) -> AsyncClient {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *guard, new_client)
    }
}

#[derive(Debug, Clone, Copy)]
enum RefreshKind {
    Immediate,
    AfterCommand,
}

pub struct Agent {
    config: Config,
    sensor_backends: Vec<Box<dyn SensorBackend>>,
    command_backends: Vec<Box<dyn CommandBackend>>,
}

impl Agent {
    pub fn new(
        config: Config,
        sensor_backends: Vec<Box<dyn SensorBackend>>,
        command_backends: Vec<Box<dyn CommandBackend>>,
    ) -> Self {
        Self {
            config,
            sensor_backends,
            command_backends,
        }
    }

    /// Build the single-device HA MQTT discovery topic and payload for the
    /// currently configured backends. Used both at runtime and by the
    /// `dump-discovery` CLI subcommand.
    pub fn build_discovery_payload(&self) -> (String, serde_json::Value) {
        let device_id = &self.config.device.id;
        let prefix = &self.config.mqtt.discovery_prefix;
        let device = build_device_info(&self.config);
        let origin = Origin::agent();
        let expire_after = expire_after_secs(self.config.mqtt.poll_interval_secs);
        let sensor_descriptors: Vec<_> = self
            .sensor_backends
            .iter()
            .flat_map(|b| b.sensors())
            .collect();
        let command_descriptors: Vec<_> = self
            .command_backends
            .iter()
            .flat_map(|b| b.commands())
            .collect();
        let launcher_profile_ids: Vec<String> = self
            .config
            .backends
            .launcher
            .apps
            .iter()
            .map(|p| p.id.clone())
            .collect();
        let retired = retired_components(&launcher_profile_ids);
        device_discovery(
            prefix,
            &device,
            &origin,
            device_id,
            expire_after,
            &sensor_descriptors,
            &command_descriptors,
            &retired,
        )
    }

    /// Run until SIGTERM/SIGINT: retained `offline` then a clean
    /// `disconnect()` on exit (the broker discards the last will on a
    /// graceful disconnect, so the offline must be published explicitly).
    pub async fn run(self) -> anyhow::Result<()> {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        tokio::spawn(async move {
            shutdown_signal().await;
            let _ = shutdown_tx.send(true);
        });
        self.run_with_shutdown(shutdown_rx).await
    }

    /// The supervisor loop. Public so integration tests drive the shutdown
    /// channel directly instead of raising process signals.
    pub async fn run_with_shutdown(
        self,
        mut shutdown: watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        let device_id = self.config.device.id.clone();
        let prefix = self.config.mqtt.discovery_prefix.clone();
        let poll_interval = Duration::from_secs(self.config.mqtt.poll_interval_secs.max(1));
        let reassert_interval = self.config.mqtt.reassert_interval_secs;
        let expire_after = expire_after_secs(self.config.mqtt.poll_interval_secs);
        let heartbeat_interval = Duration::from_secs(effective_heartbeat_secs(
            expire_after,
            self.config.mqtt.heartbeat_interval_secs,
        ));
        let change_only = self.config.mqtt.change_only;

        let device = build_device_info(&self.config);
        let origin = Origin::agent();
        let avail_topic = availability_topic(&device_id);
        let client_id = format!("ha-linux-agent-{device_id}");

        let mut current_password = self.config.mqtt.resolve_password()?;
        let opts = build_mqtt_options(
            &self.config,
            &client_id,
            current_password.as_deref(),
            Some(&avail_topic),
        )?;
        let (initial_client, mut eventloop) = AsyncClient::new(opts, 64);
        let client_slot = ClientSlot::new(initial_client);

        // -- Static surface, computed once so discovery, state seeding, and
        //    decommission can never drift apart. --
        let sensor_descriptors: Vec<_> = self
            .sensor_backends
            .iter()
            .flat_map(|b| b.sensors())
            .collect();
        let command_descriptors: Vec<_> = self
            .command_backends
            .iter()
            .flat_map(|b| b.commands())
            .collect();
        let launcher_profile_ids: Vec<String> = self
            .config
            .backends
            .launcher
            .apps
            .iter()
            .map(|p| p.id.clone())
            .collect();
        let retired = retired_components(&launcher_profile_ids);

        let (discovery_topic, discovery_json) = device_discovery(
            &prefix,
            &device,
            &origin,
            &device_id,
            expire_after,
            &sensor_descriptors,
            &command_descriptors,
            &retired,
        );
        let discovery_payload = Arc::new((
            discovery_topic,
            serde_json::to_vec(&discovery_json).unwrap(),
        ));
        let legacy_topics = Arc::new(legacy_discovery_topics(
            &prefix,
            &device_id,
            &sensor_descriptors,
            &command_descriptors,
            &launcher_profile_ids,
        ));
        let state_dir = self.config.resolve_state_dir();
        let marker_path = state_dir.as_ref().map(|d| d.join(MIGRATION_MARKER_FILE));

        // command_topic -> (backend index, command id)
        let mut command_routes: HashMap<String, (usize, String)> = HashMap::new();
        let command_backends: Vec<Arc<dyn CommandBackend>> = self
            .command_backends
            .into_iter()
            .map(Arc::from)
            .collect();
        for (idx, backend) in command_backends.iter().enumerate() {
            for cmd in backend.commands() {
                let topic = command_topic(&device_id, &cmd.id);
                command_routes.insert(topic, (idx, cmd.id.clone()));
            }
        }

        let birth_topic = format!("{prefix}/status");
        let mut subscribe_topics: Vec<String> = command_routes.keys().cloned().collect();
        subscribe_topics.push(birth_topic.clone());

        let sensor_backends: Vec<Arc<dyn SensorBackend>> =
            self.sensor_backends.into_iter().map(Arc::from).collect();

        let connected = Arc::new(AtomicBool::new(false));
        let dispatch_lock = Arc::new(tokio::sync::Mutex::new(()));

        // Channels for refresh triggers, push state updates, and reconnect requests.
        let (refresh_tx, mut refresh_rx) = mpsc::channel::<RefreshKind>(8);
        let (state_update_tx, mut state_update_rx) = mpsc::channel::<Vec<SensorState>>(64);
        let (event_tx, mut event_rx) = mpsc::channel::<AgentEvent>(128);
        let (reconnect_tx, mut reconnect_rx) = mpsc::channel::<()>(4);

        // -- Spawn push-based backend subscribe() tasks. --
        for backend in &sensor_backends {
            let backend = backend.clone();
            let tx = event_tx.clone();
            let mut sub_shutdown = shutdown.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = backend.subscribe(tx) => {}
                    _ = sub_shutdown.changed() => {}
                }
            });
        }
        drop(event_tx);

        // -- Event router task: translates AgentEvents into MQTT publishes / triggers. --
        {
            let ev_client = client_slot.clone();
            let ev_device_id = device_id.clone();
            let ev_connected = connected.clone();
            let ev_state_tx = state_update_tx;
            let ev_reconnect_tx = reconnect_tx.clone();
            let mut ev_shutdown = shutdown.clone();
            tokio::spawn(async move {
                loop {
                    let ev = tokio::select! {
                        ev = event_rx.recv() => match ev {
                            Some(e) => e,
                            None => return,
                        },
                        _ = ev_shutdown.changed() => return,
                    };
                    match ev {
                        AgentEvent::StateUpdate(states) => {
                            if !states.is_empty() {
                                let _ = ev_state_tx.send(states).await;
                            }
                        }
                        AgentEvent::HaEvent {
                            id,
                            event_type,
                            mut attributes,
                        } => {
                            if !ev_connected.load(Ordering::SeqCst) {
                                continue;
                            }
                            attributes.insert(
                                "event_type".to_string(),
                                serde_json::Value::String(event_type),
                            );
                            let topic = event_topic(&ev_device_id, &id);
                            let bytes = serde_json::to_vec(&serde_json::Value::Object(attributes))
                                .unwrap_or_default();
                            let c = ev_client.get();
                            match tokio::time::timeout(
                                PUBLISH_TIMEOUT,
                                c.publish(&topic, QoS::AtLeastOnce, false, bytes),
                            )
                            .await
                            {
                                Ok(Ok(())) => {}
                                Ok(Err(e)) => warn!("publishing event to {topic}: {e}"),
                                Err(_) => warn!("event publish to {topic} timed out"),
                            }
                        }
                        AgentEvent::UpdateState { id, payload } => {
                            if !ev_connected.load(Ordering::SeqCst) {
                                continue;
                            }
                            let topic = update_topic(&ev_device_id, &id);
                            let bytes = serde_json::to_vec(&payload).unwrap_or_default();
                            let c = ev_client.get();
                            match tokio::time::timeout(
                                PUBLISH_TIMEOUT,
                                c.publish(&topic, QoS::AtLeastOnce, true, bytes),
                            )
                            .await
                            {
                                Ok(Ok(())) => {}
                                Ok(Err(e)) => warn!("publishing update state to {topic}: {e}"),
                                Err(_) => warn!("update state publish to {topic} timed out"),
                            }
                        }
                        AgentEvent::ReconnectMqtt => {
                            let _ = ev_reconnect_tx.try_send(());
                        }
                    }
                }
            });
        }

        // -- Periodic discovery + availability re-assert task. --
        if reassert_interval > 0 {
            let ra_client = client_slot.clone();
            let ra_connected = connected.clone();
            let ra_discovery = discovery_payload.clone();
            let ra_avail = avail_topic.clone();
            let mut ra_shutdown = shutdown.clone();
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_secs(reassert_interval));
                ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
                ticker.tick().await; // first tick completes immediately
                loop {
                    tokio::select! {
                        _ = ticker.tick() => {}
                        _ = ra_shutdown.changed() => return,
                    }
                    if !ra_connected.load(Ordering::SeqCst) {
                        continue;
                    }
                    let c = ra_client.get();
                    publish_device_discovery(&c, &ra_discovery, &ra_avail).await;
                }
            });
        }

        // -- Poll & state snapshot task: interval ticks, command settle refreshes,
        //    ConnAck immediate refreshes, and push StateUpdates. --
        {
            let state_topic = state_topic(&device_id);
            let poll_client = client_slot.clone();
            let poll_connected = connected.clone();
            let poll_lock = dispatch_lock.clone();
            let mut poll_shutdown = shutdown.clone();
            let seeded = seed_state_snapshot(&sensor_descriptors, &command_descriptors);
            let watchdog = sd_notify::watchdog_interval();
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(poll_interval);
                ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
                let mut snapshot = seeded;
                let mut last_published_bytes: Option<Vec<u8>> = None;
                let mut last_published_at: Option<Instant> = None;

                loop {
                    enum Wake {
                        Tick,
                        Refresh(RefreshKind),
                        Push(Vec<SensorState>),
                    }
                    let wake = tokio::select! {
                        _ = ticker.tick() => Wake::Tick,
                        Some(kind) = refresh_rx.recv() => Wake::Refresh(kind),
                        Some(states) = state_update_rx.recv() => Wake::Push(states),
                        _ = poll_shutdown.changed() => return,
                    };

                    let force_publish = match wake {
                        Wake::Tick => {
                            if !poll_connected.load(Ordering::SeqCst) {
                                continue;
                            }
                            let _guard = poll_lock.lock().await;
                            for state in poll_backends(&sensor_backends, BACKEND_TIMEOUT).await {
                                snapshot.insert(state.id, state.value);
                            }
                            false
                        }
                        Wake::Refresh(kind) => {
                            if matches!(kind, RefreshKind::AfterCommand) {
                                tokio::time::sleep(COMMAND_SETTLE_DELAY).await;
                            }
                            if !poll_connected.load(Ordering::SeqCst) {
                                continue;
                            }
                            let _guard = poll_lock.lock().await;
                            for state in poll_backends(&sensor_backends, BACKEND_TIMEOUT).await {
                                snapshot.insert(state.id, state.value);
                            }
                            true
                        }
                        Wake::Push(states) => {
                            for state in states {
                                snapshot.insert(state.id, state.value);
                            }
                            if !poll_connected.load(Ordering::SeqCst) {
                                continue;
                            }
                            false
                        }
                    };

                    let bytes =
                        serde_json::to_vec(&serde_json::Value::Object(snapshot.clone())).unwrap();
                    let changed = last_published_bytes.as_deref() != Some(bytes.as_slice());
                    let heartbeat_due = last_published_at
                        .is_none_or(|at| at.elapsed() >= heartbeat_interval);

                    if !change_only || force_publish || changed || heartbeat_due {
                        let c = poll_client.get();
                        match tokio::time::timeout(
                            PUBLISH_TIMEOUT,
                            c.publish(&state_topic, QoS::AtLeastOnce, true, bytes.clone()),
                        )
                        .await
                        {
                            Ok(Ok(())) => {
                                last_published_bytes = Some(bytes);
                                last_published_at = Some(Instant::now());
                            }
                            Ok(Err(e)) => warn!("publishing state: {e}"),
                            Err(_) => {
                                warn!("state publish timed out (eventloop stalled?), dropping tick")
                            }
                        }
                    }

                    if watchdog.is_some() {
                        let _ = sd_notify::watchdog_ping().await;
                    }
                }
            });
        }

        let sd = sd_notify::notify_ready().await;
        if sd.is_err() {
            tracing::debug!("sd_notify READY not sent (no NOTIFY_SOCKET)");
        }

        info!(
            device = %device_id,
            "ha-linux-agent connecting to {}:{}",
            self.config.mqtt.host,
            self.config.mqtt.port
        );

        let migrated = Arc::new(AtomicBool::new(migration_already_done(
            marker_path.as_deref(),
        )));
        let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();
        let mut backoff = BACKOFF_MIN;

        loop {
            enum LoopEvent {
                Mqtt(Result<Event, ConnectionError>),
                Sighup,
                Reconnect,
                Shutdown,
            }

            let loop_ev = tokio::select! {
                ev = eventloop.poll() => LoopEvent::Mqtt(ev),
                _ = async {
                    match &mut sighup {
                        Some(sig) => { sig.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => LoopEvent::Sighup,
                Some(()) = reconnect_rx.recv() => LoopEvent::Reconnect,
                _ = shutdown.changed() => LoopEvent::Shutdown,
            };

            match loop_ev {
                LoopEvent::Shutdown => {
                    let c2 = client_slot.get();
                    let avail2 = avail_topic.clone();
                    tokio::spawn(async move {
                        let _ = tokio::time::timeout(
                            PUBLISH_TIMEOUT,
                            c2.publish(&avail2, QoS::AtLeastOnce, true, AVAILABILITY_OFFLINE),
                        )
                        .await;
                        let _ = tokio::time::timeout(PUBLISH_TIMEOUT, c2.disconnect()).await;
                    });
                    while let Ok(Ok(_)) =
                        tokio::time::timeout(PUBLISH_TIMEOUT, eventloop.poll()).await
                    {}
                    info!("shutdown: published offline, disconnected");
                    return Ok(());
                }
                LoopEvent::Sighup => {
                    match self.config.mqtt.resolve_password() {
                        Ok(new_pw) if new_pw != current_password => {
                            info!("SIGHUP: mqtt password changed — rebuilding client and reconnecting");
                            current_password = new_pw;
                            if let Ok(new_opts) = build_mqtt_options(
                                &self.config,
                                &client_id,
                                current_password.as_deref(),
                                Some(&avail_topic),
                            ) {
                                connected.store(false, Ordering::SeqCst);
                                let (new_client, new_eventloop) = AsyncClient::new(new_opts, 64);
                                let old_client = client_slot.swap(new_client);
                                tokio::spawn(async move {
                                    let _ = old_client.disconnect().await;
                                });
                                eventloop = new_eventloop;
                                backoff = BACKOFF_MIN;
                            }
                        }
                        Ok(_) => {
                            info!("SIGHUP received — mqtt password unchanged");
                        }
                        Err(e) => {
                            warn!("SIGHUP: failed reading mqtt password_file: {e}");
                        }
                    }
                }
                LoopEvent::Reconnect => {
                    info!("backend requested MQTT reconnect — rebuilding client");
                    if let Ok(new_pw) = self.config.mqtt.resolve_password() {
                        current_password = new_pw;
                    }
                    if let Ok(new_opts) = build_mqtt_options(
                        &self.config,
                        &client_id,
                        current_password.as_deref(),
                        Some(&avail_topic),
                    ) {
                        connected.store(false, Ordering::SeqCst);
                        let (new_client, new_eventloop) = AsyncClient::new(new_opts, 64);
                        let old_client = client_slot.swap(new_client);
                        tokio::spawn(async move {
                            let _ = old_client.disconnect().await;
                        });
                        eventloop = new_eventloop;
                        backoff = BACKOFF_MIN;
                    }
                }
                LoopEvent::Mqtt(Ok(Event::Incoming(Packet::ConnAck(ack)))) => {
                    backoff = BACKOFF_MIN;
                    connected.store(true, Ordering::SeqCst);
                    info!(session_present = ack.session_present, "mqtt connected");

                    let client2 = client_slot.get();
                    let avail = avail_topic.clone();
                    let subs = subscribe_topics.clone();
                    let discovery = discovery_payload.clone();
                    let refresh = refresh_tx.clone();
                    let migrated_flag = migrated.clone();
                    let legacy = legacy_topics.clone();
                    let marker = marker_path.clone();
                    let state_dir2 = state_dir.clone();
                    let prefix2 = prefix.clone();
                    let device_id2 = device_id.clone();
                    let sensors = sensor_descriptors.clone();
                    let commands = command_descriptors.clone();
                    let mut mig_shutdown = shutdown.clone();

                    tokio::spawn(async move {
                        for topic in &subs {
                            if let Err(e) = client2.subscribe(topic, QoS::AtLeastOnce).await {
                                warn!("subscribing to {topic}: {e}");
                            }
                        }
                        if let Err(e) = tokio::time::timeout(
                            PUBLISH_TIMEOUT,
                            client2.publish(&avail, QoS::AtLeastOnce, true, AVAILABILITY_ONLINE),
                        )
                        .await
                        {
                            warn!("re-asserting availability: {e:?}");
                        }
                        let _ = refresh.try_send(RefreshKind::Immediate);

                        if !migrated_flag.swap(true, Ordering::SeqCst) {
                            let migrating = start_legacy_migration(
                                &client2,
                                &discovery,
                                &legacy,
                            )
                            .await;
                            // Hold legacy migration hints in a separate task so
                            // discovery/birth/shutdown remain immediately responsive.
                            let c_hold = client2.clone();
                            tokio::spawn(async move {
                                tokio::select! {
                                    _ = tokio::time::sleep(MIGRATION_HINT_HOLD) => {
                                        for topic in &migrating {
                                            publish_retained_bounded(&c_hold, topic, b"").await;
                                        }
                                        record_migration_done(marker.as_deref());
                                        if let Some(dir) = &state_dir2 {
                                            record_discovery(
                                                dir,
                                                &prefix2,
                                                &device_id2,
                                                &sensors,
                                                &commands,
                                                &c_hold,
                                            )
                                            .await;
                                        }
                                    }
                                    _ = mig_shutdown.changed() => {}
                                }
                            });
                        } else {
                            publish_device_discovery(&client2, &discovery, &avail).await;
                            if let Some(dir) = &state_dir2 {
                                record_discovery(
                                    dir,
                                    &prefix2,
                                    &device_id2,
                                    &sensors,
                                    &commands,
                                    &client2,
                                )
                                .await;
                            }
                        }
                    });
                }
                LoopEvent::Mqtt(Ok(Event::Incoming(Packet::Publish(p)))) => {
                    let topic = p.topic.clone();
                    let payload = String::from_utf8_lossy(&p.payload).to_string();
                    if topic == birth_topic && payload.trim() == AVAILABILITY_ONLINE {
                        let client2 = client_slot.get();
                        let discovery = discovery_payload.clone();
                        let avail = avail_topic.clone();
                        let jitter = jitter_duration(self.config.mqtt.discovery_jitter_secs);
                        tokio::spawn(async move {
                            if jitter > Duration::ZERO {
                                tokio::time::sleep(jitter).await;
                            }
                            publish_device_discovery(&client2, &discovery, &avail).await;
                        });
                    } else if let Some((backend_idx, command_id)) = command_routes.get(&topic) {
                        let backend = command_backends[*backend_idx].clone();
                        let id = command_id.clone();
                        let lock = dispatch_lock.clone();
                        let refresh = refresh_tx.clone();
                        tokio::spawn(async move {
                            let _guard = lock.lock().await;
                            info!(command = %id, "dispatching command");
                            match tokio::time::timeout(
                                BACKEND_TIMEOUT,
                                backend.handle(&id, &payload),
                            )
                            .await
                            {
                                Ok(Ok(())) => {
                                    let _ = refresh.try_send(RefreshKind::AfterCommand);
                                }
                                Ok(Err(e)) => warn!("command {id} failed: {e}"),
                                Err(_) => warn!("command {id} timed out"),
                            }
                        });
                    }
                }
                LoopEvent::Mqtt(Ok(_)) => {}
                LoopEvent::Mqtt(Err(e)) => {
                    connected.store(false, Ordering::SeqCst);
                    if is_auth_error(&e) && self.config.mqtt.password_file.is_some() {
                        match self.config.mqtt.resolve_password() {
                            Ok(new_pw) if new_pw != current_password => {
                                info!(
                                    "mqtt auth refused ({e}) and password_file changed — reloading credentials"
                                );
                                current_password = new_pw;
                                if let Ok(new_opts) = build_mqtt_options(
                                    &self.config,
                                    &client_id,
                                    current_password.as_deref(),
                                    Some(&avail_topic),
                                ) {
                                    let (new_client, new_eventloop) =
                                        AsyncClient::new(new_opts, 64);
                                    let _ = client_slot.swap(new_client);
                                    eventloop = new_eventloop;
                                    backoff = BACKOFF_MIN;
                                    continue;
                                }
                            }
                            Ok(_) => {
                                warn!("mqtt auth error: {e} (password_file unchanged)");
                            }
                            Err(read_err) => {
                                warn!("mqtt auth error: {e} (re-reading password_file failed: {read_err})");
                            }
                        }
                    } else {
                        warn!("mqtt connection error: {e}");
                    }

                    let sleep_for = jitter_backoff(backoff);
                    backoff = (backoff * 2).min(BACKOFF_MAX);
                    tokio::select! {
                        _ = tokio::time::sleep(sleep_for) => {}
                        _ = shutdown.changed() => {
                            info!("shutdown during reconnect backoff");
                            return Ok(());
                        }
                        _ = async {
                            match &mut sighup {
                                Some(sig) => { sig.recv().await; }
                                None => std::future::pending::<()>().await,
                            }
                        } => {
                            if let Ok(new_pw) = self.config.mqtt.resolve_password() {
                                if new_pw != current_password {
                                    info!("SIGHUP during backoff: mqtt password changed — reconnecting");
                                    current_password = new_pw;
                                    if let Ok(new_opts) = build_mqtt_options(
                                        &self.config,
                                        &client_id,
                                        current_password.as_deref(),
                                        Some(&avail_topic),
                                    ) {
                                        let (new_client, new_eventloop) = AsyncClient::new(new_opts, 64);
                                        let _ = client_slot.swap(new_client);
                                        eventloop = new_eventloop;
                                        backoff = BACKOFF_MIN;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// `--decommission`: publish zero-length retained payloads to every
    /// owned topic — state, update topics, and availability first, device
    /// discovery config last — which is HA's official entity-removal semantic.
    pub async fn run_decommission(self) -> anyhow::Result<()> {
        let device_id = self.config.device.id.clone();
        let prefix = self.config.mqtt.discovery_prefix.clone();
        let sensor_descriptors: Vec<_> = self
            .sensor_backends
            .iter()
            .flat_map(|b| b.sensors())
            .collect();
        let command_descriptors: Vec<_> = self
            .command_backends
            .iter()
            .flat_map(|b| b.commands())
            .collect();

        let password = self.config.mqtt.resolve_password()?;
        let opts = build_mqtt_options(
            &self.config,
            &format!("ha-linux-agent-decommission-{device_id}"),
            password.as_deref(),
            None,
        )?;
        let (client, mut eventloop) = AsyncClient::new(opts, 64);

        let topics = owned_topics(
            &prefix,
            &device_id,
            &sensor_descriptors,
            &command_descriptors,
        );
        info!(device = %device_id, count = topics.len(), "decommission: clearing owned topics");

        let expected = topics.len();
        let mut publishing = false;
        let mut acks = 0usize;
        let mut disconnecting = false;
        loop {
            if disconnecting {
                match tokio::time::timeout(Duration::from_secs(2), eventloop.poll()).await {
                    Ok(Ok(_)) => continue,
                    Ok(Err(_)) | Err(_) => break,
                }
            }
            match eventloop.poll().await {
                Ok(Event::Incoming(Packet::ConnAck(_))) => {
                    let c2 = client.clone();
                    let topics2 = topics.clone();
                    tokio::spawn(async move {
                        for topic in &topics2 {
                            if let Err(e) = c2.publish(topic, QoS::AtLeastOnce, true, "").await {
                                warn!("decommission: clearing {topic}: {e}");
                            }
                        }
                    });
                    publishing = true;
                }
                Ok(Event::Incoming(Packet::PubAck(_))) => {
                    acks += 1;
                    if publishing && acks >= expected {
                        client.disconnect().await?;
                        disconnecting = true;
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    if publishing && acks >= expected {
                        break;
                    }
                    warn!("decommission: mqtt error: {e}");
                    tokio::time::sleep(jitter_backoff(BACKOFF_MIN)).await;
                }
            }
        }
        if let Some(dir) = self.config.resolve_state_dir() {
            let _ = std::fs::remove_file(dir.join("last-discovery.json"));
            let _ = std::fs::remove_file(dir.join(MIGRATION_MARKER_FILE));
        }
        info!("decommission complete");
        Ok(())
    }
}

fn build_mqtt_options(
    config: &Config,
    client_id: &str,
    password: Option<&str>,
    avail_topic: Option<&str>,
) -> anyhow::Result<MqttOptions> {
    let mut opts = MqttOptions::new(client_id, config.mqtt.host.clone(), config.mqtt.port);
    opts.set_keep_alive(Duration::from_secs(30));
    opts.set_clean_session(true);
    // rumqttc's default max packet size is 10 KiB. A single device-discovery
    // payload (all entities in one retained message) exceeds it once a host
    // enables several backends — e.g. RAPL PL1/PL2 power-limit numbers — which
    // left kiosks unable to publish discovery and stuck reconnecting.
    opts.set_max_packet_size(1024 * 1024, 1024 * 1024);
    if let Some(user) = &config.mqtt.username {
        opts.set_credentials(user, password.unwrap_or_default());
    }
    if config.mqtt.tls {
        let ca = config.mqtt.ca_file.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "mqtt.tls = true requires mqtt.ca_file (PEM path) — rumqttc builds its root store from these bytes"
            )
        })?;
        let pem = std::fs::read(ca)
            .map_err(|e| anyhow::anyhow!("reading mqtt.ca_file {ca}: {e}"))?;
        opts.set_transport(Transport::tls(pem, None, None));
    }
    if let Some(topic) = avail_topic {
        opts.set_last_will(rumqttc::LastWill::new(
            topic,
            AVAILABILITY_OFFLINE,
            QoS::AtLeastOnce,
            true,
        ));
    }
    Ok(opts)
}

fn is_auth_error(e: &ConnectionError) -> bool {
    matches!(
        e,
        ConnectionError::ConnectionRefused(
            ConnectReturnCode::NotAuthorized | ConnectReturnCode::BadUserNamePassword
        )
    )
}

fn expire_after_secs(poll_interval_secs: u64) -> u64 {
    poll_interval_secs.max(1) * 2 + 30
}

/// Effective heartbeat interval when `mqtt.change_only = true`, strictly
/// bounded below `expire_after / 2` so Home Assistant's `expire_after` never
/// marks unchanged sensors unavailable.
pub fn effective_heartbeat_secs(expire_after: u64, configured: Option<u64>) -> u64 {
    let max_safe = (expire_after / 2).saturating_sub(1).max(1);
    match configured {
        Some(v) if v > 0 => v.min(max_safe),
        _ => max_safe,
    }
}

fn build_device_info(config: &Config) -> DeviceInfo {
    DeviceInfo {
        identifiers: vec![config.device.id.clone()],
        name: config.device.name.clone(),
        model: "ha-linux-agent".to_string(),
        manufacturer: "ha-linux-agent".to_string(),
        sw_version: env!("CARGO_PKG_VERSION").to_string(),
        configuration_url: Some("https://github.com/belikh/ha-linux-agent".to_string()),
        hw_version: kernel_release(),
        connections: primary_mac().map(|c| vec![c]),
    }
}

fn kernel_release() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn primary_mac() -> Option<(String, String)> {
    let mut entries: Vec<_> = std::fs::read_dir("/sys/class/net")
        .ok()?
        .filter_map(|e| e.ok())
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == "lo" {
            continue;
        }
        if let Ok(mac) = std::fs::read_to_string(entry.path().join("address")) {
            let mac = mac.trim();
            if !mac.is_empty() && mac != "00:00:00:00:00:00" {
                return Some(("mac".to_string(), mac.to_string()));
            }
        }
    }
    None
}

async fn poll_backends(backends: &[Arc<dyn SensorBackend>], timeout: Duration) -> Vec<SensorState> {
    let mut jobs: JoinSet<Vec<SensorState>> = JoinSet::new();
    for backend in backends {
        let backend = backend.clone();
        jobs.spawn(async move {
            match tokio::time::timeout(timeout, backend.poll()).await {
                Ok(states) => states,
                Err(_) => {
                    warn!(backend = backend.id(), "poll timed out, skipping this tick");
                    Vec::new()
                }
            }
        });
    }
    let mut out = Vec::new();
    while let Some(res) = jobs.join_next().await {
        if let Ok(states) = res {
            out.extend(states);
        }
    }
    out
}

/// Pre-seed the shared state JSON map with explicit `null` for every key
/// declared on the shared state topic. Dedicated-topic components (`Event`,
/// `Update`) are excluded because they publish on their own topics.
pub(crate) fn seed_state_snapshot(
    sensor_descriptors: &[SensorDescriptor],
    command_descriptors: &[CommandDescriptor],
) -> serde_json::Map<String, serde_json::Value> {
    let mut map = serde_json::Map::new();
    for d in sensor_descriptors {
        if matches!(d.component, Component::Event | Component::Update) {
            continue;
        }
        map.insert(d.id.clone(), serde_json::Value::Null);
    }
    for d in command_descriptors {
        for key in d.state_keys() {
            map.insert(key, serde_json::Value::Null);
        }
    }
    map
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LegacyAction {
    Migrate,
    Remove,
}

pub(crate) fn legacy_discovery_topics(
    prefix: &str,
    device_id: &str,
    sensor_descriptors: &[SensorDescriptor],
    command_descriptors: &[CommandDescriptor],
    launcher_profile_ids: &[String],
) -> Vec<(String, LegacyAction)> {
    let migrate: Vec<String> = sensor_descriptors
        .iter()
        .map(|d| discovery_config_topic(prefix, d.component.discovery_key(), device_id, &d.id))
        .chain(
            command_descriptors
                .iter()
                .filter(|d| d.discoverable)
                .map(|d| {
                    discovery_config_topic(prefix, d.component.discovery_key(), device_id, &d.id)
                }),
        )
        .collect();
    let claimed: HashSet<&String> = migrate.iter().collect();

    let mut out: Vec<(String, LegacyAction)> = Vec::new();
    for (platform, entity_id) in retired_legacy_entities(launcher_profile_ids) {
        let topic = discovery_config_topic(prefix, &platform, device_id, &entity_id);
        if claimed.contains(&topic) {
            continue;
        }
        out.push((topic, LegacyAction::Remove));
    }
    out.extend(migrate.into_iter().map(|t| (t, LegacyAction::Migrate)));
    out
}

fn retired_legacy_entities(launcher_profile_ids: &[String]) -> Vec<(String, String)> {
    const STATIC: &[(&str, &str)] = &[
        ("sensor", "cpu_governor"),
        ("sensor", "cpu_energy_performance_preference"),
        ("sensor", "backlight_brightness"),
        ("binary_sensor", "locked"),
        ("button", "lock"),
        ("sensor", "uptime_seconds"),
    ];
    let mut out: Vec<(String, String)> = STATIC
        .iter()
        .map(|(p, id)| (p.to_string(), id.to_string()))
        .collect();
    for id in launcher_profile_ids {
        out.push(("binary_sensor".to_string(), format!("launcher_{id}_active")));
        out.push(("switch".to_string(), format!("launcher_{id}")));
    }
    out
}

pub(crate) fn retired_components(launcher_profile_ids: &[String]) -> Vec<RetiredComponent> {
    let mut out = vec![
        RetiredComponent::new("sensor", "uptime_seconds"),
        RetiredComponent::new("binary_sensor", "locked"),
        RetiredComponent::new("sensor", "backlight_brightness"),
        RetiredComponent::new("sensor", "cpu_governor"),
        RetiredComponent::new("sensor", "cpu_energy_performance_preference"),
    ];
    for id in launcher_profile_ids {
        out.push(RetiredComponent::new(
            "binary_sensor",
            format!("launcher_{id}_active"),
        ));
    }
    out
}

async fn publish_retained_bounded(client: &AsyncClient, topic: &str, bytes: &[u8]) {
    match tokio::time::timeout(
        PUBLISH_TIMEOUT,
        client.publish(topic, QoS::AtLeastOnce, true, bytes.to_vec()),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(e)) => warn!("publishing retained to {topic}: {e}"),
        Err(_) => warn!("retained publish to {topic} timed out"),
    }
}

async fn publish_device_discovery(
    client: &AsyncClient,
    discovery: &(String, Vec<u8>),
    avail_topic: &str,
) {
    publish_retained_bounded(client, &discovery.0, &discovery.1).await;
    publish_retained_bounded(client, avail_topic, AVAILABILITY_ONLINE.as_bytes()).await;
}

/// Runs the immediate phase of legacy per-entity -> device-discovery migration
/// and returns the list of `migrating` topics to clear after `MIGRATION_HINT_HOLD`.
async fn start_legacy_migration(
    client: &AsyncClient,
    discovery: &(String, Vec<u8>),
    legacy: &[(String, LegacyAction)],
) -> Vec<String> {
    let migrating: Vec<String> = legacy
        .iter()
        .filter(|(_, a)| *a == LegacyAction::Migrate)
        .map(|(t, _)| t.clone())
        .collect();
    let removing: Vec<&String> = legacy
        .iter()
        .filter(|(_, a)| *a == LegacyAction::Remove)
        .map(|(t, _)| t)
        .collect();
    info!(
        migrating = migrating.len(),
        removing = removing.len(),
        "running one-time legacy discovery migration"
    );
    for topic in &migrating {
        publish_retained_bounded(client, topic, br#"{"migrate_discovery": true}"#).await;
    }
    publish_retained_bounded(client, &discovery.0, &discovery.1).await;
    for topic in removing {
        publish_retained_bounded(client, topic, b"").await;
    }
    migrating
}

fn migration_already_done(marker: Option<&Path>) -> bool {
    let Some(marker) = marker else {
        return false;
    };
    std::fs::read_to_string(marker)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .is_some_and(|v| v >= MIGRATION_SCHEMA_VERSION)
}

fn record_migration_done(marker: Option<&Path>) {
    let Some(marker) = marker else {
        return;
    };
    if let Some(parent) = marker.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            warn!("creating state directory {}: {e}", parent.display());
            return;
        }
    }
    if let Err(e) = std::fs::write(marker, MIGRATION_SCHEMA_VERSION.to_string()) {
        warn!("writing migration marker {}: {e}", marker.display());
    }
}

/// Opportunistic decommission: if the owned topic set changed since the last
/// run, clear vanished topics with zero-length retained payloads and update
/// `last-discovery.json`.
async fn record_discovery(
    state_dir: &Path,
    prefix: &str,
    device_id: &str,
    sensors: &[SensorDescriptor],
    commands: &[CommandDescriptor],
    client: &AsyncClient,
) {
    let current = owned_topics(prefix, device_id, sensors, commands);
    let manifest = state_dir.join("last-discovery.json");
    let previous: Vec<String> = std::fs::read(&manifest)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    for topic in previous.iter().filter(|t| !current.contains(t)) {
        publish_retained_bounded(client, topic, b"").await;
        info!("cleared stale discovery topic {topic}");
    }
    if let Err(e) = std::fs::create_dir_all(state_dir) {
        warn!("creating state dir {}: {e}", state_dir.display());
        return;
    }
    if let Err(e) = serde_json::to_vec(&current)
        .map_err(anyhow::Error::new)
        .and_then(|bytes| std::fs::write(&manifest, bytes).map_err(anyhow::Error::new))
    {
        warn!("writing {}: {e}", manifest.display());
    }
}

fn jitter_duration(max_secs: u64) -> Duration {
    if max_secs == 0 {
        return Duration::ZERO;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let millis = nanos as u64 % (max_secs * 1000);
    Duration::from_millis(millis)
}

fn jitter_backoff(nominal: Duration) -> Duration {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0) as f64;
    let frac = 0.8 + 0.4 * (nanos / 1_000_000_000.0);
    Duration::from_secs_f64(nominal.as_secs_f64() * frac)
}

async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).expect("installing SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_heartbeat_is_strictly_below_half_expire_after() {
        // Default 30s poll -> expire_after = 90s -> half = 45s -> max_safe = 44s.
        assert_eq!(effective_heartbeat_secs(90, None), 44);
        assert!(effective_heartbeat_secs(90, None) < 90 / 2);
        // Configured value above max_safe gets clamped safely below expire_after / 2.
        assert_eq!(effective_heartbeat_secs(90, Some(60)), 44);
        // Smaller configured value is honoured.
        assert_eq!(effective_heartbeat_secs(90, Some(10)), 10);
        // 1s poll -> expire_after = 32s -> half = 16s -> max_safe = 15s.
        assert_eq!(effective_heartbeat_secs(32, None), 15);
    }

    #[test]
    fn seed_state_snapshot_includes_shared_keys_and_skips_event_and_update() {
        let sensors = vec![
            SensorDescriptor::sensor("cpu_usage", "CPU Usage"),
            SensorDescriptor::event("power_ev", "Power", vec!["suspend".into()]),
            SensorDescriptor::update("sys_upd", "Updates"),
        ];
        let commands = vec![
            CommandDescriptor::button("suspend", "Suspend"),
            CommandDescriptor::lock("lock", "Lock").with_state_key("locked"),
            CommandDescriptor::light("launcher_screen", "Screen"),
            CommandDescriptor::text("clipboard", "Clipboard"),
        ];
        let seeded = seed_state_snapshot(&sensors, &commands);
        for key in [
            "cpu_usage",
            "locked",
            "launcher_screen_active",
            "launcher_screen_brightness",
            "clipboard",
        ] {
            assert_eq!(seeded.get(key), Some(&serde_json::Value::Null));
        }
        assert!(!seeded.contains_key("suspend"));
        assert!(!seeded.contains_key("power_ev"));
        assert!(!seeded.contains_key("sys_upd"));
    }

    #[test]
    fn migration_marker_gates_second_run() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join(MIGRATION_MARKER_FILE);
        assert!(!migration_already_done(Some(&marker)));
        record_migration_done(Some(&marker));
        assert!(migration_already_done(Some(&marker)));
        std::fs::write(&marker, "0").unwrap();
        assert!(!migration_already_done(Some(&marker)));
    }

    #[test]
    fn legacy_topics_separate_migrate_and_remove() {
        let commands = vec![CommandDescriptor::select(
            "cpu_governor",
            "Set CPU Governor",
            vec!["powersave".into()],
        )];
        let topics = legacy_discovery_topics("homeassistant", "amalthea", &[], &commands, &[]);
        assert!(topics.contains(&(
            "homeassistant/select/amalthea_cpu_governor/config".to_string(),
            LegacyAction::Migrate
        )));
        assert!(topics.contains(&(
            "homeassistant/sensor/amalthea_cpu_governor/config".to_string(),
            LegacyAction::Remove
        )));
    }
}
