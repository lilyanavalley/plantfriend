extern crate self as esp_idf_svc;

use std::sync::Mutex;
use std::time::Duration;

use plantfriend_core::sensors::LiquidState;

type Callback = Box<dyn FnMut(mqtt::client::Event) + Send>;
type Publication = (String, bool, String);

static CALLBACK: Mutex<Option<Callback>> = Mutex::new(None);
static PUBLICATIONS: Mutex<Vec<Publication>> = Mutex::new(Vec::new());
static FAIL_NEXT_ENQUEUE: Mutex<bool> = Mutex::new(false);

mod tls {
    pub struct X509;

    impl X509 {
        pub fn pem_until_nul(_: &[u8]) -> Self {
            Self
        }
    }
}

#[allow(dead_code)]
mod mqtt {
    pub mod client {
        use std::marker::PhantomData;
        use std::time::Duration;

        use crate::{tls::X509, CALLBACK, FAIL_NEXT_ENQUEUE, PUBLICATIONS};

        pub enum QoS {
            AtLeastOnce,
        }

        pub struct LwtConfiguration<'a> {
            pub topic: &'a str,
            pub payload: &'a [u8],
            pub qos: QoS,
            pub retain: bool,
        }

        #[derive(Default)]
        pub struct MqttClientConfiguration<'a> {
            pub client_id: Option<&'a str>,
            pub username: Option<&'a str>,
            pub password: Option<&'a str>,
            pub lwt: Option<LwtConfiguration<'a>>,
            pub keep_alive_interval: Option<Duration>,
            pub reconnect_timeout: Option<Duration>,
            pub server_certificate: Option<X509>,
            pub client_certificate: Option<X509>,
            pub private_key: Option<X509>,
        }

        pub enum EventPayload<'a> {
            Connected(bool),
            Disconnected,
            Error(&'a str),
            Other,
        }

        pub struct Event(pub EventPayload<'static>);

        impl Event {
            pub fn payload(&self) -> &EventPayload<'static> {
                &self.0
            }
        }

        pub struct EspMqttClient<'a>(PhantomData<&'a ()>);

        impl EspMqttClient<'static> {
            pub fn new_cb(
                _: &str,
                config: &MqttClientConfiguration<'_>,
                callback: impl FnMut(Event) + Send + 'static,
            ) -> anyhow::Result<Self> {
                assert_eq!(config.reconnect_timeout, Some(Duration::from_secs(10)));
                *CALLBACK.lock().unwrap() = Some(Box::new(callback));
                Ok(Self(PhantomData))
            }

            pub fn enqueue(
                &mut self,
                topic: &str,
                _: QoS,
                retain: bool,
                payload: &[u8],
            ) -> anyhow::Result<()> {
                let mut fail = FAIL_NEXT_ENQUEUE.lock().unwrap();
                if *fail {
                    *fail = false;
                    anyhow::bail!("outbox full");
                }
                PUBLICATIONS.lock().unwrap().push((
                    topic.to_owned(),
                    retain,
                    std::str::from_utf8(payload).unwrap().to_owned(),
                ));
                Ok(())
            }
        }
    }
}

mod config {
    pub const GEN_HA_MODEL: &str = "model";
    pub const GEN_HA_MANUFACTURER: &str = "manufacturer";

    pub struct Config {
        pub mqtt: MqttConfig,
        pub ha: HaConfig,
        pub runtime: Runtime,
    }
    pub struct MqttConfig {
        pub broker_uri: &'static str,
        pub username: &'static str,
        pub password: &'static str,
        pub client_id: &'static str,
        pub tls: Option<TlsConfig>,
    }
    pub struct TlsConfig {
        pub ca_cert: Option<&'static [u8]>,
        pub client_cert: Option<&'static [u8]>,
        pub client_key: Option<&'static [u8]>,
    }
    pub struct HaConfig {
        pub availability_topic: &'static str,
        pub discovery_prefix: &'static str,
        pub device_id: &'static str,
        pub device_name: &'static str,
    }
    pub struct Runtime {
        pub sensors: &'static [Sensor],
    }
    pub struct Sensor {
        pub id: &'static str,
        pub mqtt_state_topic: Option<&'static str>,
        pub outputs: Outputs,
        pub ha_object_id: Option<&'static str>,
        pub ha_name: Option<&'static str>,
        pub ha_device_class: Option<&'static str>,
    }
    pub struct Outputs {
        pub mqtt: bool,
        pub homeassistant: bool,
    }
}

