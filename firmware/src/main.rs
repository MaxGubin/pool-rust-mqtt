use esp_idf_svc::{
  eventloop::EspSystemEventLoop,
  hal::{
    peripherals::Peripherals,
    uart::{UartConfig, UartDriver},
  },
  mqtt::client::{EspMqttClient, EventPayload},
  nvs::EspDefaultNvsPartition,
  wifi::{ClientConfiguration, Configuration, EspWifi},
};
use log::*;
use pentair::TxOutcome;
use std::{
  sync::{Arc, Mutex, mpsc},
  time::{Duration, Instant},
};

pub mod bus;
pub mod circuits;
pub mod clock_sync;
pub mod mqtt;
pub mod ota;
pub mod panel_status;
pub mod pool_state;
pub mod settings;
pub mod setup_button;
pub mod setup_portal;
pub mod status_led;

use bus::{BusEvent, BusRequest};
use circuits::{Body, CircuitTable};
use panel_status::PanelStatus;
use pool_state::PoolState;
use settings::SettingsStore;

/// How long to wait for a Wi-Fi connection at boot before asking for it again.
const WIFI_RETRY: Duration = Duration::from_secs(15);

fn main() -> Result<(), Box<dyn std::error::Error>> {
  esp_idf_svc::sys::link_patches();
  esp_idf_svc::log::EspLogger::initialize_default();
  log::set_max_level(log::LevelFilter::Debug);
  unsafe {
    esp_idf_svc::sys::esp_log_level_set(b"*\0".as_ptr() as *const _, 4);
  }

  // Arms the rollback timer if this is a new, unconfirmed image; see ota.rs.
  ota::check_boot();

  info!("Initializing Peripherals...");
  let peripherals = Peripherals::take()?;
  // Red until Wi-Fi, MQTT and the bus are up; see status_led.rs.
  status_led::spawn(peripherals.pins.gpio8);
  let sys_loop = EspSystemEventLoop::take()?;
  let nvs = EspDefaultNvsPartition::take()?;

  // Settings from flash. Without any, or if asked for with the BOOT button, run the setup page
  // instead of the controller; it ends in a restart.
  let store = SettingsStore::open(nvs.clone())?;
  let setup_requested = store.take_setup_request();
  let settings = match store.load() {
    Some(settings) if !setup_requested => settings,
    saved => setup_portal::run(peripherals.modem, sys_loop, nvs, store, saved),
  };
  info!("{:?}", settings);
  setup_button::spawn(peripherals.pins.gpio9, store);

  // 1. Initialize Wi-Fi
  info!("Connecting to Wi-Fi SSID: {}", settings.wifi_ssid);
  let mut wifi = EspWifi::new(peripherals.modem, sys_loop, Some(nvs))?;
  wifi.set_configuration(&Configuration::Client(ClientConfiguration {
    // `Settings::validate` checked that these fit.
    ssid: settings.wifi_ssid.as_str().try_into().unwrap(),
    password: settings.wifi_password.as_str().try_into().unwrap(),
    auth_method: settings::wifi_auth(&settings.wifi_password),
    ..Default::default()
  }))?;

  // Set DHCP hostname
  use esp_idf_svc::handle::RawHandle;
  let netif_handle = wifi.sta_netif().handle();
  unsafe {
    if let Ok(hostname) = std::ffi::CString::new("pool-controller") {
      let err = esp_idf_svc::sys::esp_netif_set_hostname(netif_handle, hostname.as_ptr());
      if err != 0 {
        warn!("Failed to set DHCP hostname: {}", err);
      } else {
        info!("DHCP Hostname set to 'pool-controller'");
      }
    }
  }

  wifi.start()?;
  wifi.connect()?;

  info!("Waiting for Wi-Fi DHCP IP...");
  // The router may be down, e.g. still starting after a power cut, so keep trying.
  let mut last_attempt = Instant::now();
  while !wifi.is_connected()? || wifi.sta_netif().get_ip_info()?.ip.is_unspecified() {
    std::thread::sleep(Duration::from_millis(500));
    if last_attempt.elapsed() >= WIFI_RETRY {
      last_attempt = Instant::now();
      if !wifi.is_connected()? {
        warn!("Wi-Fi not connected; trying again");
        if let Err(err) = wifi.connect() {
          error!("Failed to start the Wi-Fi connection: {:?}", err);
        }
      }
    }
  }
  info!("Wi-Fi Connected! IP: {:?}", wifi.sta_netif().get_ip_info()?);
  status_led::set_wifi(true);

  // Network time for the controller clock check (clock_sync.rs). Kept alive for the whole run.
  let _sntp = match clock_sync::start_sntp(&settings.time_zone) {
    Ok(sntp) => Some(sntp),
    Err(err) => {
      error!("SNTP failed to start: {:?}; the controller clock won't be checked", err);
      None
    }
  };

  // Unique MQTT client id: a second client with the same id would keep kicking this one off.
  let mac = wifi.sta_netif().get_mac()?;
  let client_id = format!("pool-controller-{:02x}{:02x}{:02x}", mac[3], mac[4], mac[5]);

  // Spawn a background thread to monitor Wi-Fi status and reconnect if needed
  std::thread::spawn(move || {
    loop {
      std::thread::sleep(Duration::from_secs(5));
      match wifi.is_connected() {
        Ok(false) => {
          status_led::set_wifi(false);
          warn!("Wi-Fi disconnected! Attempting to reconnect...");
          if let Err(err) = wifi.connect() {
            error!("Failed to trigger Wi-Fi reconnection: {:?}", err);
          }
        }
        Ok(true) => status_led::set_wifi(true),
        Err(err) => {
          error!("Error checking Wi-Fi status: {:?}", err);
        }
      }
    }
  });

  // 2. Initialize UART1 for the RS-485 transceiver.
  // GPIO16/17 are the UART0 console pins on the ESP32-C6 (labelled TX/RX on the Super Mini),
  // so we use GPIO22/23, which have no boot/strapping/USB role.
  info!("Initializing UART...");
  // RX buffer ≥ 256 bytes: survives a ~250 ms stall of the bus thread at 9600 baud.
  let config = UartConfig::new().baudrate(9600.into()).rx_fifo_size(256);
  let uart = UartDriver::new(
    peripherals.uart1,
    peripherals.pins.gpio22, // TX -> RS-485 DI
    peripherals.pins.gpio23, // RX <- RS-485 RO
    Option::<esp_idf_svc::hal::gpio::AnyIOPin>::None,
    Option::<esp_idf_svc::hal::gpio::AnyIOPin>::None,
    &config,
  )?;

  // 3. Initialize MQTT client (local Mosquitto shared with Home Assistant)
  info!(
    "Connecting to MQTT broker {} as {} (client id {})",
    settings.mqtt_url, settings.mqtt_user, client_id
  );
  let mqtt_config = mqtt::client_configuration(&settings, &client_id);
  let (client, mut connection) = EspMqttClient::new(&settings.mqtt_url, &mqtt_config)?;
  let client = Arc::new(Mutex::new(client));
  let client_clone = client.clone();
  // Circuit table read from the controller: written by the publisher loop, read by the MQTT
  // thread (command validation, discovery after reconnect).
  let circuits: Arc<Mutex<Option<CircuitTable>>> = Arc::new(Mutex::new(None));
  let circuits_mqtt = circuits.clone();

  // Channels: MQTT → bus (commands), bus → MQTT (status, results, diagnostics).
  // The bus thread never locks the MQTT client.
  let (cmd_tx, cmd_rx) = mpsc::channel::<BusRequest>();
  let (event_tx, event_rx) = mpsc::channel::<BusEvent>();
  // The MQTT thread reports refused commands through the publisher loop: publishing from the
  // event-loop thread itself could deadlock (see the Connected handler).
  let refused_tx = event_tx.clone();
  bus::spawn(uart, cmd_rx, event_tx);

  // Spawn a background thread to process MQTT connection events and incoming messages
  std::thread::spawn(move || {
    let client = client_clone;
    loop {
      match connection.next() {
        Ok(event) => match event.payload() {
          EventPayload::Connected(_) => {
            status_led::set_mqtt(true);
            info!(
              "MQTT connected. Publishing subscriptions and discovery in a background thread..."
            );
            // Done off this thread: the client calls block until the event loop (this thread)
            // processes their events, so calling them here could deadlock.
            let client_setup = client.clone();
            let table = circuits_mqtt.lock().ok().and_then(|t| t.clone());
            std::thread::spawn(move || {
              mqtt::on_connected(&mut client_setup.lock().unwrap(), table.as_ref())
            });
          }
          EventPayload::Disconnected => {
            status_led::set_mqtt(false);
            warn!("MQTT disconnected from broker!");
          }
          EventPayload::Subscribed(_) => {
            info!("MQTT subscription confirmed by broker.");
          }
          EventPayload::Received { topic, data, .. } => {
            let topic = topic.unwrap_or("");
            info!("Received command on topic '{}': {:?}", topic, data);

            if topic == ota::TOPIC_AVAILABLE {
              ota::on_available(data);
              continue;
            }
            if topic == ota::TOPIC_INSTALL {
              ota::on_install(data);
              continue;
            }

            if topic == mqtt::TOPIC_BODY_SET {
              match Body::parse(data) {
                Some(body) => {
                  if cmd_tx.send(BusRequest::Body(body)).is_err() {
                    error!("Bus thread is not running; command dropped");
                  }
                }
                None => {
                  warn!("Ignoring invalid payload on '{}' (expected Pool, Spa or Off)", topic)
                }
              }
              continue;
            }

            let Some(state) = mqtt::parse_switch_payload(data) else {
              warn!("Ignoring invalid payload on '{}' (expected ON or OFF)", topic);
              continue;
            };
            let result = match circuits_mqtt.lock() {
              Ok(table) => mqtt::command_for(topic, state, table.as_ref()),
              Err(_) => Err(mqtt::CommandRefused::NoCircuitTable),
            };
            match result {
              Ok(cmd) => {
                info!("Sending {:?} to the bus thread", cmd);
                if cmd_tx.send(BusRequest::Command(cmd)).is_err() {
                  error!("Bus thread is not running; command dropped");
                }
              }
              Err(why) => {
                warn!("Ignoring command on '{}': {:?}", topic, why);
                status_led::command_failed();
                let _ = refused_tx.send(BusEvent::CommandRefused {
                  topic: topic.to_string(),
                  on: state,
                  why,
                });
              }
            }
          }
          _ => {}
        },
        Err(err) => {
          status_led::set_mqtt(false);
          error!("MQTT connection next() returned error: {:?}. Retrying in 2 seconds...", err);
          std::thread::sleep(Duration::from_secs(2));
        }
      }
    }
  });

  // 4. Publisher: turns bus events into MQTT messages.
  info!("Pool controller running.");
  let mut pool_state = PoolState::default();
  let mut panel_status = PanelStatus::new(Instant::now());
  loop {
    match event_rx.recv_timeout(Duration::from_secs(1)) {
      Ok(BusEvent::Status(status)) => pool_state.update(status),
      Ok(BusEvent::CommandDone { cmd, outcome }) => {
        if !matches!(outcome, TxOutcome::Acked { .. }) {
          status_led::command_failed();
          let payload = mqtt::command_result_json(&cmd, &outcome);
          mqtt::publish(&client, mqtt::TOPIC_COMMAND_RESULT, false, &payload);
        }
      }
      Ok(BusEvent::Circuits(table)) => {
        if let Ok(mut c) = circuits.lock() {
          *c = Some(table.clone());
        }
        match client.lock() {
          Ok(mut c) => mqtt::publish_circuit_discovery(&mut c, &table),
          Err(_) => error!("MQTT client mutex poisoned; circuit discovery not published"),
        }
      }
      Ok(BusEvent::BodyFailed { target, reason }) => {
        status_led::command_failed();
        let payload = mqtt::body_result_json(target, reason);
        mqtt::publish(&client, mqtt::TOPIC_COMMAND_RESULT, false, &payload);
      }
      Ok(BusEvent::CommandRefused { topic, on, why }) => {
        let payload = mqtt::refused_result_json(&topic, on, &why);
        mqtt::publish(&client, mqtt::TOPIC_COMMAND_RESULT, false, &payload);
      }
      Ok(BusEvent::Unknown { frame, reason }) => {
        let payload = mqtt::unknown_frame_json(&frame, &reason);
        mqtt::publish(&client, mqtt::TOPIC_BUS_UNKNOWN, false, &payload);
      }
      Ok(BusEvent::Diag { framer, traffic, link }) => {
        let payload = mqtt::diag_json(&framer, &traffic, &link);
        info!("Bus diagnostics: {}", payload);
        mqtt::publish(&client, mqtt::TOPIC_DIAG, true, &payload);
      }
      Err(mpsc::RecvTimeoutError::Timeout) => {}
      Err(mpsc::RecvTimeoutError::Disconnected) => {
        error!("Bus thread stopped; restarting");
        std::thread::sleep(Duration::from_secs(1));
        // SAFETY: plain FFI call; reboots the chip.
        unsafe { esp_idf_svc::sys::esp_restart() };
      }
    }
    ota::tick(status_led::mqtt_connected());
    if let Some(payload) = ota::take_state_json() {
      info!("Publishing OTA state: {}", payload);
      mqtt::publish(&client, ota::TOPIC_STATE, true, &payload);
    }
    if let Some(payload) = panel_status.due(Instant::now(), status_led::mqtt_connected()) {
      info!("Publishing panel status: {}", payload);
      mqtt::publish(&client, panel_status::TOPIC_PANEL, true, &payload);
    }
    if let Some(payload) = pool_state.due(Instant::now()) {
      info!("Publishing state: {}", payload);
      mqtt::publish(&client, mqtt::TOPIC_STATE, true, &payload);
    }
  }
}
