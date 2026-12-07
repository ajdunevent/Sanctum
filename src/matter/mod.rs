//! Matter commissioning over the phone's Bluetooth. A device joins a fabric
//! that lasts for one session, gets a pairing window for Home Assistant, and
//! is left once Home Assistant has added it.

pub mod trust;
pub mod wifi;

use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};

use matter_commissioning::driver::DriverError;
use matter_commissioning::{CommissioningError, RemediationHint};
use matter_controller::{
    AttestationTrust, CommandPath, ControllerStore, Error, FabricConfig, InvokeResult,
    MatterController, MatterTime, NetworkCredentials, NetworkKind, ReadPath, StoreError,
    ThreadDataset, Value, WiFiCredentials,
};

const OPERATIONAL_CREDENTIALS: u32 = 0x003E;
const CURRENT_FABRIC_INDEX: u32 = 0x0005;
const REMOVE_FABRIC: u32 = 0x000A;
const FABRIC_VALIDITY_SECS: u64 = 24 * 60 * 60;
const WINDOW_SECS: u16 = 600;

/// matter-ble caches its BlueZ connection for the process. After the runtime
/// that created it shut down, later scans failed with "bluetooth adapter
/// unavailable", so the runtime starts with the first session and stays.
static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

fn runtime() -> Result<&'static tokio::runtime::Runtime, Failure> {
    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("sanctum-matter")
        .enable_all()
        .build()
        .map_err(|err| Failure::Other(err.to_string()))?;
    Ok(RUNTIME.get_or_init(|| runtime))
}

fn run<T, F>(future: F) -> impl Future<Output = Result<T, Failure>> + use<T, F>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let handle = runtime().map(|runtime| runtime.spawn(future));
    async move {
        handle?
            .await
            .map_err(|err| Failure::Other(format!("Matter task failed: {err}")))
    }
}

/// The fabric is discarded with the session, so its keys never reach disk.
#[derive(Default)]
struct MemoryStore(Mutex<Option<Vec<u8>>>);

impl ControllerStore for MemoryStore {
    fn load(&self) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self.0.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    fn save(&self, snapshot: &[u8]) -> Result<(), StoreError> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(snapshot.to_vec());
        Ok(())
    }
}

pub enum Network {
    WiFi {
        ssid: Vec<u8>,
        password: String,
    },
    /// An operational dataset in TLV form.
    Thread(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Failure {
    /// The device has no interface for the network type that was offered.
    Unsupported(NetworkKind),
    PasswordRejected,
    NetworkNotFound,
    NetworkRejected(String),
    /// The device is not certified, or its certificates did not verify.
    Attestation(String),
    BluetoothUnavailable(String),
    DeviceNotFound,
    /// The device was not found on the local network after it joined.
    Unreachable,
    InvalidCode,
    Other(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(kind) => write!(f, "device has no {kind:?} interface"),
            Self::PasswordRejected => write!(f, "Wi-Fi password rejected"),
            Self::NetworkNotFound => write!(f, "Wi-Fi network not found"),
            Self::NetworkRejected(text) | Self::Attestation(text) | Self::Other(text) => {
                write!(f, "{text}")
            }
            Self::BluetoothUnavailable(text) => write!(f, "{text}"),
            Self::DeviceNotFound => write!(f, "device not found over Bluetooth"),
            Self::Unreachable => write!(f, "device not found on the local network"),
            Self::InvalidCode => write!(f, "invalid setup code"),
        }
    }
}

impl From<Error> for Failure {
    fn from(err: Error) -> Self {
        if let Some(kind) = err.network_feature_unsupported() {
            return Self::Unsupported(kind);
        }
        if matches!(err, Error::Driver(DriverError::Discovery(_))) {
            return Self::Unreachable;
        }
        if let Error::Driver(DriverError::Commissioning(commissioning)) = &err {
            match commissioning {
                CommissioningError::NetworkRejected {
                    remediation_hint, ..
                } => {
                    return match remediation_hint {
                        RemediationHint::CheckPassphrase => Self::PasswordRejected,
                        RemediationHint::CheckSsid => Self::NetworkNotFound,
                        _ => Self::NetworkRejected(err.to_string()),
                    };
                }
                CommissioningError::Attestation(_) => return Self::Attestation(err.to_string()),
                _ => {}
            }
        }
        // matter-ble errors reach the controller as text only.
        let text = err.to_string();
        if matches!(err, Error::SetupCode(_)) {
            Self::InvalidCode
        } else if text.contains("ble: bluetooth adapter unavailable") {
            Self::BluetoothUnavailable(text)
        } else if text.contains("ble: no matching commissionable device") {
            Self::DeviceNotFound
        } else {
            Self::Other(text)
        }
    }
}

/// Whether a scanned or typed code parses as a Matter setup code.
pub fn is_setup_code(code: &str) -> bool {
    setup_payload(code).is_some()
}

/// Whether the code says the device is already on the network and cannot be
/// reached over Bluetooth. Manual codes do not say.
pub fn on_network_only(code: &str) -> bool {
    use matter_commissioning::DiscoveryCapabilities;
    setup_payload(code).is_some_and(|payload| {
        code.trim().starts_with("MT:")
            && payload
                .discovery_capabilities
                .contains(DiscoveryCapabilities::ON_NETWORK)
            && !payload
                .discovery_capabilities
                .contains(DiscoveryCapabilities::BLE)
    })
}

fn setup_payload(code: &str) -> Option<matter_commissioning::SetupPayload> {
    let code = code.trim();
    match code.strip_prefix("MT:") {
        Some(_) => matter_commissioning::parse_qr(code).ok(),
        None => {
            let digits: String = code.chars().filter(char::is_ascii_digit).collect();
            matter_commissioning::parse_manual_code(&digits).ok()
        }
    }
}

/// Manual codes are often typed with spaces or dashes.
fn normalize(code: &str) -> String {
    let code = code.trim();
    if code.starts_with("MT:") {
        code.to_owned()
    } else {
        code.chars().filter(char::is_ascii_digit).collect()
    }
}

pub struct Device {
    pub node_id: u64,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
}

/// A controller with a fabric that lasts while one device is being added.
pub struct Session {
    controller: Arc<MatterController>,
}

impl Session {
    pub async fn start(roots: &trust::Roots) -> Result<Self, Failure> {
        let trust = AttestationTrust::from_dirs(&roots.paa, &roots.cd)
            .map_err(|err| Failure::Other(err.to_string()))?;
        let controller = run(async move {
            let controller = MatterController::builder(Arc::new(MemoryStore::default()))
                .attestation_trust(trust)
                .build()
                .await?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_secs());
            // Devices reject certificates that start at the Matter epoch,
            // and a little backdating covers clock skew.
            controller
                .create_fabric(FabricConfig::new(
                    1,
                    1,
                    1,
                    (
                        MatterTime::from_unix_secs(now.saturating_sub(3600)),
                        MatterTime::from_unix_secs(now + FABRIC_VALIDITY_SECS),
                    ),
                ))
                .await?;
            Ok::<_, Error>(controller)
        })
        .await??;
        Ok(Self {
            controller: Arc::new(controller),
        })
    }

