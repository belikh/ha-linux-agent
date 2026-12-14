//! Integration tests for the ConnAck-driven supervisor — the five
//! defect-named regression guards from the reliability roadmap plus tests
//! for source-side `change_only` + heartbeat hygiene, push `HaEvent`
//! publishing, and `password_file` hot-reload, run against a real mosquitto
//! broker spawned as a subprocess.

use ha_agent_core::config::Config;
use ha_agent_core::model::{CommandDescriptor, SensorDescriptor, SensorState};
use ha_agent_core::traits::{AgentEvent, CommandBackend, EventSender, SensorBackend};
use ha_agent_core::Agent;
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};

const TEST_TIMEOUT: Duration = Duration::from_secs(30);
const WAIT_TIMEOUT: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------
// Mosquitto subprocess harness
// ---------------------------------------------------------------------------

struct Mosquitto {
    child: tokio::process::Child,
    port: u16,
    _cfg_dir: Option<tempfile::TempDir>,
}

impl Mosquitto {
    /// Spawn `mosquitto -p <port>` on a fresh loopback port, probing until
    /// the broker accepts TCP.
    async fn spawn() -> anyhow::Result<Self> {
        let port = free_port().await?;
        Self::spawn_on(port).await
    }

    /// Spawn on a specific port (the restart test re-takes the same port
    /// after kill -9).
    async fn spawn_on(port: u16) -> anyhow::Result<Self> {
        let child = tokio::process::Command::new("mosquitto")
            .arg("-p")
            .arg(port.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| {
                anyhow::anyhow!(
                    "spawning mosquitto (is it on PATH? nix flake check and the devShell provide it): {e}"
                )
            })?;

        let mut broker = Self {
            child,
            port,
            _cfg_dir: None,
        };
        broker.wait_ready().await?;
        Ok(broker)
    }

