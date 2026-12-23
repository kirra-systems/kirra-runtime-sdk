//! Process identity shared by the verifier and HTTP sidecars.
use serde::Serialize;
#[cfg(target_os = "linux")]
use std::sync::OnceLock;

#[derive(Serialize)]
pub struct ServiceHealth {
    pub status: &'static str,
    pub service: &'static str,
    pub pkg_version: &'static str,
    pub build_id: Option<&'static str>,
}

impl ServiceHealth {
    pub fn new(status: &'static str, service: &'static str, pkg_version: &'static str) -> Self {
        Self {
            status,
            service,
            pkg_version,
            build_id: running_build_id(),
        }
    }
}

/// Hash the executable once before serving. On Linux the proc handle identifies
/// the running inode even after the installation path is replaced.
#[cfg(target_os = "linux")]
pub fn running_build_id() -> Option<&'static str> {
    static ID: OnceLock<Option<String>> = OnceLock::new();
    ID.get_or_init(|| executable_digest().ok()).as_deref()
}

/// Other targets without a running-image handle report unknown.
#[cfg(not(target_os = "linux"))]
pub fn running_build_id() -> Option<&'static str> {
    None
}

#[cfg(target_os = "linux")]
fn executable_digest() -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let mut file = std::fs::File::open("/proc/self/exe")?;

    let mut hash = Sha256::new();
    let mut buf = [0; 16384];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    use std::fmt::Write;
    let mut id = String::from("sha256:");
    for byte in hash.finalize() {
        write!(id, "{byte:02x}").expect("writing to String");
    }
    Ok(id)
}
