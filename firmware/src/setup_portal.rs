//! Setup mode: the controller opens its own Wi-Fi network with a page to enter the settings.
//!
//! It runs instead of the controller when no settings are saved, or after holding the BOOT button
//! (setup_button.rs). The network is `pool-controller-setup` with password [`AP_PASSWORD`]; the
//! page is at <http://192.168.4.1/>. All DNS names resolve to the controller, so phones notice
//! the "captive portal" and open the page by themselves.
//!
//! It always ends in a restart: after saving, or, if there are saved settings to go back to, after
//! [`IDLE_TIMEOUT`] without anyone using the page. Meanwhile the Pentair panel runs the pool on
//! its own.

use std::{
  net::{Ipv4Addr, UdpSocket},
  sync::{Mutex, mpsc},
  time::Duration,
};

use esp_idf_svc::{
  eventloop::EspSystemEventLoop,
  hal::{modem::Modem, reset},
  http::{
    Method,
    server::{Configuration as HttpConfiguration, EspHttpServer},
  },
  io::Write,
  ipv4,
  netif::{EspNetif, NetifConfiguration, NetifStack},
  nvs::EspDefaultNvsPartition,
  wifi::{
    AccessPointConfiguration, AuthMethod, ClientConfiguration, Configuration, EspWifi, WifiDriver,
  },
};
use log::*;
use provisioning::{Settings, dns_reply, posted_values, render_form, render_saved};

use crate::{settings::SettingsStore, status_led};

const AP_SSID: &str = "pool-controller-setup";
/// Password of the setup network. `SETUP_AP_PW` overrides it at build time.
const AP_PASSWORD: &str = match option_env!("SETUP_AP_PW") {
  Some(pw) => pw,
  None => "pool-setup",
};
const _: () = assert!(
  AP_PASSWORD.len() >= 8 && AP_PASSWORD.len() <= 63,
  "SETUP_AP_PW must be 8 to 63 characters"
);
const AP_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 4, 1);
const PAGE_URL: &str = "http://192.168.4.1/";

const IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Time for the "Saved" page to reach the phone before the network disappears.
const RESTART_DELAY: Duration = Duration::from_secs(3);
const MAX_FORM: usize = 4096;
const STACK: usize = 10 * 1024;

type AnyError = Box<dyn std::error::Error>;

enum Event {
  /// Someone opened or submitted the page.
  Used,
  Saved,
}

/// Runs setup mode, then restarts.
pub fn run(
  modem: Modem<'static>,
  sys_loop: EspSystemEventLoop,
  nvs: EspDefaultNvsPartition,
  store: SettingsStore,
  saved: Option<Settings>,
) -> ! {
  status_led::set_setup();
  // On its own thread: the main task's stack is small.
  let portal =
    std::thread::Builder::new().name("setup-portal".into()).stack_size(STACK).spawn(move || {
      if let Err(err) = serve(modem, sys_loop, nvs, store, saved) {
        error!("Setup mode failed: {}", err);
      }
    });
  match portal {
    Ok(thread) => drop(thread.join()),
    Err(err) => error!("Failed to spawn the setup thread: {:?}", err),
  }
  info!("Leaving setup mode; restarting");
  std::thread::sleep(RESTART_DELAY);
  reset::restart()
}

/// Returns when the controller should restart.
fn serve(
  modem: Modem<'static>,
  sys_loop: EspSystemEventLoop,
  nvs: EspDefaultNvsPartition,
  store: SettingsStore,
  saved: Option<Settings>,
) -> Result<(), AnyError> {
  // Kept until the restart, so the last page can still be delivered.
  let (wifi, networks) = start_wifi(modem, sys_loop, nvs)?;
  let has_saved = saved.is_some();
  let (events, used) = mpsc::channel();
  let server = start_server(store, saved, networks, events)?;
  std::thread::Builder::new().name("setup-dns".into()).stack_size(4096).spawn(|| {
    if let Err(err) = run_dns() {
      // The page still works by address.
      error!("Setup DNS stopped: {:?}", err);
    }
  })?;
  info!("Setup mode: join Wi-Fi '{}', password '{}', open {}", AP_SSID, AP_PASSWORD, PAGE_URL);

  loop {
    match used.recv_timeout(IDLE_TIMEOUT) {
      Ok(Event::Used) => {}
      Ok(Event::Saved) => break,
      Err(_) if has_saved => {
        info!("Setup page not used; keeping the saved settings");
        break;
      }
      Err(_) => {}
    }
  }
  std::mem::forget((wifi, server));
  Ok(())
}