    /// Spawn mosquitto requiring username/password authentication.
    async fn spawn_with_auth(username: &str, password: &str) -> anyhow::Result<Self> {
        let port = free_port().await?;
        let dir = tempfile::tempdir()?;
        let passwd_path = dir.path().join("passwd");
        let conf_path = dir.path().join("mosquitto.conf");

        let status = tokio::process::Command::new("mosquitto_passwd")
            .arg("-b")
            .arg("-c")
            .arg(&passwd_path)
            .arg(username)
            .arg(password)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await?;
        if !status.success() {
            anyhow::bail!("mosquitto_passwd failed with {status}");
        }

        std::fs::write(
            &conf_path,
            format!(
                "listener {port} 127.0.0.1\nallow_anonymous false\npassword_file {}\n",
                passwd_path.display()
            ),
        )?;

        let child = tokio::process::Command::new("mosquitto")
            .arg("-c")
            .arg(&conf_path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;

        let mut broker = Self {
            child,
            port,
            _cfg_dir: Some(dir),
        };
        broker.wait_ready().await?;
        Ok(broker)
    }

    async fn wait_ready(&mut self) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            if TcpStream::connect(("127.0.0.1", self.port)).await.is_ok() {
                return Ok(());
            }
            if let Ok(Some(_)) = self.child.try_wait() {
                anyhow::bail!(
                    "mosquitto exited before becoming ready (port {} taken?)",
                    self.port
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        anyhow::bail!("mosquitto did not accept TCP within 10 s");
    }

    fn kill_hard(&mut self) {
        let _ = self.child.start_kill();
    }
}

impl Drop for Mosquitto {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

async fn free_port() -> anyhow::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    Ok(listener.local_addr()?.port())
}

// ---------------------------------------------------------------------------
// Observer: a second rumqttc client recording everything it sees
// ---------------------------------------------------------------------------

struct Observer {
    messages: Arc<Mutex<Vec<(String, String)>>>,
    _task: tokio::task::JoinHandle<()>,
    client: AsyncClient,
}

impl Observer {
    async fn connect(port: u16, id: &str) -> Self {
        Self::connect_with_auth(port, id, None).await
    }

    async fn connect_with_auth(port: u16, id: &str, creds: Option<(&str, &str)>) -> Self {
        let mut opts = MqttOptions::new(format!("observer-{id}"), "127.0.0.1", port);
        if let Some((u, p)) = creds {
            opts.set_credentials(u, p);
        }
        let (client, mut eventloop) = AsyncClient::new(opts, 64);
        let messages = Arc::new(Mutex::new(Vec::new()));
        let sink = messages.clone();
        let task = tokio::spawn(async move {
            loop {
                match eventloop.poll().await {
                    Ok(Event::Incoming(Packet::Publish(p))) => {
                        sink.lock().unwrap().push((
                            p.topic.clone(),
                            String::from_utf8_lossy(&p.payload).into_owned(),
                        ));
                    }
                    Ok(_) => {}
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        });
        Self {
            messages,
            _task: task,
            client,
        }
    }

    async fn subscribe(&self, topic: &str) {
        self.client.subscribe(topic, QoS::AtLeastOnce).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    async fn publish(&self, topic: &str, payload: &str) {
        self.client
            .publish(topic, QoS::AtLeastOnce, false, payload)
            .await
            .unwrap();
    }

    async fn wait_for(&self, pred: impl Fn(&str, &str) -> bool) -> anyhow::Result<(String, String)> {
        let deadline = tokio::time::Instant::now() + WAIT_TIMEOUT;
        loop {
            if let Some(hit) = self
                .messages
                .lock()
                .unwrap()
                .iter()
                .find(|(t, p)| pred(t, p))
                .cloned()
            {
                return Ok(hit);
            }
            if tokio::time::Instant::now() >= deadline {
                let seen = self.messages.lock().unwrap().clone();
                anyhow::bail!(
                    "condition not met within {WAIT_TIMEOUT:?}; saw {} messages: {seen:?}",
                    seen.len()
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

// ---------------------------------------------------------------------------
// Test backends
// ---------------------------------------------------------------------------

struct TestSensors;

#[async_trait::async_trait]
impl SensorBackend for TestSensors {
    fn id(&self) -> &str {
        "test-sensors"
    }
    fn sensors(&self) -> Vec<SensorDescriptor> {
        vec![SensorDescriptor::sensor("alive", "Alive Sensor")]
    }
    async fn poll(&self) -> Vec<SensorState> {
        vec![SensorState::new("alive", 42)]
    }
}

/// Hangs forever — the starvation test's pathological backend.
struct HungBackend;

#[async_trait::async_trait]
impl SensorBackend for HungBackend {
    fn id(&self) -> &str {
        "hung"
    }
    fn sensors(&self) -> Vec<SensorDescriptor> {
        vec![SensorDescriptor::sensor("never", "Never Published")]
    }
    async fn poll(&self) -> Vec<SensorState> {
        futures_pending().await
    }
}

async fn futures_pending() -> Vec<SensorState> {
    std::future::pending().await
}

struct TestCommands {
    hits: AtomicUsize,
}

#[async_trait::async_trait]
impl CommandBackend for TestCommands {
    fn id(&self) -> &str {
        "test-commands"
    }
    fn commands(&self) -> Vec<CommandDescriptor> {
        vec![CommandDescriptor::button("ping", "Ping")]
    }
    async fn handle(&self, _command_id: &str, _payload: &str) -> anyhow::Result<()> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct EventEmitterBackend {
    trigger: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl SensorBackend for EventEmitterBackend {
    fn id(&self) -> &str {
        "event-emitter"
    }
    fn sensors(&self) -> Vec<SensorDescriptor> {
        vec![SensorDescriptor::event(
            "power_event",
            "Power Event",
            vec!["suspend".into(), "resume".into()],
        )]
    }
    async fn poll(&self) -> Vec<SensorState> {
        Vec::new()
    }
    async fn subscribe(&self, tx: EventSender) {
        self.trigger.notified().await;
        let mut attrs = serde_json::Map::new();
        attrs.insert("reason".to_string(), serde_json::json!("lid"));
        let _ = tx
            .send(AgentEvent::HaEvent {
                id: "power_event".to_string(),
                event_type: "suspend".to_string(),
                attributes: attrs,
            })
            .await;
    }
}

// ---------------------------------------------------------------------------

fn test_config(device_id: &str, port: u16, state_dir: &std::path::Path) -> Config {
    let cfg = format!(
        r#"
[device]
id = "{device_id}"
name = "{device_id}"

[mqtt]
host = "127.0.0.1"
port = {port}
poll_interval_secs = 1
discovery_jitter_secs = 0
reassert_interval_secs = 0

[backends.generic]
enable = false
[backends.hardware]
enable = false
"#,
    );
    let mut config: Config = toml::from_str(&cfg).expect("test config parses");
    config.state_dir = state_dir.to_string_lossy().into_owned();
    config
}

fn spawn_agent(
    config: Config,
) -> (
    tokio::task::JoinHandle<anyhow::Result<()>>,
    tokio::sync::watch::Sender<bool>,
) {
    let (tx, rx) = tokio::sync::watch::channel(false);
    let handle = tokio::spawn(async move {
        let agent = Agent::new(
            config,
            vec![Box::new(TestSensors)],
            vec![Box::new(TestCommands {
                hits: AtomicUsize::new(0),
            })],
        );
        agent.run_with_shutdown(rx).await
    });
    (handle, tx)
}

// ---------------------------------------------------------------------------
// The five defect-named regression tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn broker_restart_resubscribes_and_reasserts_availability() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let mut broker = Mosquitto::spawn().await.expect("mosquitto up");
        let port = broker.port;
        let state_dir = tempfile::tempdir().unwrap();
        let config = test_config("test-restart", port, state_dir.path());
        let device = "ha-linux-agent/test-restart";
        let (agent_handle, shutdown) = spawn_agent(config);

        let observer = Observer::connect(port, "restart").await;
        observer.subscribe("ha-linux-agent/test-restart/#").await;
        let availability = format!("{device}/availability");
        observer
            .wait_for(|t, p| t == availability.as_str() && p == "online")
            .await
            .expect("agent came online");

        broker.kill_hard();
        let _ = broker.child.wait().await;
        let broker2 = Mosquitto::spawn_on(port).await.expect("mosquitto restarted");

        let observer2 = Observer::connect(port, "restart-2").await;
        observer2.subscribe("ha-linux-agent/test-restart/#").await;
        observer2
            .wait_for(|t, p| t == availability.as_str() && p == "online")
            .await
            .expect("availability re-asserted after restart");

        let cmd_client = Observer::connect(port, "cmd-publisher").await;
        cmd_client
            .publish(&format!("{device}/cmd/ping"), "go")
            .await;
        let state_topic = format!("{device}/state");
        observer2
            .wait_for(|t, _| t == state_topic.as_str())
            .await
            .expect("state still flowing post-restart (loop alive)");

        shutdown.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), agent_handle)
            .await
            .expect("agent exited promptly")
            .unwrap()
            .expect("agent exited cleanly");
        drop(broker2);
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread")]
async fn birth_message_triggers_discovery_republish() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let broker = Mosquitto::spawn().await.expect("mosquitto up");
        let state_dir = tempfile::tempdir().unwrap();
        let config = test_config("test-birth", broker.port, state_dir.path());
        let (agent_handle, shutdown) = spawn_agent(config);

        let observer = Observer::connect(broker.port, "birth").await;
        observer.subscribe("homeassistant/device/test-birth/config").await;

        let device_topic = "homeassistant/device/test-birth/config";
        let (_, first_payload) = observer
            .wait_for(|t, p| t == device_topic && !p.is_empty())
            .await
            .expect("initial single-device discovery arrived");
        let parsed: serde_json::Value = serde_json::from_str(&first_payload).unwrap();
        assert!(parsed["components"]["alive"].is_object());
        assert!(parsed["components"]["ping"].is_object());

        tokio::time::sleep(Duration::from_millis(300)).await;
        let before = observer
            .messages
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _)| t == device_topic)
            .count();
        assert!(before >= 1);

        observer.publish("homeassistant/status", "online").await;
        let deadline = tokio::time::Instant::now() + WAIT_TIMEOUT;
        loop {
            let after = observer
                .messages
                .lock()
                .unwrap()
                .iter()
                .filter(|(t, _)| t == device_topic)
                .count();
            if after > before {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "device discovery not republished on birth (before={before}, after={after})"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        shutdown.send(true).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), agent_handle).await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_publishes_retained_offline() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let broker = Mosquitto::spawn().await.expect("mosquitto up");
        let state_dir = tempfile::tempdir().unwrap();
        let config = test_config("test-sigterm", broker.port, state_dir.path());
        let (agent_handle, shutdown) = spawn_agent(config);

        let availability = "ha-linux-agent/test-sigterm/availability";
        let observer = Observer::connect(broker.port, "sigterm").await;
        observer.subscribe(availability).await;
        observer
            .wait_for(|t, p| t == availability && p == "online")
            .await
            .expect("agent online before shutdown");

        shutdown.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), agent_handle)
            .await
            .expect("agent exited")
            .unwrap()
            .expect("clean exit");

        let late = Observer::connect(broker.port, "sigterm-late").await;
        late.subscribe(availability).await;
        let (topic, payload) = late
            .wait_for(|t, p| t == availability && p == "offline")
            .await
            .expect("retained offline after graceful shutdown");
        assert_eq!(payload, "offline");
        assert_eq!(topic, availability);
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread")]
async fn hung_backend_doesnt_starve_sensors() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let broker = Mosquitto::spawn().await.expect("mosquitto up");
        let state_dir = tempfile::tempdir().unwrap();
        let mut config = test_config("test-hung", broker.port, state_dir.path());
        // Disable change_only so every tick publishes even with constant value 42.
        config.mqtt.change_only = false;

        let (tx, rx) = tokio::sync::watch::channel(false);
        let handle = tokio::spawn(async move {
            let agent = Agent::new(
                config,
                vec![Box::new(TestSensors), Box::new(HungBackend)],
                vec![],
            );
            agent.run_with_shutdown(rx).await
        });

        let state = "ha-linux-agent/test-hung/state";
        let observer = Observer::connect(broker.port, "hung").await;
        observer.subscribe(state).await;

        let first = observer
            .wait_for(|t, p| t == state && p.contains("\"alive\":42"))
            .await
            .expect("healthy sensor published despite hung sibling");
        let parsed: serde_json::Value = serde_json::from_str(&first.1).unwrap();
        assert_eq!(parsed["alive"], 42);
        assert!(
            parsed["never"].is_null(),
            "hung backend must not populate a value"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        let mut publishes = 0;
        let mut last_len = 0;
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let len = observer.messages.lock().unwrap().len();
            if len > last_len {
                publishes += 1;
                last_len = len;
            }
            if publishes >= 2 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "state flow stalled after hung-backend timeout ({publishes} further publishes)"
            );
        }

        tx.send(true).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread")]
async fn decommission_zero_payload() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let broker = Mosquitto::spawn().await.expect("mosquitto up");
        let state_dir = tempfile::tempdir().unwrap();
        let config = test_config("test-dec", broker.port, state_dir.path());

        let (agent_handle, shutdown) = spawn_agent(config.clone());
        let availability = "ha-linux-agent/test-dec/availability";
        let observer = Observer::connect(broker.port, "dec").await;
        observer.subscribe("ha-linux-agent/test-dec/#").await;
        observer.subscribe("homeassistant/device/test-dec/config").await;
        observer
            .wait_for(|t, p| t == availability && p == "online")
            .await
            .expect("agent online");
        tokio::time::sleep(Duration::from_millis(300)).await;

        shutdown.send(true).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), agent_handle).await;

        let marker = observer.messages.lock().unwrap().len();
        let agent = Agent::new(
            config,
            vec![Box::new(TestSensors)],
            vec![Box::new(TestCommands {
                hits: AtomicUsize::new(0),
            })],
        );
        tokio::time::timeout(Duration::from_secs(10), agent.run_decommission())
            .await
            .expect("decommission bounded")
            .expect("decommission ok");

        let expected = [
            "ha-linux-agent/test-dec/state",
            "ha-linux-agent/test-dec/availability",
            "homeassistant/device/test-dec/config",
        ];
        let deadline = tokio::time::Instant::now() + WAIT_TIMEOUT;
        loop {
            let after: Vec<(String, String)> =
                observer.messages.lock().unwrap()[marker..].to_vec();
            let all_cleared = expected
                .iter()
                .all(|topic| after.iter().any(|(t, p)| t == topic && p.is_empty()));
            if all_cleared {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "zero-payload clears not observed for every owned topic; got {after:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let late = Observer::connect(broker.port, "dec-late").await;
        late.subscribe("ha-linux-agent/test-dec/#").await;
        late.subscribe("homeassistant/device/test-dec/config").await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        let late_msgs = late.messages.lock().unwrap().clone();
        for topic in expected {
            assert!(
                !late_msgs.iter().any(|(t, _)| t == topic),
                "topic {topic} still has a retained message after decommission: {late_msgs:?}"
            );
        }
    })
    .await
    .expect("test timed out");
}

// ---------------------------------------------------------------------------
// New Stage 1 feature tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn change_only_suppresses_duplicates_and_heartbeat_fires() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let broker = Mosquitto::spawn().await.expect("mosquitto up");
        let state_dir = tempfile::tempdir().unwrap();
        let mut config = test_config("test-hygiene", broker.port, state_dir.path());
        config.mqtt.poll_interval_secs = 1;
        config.mqtt.change_only = true;
        config.mqtt.heartbeat_interval_secs = Some(3);

        let state_topic = "ha-linux-agent/test-hygiene/state";
        let observer = Observer::connect(broker.port, "hygiene").await;
        observer.subscribe(state_topic).await;

        let (agent_handle, shutdown) = spawn_agent(config);

        // Wait for the initial state publish.
        observer
            .wait_for(|t, p| t == state_topic && p.contains("\"alive\":42"))
            .await
            .expect("initial state arrived");

        let count_after_first = observer
            .messages
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _)| t == state_topic)
            .count();

        // Wait 1.8 s (at 1 s poll, at least one poll tick fires with unchanged
        // state, but heartbeat_interval_secs = 3 has not elapsed yet).
        tokio::time::sleep(Duration::from_millis(1800)).await;
        let count_mid = observer
            .messages
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _)| t == state_topic)
            .count();
        assert_eq!(
            count_mid, count_after_first,
            "unchanged state must be suppressed before heartbeat interval"
        );

        // Wait for the heartbeat publish (should fire around t=3s..4s).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        loop {
            let count_now = observer
                .messages
                .lock()
                .unwrap()
                .iter()
                .filter(|(t, _)| t == state_topic)
                .count();
            if count_now > count_after_first {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "heartbeat did not fire within window"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        shutdown.send(true).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), agent_handle).await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread")]