#[allow(dead_code)]
#[path = "../../../firmware/esp32c6/src/mqtt.rs"]
mod implementation;

fn emit(event: mqtt::client::EventPayload<'static>) {
    CALLBACK.lock().unwrap().as_mut().unwrap()(mqtt::client::Event(event));
}

fn take_publications() -> Vec<Publication> {
    std::mem::take(&mut *PUBLICATIONS.lock().unwrap())
}

#[test]
fn restores_latest_state_and_availability_after_each_connection() {
    use config::*;
    use mqtt::client::EventPayload;

    static SENSORS: &[Sensor] = &[Sensor {
        id: "level",
        mqtt_state_topic: Some("sensor/state"),
        outputs: Outputs {
            mqtt: true,
            homeassistant: true,
        },
        ha_object_id: Some("level"),
        ha_name: Some("Level"),
        ha_device_class: Some("moisture"),
    }];
    let config = Config {
        mqtt: MqttConfig {
            broker_uri: "mqtt://broker",
            username: "",
            password: "",
            client_id: "device",
            tls: None,
        },
        ha: HaConfig {
            availability_topic: "sensor/availability",
            discovery_prefix: "homeassistant",
            device_id: "device",
            device_name: "Device",
        },
        runtime: Runtime { sensors: SENSORS },
    };
    let mut manager = implementation::MqttManager::connect(&config).unwrap();
    manager
        .publish_state_for_sensor("level", LiquidState::Present)
        .unwrap();
    manager.poll_connection().unwrap();
    assert!(take_publications().is_empty());

    emit(EventPayload::Connected(false));
    manager.poll_connection().unwrap();
    let first = take_publications();
    assert_eq!(first.len(), 3);
    assert!(first[0].0.ends_with("/config") && first[0].1);
    assert_eq!(first[1], ("sensor/state".into(), false, "ON".into()));
    assert_eq!(
        first[2],
        ("sensor/availability".into(), true, "online".into())
    );

    emit(EventPayload::Disconnected);
    manager
        .publish_state_for_sensor("level", LiquidState::Absent)
        .unwrap();
    manager.poll_connection().unwrap();
    assert!(take_publications().is_empty());

    // Both events can arrive before the main loop polls the client.
    emit(EventPayload::Connected(false));
    emit(EventPayload::Disconnected);
    emit(EventPayload::Connected(false));
    *FAIL_NEXT_ENQUEUE.lock().unwrap() = true;
    assert!(manager.poll_connection().is_err());
    manager.poll_connection().unwrap();
    assert!(take_publications().is_empty());
    std::thread::sleep(Duration::from_millis(5100));
    manager.poll_connection().unwrap();
    let restored = take_publications();
    assert_eq!(restored.len(), 3);
    assert_eq!(restored[1], ("sensor/state".into(), false, "OFF".into()));
    assert_eq!(
        restored[2],
        ("sensor/availability".into(), true, "online".into())
    );
    manager.poll_connection().unwrap();
    assert!(take_publications().is_empty());

    *FAIL_NEXT_ENQUEUE.lock().unwrap() = true;
    assert!(manager
        .publish_state_for_sensor("level", LiquidState::Present)
        .is_err());
    manager.poll_connection().unwrap();
    let retried = take_publications();
    assert_eq!(retried.len(), 3);
    assert_eq!(retried[1], ("sensor/state".into(), false, "ON".into()));
}