    pub async fn commission(&self, code: &str, network: Network) -> Result<Device, Failure> {
        let code = normalize(code);
        let credentials = match network {
            Network::WiFi { ssid, password } => NetworkCredentials::WiFi(WiFiCredentials {
                ssid,
                credentials: password.into_bytes(),
            }),
            Network::Thread(tlv) => NetworkCredentials::Thread(
                ThreadDataset::new(tlv).map_err(|err| Failure::Other(format!("{err:?}")))?,
            ),
        };
        let controller = self.controller.clone();
        let info =
            run(async move { controller.commission_ble(&code, credentials, None).await }).await??;
        Ok(Device {
            node_id: info.node_id,
            vendor_id: info.vendor_id,
            product_id: info.product_id,
        })
    }

    /// Opens an enhanced commissioning window and returns the code another
    /// controller pairs with.
    pub async fn open_window(&self, device: &Device) -> Result<String, Failure> {
        let node = self.controller.node(device.node_id);
        let mut opts = matter_controller::OpenWindowOpts::default();
        opts.timeout_s = WINDOW_SECS;
        opts.vendor_id = device.vendor_id;
        opts.product_id = device.product_id;
        let window = run(async move { node.open_commissioning_window(opts).await }).await??;
        Ok(window.qr_code.unwrap_or(window.manual_code))
    }

    /// Removes this session's fabric from the device. `Node::remove_fabric`
    /// refuses to remove the fabric it talks over, so the command is sent
    /// as is.
    pub async fn leave(&self, device: &Device) -> Result<(), Failure> {
        let node = self.controller.node(device.node_id);
        run(async move {
            let reports = node
                .read(&[ReadPath::concrete(
                    0,
                    OPERATIONAL_CREDENTIALS,
                    CURRENT_FABRIC_INDEX,
                )])
                .await?;
            let index = reports
                .iter()
                .find_map(|(_, value)| match value {
                    Value::Uint(index) => Some(*index),
                    _ => None,
                })
                .ok_or_else(|| Error::Operational("no CurrentFabricIndex".into()))?;
            let fields =
                Value::Structure(vec![(matter_codec::Tag::Context(0), Value::Uint(index))]);
            let path = CommandPath {
                endpoint: 0,
                cluster: OPERATIONAL_CREDENTIALS,
                command: REMOVE_FABRIC,
            };
            match node.invoke(path, fields).await? {
                InvokeResult::Status(matter_controller::ImStatus::Failure(code)) => {
                    Err(Error::OperationalCredentialsRejected(code))
                }
                _ => Ok(()),
            }
        })
        .await?
        .map_err(Failure::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_setup_codes() {
        assert!(is_setup_code("MT:Y.K9042C00KA0648G00"));
        assert!(is_setup_code("3497-011-2332"));
        assert!(is_setup_code(" 34970112332 "));
        assert!(!is_setup_code("34970112333"));
        assert!(!is_setup_code("https://example.com"));
        assert!(!on_network_only("MT:Y.K9042C00KA0648G00"));
        assert!(!on_network_only("34970112332"));
        assert_eq!(normalize("3497-011-2332"), "34970112332");
    }
}