async fn ha_event_backend_publishes_non_retained_event() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let broker = Mosquitto::spawn().await.expect("mosquitto up");
        let state_dir = tempfile::tempdir().unwrap();
        let config = test_config("test-event", broker.port, state_dir.path());

        let trigger = Arc::new(tokio::sync::Notify::new());
        let trigger_for_backend = trigger.clone();
        let (tx, rx) = tokio::sync::watch::channel(false);
        let agent_handle = tokio::spawn(async move {
            let agent = Agent::new(
                config,
                vec![Box::new(EventEmitterBackend {
                    trigger: trigger_for_backend,
                })],
                vec![],
            );
            agent.run_with_shutdown(rx).await
        });

        let avail_topic = "ha-linux-agent/test-event/availability";
        let ev_topic = "ha-linux-agent/test-event/event/power_event";
        let observer = Observer::connect(broker.port, "event").await;
        observer.subscribe("ha-linux-agent/test-event/#").await;
        observer
            .wait_for(|t, p| t == avail_topic && p == "online")
            .await
            .expect("agent online");

        trigger.notify_one();

        let (_, payload) = observer
            .wait_for(|t, _| t == ev_topic)
            .await
            .expect("HaEvent published");
        let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(parsed["event_type"], "suspend");
        assert_eq!(parsed["reason"], "lid");

        // Must be non-retained: a fresh subscriber sees nothing on ev_topic.
        let late = Observer::connect(broker.port, "event-late").await;
        late.subscribe(ev_topic).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            late.messages.lock().unwrap().is_empty(),
            "HaEvent topic must not retain messages"
        );

        tx.send(true).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), agent_handle).await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread")]
