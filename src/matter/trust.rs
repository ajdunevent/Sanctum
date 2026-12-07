//! Attestation roots for commissioning. PAA roots come from the CSA
//! Distributed Compliance Ledger and are cached. The CD signing certificates
//! are bundled from connectedhomeip's `credentials/production/cd-certs`; the
//! ledger does not carry them.

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt;
use serde::Deserialize;

const LEDGER: &str = "https://on.dcl.csa-iot.org/dcl/pki";
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const PARALLEL_FETCHES: usize = 8;
const STAMP: &str = "fetched";
const CD_SIGNING_KEYS: &str = include_str!("../../data/matter/cd-signing-keys.pem");

pub struct Roots {
    pub paa: PathBuf,
    pub cd: PathBuf,
}

fn base() -> PathBuf {
    glib::user_cache_dir().join("sanctum").join("matter")
}

/// Refreshes the cached PAA roots once they are a week old. A failed refresh
/// keeps the previous cache when there is one.
pub async fn prepare() -> Result<Roots, String> {
    let base = base();
    let roots = Roots {
        paa: base.join("paa"),
        cd: base.join("cd"),
    };
    write_ders(&roots.cd, &pem_blocks(CD_SIGNING_KEYS))
        .map_err(|err| format!("could not write the CD signing certificates: {err}"))?;
    if is_fresh(&roots.paa) {
        return Ok(roots);
    }
    match fetch_roots().await {
        Ok(ders) => {
            let staging = base.join("paa.new");
            write_ders(&staging, &ders)
                .and_then(|()| std::fs::write(staging.join(STAMP), b""))
                .and_then(|()| {
                    if roots.paa.exists() {
                        std::fs::remove_dir_all(&roots.paa)?;
                    }
                    std::fs::rename(&staging, &roots.paa)
                })
                .map_err(|err| format!("could not cache the PAA roots: {err}"))?;
            log::info!("Cached {} PAA roots from the ledger", ders.len());
        }
        Err(err) if has_roots(&roots.paa) => {
            log::warn!("Kept the cached PAA roots: {err}");
        }
        Err(err) => return Err(err),
    }
    Ok(roots)
}

fn is_fresh(dir: &Path) -> bool {
    std::fs::metadata(dir.join(STAMP))
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < MAX_AGE)
        && has_roots(dir)
}

fn has_roots(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.path().extension().is_some_and(|ext| ext == "der"))
    })
}

fn write_ders(dir: &Path, ders: &[Vec<u8>]) -> std::io::Result<()> {
    if dir.exists() {
        std::fs::remove_dir_all(dir)?;
    }
    std::fs::create_dir_all(dir)?;
    for (index, der) in ders.iter().enumerate() {
        std::fs::write(dir.join(format!("{index:03}.der")), der)?;
    }
    Ok(())
}

fn pem_blocks(text: &str) -> Vec<Vec<u8>> {
    text.split("-----BEGIN CERTIFICATE-----")
        .filter_map(|block| block.split_once("-----END CERTIFICATE-----"))
        .map(|(body, _)| {
            let body: String = body.chars().filter(|c| !c.is_whitespace()).collect();
            glib::base64_decode(&body)
        })
        .filter(|der| !der.is_empty())
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RootList {
    approved_root_certificates: RootCerts,
}

#[derive(Deserialize)]
struct RootCerts {
    certs: Vec<RootId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RootId {
    subject: String,
    subject_key_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Approved {
    approved_certificates: ApprovedCerts,
}

#[derive(Deserialize)]
struct ApprovedCerts {
    certs: Vec<Certificate>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Certificate {
    pem_cert: String,
    #[serde(default)]
    is_root: bool,
    /// Absent in older ledger records, which predate operational PKI roots.
    #[serde(default)]
    certificate_type: Option<String>,
}

async fn get_json<T: serde::de::DeserializeOwned>(url: &str) -> Result<T, String> {
    let response = crate::ha::http::get(url, None)
        .await
        .and_then(crate::ha::http::Response::error_for_status)
        .map_err(|err| err.to_string())?;
    response.json().map_err(|err| err.to_string())
}

async fn fetch_roots() -> Result<Vec<Vec<u8>>, String> {
    let list: RootList = get_json(&format!("{LEDGER}/root-certificates")).await?;
    let ids = list.approved_root_certificates.certs;
    let results: Vec<Result<Vec<Vec<u8>>, String>> = futures_util::stream::iter(ids)
        .map(|id| async move {
            let url = format!(
                "{LEDGER}/certificates/{}/{}",
                glib::Uri::escape_string(&id.subject, None, false),
                glib::Uri::escape_string(&id.subject_key_id, None, false),
            );
            let approved: Approved = get_json(&url).await?;
            Ok(approved
                .approved_certificates
                .certs
                .into_iter()
                .filter(|cert| {
                    cert.is_root
                        && cert
                            .certificate_type
                            .as_deref()
                            .is_none_or(|kind| kind == "DeviceAttestationPKI")
                })
                .flat_map(|cert| pem_blocks(&cert.pem_cert))
                .collect())
        })
        .buffer_unordered(PARALLEL_FETCHES)
        .collect()
        .await;
    let mut ders = Vec::new();
    for result in results {
        ders.extend(result?);
    }
    if ders.is_empty() {
        return Err("the ledger listed no PAA roots".into());
    }
    Ok(ders)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_bundled_cd_keys() {
        let ders = pem_blocks(CD_SIGNING_KEYS);
        assert_eq!(ders.len(), 5);
        assert!(ders.iter().all(|der| der[0] == 0x30));
    }
}
