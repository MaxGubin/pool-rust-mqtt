use std::process::Command;

fn main() {
  embuild::espidf::sysenv::output();

  // FIRMWARE_VERSION = "<package version>+<git commit>[.dirty.<build time>]", e.g. "0.1.0+ed46395"
  // or "0.1.0+ed46395.dirty.1766383200". Reported to Home Assistant and compared with the version
  // offered for an OTA update, so two builds of uncommitted changes must differ: hence the time.
  let git = |args: &[&str]| {
    Command::new("git")
      .args(args)
      .output()
      .ok()
      .filter(|o| o.status.success())
      .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
  };
  let commit = git(&["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "unknown".into());
  let dirty =
    git(&["status", "--porcelain", "--", ".", "../crates/pentair", "../crates/provisioning"])
      .is_some_and(|s| !s.is_empty());
  let suffix = if dirty {
    let secs =
      std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    format!(".dirty.{secs}")
  } else {
    String::new()
  };
  let version = format!("{}+{commit}{suffix}", std::env::var("CARGO_PKG_VERSION").unwrap());
  println!("cargo:rustc-env=FIRMWARE_VERSION={version}");
  // Also next to the binary (target/<triple>/<profile>/), for ota-publish.sh.
  if let Some(profile_dir) = std::env::var_os("OUT_DIR")
    .map(std::path::PathBuf::from)
    .and_then(|p| p.ancestors().nth(3).map(|p| p.to_path_buf()))
  {
    let _ = std::fs::write(profile_dir.join("firmware-version.txt"), &version);
  }
  for path in [
    "src",
    "../crates/pentair/src",
    "../crates/provisioning/src",
    "../.git/HEAD",
    "../.git/index",
    "build.rs",
  ] {
    println!("cargo:rerun-if-changed={path}");
  }
}