async fn password_file_hot_reloads_on_auth_refusal() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let broker = Mosquitto::spawn_with_auth("agent", "correct-secret")
            .await
            .expect("auth mosquitto up");
        let state_dir = tempfile::tempdir().unwrap();
        let pw_path = state_dir.path().join("mqtt-pass");
        std::fs::write(&pw_path, "wrong-secret\n").unwrap();

        let mut config = test_config("test-reload", broker.port, state_dir.path());
        config.mqtt.username = Some("agent".to_string());
        config.mqtt.password_file = Some(pw_path.to_string_lossy().into_owned());

        let observer =
            Observer::connect_with_auth(broker.port, "reload", Some(("agent", "correct-secret")))
                .await;
        let avail_topic = "ha-linux-agent/test-reload/availability";
        observer.subscribe(avail_topic).await;

        let (agent_handle, shutdown) = spawn_agent(config);

        // Give the agent a moment to hit the auth refusal with wrong-secret.
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(
            observer.messages.lock().unwrap().is_empty(),
            "agent must not be online with wrong password"
        );

        // Rotate password_file to the real secret; agent must self-heal on
        // the next auth refusal without restarting.
        std::fs::write(&pw_path, "correct-secret\n").unwrap();

        observer
            .wait_for(|t, p| t == avail_topic && p == "online")
            .await
            .expect("agent reloaded password_file and came online");

        shutdown.send(true).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), agent_handle).await;
    })
    .await
    .expect("test timed out");
}