/// Starts the setup network. Also returns the names of the networks in range.
fn start_wifi(
  modem: Modem<'static>,
  sys_loop: EspSystemEventLoop,
  nvs: EspDefaultNvsPartition,
) -> Result<(EspWifi<'static>, Vec<String>), AnyError> {
  // Like the default access point interface, but handing out our own address as DNS server.
  let ap_netif = EspNetif::new_with_conf(&NetifConfiguration {
    ip_configuration: Some(ipv4::Configuration::Router(ipv4::RouterConfiguration {
      subnet: ipv4::Subnet { gateway: AP_IP, mask: ipv4::Mask(24) },
      dhcp_enabled: true,
      dns: Some(AP_IP),
      secondary_dns: None,
    })),
    ..NetifConfiguration::wifi_default_router()
  })?;
  let mut wifi = EspWifi::wrap_all(
    WifiDriver::new(modem, sys_loop, Some(nvs))?,
    EspNetif::new(NetifStack::Sta)?,
    ap_netif,
  )?;
  // Client mode is on as well because scanning needs it.
  wifi.set_configuration(&Configuration::Mixed(
    ClientConfiguration::default(),
    AccessPointConfiguration {
      ssid: AP_SSID.try_into().unwrap(),
      password: AP_PASSWORD.try_into().unwrap(),
      auth_method: AuthMethod::WPA2Personal,
      max_connections: 4,
      ..Default::default()
    },
  ))?;
  wifi.start()?;

  let mut networks: Vec<String> = match wifi.scan() {
    Ok(found) => found.iter().map(|ap| ap.ssid.as_str().to_string()).collect(),
    Err(err) => {
      warn!("Wi-Fi scan failed: {:?}; the network name must be typed in", err);
      Vec::new()
    }
  };
  networks.retain(|name| !name.is_empty());
  networks.sort();
  networks.dedup();
  Ok((wifi, networks))
}

fn start_server(
  store: SettingsStore,
  saved: Option<Settings>,
  networks: Vec<String>,
  events: mpsc::Sender<Event>,
) -> Result<EspHttpServer<'static>, AnyError> {
  let mut server = EspHttpServer::new(&HttpConfiguration {
    stack_size: STACK,
    uri_match_wildcard: true,
    ..Default::default()
  })?;
  const HTML: [(&str, &str); 2] =
    [("Content-Type", "text/html; charset=utf-8"), ("Cache-Control", "no-store")];

  let form = render_form(saved.as_ref(), saved.is_some(), &networks, None);
  let used = events.clone();
  server.fn_handler::<AnyError, _>("/", Method::Get, move |req| {
    let _ = used.send(Event::Used);
    req.into_response(200, None, &HTML)?.write_all(form.as_bytes())?;
    Ok(())
  })?;

  let store = Mutex::new(store);
  server.fn_handler::<AnyError, _>("/save", Method::Post, move |mut req| {
    let _ = events.send(Event::Used);
    let len = req.header("Content-Length").and_then(|v| v.parse().ok()).unwrap_or(0usize);
    if len > MAX_FORM {
      req.into_response(413, None, &HTML)?.write_all(b"Form too large")?;
      return Ok(());
    }
    let mut body = vec![0; len];
    let mut filled = 0;
    while filled < len {
      match req.read(&mut body[filled..])? {
        0 => return Err("the form was cut off".into()),
        n => filled += n,
      }
    }
    let body = String::from_utf8(body).unwrap_or_default();

    let result = Settings::from_form(&body, saved.as_ref()).and_then(|settings| {
      let store = store.lock().unwrap_or_else(|e| e.into_inner());
      store.save(&settings).map_err(|err| {
        error!("Can't save the settings: {:?}", err);
        "The settings could not be saved. Please try again."
      })?;
      Ok(settings)
    });
    match result {
      Ok(settings) => {
        info!("Saved {:?}", settings);
        // Restart even if the phone is gone before the page is delivered.
        let sent = req
          .into_response(200, None, &HTML)
          .and_then(|mut resp| resp.write_all(render_saved(&settings).as_bytes()));
        let _ = events.send(Event::Saved);
        sent?;
      }
      Err(why) => {
        warn!("Setup form refused: {}", why);
        let page =
          render_form(posted_values(&body).as_ref(), saved.is_some(), &networks, Some(why));
        req.into_response(422, None, &HTML)?.write_all(page.as_bytes())?;
      }
    }
    Ok(())
  })?;

  // Everything else, including the addresses phones probe to detect a captive portal.
  // Registered last: the first match wins.
  server.fn_handler::<AnyError, _>("/*", Method::Get, |req| {
    req.into_response(302, None, &[("Location", PAGE_URL), ("Cache-Control", "no-store")])?;
    Ok(())
  })?;
  Ok(server)
}

fn run_dns() -> std::io::Result<()> {
  let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 53))?;
  let mut buf = [0u8; 512];
  loop {
    let (len, from) = match socket.recv_from(&mut buf) {
      Ok(received) => received,
      Err(err) => {
        // E.g. a phone that left; don't spin if it persists.
        warn!("Setup DNS: {:?}", err);
        std::thread::sleep(Duration::from_millis(500));
        continue;
      }
    };
    if let Some(reply) = dns_reply(&buf[..len], AP_IP) {
      let _ = socket.send_to(&reply, from);
    }
  }
}
